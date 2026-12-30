//! Centralised, atomic TOML config persistence.
//!
//! Several subsystems (`Agent::persist_config`, API-profile tooling, federation
//! peers) used to read, patch and rewrite the same config file independently —
//! concurrent writes could silently lose each other's changes. `ConfigStore`
//! serialises cooperating patches via a sibling file lock and publishes each
//! complete document by atomic rename.
//!
//! 归属（解耦计划 B3）：本 crate 属**机制层**——TOML 原子读改写是通用件，
//! 不含任何业务词汇（无 qq/deepseek/panel/workspace/persona 命中，实测）。
//! 物理位置与其它内置模块统一在 `source/modules/`；目录同居不改变它
//! 零业务、零 echo-* 依赖的底座性质。`scripts/deps-policy.txt` 把它登记为零
//! echo-* 依赖的底座 crate。
//!
//! **This crate knows nothing about any section's meaning**: it stores an
//! opaque `toml::Table`. Callers own their sections; `ensure_table` only
//! guarantees "this key is a table" so a hand-edited file cannot panic us.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Error type for config store operations.
#[derive(Debug, thiserror::Error)]
pub enum ConfigStoreError {
    #[error("config read failed: {0}")]
    Read(String),
    #[error("config parse failed: {0}")]
    Parse(String),
    #[error("config serialize failed: {0}")]
    Serialize(String),
    #[error("config write failed: {0}")]
    Write(String),
}

/// Shared, atomic access to one TOML config file.
#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<ConfigStoreInner>,
}

struct ConfigStoreInner {
    path: PathBuf,
    /// Serialises read-modify-write cycles; held across the file I/O so two
    /// patchers cannot interleave and lose updates.
    ///
    /// Deliberately a `std::sync::Mutex` (not tokio): `patch` is called from
    /// both async contexts and from synchronous `ModuleInstance` trait methods.
    write_lock: Mutex<()>,
}

impl ConfigStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(ConfigStoreInner {
                path: path.into(),
                write_lock: Mutex::new(()),
            }),
        }
    }

    /// The config file path this store manages.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// Read the whole document as a TOML table.
    pub fn read(&self) -> Result<toml::Table, ConfigStoreError> {
        let content = std::fs::read_to_string(&self.inner.path)
            .map_err(|e| ConfigStoreError::Read(e.to_string()))?;
        toml::from_str(&content).map_err(|e| ConfigStoreError::Parse(e.to_string()))
    }

    /// Atomically apply `f` to the document and write it back.
    ///
    /// Mutate only owned keys, using the current document inside `f`. Only
    /// missing files start empty. Requires a trusted parent directory, regular
    /// config file (no symlinks) and a reserved, persistent `.lock` sibling.
    /// Blocks until other cooperating writers finish; do not patch recursively.
    /// On Unix replacement retains at most the owner's read/write bits.
    pub fn patch(
        &self,
        f: impl FnOnce(&mut toml::Table) -> Result<(), String>,
    ) -> Result<(), ConfigStoreError> {
        self.edit(|_, exists| {
            let mut root = if exists {
                self.read()?
            } else {
                toml::Table::new()
            };
            f(&mut root).map_err(ConfigStoreError::Write)?;
            let updated = toml::to_string_pretty(&root)
                .map_err(|e| ConfigStoreError::Serialize(e.to_string()))?;
            Ok((Some(updated), ()))
        })
    }

    /// Run a format-preserving editor under the same locks as `patch`.
    /// Read the supplied path inside the callback (second argument: file exists).
    /// Return replacement text or `None` to skip publication, plus the caller's
    /// result. Never write directly or re-enter a writer for this path.
    pub fn edit<T, E: From<ConfigStoreError>>(
        &self,
        f: impl FnOnce(&Path, bool) -> Result<(Option<String>, T), E>,
    ) -> Result<T, E> {
        let _guard = self
            .inner
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = self.path();
        // Lock a permanent sibling, never the inode replaced by rename. Each
        // independent store/process opens its own handle; drop releases it.
        let _lock = lock_writer(path).map_err(|e| ConfigStoreError::Write(format!("lock: {e}")))?;
        let mode = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                #[cfg(unix)]
                let mode = meta.permissions().mode() & 0o600;
                #[cfg(not(unix))]
                let mode = 0o600;
                Some(mode)
            }
            Ok(_) => return Err(ConfigStoreError::Read("expected a regular file".into()).into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(ConfigStoreError::Read(e.to_string()).into()),
        };
        let (updated, result) = f(path, mode.is_some())?;
        if let Some(text) = updated {
            replace(path, text.as_bytes(), mode.unwrap_or(0o600))
                .map_err(|e| ConfigStoreError::Write(format!("replace {}: {e}", path.display())))?;
        }
        Ok(result)
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn private_options(_mode: u32) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    options.mode(_mode);
    options
}

fn lock_writer(path: &Path) -> io::Result<File> {
    let lock_path = sibling(path, ".lock");
    let file = match private_options(0o600).create_new(true).open(&lock_path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&lock_path)?.is_file() {
                return Err(io::Error::other("expected a regular lock file"));
            }
            private_options(0o600).open(lock_path)?
        }
        result => result?,
    };
    file.lock()?;
    Ok(file)
}

fn replace(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = sibling(path, &format!(".tmp.{}.{seq}", std::process::id()));
        let mut file = match private_options(mode).create_new(true).open(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "temporary names exhausted",
    ))
}

/// Get or create a sub-table inside `parent`.
///
/// If the key holds a non-table value (hand-edited/corrupted config), it is
/// replaced with an empty table instead of panicking.
pub fn ensure_table<'a>(parent: &'a mut toml::Table, key: &str) -> &'a mut toml::Table {
    if !matches!(parent.get(key), Some(toml::Value::Table(_))) {
        tracing::warn!(key = %key, "config section is not a table, replacing with empty table");
        parent.insert(key.into(), toml::Value::Table(toml::Table::new()));
    }
    match parent.get_mut(key) {
        Some(toml::Value::Table(t)) => t,
        _ => unreachable!("just inserted a table at {key}"),
    }
}

/// 模块声明文件——本 crate 零 `echo-*` 依赖，因此只暴露字符串，
/// 由组合根解析成 manifest。
pub const MANIFEST_TOML: &str = include_str!("../module.toml");

/// 模块 id：本 crate 在 `catalog` 里的身份。
///
/// 与 `echo-defs` 同理：本 crate 零 `echo-*` 依赖（TOML I/O 不该知道任何
/// 宿主词汇），manifest 因此由组合根用 `push_builtin_identity` 声明。
pub const MODULE_ID: &str = "echo-agent.kernel.config";

#[cfg(test)]
mod tests {
    use super::*;

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "echo-config-store-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> PathBuf {
            self.0.join("config.toml")
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn increment(path: PathBuf) {
        let store = ConfigStore::new(path);
        for _ in 0..12 {
            store
                .patch(|root| {
                    let n = root.get("count").map_or(0, |v| v.as_integer().unwrap());
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    root.insert("count".into(), (n + 1).into());
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn independent_stores_keep_both_updates() {
        let dir = Sandbox::new("threads");
        std::thread::scope(|s| {
            let start = Arc::new(std::sync::Barrier::new(2));
            for _ in 0..2 {
                let start = start.clone();
                let path = dir.path();
                s.spawn(move || {
                    start.wait();
                    increment(path);
                });
            }
        });
        assert_eq!(
            ConfigStore::new(dir.path()).read().unwrap()["count"].as_integer(),
            Some(24)
        );
    }

    #[test]
    fn independent_processes_keep_both_updates() {
        const CHILD: &str = "ECHO_CONFIG_TEST_CHILD_DIR";
        if let Some(name) = std::env::var_os(CHILD) {
            let dir = std::env::temp_dir().join(name);
            assert_eq!(dir.parent(), Some(std::env::temp_dir().as_path()));
            increment(dir.join("config.toml"));
            return;
        }
        let dir = Sandbox::new("processes");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::independent_processes_keep_both_updates"])
            .env(CHILD, dir.0.file_name().unwrap())
            .spawn()
            .unwrap();
        increment(dir.path());
        assert!(child.wait().unwrap().success());
        assert_eq!(
            ConfigStore::new(dir.path()).read().unwrap()["count"].as_integer(),
            Some(24)
        );
    }

    #[test]
    fn bad_input_is_not_empty() {
        let dir = Sandbox::new("bad");
        let store = ConfigStore::new(dir.path());
        for bytes in [b"\xff".as_slice(), b"[broken"] {
            fs::write(store.path(), bytes).unwrap();
            let err = store
                .patch(|_| panic!("must not patch bad input"))
                .unwrap_err();
            if bytes == b"\xff" {
                assert!(matches!(err, ConfigStoreError::Read(_)));
            } else {
                assert!(matches!(err, ConfigStoreError::Parse(_)));
            }
            assert_eq!(fs::read(store.path()).unwrap(), bytes);
        }
    }

    #[test]
    fn failed_rename_removes_temp() {
        let dir = Sandbox::new("rename");
        fs::create_dir(dir.path()).unwrap();
        assert!(replace(&dir.path(), b"content", 0o600).is_err());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_stable_lock() {
        use std::os::unix::fs::MetadataExt;
        let dir = Sandbox::new("private");
        let store = ConfigStore::new(dir.path());
        let lock = sibling(store.path(), ".lock");
        store.patch(|_| Ok(())).unwrap();
        let inode = fs::metadata(&lock).unwrap().ino();
        for path in [store.path(), &lock] {
            assert_eq!(fs::metadata(path).unwrap().mode() & 0o077, 0);
        }
        fs::set_permissions(store.path(), fs::Permissions::from_mode(0o400)).unwrap();
        store.patch(|_| Ok(())).unwrap();
        assert_eq!(fs::metadata(&lock).unwrap().ino(), inode);
        assert_eq!(fs::metadata(store.path()).unwrap().mode() & 0o777, 0o400);
    }

    #[test]
    fn patch_creates_missing_file_and_section() {
        let dir = Sandbox::new("create");
        let path = dir.path();
        let store = ConfigStore::new(path.clone());
        store
            .patch(|root| {
                ensure_table(ensure_table(root, "outer"), "inner")
                    .insert("mode".into(), toml::Value::String("allowlist".into()));
                Ok(())
            })
            .unwrap();
        let root = store.read().unwrap();
        assert_eq!(root["outer"]["inner"]["mode"].as_str(), Some("allowlist"));
    }

    #[test]
    fn patch_preserves_unrelated_sections() {
        let dir = Sandbox::new("preserve");
        let path = dir.path();
        std::fs::write(
            &path,
            "[agent]\nprovider = \"openai\"\nmodel = \"m1\"\n\n[other]\nkeep = true\n",
        )
        .unwrap();
        let store = ConfigStore::new(path.clone());
        store
            .patch(|root| {
                let agent = ensure_table(root, "agent");
                agent.insert("model".into(), toml::Value::String("m2".into()));
                Ok(())
            })
            .unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("model = \"m2\""));
        assert!(
            content.contains("keep = true"),
            "unrelated section lost:\n{content}"
        );
    }

    #[test]
    fn patch_overwrites_non_table_value_safely() {
        let dir = Sandbox::new("nontable");
        let path = dir.path();
        std::fs::write(&path, "[outer]\ninner = \"disabled\"\n").unwrap();
        let store = ConfigStore::new(path.clone());
        store
            .patch(|root| {
                ensure_table(ensure_table(root, "outer"), "inner")
                    .insert("mode".into(), toml::Value::String("none".into()));
                Ok(())
            })
            .unwrap();
        let root = store.read().unwrap();
        assert_eq!(root["outer"]["inner"]["mode"].as_str(), Some("none"));
    }
}

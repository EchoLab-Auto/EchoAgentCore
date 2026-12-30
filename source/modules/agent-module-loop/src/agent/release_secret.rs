//! 每个 Agent 独占一个暂存区。调用方须在记录消息前调用 stage；命令格式
//! 错误或暂存失败时，None 不代表原文可以安全记录。
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const COMMAND: &str = "/configure-github-release ";
const PAT: &str = "github_pat_";
const TTL: Duration = Duration::from_secs(300);
const CAPACITY: usize = 64;
const MAX_FIELD: usize = 4096;
const INVALID: &str = "发布凭据无效或已过期";
const WRITE_FAILED: &str = "无法安全创建发布凭据，或配置已存在";

struct Secret(Box<[u8]>);

impl Drop for Secret {
    fn drop(&mut self) {
        for byte in self.0.iter_mut() {
            // SAFETY: 独占仍有效的字节；volatile 防止释放前的写被优化掉。
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

struct Entry {
    session: Box<str>,
    id: String,
    expires: Instant,
    secret: Secret,
}

#[derive(Default)]
struct State {
    entries: VecDeque<Entry>,
    running: bool,
}

impl State {
    fn purge(&mut self) {
        let now = Instant::now();
        while self.entries.front().is_some_and(|e| e.expires <= now) {
            self.entries.pop_front();
        }
    }
}

#[derive(Default)]
struct Cache {
    state: Mutex<State>,
    changed: Condvar,
}

impl Cache {
    // 不依赖调用线程处于 Tokio runtime。空队列时退出，下一次暂存再启动。
    fn reap(self: Arc<Self>) {
        let mut state = self.state.lock();
        loop {
            state.purge();
            let Some(deadline) = state.entries.front().map(|e| e.expires) else {
                state.running = false;
                return;
            };
            self.changed.wait_until(&mut state, deadline);
        }
    }
}

#[derive(Default)]
pub(crate) struct ReleaseSecrets {
    cache: Arc<Cache>,
}

impl Drop for ReleaseSecrets {
    fn drop(&mut self) {
        self.cache.state.lock().entries.clear();
        self.cache.changed.notify_one();
    }
}

fn split_pat(body: &str) -> Option<(&str, &str, &str)> {
    let mut found = None;
    for (start, _) in body.match_indices(PAT) {
        let tail = &body[start + PAT.len()..];
        let len = tail
            .bytes()
            .take(MAX_FIELD + 1)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        if len < 20 {
            continue;
        }
        if found.is_some() || len > MAX_FIELD {
            return None;
        }
        let end = start + PAT.len() + len;
        found = Some((&body[..start], &body[start..end], &body[end..]));
    }
    found
}

impl ReleaseSecrets {
    pub(crate) fn stage(&self, session: &str, text: &str) -> Option<String> {
        let body = text.strip_prefix(COMMAND)?;
        if session.is_empty() || session.len() > MAX_FIELD {
            return None;
        }
        let (before, token, after) = split_pat(body)?;
        let id = Uuid::new_v4().simple().to_string();
        let hidden = format!("{before}【已隐藏:github-release:{id}】{after}");
        let mut state = self.cache.state.lock();
        state.purge();
        if state.entries.len() >= CAPACITY || state.entries.iter().any(|e| e.id == id) {
            return None;
        }
        if !state.running {
            let cache = Arc::clone(&self.cache);
            std::thread::Builder::new()
                .name("release-expiry".into())
                .spawn(move || cache.reap())
                .ok()?;
            state.running = true;
        }
        state.entries.push_back(Entry {
            session: session.into(),
            id,
            expires: Instant::now() + TTL,
            secret: Secret(token.as_bytes().into()),
        });
        Some(hidden)
    }

    fn take(&self, session: &str, id: &str) -> Result<Secret, &'static str> {
        let mut state = self.cache.state.lock();
        state.purge();
        let index = state
            .entries
            .iter()
            .position(|e| e.id == id && &*e.session == session)
            .ok_or(INVALID)?;
        let entry = state.entries.remove(index).ok_or(INVALID)?;
        if index == 0 {
            self.cache.changed.notify_one();
        }
        if Instant::now() >= entry.expires {
            return Err(INVALID);
        }
        Ok(entry.secret)
    }

    pub(crate) fn configure(&self, session: &str, id: &str) -> Result<(), &'static str> {
        // 先消费再做 I/O；落盘失败也不可重放。
        let secret = self.take(session, id)?;
        let home = std::env::var_os("HOME").ok_or(WRITE_FAILED)?;
        storage::publish(std::path::Path::new(&home), &secret.0).map_err(|_| WRITE_FAILED)
    }
}

// Linux 通用 ABI 的 O_* 常量；其他 ABI 不猜测标志位，不退化为路径检查后写入。
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
mod storage {
    use std::fs::{DirBuilder, File, OpenOptions, Permissions};
    use std::io::{self, Write};
    use std::os::fd::AsRawFd;
    use std::os::raw::{c_char, c_int};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Component, Path, PathBuf};

    const O_DIRECTORY: i32 = 0o200000;
    const O_NOFOLLOW: i32 = 0o400000;
    const O_TMPFILE: i32 = 0o20000000 | O_DIRECTORY;
    const AT_FDCWD: i32 = -100;
    const AT_SYMLINK_FOLLOW: i32 = 0x400;

    unsafe extern "C" {
        fn geteuid() -> u32;
        fn linkat(
            oldfd: c_int,
            old: *const c_char,
            newfd: c_int,
            new: *const c_char,
            flags: c_int,
        ) -> c_int;
    }

    fn fd_path(file: &File) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    fn directory(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_DIRECTORY | O_NOFOLLOW)
            .open(path)
    }

    fn trusted(dir: &File) -> io::Result<()> {
        let meta = dir.metadata()?;
        // SAFETY: geteuid 无参数，无前置条件。
        if meta.uid() != unsafe { geteuid() } || meta.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    }

    fn child(parent: &File, name: &str) -> io::Result<File> {
        let path = fd_path(parent).join(name);
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let dir = directory(&path)?;
        trusted(&dir)?;
        Ok(dir)
    }

    pub(super) fn publish(home: &Path, bytes: &[u8]) -> io::Result<()> {
        if !home.is_absolute() || home == Path::new("/") {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // 每次仅解析一个不可信分量；父目录由打开的 fd 固定。
        let mut dir = directory(Path::new("/"))?;
        for component in home.components().skip(1) {
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = directory(&fd_path(&dir).join(name))?;
        }
        trusted(&dir)?;
        let config = child(&dir, ".config")?;
        let release = child(&config, "echo-release")?;
        release.set_permissions(Permissions::from_mode(0o700))?;
        let mut tmp = OpenOptions::new()
            .write(true)
            .mode(0o600)
            .custom_flags(O_TMPFILE)
            .open(fd_path(&release))?;
        tmp.set_permissions(Permissions::from_mode(0o600))?;
        tmp.write_all(bytes)?;
        tmp.sync_all()?;

        // 只跟随内核提供的匿名文件 fd 链接。目标固定为目录 fd 下的 token，
        // linkat 在目标已存在（含悬空软链）时原子失败；关闭 fd 即回收匿名文件。
        let source = std::ffi::CString::new(format!("/proc/self/fd/{}", tmp.as_raw_fd()))?;
        // SAFETY: 两个 C 字符串和两个文件句柄在调用期间均存活。
        let rc = unsafe {
            linkat(
                AT_FDCWD,
                source.as_ptr(),
                release.as_raw_fd(),
                c"token".as_ptr(),
                AT_SYMLINK_FOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
)))]
mod storage {
    pub(super) fn publish(_: &std::path::Path, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const FAKE: &str = concat!("github_", "pat_", "aB3_456789", "0123456789");

    fn stage(store: &ReleaseSecrets) -> String {
        let text = format!("{COMMAND} 发版：{FAKE}！\n");
        let result = store.stage("s", &text).unwrap();
        let id = result
            .strip_prefix(" 发版：【已隐藏:github-release:")
            .unwrap()
            .strip_suffix("】！\n")
            .unwrap();
        assert_eq!(id.len(), 32);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        id.into()
    }

    #[test]
    fn strict_command_and_unique_token() {
        let store = ReleaseSecrets::default();
        for text in [
            format!(" {COMMAND}{FAKE}"),
            format!("/configure-github-release\t{FAKE}"),
            format!("{COMMAND}{FAKE} {FAKE}"),
            format!("{COMMAND}{}", &FAKE[..FAKE.len() - 1]),
            format!("{COMMAND}nothing"),
            FAKE.into(),
        ] {
            assert!(store.stage("s", &text).is_none());
        }
        assert!(store.cache.state.lock().entries.is_empty());
    }

    #[test]
    fn isolated_bounded_and_single_use() {
        let store = ReleaseSecrets::default();
        let id = stage(&store);
        assert!(ReleaseSecrets::default().take("s", &id).is_err());
        assert!(store.take("other", &id).is_err());
        for _ in 1..CAPACITY {
            stage(&store);
        }
        assert!(store.stage("s", &format!("{COMMAND}{FAKE}")).is_none());
        assert!(&*store.take("s", &id).unwrap().0 == FAKE.as_bytes());
        assert!(store.take("s", &id).is_err());
    }

    #[test]
    fn expiry_on_access_and_without_access() {
        let store = ReleaseSecrets::default();
        let id = stage(&store);
        store.cache.state.lock().entries[0].expires = Instant::now();
        assert!(store.take("s", &id).is_err());
        stage(&store);
        store.cache.state.lock().entries[0].expires = Instant::now() + Duration::from_millis(20);
        store.cache.changed.notify_one();
        let limit = Instant::now() + Duration::from_secs(3);
        while store.cache.state.lock().running {
            assert!(Instant::now() < limit);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(store.cache.state.lock().entries.is_empty());
    }

    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    ))]
    mod disk {
        use super::*;
        use std::fs;
        use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt};
        use std::path::PathBuf;

        struct Home(PathBuf);
        impl Home {
            fn new() -> Self {
                let path = std::env::temp_dir().join(format!("release-{}", Uuid::new_v4()));
                fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
                Self(path)
            }
        }
        impl Drop for Home {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn atomic_no_replace_and_modes() {
            let home = Home::new();
            let path = &home.0;
            std::thread::scope(|scope| {
                let a = scope.spawn(|| storage::publish(path, FAKE.as_bytes()));
                let b = scope.spawn(|| storage::publish(path, FAKE.as_bytes()));
                assert_ne!(a.join().unwrap().is_ok(), b.join().unwrap().is_ok());
            });
            let dir = path.join(".config/echo-release");
            let token = dir.join("token");
            assert!(storage::publish(path, b"other").is_err());
            assert!(fs::read(&token).unwrap() == FAKE.as_bytes());
            assert_eq!(fs::metadata(dir).unwrap().mode() & 0o7777, 0o700);
            assert_eq!(fs::metadata(token).unwrap().mode() & 0o7777, 0o600);
        }

        #[test]
        fn rejects_symlinks_at_every_level() {
            let home = Home::new();
            let outside = Home::new();
            for name in [
                "alias",
                ".config",
                ".config/echo-release",
                ".config/echo-release/token",
            ] {
                let link = home.0.join(name);
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                symlink(&outside.0, &link).unwrap();
                let base = if name == "alias" { &link } else { &home.0 };
                assert!(storage::publish(base, FAKE.as_bytes()).is_err());
                assert!(link.is_symlink());
                fs::remove_file(link).unwrap();
            }
            assert!(fs::read_dir(&outside.0).unwrap().next().is_none());
        }
    }
}

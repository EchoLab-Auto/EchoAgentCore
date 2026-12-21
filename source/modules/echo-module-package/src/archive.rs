//! 模块包归档：确定性 tar.gz 写出 + 安全解包。
//!
//! ## 为什么打包要求「确定性」
//!
//! 同一个源码、同一个工具链应当产出**逐字节相同**的 tar.gz——这样才能把
//! 包的 sha256 写进分发记录 / 锁定表，作为"这份产物是什么"的身份。时间戳、
//! uid/gid、条目顺序都是不确定性的来源，这里统一归零/排序。
//!
//! ## 为什么解包自己写而不是调 `tar` 命令
//!
//! 模块包可能来自外部（本地文件、git 仓库、面板上传），解包是**不可信输入**
//! 的入口：绝对路径、`..` 逃逸、符号链接、设备文件、压缩炸弹都必须当场拒绝。
//! 交给系统 `tar` 再去猜它的参数组合不如在这里逐条检查。

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

/// 解包允许的条目总数上限。
const MAX_ENTRIES: usize = 4096;
/// 解包允许的单文件字节上限。
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
/// 解包允许的解压后总字节上限（防压缩炸弹）。
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// 把 `package_dir` 打成 tar.gz 写到 `out`，归档内顶层目录为 `root_name/`。
///
/// 确定性：条目按相对路径排序、mtime 归零、uid/gid 归零、权限归一
/// （目录与可执行文件 755，其余 644）。
pub fn create_tar_gz(package_dir: &Path, root_name: &str, out: &Path) -> Result<(), String> {
    if let Some(parent) = out.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
    }
    let file =
        File::create(out).map_err(|error| format!("创建 {} 失败：{error}", out.display()))?;
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = tar::Builder::new(encoder);
    builder.follow_symlinks(false);

    let mut entries: Vec<(PathBuf, EntryKind)> = Vec::new();
    for entry in walkdir::WalkDir::new(package_dir).sort_by_file_name() {
        let entry = entry.map_err(|error| format!("遍历包目录失败：{error}"))?;
        let rel = entry
            .path()
            .strip_prefix(package_dir)
            .map_err(|error| format!("路径越界：{error}"))?
            .to_path_buf();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "模块包里不允许符号链接：{}",
                entry.path().display()
            ));
        }
        let meta = entry
            .metadata()
            .map_err(|error| format!("读 {} 失败：{error}", entry.path().display()))?;
        if file_type.is_dir() {
            entries.push((rel, EntryKind::Dir));
        } else if file_type.is_file() {
            #[cfg(unix)]
            let executable = {
                // walkdir 3 的 metadata() 返回自己的 Permissions 类型，
                // mode() 要走 walkdir 的扩展 trait（不是 std 的同名 trait）。
                use walkdir::os::unix::PermissionsExt as _;
                meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            entries.push((rel, EntryKind::File { executable }));
        } else {
            return Err(format!(
                "模块包里不允许的文件类型：{}",
                entry.path().display()
            ));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (rel, kind) in entries {
        let src = package_dir.join(&rel);
        let mut in_archive = PathBuf::from(root_name);
        in_archive.push(&rel);
        let mut header = tar::Header::new_gnu();
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        match kind {
            EntryKind::Dir => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(0o755);
                builder
                    .append_data(&mut header, &in_archive, io::empty())
                    .map_err(|error| format!("写入归档条目 {} 失败：{error}", rel.display()))?;
            }
            EntryKind::File { executable } => {
                header.set_entry_type(tar::EntryType::Regular);
                let meta = fs::metadata(&src)
                    .map_err(|error| format!("读 {} 失败：{error}", src.display()))?;
                header.set_size(meta.len());
                header.set_mode(if executable { 0o755 } else { 0o644 });
                let mut reader = io::BufReader::new(
                    File::open(&src)
                        .map_err(|error| format!("读 {} 失败：{error}", src.display()))?,
                );
                builder
                    .append_data(&mut header, &in_archive, &mut reader)
                    .map_err(|error| format!("写入归档条目 {} 失败：{error}", rel.display()))?;
            }
        }
    }

    let encoder = builder
        .into_inner()
        .map_err(|error| format!("归档收尾失败：{error}"))?;
    let mut file = encoder
        .finish()
        .map_err(|error| format!("gzip 收尾失败：{error}"))?;
    file.flush()
        .map_err(|error| format!("写入 {} 失败：{error}", out.display()))?;
    Ok(())
}

enum EntryKind {
    Dir,
    File { executable: bool },
}

/// 从 tar.gz 文件解包到 `dest`，返回包根目录（含 `module.toml` 的那一层）。
pub fn extract_tar_gz(archive_path: &Path, dest: &Path) -> Result<PathBuf, String> {
    let file = File::open(archive_path)
        .map_err(|error| format!("打开 {} 失败：{error}", archive_path.display()))?;
    extract_reader(file, dest)
}

/// 从内存中的 tar.gz 字节解包到 `dest`，返回包根目录。
pub fn extract_tar_gz_bytes(bytes: &[u8], dest: &Path) -> Result<PathBuf, String> {
    extract_reader(io::Cursor::new(bytes), dest)
}

fn extract_reader<R: Read>(reader: R, dest: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dest).map_err(|error| format!("创建 {} 失败：{error}", dest.display()))?;
    let decoder = GzDecoder::new(reader);
    let mut archive = tar::Archive::new(decoder);
    let mut count = 0usize;
    let mut total: u64 = 0;

    let entries = archive
        .entries()
        .map_err(|error| format!("读取归档失败：{error}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| format!("读取归档条目失败：{error}"))?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(format!("归档条目过多（超过 {MAX_ENTRIES} 条）"));
        }
        let path = entry
            .path()
            .map_err(|error| format!("归档条目路径非法：{error}"))?
            .into_owned();
        let rel = sanitize_relative(&path)?;
        let target = dest.join(&rel);
        if !target.starts_with(dest) {
            return Err(format!("归档条目越界：{}", path.display()));
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|error| format!("创建 {} 失败：{error}", target.display()))?;
            continue;
        }
        if !(entry_type.is_file() || entry_type == tar::EntryType::Continuous) {
            return Err(format!(
                "模块包里不允许的条目类型（符号链接 / 设备 / 硬链接）：{}",
                path.display()
            ));
        }
        let size = entry.size();
        if size > MAX_ENTRY_BYTES {
            return Err(format!(
                "归档条目过大：{}（{size} 字节，上限 {MAX_ENTRY_BYTES}）",
                path.display()
            ));
        }
        total = total.saturating_add(size);
        if total > MAX_UNPACKED_BYTES {
            return Err(format!("解压后总大小超过上限（{MAX_UNPACKED_BYTES} 字节）"));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
        }
        let mut out = File::create(&target)
            .map_err(|error| format!("写 {} 失败：{error}", target.display()))?;
        let copied = io::copy(&mut entry, &mut out)
            .map_err(|error| format!("写 {} 失败：{error}", target.display()))?;
        if copied != size {
            return Err(format!(
                "归档条目 {} 长度不符（声明 {size}，实际 {copied}）",
                path.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = match entry.header().mode() {
                Ok(mode) if mode & 0o111 != 0 => 0o755,
                _ => 0o644,
            };
            let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
        }
    }

    package_root(dest)
}

/// 包根：`dest` 下恰好一个目录且里面有 `module.toml` → 用它；否则用 `dest` 本身。
fn package_root(dest: &Path) -> Result<PathBuf, String> {
    if dest.join("module.toml").is_file() {
        return Ok(dest.to_path_buf());
    }
    let mut subdirs = Vec::new();
    let read =
        fs::read_dir(dest).map_err(|error| format!("读 {} 失败：{error}", dest.display()))?;
    for entry in read {
        let entry = entry.map_err(|error| format!("读 {} 失败：{error}", dest.display()))?;
        if entry.path().is_dir() {
            subdirs.push(entry.path());
        }
    }
    if subdirs.len() == 1 && subdirs[0].join("module.toml").is_file() {
        return Ok(subdirs.remove(0));
    }
    Err(format!("归档里没有找到 module.toml（{}）", dest.display()))
}

/// 归档条目路径必须是纯「正常」分段（不得绝对、不得含 `..`）。
fn sanitize_relative(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Err(format!("归档条目是绝对路径：{}", path.display()));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return Err(format!("归档条目含非法路径分段：{}", path.display())),
        }
    }
    if out.as_os_str().is_empty() {
        return Err("归档条目路径为空".to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("echo-module-package-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_is_deterministic() {
        let root = temp_root("roundtrip");
        let pkg = root.join("pkg");
        fs::create_dir_all(pkg.join("bin/linux-x86_64")).unwrap();
        fs::write(pkg.join("module.toml"), "id = \"x\"\n").unwrap();
        fs::write(pkg.join("bin/linux-x86_64/x"), b"hello").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                pkg.join("bin/linux-x86_64/x"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }

        let a = root.join("a.tar.gz");
        let b = root.join("b.tar.gz");
        create_tar_gz(&pkg, "x-0.1.0-linux-x86_64", &a).unwrap();
        create_tar_gz(&pkg, "x-0.1.0-linux-x86_64", &b).unwrap();
        assert_eq!(
            fs::read(&a).unwrap(),
            fs::read(&b).unwrap(),
            "同一份输入两次打包必须字节相同"
        );

        let out = root.join("out");
        let pkg_root = extract_tar_gz(&a, &out).unwrap();
        assert_eq!(pkg_root, out.join("x-0.1.0-linux-x86_64"));
        assert_eq!(
            fs::read(pkg_root.join("module.toml")).unwrap(),
            b"id = \"x\"\n"
        );
        assert_eq!(
            fs::read(pkg_root.join("bin/linux-x86_64/x")).unwrap(),
            b"hello"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(pkg_root.join("bin/linux-x86_64/x"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755, "可执行位必须保留");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_rejects_escapes() {
        assert!(sanitize_relative(Path::new("a/b")).is_ok());
        assert!(sanitize_relative(Path::new("/etc/passwd")).is_err());
        assert!(sanitize_relative(Path::new("../x")).is_err());
        assert!(sanitize_relative(Path::new("a/../../x")).is_err());
    }
}

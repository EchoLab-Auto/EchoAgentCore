//! mihomo 二进制的定位 / 下载 / 完整性校验。
//!
//! # 为什么模块自己下载
//!
//! 手工装二进制是这套机制最容易烂的一环：版本随 Clash Verge 升级就落后、
//! 换台机器忘了复制、路径写死在 systemd 单元里。让模块自己拿，把"装没装"
//! 从运维知识变成代码事实。
//!
//! # 为什么必须校验
//!
//! 下载来的东西是要**以普通用户权限常驻运行**的网络代理。mihomo 的发布页
//! 不带 `.sha256` 资产（实测 127 个资产里一个都没有），所以"校验"只能是我们
//! 自己钉死哈希：`PINNED` 表里每条都是发布包实测值，对不上就拒绝。
//!
//! 三道闸，任一不过就拒绝启动：
//!
//! 1. `.gz` 的 sha256 == `PINNED[arch].archive_sha256`
//! 2. 解压后二进制的 sha256 == `PINNED[arch].binary_sha256`
//! 3. `mihomo -v` 输出含 `PinnedVersion`（证明它真的能跑，且是那个版本）
//!
//! # 为什么不支持任意版本
//!
//! 钉死版本是校验的前提：给一个"随便什么版本"的开关，哈希就无从钉起。要升级
//! 就改这里的 `PINNED` 常量——一次显式决定，附上新的实测哈希。

use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::settings::Settings;

/// 钉死的 mihomo 版本。
pub const PINNED_VERSION: &str = "v1.19.33";

/// 发布产物的文件名模板（`{arch}` 由 [`arch_tag`] 给）。
const ASSET: &str = "mihomo-linux-{arch}-{version}.gz";
/// 发布页地址前缀。
const RELEASE_BASE: &str = "https://github.com/MetaCubeX/mihomo/releases/download";

/// 一个已核验发布包。
struct Pin {
    /// 发布页架构标签（`amd64` / `arm64`）。
    arch: &'static str,
    /// 下载到的 `.gz` 的 sha256。
    archive_sha256: &'static str,
    /// 解压后二进制的 sha256。
    binary_sha256: &'static str,
}

/// 已核验的发布包（发布包实测值，不是猜的）。
///
/// amd64 两行来自 `v1.19.33` 官方发布包：下载 → sha256 → `gzip -dc` → sha256
/// → `-v` 自检通过。新增架构时照同样流程补一行；**不要**为了"支持更多机器"
/// 而放宽到"哈希为空也放行"。
const PINNED: &[Pin] = &[Pin {
    arch: "amd64",
    archive_sha256: "132f6f3edf9a65e62f04853aed3358472e0b2b7666daa8419edfa2ddf5bb6323",
    binary_sha256: "09c2cb429cf45fb56884ceb91a0e5b17cc8b2c866c07811bcf75dfb59fef7662",
}];

/// 二进制是否已就位（存在 + 可执行 + `-v` 能跑）。
///
/// 只看"文件在"不够：半截下载、权限丢失、架构不对都表现为"文件在"。
pub fn locate(settings: &Settings, data_dir: &Path) -> Result<PathBuf, String> {
    let path = settings.effective_binary_path(data_dir);
    if !path.exists() {
        return Err(format!(
            "mihomo 二进制不存在：{}（可以点「下载二进制」，或把文件放到这个路径）",
            path.display()
        ));
    }
    verify_runnable(&path)?;
    Ok(path)
}

/// 校验一个已有二进制能跑、且版本是钉死的那一版。
fn verify_runnable(path: &Path) -> Result<(), String> {
    let output = std::process::Command::new(path)
        .arg("-v")
        .output()
        .map_err(|error| format!("执行 {} -v 失败：{error}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} -v 退出码非 0（{}），这个文件不是可用的 mihomo",
            path.display(),
            output.status
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if !text.contains("Mihomo") {
        return Err(format!(
            "{} -v 的输出不像 mihomo：{}",
            path.display(),
            text.chars().take(120).collect::<String>()
        ));
    }
    // 版本固定是**校验**的一部分（哈希钉的就是这一版）：版本对不上说明
    // 有人换了文件，此时哈希也必然对不上——但直接说版本更利于排查。
    if !text.contains(PINNED_VERSION) {
        return Err(format!(
            "{} 的版本不是 {PINNED_VERSION}（实测：{}）。要升级请改模块里的 PINNED 常量",
            path.display(),
            text.lines().next().unwrap_or_default()
        ));
    }
    Ok(())
}

/// 当前机器对应的发布页架构标签。
fn arch_tag() -> Result<&'static str, String> {
    match std::env::consts::ARCH {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        other => Err(format!(
            "不支持的架构 {other}：模块只钉了 amd64 / arm64 的发布包哈希。\
             请手工把 mihomo {PINNED_VERSION} 放到二进制路径后重试"
        )),
    }
}

/// 下载并安装二进制（校验失败即删除，不留半成品）。
///
/// 返回安装路径。整个过程同步放在 `spawn_blocking` 里跑（下载 + gunzip 都可能
/// 几十秒），调用方负责别阻塞命令泵。
/// 安装过程里可观察的阶段。
///
/// 为什么是这五步而不是"一个百分比"：只有第一步（下载）的进度是**可测**的
/// ——它来自 HTTP 响应的字节流。后面四步的耗时取决于磁盘与 CPU（sha256 16 MB、
/// `gzip -dc`、原子换名、跑一次 `-v` 自检），每一步都快到不值得再切分子进度，
/// 但**必须**报出来：否则下载到 100% 之后界面会僵在那里，看起来像卡死。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallStep {
    /// 正在下载：已收字节数 + 总字节数（服务端没给 `Content-Length` 时为 `None`）。
    Downloading { downloaded: u64, total: Option<u64> },
    /// 校验下载包的 sha256。
    VerifyingArchive,
    /// `gzip -dc` 解压。
    Extracting,
    /// 校验解压后二进制的 sha256。
    VerifyingBinary,
    /// chmod + 原子换名到目标路径。
    Installing,
    /// 跑一次 `-v` 自检。
    SelfCheck,
}

/// 下载并安装 mihomo 二进制（无进度回调的薄封装）。
pub fn install(settings: &Settings, data_dir: &Path) -> Result<PathBuf, String> {
    install_with_progress(settings, data_dir, &mut |_| {})
}

/// 下载并安装 mihomo 二进制，过程中按阶段回调。
///
/// 回调在**调用线程**上同步执行，调用方要保证它廉价（本模块的实现只做一次
/// 加锁写快照 + 限频日志）。这里刻意不用 channel：安装本身是阻塞的 CPU/IO
/// 活，多一层异步搬运只会让"进度是哪一刻的"变得难说清。
pub fn install_with_progress(
    settings: &Settings,
    data_dir: &Path,
    on_step: &mut dyn FnMut(InstallStep),
) -> Result<PathBuf, String> {
    let arch = arch_tag()?;
    let pin = PINNED
        .iter()
        .find(|pin| pin.arch == arch)
        .ok_or_else(|| {
            format!(
                "模块没有 {arch} 的钉死哈希，无法校验下载内容。\
                 请手工把 mihomo {PINNED_VERSION} 放到二进制路径后重试"
            )
        })?;
    let target = settings.effective_binary_path(data_dir);
    let url = format!("{RELEASE_BASE}/{PINNED_VERSION}/{}", asset_name(arch));

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
    }
    let archive_path = target.with_extension("gz.download");
    tracing::info!(%url, target = %target.display(), "下载 mihomo 二进制");
    download(&url, &archive_path, &mut |downloaded, total| {
        on_step(InstallStep::Downloading { downloaded, total });
    })?;

    on_step(InstallStep::VerifyingArchive);
    let actual_archive = sha256_file(&archive_path)?;
    if actual_archive != pin.archive_sha256 {
        let _ = std::fs::remove_file(&archive_path);
        return Err(format!(
            "下载包的 sha256 不符（期望 {}，实际 {actual_archive}）。\
             已删除下载内容；可能是发布页被替换或网络中间人",
            pin.archive_sha256
        ));
    }

    on_step(InstallStep::Extracting);
    let binary_path = target.with_extension("bin.download");
    gunzip(&archive_path, &binary_path)?;
    let _ = std::fs::remove_file(&archive_path);

    on_step(InstallStep::VerifyingBinary);
    let actual_binary = sha256_file(&binary_path)?;
    if actual_binary != pin.binary_sha256 {
        let _ = std::fs::remove_file(&binary_path);
        return Err(format!(
            "解压后二进制的 sha256 不符（期望 {}，实际 {actual_binary}）",
            pin.binary_sha256
        ));
    }

    // 先 chmod 再原子换名：反过来的话有个瞬间是"新文件但不可执行"。
    on_step(InstallStep::Installing);
    set_executable(&binary_path)?;
    std::fs::rename(&binary_path, &target).map_err(|error| {
        let _ = std::fs::remove_file(&binary_path);
        format!("安装到 {} 失败：{error}", target.display())
    })?;

    // 最后一道：真的能跑。
    on_step(InstallStep::SelfCheck);
    if let Err(error) = verify_runnable(&target) {
        let _ = std::fs::remove_file(&target);
        return Err(error);
    }
    tracing::info!(target = %target.display(), "mihomo 二进制已安装并校验通过");
    Ok(target)
}

fn asset_name(arch: &str) -> String {
    ASSET
        .replace("{arch}", arch)
        .replace("{version}", PINNED_VERSION)
}

/// 下载到 `path`（16MB 级别的文件给足 5 分钟），边写边报字节数。
///
/// 为什么不用 `std::io::copy`：它是"一次性搬到完"，中途没有任何可观察点。
/// 而这一步在慢链路上可以持续几分钟——用户唯一的反馈是按钮一直转圈，直到
/// 面板 15 秒的服务超时先把它判死（真实踩过：界面报超时，后台其实还在下）。
/// 分块读 + 每块回调，才能让"下到哪了"成为可查事实。
fn download(
    url: &str,
    path: &Path,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    use std::io::Read;

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|error| format!("构造 HTTP 客户端失败：{error}"))?;
    let mut response = client
        .get(url)
        .header("User-Agent", "echo-agent-proxy")
        .send()
        .map_err(|error| format!("下载失败：{error}"))?;
    if !response.status().is_success() {
        return Err(format!("下载失败：HTTP {}", response.status()));
    }
    // GitHub 的 release 资产会带 `Content-Length`；拿不到时 total=None，
    // 前端退化成"不确定进度"（无限流动条），而不是假装有百分比。
    let total = response.content_length();
    let mut file = std::fs::File::create(path)
        .map_err(|error| format!("创建 {} 失败：{error}", path.display()))?;

    let mut buffer = vec![0u8; 64 * 1024];
    let mut downloaded = 0u64;
    on_progress(0, total);
    loop {
        let read = response
            .read(&mut buffer)
            .map_err(|error| format!("读取下载流失败：{error}"))?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])
            .map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
        downloaded += read as u64;
        on_progress(downloaded, total);
    }
    file.flush()
        .map_err(|error| format!("刷新 {} 失败：{error}", path.display()))?;
    Ok(())
}

/// `gzip -dc` 解压。
///
/// 不引 `flate2`：整个模块只需要解一次 gzip，而 `gzip` 在任何装了 systemd 的
/// Linux 上都在。缺 `gzip` 时给一句能照做的错误，比多背一个依赖好。
fn gunzip(archive: &Path, out: &Path) -> Result<(), String> {
    let output = std::process::Command::new("gzip")
        .arg("-dc")
        .arg(archive)
        .output()
        .map_err(|error| format!("调用 gzip 失败：{error}（系统缺 gzip？）"))?;
    if !output.status.success() {
        return Err(format!(
            "gzip 解压失败：{}",
            String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(200)
                .collect::<String>()
        ));
    }
    std::fs::write(out, &output.stdout)
        .map_err(|error| format!("写入 {} 失败：{error}", out.display()))
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("设置可执行位失败：{error}"))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// 文件 sha256（小写十六进制）。
fn sha256_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|error| format!("打开 {} 失败：{error}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_name_matches_the_release_layout() {
        assert_eq!(
            asset_name("amd64"),
            "mihomo-linux-amd64-v1.19.33.gz",
            "文件名拼错会让下载 404，而错误信息看起来像网络问题"
        );
    }

    /// 钉死的哈希必须是完整 64 位十六进制——空哈希等于没有校验。
    #[test]
    fn pinned_hashes_are_well_formed() {
        assert!(!PINNED.is_empty());
        for pin in PINNED {
            assert_eq!(pin.archive_sha256.len(), 64, "{} 的包哈希", pin.arch);
            assert_eq!(pin.binary_sha256.len(), 64, "{} 的二进制哈希", pin.arch);
            assert!(pin.archive_sha256.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(pin.binary_sha256.chars().all(|c| c.is_ascii_hexdigit()));
            assert_ne!(pin.archive_sha256, pin.binary_sha256, "别把两份哈希抄成一份");
        }
    }

    #[test]
    fn current_arch_is_classified() {
        // 本仓的开发/部署目标是 x86_64 与 aarch64；其它架构要显式报错而不是猜。
        match std::env::consts::ARCH {
            "x86_64" | "aarch64" => assert!(arch_tag().is_ok()),
            _ => assert!(arch_tag().is_err()),
        }
    }

    #[test]
    fn missing_binary_error_names_the_path() {
        let settings = Settings::default();
        let error = locate(&settings, Path::new("/nonexistent-proxy-dir")).unwrap_err();
        assert!(error.contains("不存在"), "{error}");
        assert!(error.contains("/nonexistent-proxy-dir"), "{error}");
    }

    #[test]
    fn sha256_of_known_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "echo-proxy-sha-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x");
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不是 mihomo 的可执行文件必须被拒——否则症状是"启动成功但立刻退出"。
    #[test]
    fn non_mihomo_executable_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "echo-proxy-notmihomo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fake");
        std::fs::write(&path, b"#!/bin/sh\necho hello\n").unwrap();
        set_executable(&path).unwrap();
        let error = verify_runnable(&path).unwrap_err();
        assert!(error.contains("不像 mihomo"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

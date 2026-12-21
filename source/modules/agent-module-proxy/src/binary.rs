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

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::settings::Settings;

/// 钉死的 mihomo 版本。
pub const PINNED_VERSION: &str = "v1.19.33";

/// 发布产物的文件名模板（`{arch}` 由 [`arch_tag`] 给）。
const ASSET: &str = "mihomo-linux-{arch}-{version}.gz";
/// 发布页地址前缀。
const RELEASE_BASE: &str = "https://github.com/MetaCubeX/mihomo/releases/download";

/// 内置 GitHub 加速前缀（按序尝试，失败的自动跳过，最后仍回退直连）。
///
/// 为什么内置而不是让用户自己填：装代理是**第一次用这个模块**的第一件事，
/// 而直连 GitHub 在国内的实测表现是 6 KB/s + 中途挂死——要求用户先知道
/// "要配个镜像"才能装上二进制，等于把门槛设在入门处。
///
/// 列多的意义是容错：这些公益站点会轮着挂（实测 `ghproxy.net` 与
/// `mirror.ghproxy.com` 已不可用），单个候选不足以保证可用。
const DEFAULT_MIRRORS: &[&str] = &["https://ghfast.top/", "https://gh-proxy.com/"];

/// 总下载尝试次数（每次失败都从**已下字节**续传，并换下一个源）。
const MAX_DOWNLOAD_ATTEMPTS: usize = 10;

/// 单次尝试的时间上限。
///
/// 这是"总超时"而不是"读超时"（reqwest 的 blocking 客户端没有读超时），所以
/// 必须大于"正常情况下下完 22 MB"所需的时间：实测镜像 2 MB/s → 11 秒；给
/// 120 秒，即慢到 190 KB/s 也能一次下完。超过它就当这条连接已死——因为
/// 直连挂死的表现正是"连着但不再来数据"，等 5 分钟只会白等。
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(120);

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
    let sources = download_sources(settings, &url);
    tracing::info!(
        target = %target.display(),
        sources = sources.len(),
        first = %sources.first().map(String::as_str).unwrap_or(""),
        "下载 mihomo 二进制"
    );
    download_resilient(&sources, &archive_path, &mut |downloaded, total| {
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

/// 本次下载的**候选源列表**（镜像优先，GitHub 直连兜底）。
///
/// `release_url` 是 GitHub 上的原始地址。返回的每一项都指向同一份字节——
/// 校验靠后面的钉死哈希，所以源只是"哪条路更快"，不是"信谁"。
pub fn download_sources(settings: &Settings, release_url: &str) -> Vec<String> {
    let configured = settings.download_mirror.trim();
    let mirrors: Vec<&str> = if configured.eq_ignore_ascii_case("direct") {
        Vec::new()
    } else if configured.is_empty() {
        DEFAULT_MIRRORS.to_vec()
    } else {
        configured
            .split(',')
            .map(str::trim)
            .filter(|prefix| !prefix.is_empty())
            .collect()
    };

    let mut sources: Vec<String> = mirrors
        .into_iter()
        // 前缀式镜像：`https://ghfast.top/` + 完整原始 URL。
        .map(|prefix| {
            let prefix = prefix.trim_end_matches('/');
            format!("{prefix}/{release_url}")
        })
        .collect();
    // 直连永远在最后：它是"兜底"而不是"首选"——国内实测它是所有选项里最慢
    // 且最容易中途挂死的那个，但网络本来就通的地方直连最快，所以留着。
    sources.push(release_url.to_string());
    sources
}

/// 已有文件大小（续传起点；文件不存在算 0）。
fn partial_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// 多源 + 断点续传地下载。
///
/// ## 为什么要重试而不是"失败就报错"
///
/// 直连 GitHub 在这台机器上的实测表现是：能连上、能收到前几百 KB、然后**连接
/// 挂死不再来数据**（reqwest 报 `request or response body error`）。这类中断
/// 与"域名解析不了"不同——它不是配置错误，重连一次通常就继续了。所以正确
/// 的处理不是让用户读一句错误，而是自己重连续传。
///
/// ## 为什么每次尝试只有 120 秒
///
/// 挂死的连接不会自己报错，它会一直占着。若不设上限，一次挂死就白等 5 分钟
/// （旧实现的总超时），而期间用户只能看着进度条不动。断开重连比干等更划算：
/// 已下的字节都留着，续传不会浪费。
fn download_resilient(
    sources: &[String],
    path: &Path,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    if sources.is_empty() {
        return Err("没有可用的下载源".into());
    }
    let mut last_error = String::new();
    // 每一轮换一个源（轮转），这样某个镜像挂了不会一直重试它。
    for attempt in 0..MAX_DOWNLOAD_ATTEMPTS {
        let source = &sources[attempt % sources.len()];
        let resume_from = partial_len(path);
        match download_once(source, path, resume_from, on_progress) {
            Ok(()) => return Ok(()),
            Err(error) => {
                tracing::warn!(
                    attempt = attempt + 1,
                    total = MAX_DOWNLOAD_ATTEMPTS,
                    %source,
                    resume_from,
                    %error,
                    "下载中断，换源续传"
                );
                last_error = error;
                // 退避：立刻重连在"连接被限流"的场景下只会继续被拒。
                let backoff = 300u64 * (attempt as u64 + 1);
                std::thread::sleep(Duration::from_millis(backoff.min(2000)));
            }
        }
    }
    Err(format!(
        "下载失败（已尝试 {MAX_DOWNLOAD_ATTEMPTS} 次，每次从断点续传）：{last_error}。\n\
         常见原因：GitHub 及其加速站在本机网络下不可达或频繁中断。\
         对策：在「设置」里把「下载镜像」改成可用的前缀（留空=用内置候选，\
         填 direct=只用直连），或手工把 mihomo {PINNED_VERSION} 放到二进制路径。"
    ))
}

/// 从**一个**源下载，支持从 `resume_from` 续传。
///
/// 服务器对 `Range` 的三种回应都要处理：
/// - `206` —— 按请求续传（正常路径）；
/// - `200` —— 忽略了 Range（部分镜像如此），必须**截断重写**，否则会得到
///   "旧前缀 + 新全文"的拼接文件（哈希必然对不上，但错因难以自证）；
/// - `416` —— 请求的起点已超过文件长度，说明之前其实已经下满了。
fn download_once(
    url: &str,
    path: &Path,
    resume_from: u64,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(ATTEMPT_TIMEOUT)
        .build()
        .map_err(|error| format!("构造 HTTP 客户端失败：{error}"))?;

    let mut request = client.get(url).header("User-Agent", "echo-agent-proxy");
    if resume_from > 0 {
        request = request.header("Range", format!("bytes={resume_from}-"));
    }
    let response = request
        .send()
        .map_err(|error| format!("连接下载源失败：{error}"))?;

    let status = response.status();
    if status.as_u16() == 416 {
        // 服务端说"你要的位置超过文件尾"——之前已经下满了。
        return Ok(());
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }

    let resuming = status.as_u16() == 206;
    // 总大小：续传时是 `内容范围的总长`，全新下载时是 Content-Length。
    let total = if resuming {
        content_range_total(&response).or_else(|| {
            response
                .content_length()
                .map(|length| length.saturating_add(resume_from))
        })
    } else {
        response.content_length()
    };

    let mut file = if resuming {
        // append：保留已下的字节。
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .map_err(|error| format!("打开 {} 失败：{error}", path.display()))?
    } else {
        // 200（服务器忽略 Range）或全新下载：必须截断，否则拼出坏文件。
        std::fs::File::create(path)
            .map_err(|error| format!("创建 {} 失败：{error}", path.display()))?
    };

    let start_at = if resuming { resume_from } else { 0 };
    on_progress(start_at, total);
    let mut downloaded = start_at;
    let mut buffer = vec![0u8; 64 * 1024];
    let mut response = response;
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

    // 短读判定：连接提前结束但没报错（服务端半关闭）也要当失败，让外层续传。
    if let Some(total) = total {
        if downloaded < total {
            return Err(format!("连接提前结束（已收 {downloaded}/{total} 字节）"));
        }
    }
    Ok(())
}

/// 从 `Content-Range: bytes 100-999/1000` 里取总长 `1000`。
fn content_range_total(response: &reqwest::blocking::Response) -> Option<u64> {
    let value = response.headers().get("content-range")?.to_str().ok()?;
    let total = value.rsplit('/').next()?.trim();
    total.parse().ok()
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
    // digest 0.11 的输出类型不再实现 LowerHex，自己转小写十六进制。
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 多源下载与续传（2026-12）────────────────────────────────────
    //
    // 真实触发场景：直连 GitHub 在国内是"连得上、收到几百 KB、然后挂死"
    // （reqwest 报 `request or response body error`）。下面这些用例钉住修复
    // 后必须成立的三件事：源列表以镜像为主、失败要能续传、续传不能被服务器
    // 忽略 Range 而拼出坏文件。

    fn release_url() -> String {
        format!("{RELEASE_BASE}/{PINNED_VERSION}/{}", asset_name("amd64"))
    }

    #[test]
    fn default_sources_put_mirrors_first_and_direct_last() {
        let sources = download_sources(&Settings::default(), &release_url());
        assert_eq!(sources.len(), DEFAULT_MIRRORS.len() + 1);
        for (index, mirror) in DEFAULT_MIRRORS.iter().enumerate() {
            assert!(
                sources[index].starts_with(mirror.trim_end_matches('/')),
                "第 {index} 个源应是镜像：{}",
                sources[index]
            );
            // 镜像 = 前缀 + 完整原始 URL（不是只拼路径）。
            assert!(sources[index].ends_with(&release_url()), "{}", sources[index]);
        }
        assert_eq!(
            sources.last().unwrap(),
            &release_url(),
            "直连必须留作兜底且排最后"
        );
    }

    #[test]
    fn direct_setting_drops_mirrors() {
        let settings = Settings {
            download_mirror: "direct".into(),
            ..Settings::default()
        };
        let sources = download_sources(&settings, &release_url());
        assert_eq!(sources, vec![release_url()], "direct = 只用直连");
    }

    #[test]
    fn custom_mirror_replaces_defaults_and_tolerates_slash() {
        let settings = Settings {
            // 尾斜杠、多余空白都要容错——用户是手填的。
            download_mirror: " https://example.com/gh/ , https://b.test ".into(),
            ..Settings::default()
        };
        let sources = download_sources(&settings, &release_url());
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0], format!("https://example.com/gh/{}", release_url()));
        assert_eq!(
            sources[1],
            format!("https://b.test/{}", release_url()),
            "前缀自带斜杠时不能拼出 //，没有时也不能漏"
        );
        assert_eq!(sources[2], release_url(), "自定义镜像失败仍回退直连");
    }

    #[test]
    fn partial_len_reads_existing_bytes_and_missing_is_zero() {
        let dir = std::env::temp_dir().join(format!(
            "echo-proxy-len-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("part");
        assert_eq!(partial_len(&path), 0, "文件不存在 = 从 0 开始");
        std::fs::write(&path, b"0123456789").unwrap();
        assert_eq!(partial_len(&path), 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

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

        // 前置条件：这个临时目录必须允许执行。`/tmp` 挂 noexec 的机器上
        // （容器里很常见）这个用例永远跑不起来——它测的是"版本不符要拒绝"，
        // 而不是"没有执行权限时报什么"。把它当环境限制跳过，而不是让它
        // 常年红着把真正的失败埋掉（此前就是这样：这条失败与改动无关，
        // 每次都得人工回忆一遍）。
        if let Err(error) = std::process::Command::new(&path).arg("-v").output() {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("跳过：临时目录不允许执行（{error}），本机无法验证版本拒绝逻辑");
            return;
        }

        let error = verify_runnable(&path).unwrap_err();
        assert!(error.contains("不像 mihomo"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

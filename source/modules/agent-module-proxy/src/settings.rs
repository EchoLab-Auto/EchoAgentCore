//! 模块设置与落盘目录。
//!
//! # 为什么不放 `[module.config]`
//!
//! 那一段是**启动期只读**的（`MountContext::config()` 一次性反序列化）。
//! 而本模块的设置几乎每一项都要被面板改（订阅地址、端口、允许地区），改完
//! 必须**立刻生效**——`core.toml` 那条路要么重启 Core，要么由宿主代写，
//! 两条都不合适：代理模块的设置不是 Core 的设置。
//!
//! 所以设置落在模块自己的数据目录（`settings.json`），面板经 `InvokeService`
//! 写，模块自己读写。这与 workspace 模块"store 由模块自己拥有"同一口径。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 出厂默认数据目录：`$XDG_DATA_HOME/echo-agent-core/proxy`。
///
/// 跟 Core 的其它数据（会话 / 附件 / 令牌）同根：这些都是"本机这份数据"，
/// 升级、重启都该留着。`ECHO_PROXY_DIR` 可覆盖（测试与多实例部署用）。
pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ECHO_PROXY_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("echo-agent-core").join("proxy")
}

/// OpenAI 支持地区的出厂白名单。
///
/// **刻意不含** HK / MO / CN / TW / RU：这些地区被 OpenAI 明确拒绝
/// （实测 HK 一律 `403 unsupported_country_region_territory`）。名单本身是
/// 保守近似——最终判据永远是 `chatgpt.com/cdn-cgi/trace` 返回的 `loc=`，
/// 这里只用来**收窄候选**，少探几个必然失败的节点。
pub const DEFAULT_ALLOWED_COUNTRIES: &str =
    "US,CA,GB,DE,FR,NL,JP,KR,SG,AU,NZ,IE,ES,IT,SE,NO,FI,DK,PL,PT,AT,BE,CH,IL,AE,SA,IN,BR,MX,ZA";

/// 节点名里出现这些词就不是真节点（机场把余额/到期信息也塞进 proxies 列表）。
pub const DEFAULT_EXCLUDE_KEYWORDS: &[&str] =
    &["剩余流量", "套餐到期", "官网", "订阅", "过期", "重置"];

/// 模块设置（`settings.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 订阅地址（Clash 格式，机场给的 URL）。空 = 未配置，模块不启动代理。
    pub subscription_url: String,
    /// 拉订阅时带的 `User-Agent`。
    ///
    /// 默认伪装成 Clash Verge：多数机场按 UA 决定下发 Clash / base64 / 明文
    /// 三种格式中的哪一种，不带 UA 常拿到 base64 列表（mihomo 的
    /// `proxy-providers` 也能吃，但拿不到规则与分组）。
    pub subscription_user_agent: String,
    /// 本地混合代理端口（HTTP + SOCKS）。LLM provider 连这个。
    pub mixed_port: u16,
    /// REST 控制口（TCP；Clash Verge 用 unix socket，两者不能共用路径）。
    pub controller_port: u16,
    /// 内置 DNS 监听端口（fake-ip）。与 mixed_port 错开，避免和别的实例抢。
    pub dns_port: u16,
    /// mihomo 二进制路径。空 = `<data_dir>/bin/mihomo`。
    pub binary_path: String,
    /// 下载二进制时用的 GitHub 加速前缀（逗号分隔；**空 = 用内置候选**）。
    ///
    /// ## 为什么需要它
    ///
    /// 发布包在 GitHub Releases 上，而直连在国内实测 6 KB/s 且会中途挂死
    /// （表现为 `request or response body error`）。这个模块存在的理由就是
    /// "要出境"，但**下载它自己**这一步绕不开 GitHub——鸡生蛋。
    ///
    /// ## 为什么走镜像不降低安全性
    ///
    /// 校验是**钉死的 sha256**（`binary::PINNED`），不是"信这个域名"：镜像
    /// 给什么都会被哈希检查一遍，对不上就删掉并报错。所以镜像只是换了条更
    /// 快的路，不是换了个信任对象。
    ///
    /// 取值：
    /// - 空 —— 用内置候选（`ghfast.top` 等）并由它们回退直连；
    /// - `direct` —— 只用 GitHub 直连（网络本来就通、或不想经第三方）；
    /// - 其它 —— 逗号分隔的前缀，按序尝试，最后仍回退直连。
    pub download_mirror: String,
    /// systemd 作用域：`auto`（默认）/ `system` / `user`。
    ///
    /// ## 为什么需要它
    ///
    /// 单元跑在哪个 manager 里决定了该敲 `systemctl` 还是 `systemctl --user`。
    /// 两者是**两套互不可见的 manager**：敲错不是报错而是"查无此单元"——不，
    /// 更糟：这台机器上 `--user` 根本没有 bus，于是报
    /// `Failed to connect to bus: No medium found`，而用户完全看不出"是作用域
    /// 选错了"。
    ///
    /// `auto` 的判定顺序（与 `scripts/update.sh` 同源，避免两处口径分叉）：
    /// 1. 环境变量 `ECHO_SERVICE_SCOPE`——install.sh 把它写进 Core 的 unit，
    ///    是最可信的来源（"我自己正被哪个 manager 管着"）；
    /// 2. `/etc/systemd/system/echo-agent-core.service` 是否存在——手工在
    ///    shell 里跑时没有 1，只能看文件；
    /// 3. 兜底 `user`（历史默认值）。
    pub service_scope: String,
    ///
    /// 用**独立单元**而不是 `--scope`：这样 Core 重启（或自更新）时代理不会
    /// 跟着退出——重启期间 provider 一挂就要重新等代理就绪，而这些请求本来
    /// 是可以直接成功的。
    pub unit_name: String,
    /// 允许的落地国家码（逗号分隔，ISO 3166-1 alpha-2）。
    pub allowed_countries: String,
    /// 节点名排除词（机场把"剩余流量：12 GB"这类条目也当节点发下来）。
    pub exclude_keywords: Vec<String>,
    /// 启动 Core 时自动拉起代理（`auto_start = false` 时面板显式点启动）。
    pub auto_start: bool,
    /// `refresh` 时是否顺带挑节点（挑节点要逐个探测，慢；默认开）。
    pub pick_after_refresh: bool,
    /// 后台自愈：定时检查代理进程与当前节点，坏了自动修。
    ///
    /// 关掉它的唯一场景是"我要手工控节点、不想被自动切换打扰"。默认开——
    /// 这套机制此前失效两次都是"没人知道它坏了"，而自动检查正是治这个的。
    pub auto_heal: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            subscription_url: String::new(),
            subscription_user_agent: "clash-verge/v2.0.0".into(),
            mixed_port: 17897,
            controller_port: 19097,
            dns_port: 11053,
            binary_path: String::new(),
            download_mirror: String::new(),
            service_scope: "auto".into(),
            unit_name: "echo-agent-proxy".into(),
            allowed_countries: DEFAULT_ALLOWED_COUNTRIES.into(),
            exclude_keywords: DEFAULT_EXCLUDE_KEYWORDS
                .iter()
                .map(|word| word.to_string())
                .collect(),
            auto_start: true,
            pick_after_refresh: true,
            auto_heal: true,
        }
    }
}

impl Settings {
    /// 允许的国家码（大写、去重）。
    pub fn allowed_country_codes(&self) -> Vec<String> {
        self.allowed_countries
            .split(',')
            .map(|code| code.trim().to_ascii_uppercase())
            .filter(|code| !code.is_empty() && code.len() == 2)
            .collect()
    }

    /// mihomo 二进制实际路径（设置给了就用设置，否则落在数据目录）。
    pub fn effective_binary_path(&self, data_dir: &Path) -> PathBuf {
        if self.binary_path.trim().is_empty() {
            data_dir.join("bin").join("mihomo")
        } else {
            PathBuf::from(self.binary_path.trim())
        }
    }

    /// 订阅是否已配置（没配置就不该尝试启动——错误会更靠后、更难懂）。
    pub fn has_subscription(&self) -> bool {
        let url = self.subscription_url.trim();
        url.starts_with("http://") || url.starts_with("https://")
    }

    /// 校验并归一。返回的错误**直接给人看**（面板原样显示）。
    pub fn validate(&self) -> Result<(), String> {
        if self.mixed_port == 0 || self.controller_port == 0 || self.dns_port == 0 {
            return Err("端口不能为 0".into());
        }
        let ports = [self.mixed_port, self.controller_port, self.dns_port];
        for (index, port) in ports.iter().enumerate() {
            if ports[index + 1..].contains(port) {
                return Err(format!(
                    "端口重复（{port}）：mixed / controller / dns 必须互不相同，\
                     否则第二个监听会失败"
                ));
            }
        }
        if !self.subscription_url.trim().is_empty() {
            let url = self.subscription_url.trim();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err("订阅地址必须是 http:// 或 https:// 开头".into());
            }
        }
        if self.allowed_country_codes().is_empty() {
            return Err("允许地区不能为空（至少写一个两位国家码，如 US,JP,SG）".into());
        }
        if self.unit_name.trim().is_empty() {
            return Err("单元名不能为空".into());
        }
        Ok(())
    }

    /// 代理 URL（provider 连这个）。
    pub fn proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.mixed_port)
    }
}

/// 设置文件路径。
pub fn settings_path(data_dir: &Path) -> PathBuf {
    data_dir.join("settings.json")
}

/// 读设置：文件不存在 → 默认值（首次使用是正常状态，不是错误）。
///
/// 损坏时**报错而不是静默回落默认**：静默会把"用户填的订阅地址"变成
/// "订阅地址为空"，面板上看起来像配置丢了。
pub fn load(data_dir: &Path) -> Result<Settings, String> {
    let path = settings_path(data_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settings::default())
        }
        Err(error) => return Err(format!("读取 {} 失败：{error}", path.display())),
    };
    serde_json::from_str(&text)
        .map_err(|error| format!("解析 {} 失败：{error}（文件被改坏了？）", path.display()))
}

/// 写设置（临时文件 + 原子 rename，权限 0600）。
///
/// 0600 不是洁癖：订阅地址里带 token，等价于机场账号凭证。
pub fn save(data_dir: &Path, settings: &Settings) -> Result<(), String> {
    std::fs::create_dir_all(data_dir)
        .map_err(|error| format!("创建 {} 失败：{error}", data_dir.display()))?;
    let path = settings_path(data_dir);
    let body = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("序列化设置失败：{error}"))?;
    let temporary = path.with_extension(format!("json.part{}", std::process::id()));
    write_private(&temporary, body.as_bytes())?;
    std::fs::rename(&temporary, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("提交 {} 失败：{error}", path.display())
    })
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| format!("打开 {} 失败：{error}", path.display()))?;
    file.write_all(bytes)
        .map_err(|error| format!("写入 {} 失败：{error}", path.display()))
}

#[cfg(not(unix))]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|error| format!("写入 {} 失败：{error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_use_the_channel_specific_port() {
        let settings = Settings::default();
        assert_eq!(settings.proxy_url(), "http://127.0.0.1:17897");
        assert!(!settings.has_subscription(), "出厂没有订阅地址");
        assert!(settings.validate().is_ok(), "默认值必须自洽");
    }

    /// 端口撞车是最常见的手改错误：两个监听抢一个口，第二个静默失败，
    /// 表现为"改了配置没生效"。
    #[test]
    fn duplicate_ports_are_rejected_with_the_number() {
        let settings = Settings {
            controller_port: 17897,
            ..Settings::default()
        };
        let error = settings.validate().unwrap_err();
        assert!(error.contains("17897"), "{error}");
        assert!(error.contains("重复"), "{error}");
    }

    #[test]
    fn subscription_must_be_http() {
        let settings = Settings {
            subscription_url: "file:///etc/passwd".into(),
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
        let ok = Settings {
            subscription_url: "https://example.com/sub".into(),
            ..Settings::default()
        };
        assert!(ok.has_subscription());
        assert!(ok.validate().is_ok());
    }

    #[test]
    fn allowed_countries_are_normalised() {
        let settings = Settings {
            allowed_countries: " us , JP ,,sg ".into(),
            ..Settings::default()
        };
        assert_eq!(
            settings.allowed_country_codes(),
            vec!["US".to_string(), "JP".to_string(), "SG".to_string()]
        );
        let empty = Settings {
            allowed_countries: "  ".into(),
            ..Settings::default()
        };
        assert!(empty.validate().is_err(), "空名单会让筛出 0 个节点");
    }

    #[test]
    fn binary_path_defaults_under_data_dir() {
        let settings = Settings::default();
        assert_eq!(
            settings.effective_binary_path(Path::new("/data/proxy")),
            PathBuf::from("/data/proxy/bin/mihomo")
        );
        let custom = Settings {
            binary_path: "/usr/local/bin/mihomo".into(),
            ..Settings::default()
        };
        assert_eq!(
            custom.effective_binary_path(Path::new("/data/proxy")),
            PathBuf::from("/usr/local/bin/mihomo")
        );
    }

    #[test]
    fn save_and_load_roundtrip_is_private() {
        let dir = std::env::temp_dir().join(format!(
            "echo-proxy-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let settings = Settings {
            subscription_url: "https://example.com/sub".into(),
            mixed_port: 27897,
            ..Settings::default()
        };
        save(&dir, &settings).unwrap();
        let loaded = load(&dir).unwrap();
        assert_eq!(loaded.mixed_port, 27897);
        assert_eq!(loaded.subscription_url, "https://example.com/sub");
        // 缺文件 ≠ 错误
        assert_eq!(
            load(&dir.join("missing")).unwrap().mixed_port,
            Settings::default().mixed_port
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(settings_path(&dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "订阅地址带 token，等价于账号凭证");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 坏文件必须报错——静默回落默认会让"订阅地址"看起来凭空丢了。
    #[test]
    fn corrupt_file_is_an_error_not_a_reset() {
        let dir = std::env::temp_dir().join(format!(
            "echo-proxy-corrupt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(settings_path(&dir), b"{not json").unwrap();
        let error = load(&dir).unwrap_err();
        assert!(error.contains("解析"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

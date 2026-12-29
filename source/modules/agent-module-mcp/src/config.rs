//! `[module.config]` 的形状（模块的唯一配置面）。
//!
//! # 为什么配置只走 `modules.toml`
//!
//! 本模块会**拉起第三方进程**。把"要不要跑某个 server、跑哪个命令"收进一个
//! 部署方手写的计划文件，比收进面板的点击式表单更可控：谁想加一个 server，
//! 就得在配置文件里写下完整命令行——那一步本身就是一次显式的安全决定。
//!
//! 面板里加 server 需要动 Core（配置回写）与前端，成本翻倍；而 server 清单
//! 变化频率以"周"计，不是"每次使用"。所以 v1 不做。
//!
//! # 缺省值为什么是这几个数
//!
//! - `startup_budget_ms = 3500`：宿主的**握手总超时是 5 秒**（
//!   `echo-module-host::supervisor::HANDSHAKE_TIMEOUT`），`configure` 必须在
//!   那之前返回。留 1.5 秒给进程启动与帧往返。
//! - `call_timeout_secs = 120`：MCP 工具里既有毫秒级查询，也有跑几分钟的
//!   构建/索引。120 秒够用，且远小于宿主 600 秒的外圈上限——模块自己先超时，
//!   能给出"哪个 server 超时了"这种可定位的错误。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 握手阶段等待 server 就绪的总预算（毫秒）。
pub const DEFAULT_STARTUP_BUDGET_MS: u64 = 3500;
/// 单次 `tools/call` 的默认超时（秒）。
pub const DEFAULT_CALL_TIMEOUT_SECS: u64 = 120;
/// 工具名前缀。宿主侧看到的形状：`mcp__<server>__<tool>`。
pub const DEFAULT_TOOL_PREFIX: &str = "mcp__";
/// 单次调用结果的文本上限（字节）。超限截断并注明。
pub const DEFAULT_MAX_RESULT_BYTES: usize = 256 * 1024;

fn default_startup_budget() -> u64 {
    DEFAULT_STARTUP_BUDGET_MS
}
fn default_call_timeout() -> u64 {
    DEFAULT_CALL_TIMEOUT_SECS
}
fn default_tool_prefix() -> String {
    DEFAULT_TOOL_PREFIX.to_string()
}
fn default_max_result() -> usize {
    DEFAULT_MAX_RESULT_BYTES
}
fn default_true() -> bool {
    true
}

/// 整个 `[module.config]`。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleConfig {
    /// 要接的 MCP server（空 = 什么都不接，模块照样挂上，工具表里一个都不出现）。
    #[serde(default)]
    pub servers: Vec<ServerSpec>,
    #[serde(default = "default_startup_budget")]
    pub startup_budget_ms: u64,
    /// 工具清单缓存目录（缺省：`$ECHO_MCP_DATA_DIR`，再缺省工作目录下 `mcp/`）。
    ///
    /// 缓存存在的理由只有一个：`npx -y <pkg>` 这类 server 冷启动可能要十几秒，
    /// 而握手预算只有 3.5 秒。有缓存时**第二次启动立刻就有完整工具表**，慢的
    /// 那几秒只在后台补。
    #[serde(default)]
    pub data_dir: Option<String>,
    #[serde(default = "default_tool_prefix")]
    pub tool_prefix: String,
    #[serde(default = "default_max_result")]
    pub max_result_bytes: usize,
}

impl Default for ModuleConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            startup_budget_ms: DEFAULT_STARTUP_BUDGET_MS,
            data_dir: None,
            tool_prefix: DEFAULT_TOOL_PREFIX.to_string(),
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
        }
    }
}

/// 传输方式：本地子进程（缺省）或远程 streamable HTTP。
///
/// 缺省是 `Stdio`，且带 `#[serde(default)]`：存量 `modules.toml` 里没有这个键，
/// 行为必须和"只有 stdio 的时代"一模一样。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TransportKind {
    /// 拉起本地子进程，走 stdin/stdout。
    #[default]
    Stdio,
    /// 连远程 MCP server 的 streamable HTTP 端点（`url`）。
    Http,
}

impl TransportKind {
    /// 小写名字（日志与错误消息用，和配置文件里写的字面量一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }

    pub fn is_http(self) -> bool {
        matches!(self, Self::Http)
    }
}

/// 一个 MCP server 的启动方式。
///
/// 也 `Serialize`：面板管理命令 `mcp.servers.set` 写用户覆盖层时要把「含缺省值
/// 的完整形状」写回 `config.json`（而不是用户发来的那份可能缺字段的原始 JSON），
/// 这样覆盖层读出来就是一份自解释的清单。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSpec {
    /// server 名：参与工具名（`mcp__<name>__<tool>`），必须唯一且能进工具名。
    pub name: String,
    /// 归属模块 id：本 server 的工具**随这个模块的人格勾选**生效（面板不出独立
    /// 开关、折叠显示在模块名下）。不写 = 归属本模块 `echo-agent.mcp`（「MCP
    /// 客户端」）；想挂到别的模块（如 prodoc → `echo-agent.prodoc`）才写它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// 传输方式（缺省 `stdio`）。
    #[serde(default)]
    pub transport: TransportKind,
    /// `transport = "stdio"` 要启动的可执行文件（绝对路径或 PATH 里的名字）。
    ///
    /// 是 `Option` 而不是空串：http 传输**不启动子进程**，"没有 command"对它是
    /// 正常状态，用"必填但可以为空"表达这件事只会让校验变成两处判断。
    #[serde(default)]
    pub command: Option<String>,
    /// `transport = "http"` 的端点地址（streamable HTTP，通常形如
    /// `https://mcp.example.com/mcp`）。stdio 传输不用它。
    #[serde(default)]
    pub url: Option<String>,
    /// `transport = "http"` 每次请求附带的 HTTP 头（`Authorization`、
    /// 各家自己的版本头之类）。stdio 传输不用它。
    ///
    /// 值按原样发送：`Authorization = "Bearer sk-xxx"` 要自己把 scheme 写上。
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// 附加环境变量（**不是**替换：宿主透传的 PATH 等仍有效）。
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// 工作目录（缺省 = 模块进程的 cwd，通常是宿主的工作区根）。
    #[serde(default)]
    pub cwd: Option<String>,
    /// 单次 `tools/call` 超时（秒）。
    #[serde(default = "default_call_timeout")]
    pub call_timeout_secs: u64,
    /// 关掉某条配置但留着它（临时停用一个 server，不必删整段）。
    #[serde(default = "default_true")]
    pub enabled: bool,
}


impl ServerSpec {
    /// 配置指纹：**传输方式 / 命令 / 参数 / 环境 / 工作目录 / 地址**任一变化就算
    /// "另一个 server"，缓存必须失效——否则改了地址却还在用旧 server 的工具表，
    /// 那种 bug 极难往"缓存"上想。
    ///
    /// # 为什么 stdio 分支不加 `transport=` 前缀
    ///
    /// 加了它，**每一个存量 stdio server 的指纹都会变**（上线时恰好一致：老
    /// 版本拼出来的第一段是命令，新版本是 `transport=stdio`）。后果不是报错，
    /// 而是升级后第一次启动时缓存全部作废——`npx` 类 server 冷启动常超握手
    /// 预算（3.5 秒），工具表就是空的，得再重启一次才补回来。为一段**装饰性**
    /// 信息付一次全量缓存失效不值得。
    ///
    /// 而它想防的事已经防住了：从 stdio 换成 http 时 `command` 消失、`url`
    /// 出现，指纹本来就不同。所以 http 分支单独带前缀（它的缓存是新格式，
    /// 没有"存量"可言），stdio 分支与加 HTTP 支持之前**逐字节相同**。
    pub fn fingerprint(&self) -> String {
        let mut parts = Vec::new();
        if self.transport.is_http() {
            // 只给 http 打标：让"这条缓存属于哪种连接"在排查时一眼可见，
            // 也堵住"url 恰好等于某条旧命令"这种巧合。
            parts.push(format!("transport={}", self.transport.as_str()));
            if let Some(url) = &self.url {
                parts.push(format!("url={url}"));
            }
        }
        if let Some(command) = &self.command {
            parts.push(command.clone());
        }
        parts.extend(self.args.iter().cloned());
        for (key, value) in &self.env {
            parts.push(format!("{key}={value}"));
        }
        for (key, value) in &self.headers {
            parts.push(format!("header:{key}={value}"));
        }
        if let Some(cwd) = &self.cwd {
            parts.push(format!("cwd={cwd}"));
        }
        // 不引入 sha2：这里只需要"变了没有"，FNV-1a 足够且零依赖。
        format!("{:016x}", fnv1a(parts.join("\u{1f}").as_bytes()))
    }
}

impl ModuleConfig {
    /// 解析 + 校验。**配置非法是硬错误**（`configure` 返回 `Err` 会让宿主按
    /// 启动失败处理），因为"静默忽略一段拼错的配置"是这类模块最难查的故障：
    /// 工具就是不见了，但没有任何地方说为什么。
    pub fn parse(value: &serde_json::Value) -> Result<Self, String> {
        let config: Self = if value.is_null() {
            Self::default()
        } else {
            serde_json::from_value(value.clone())
                .map_err(|error| format!("[module.config] 解析失败：{error}"))?
        };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for (index, server) in self.servers.iter().enumerate() {
            let name = server.name.trim();
            if name.is_empty() {
                return Err(format!("servers[{index}].name 不能为空"));
            }
            if !seen.insert(name.to_string()) {
                return Err(format!("server 名重复：「{name}」——工具名按它分区，必须唯一"));
            }
            if let Some(module) = &server.module {
                if module.trim().is_empty() {
                    return Err(format!(
                        "server「{name}」的 module 不能为空——不归属任何模块就删掉这个键"
                    ));
                }
            }
            match server.transport {
                TransportKind::Stdio => {
                    if is_blank(server.command.as_deref()) {
                        return Err(format!(
                            "server「{name}」缺少 command（transport = \"stdio\" 要拉起本地子进程；\
                             连远程 server 请写 transport = \"http\" + url）"
                        ));
                    }
                    if !is_blank(server.url.as_deref()) {
                        return Err(format!(
                            "server「{name}」配了 url，但 transport 是 \"stdio\"：本地子进程不连 url。\
                             要连远程 server 请写 transport = \"http\"，要跑本地 server 请删掉 url"
                        ));
                    }
                    if !server.headers.is_empty() {
                        return Err(format!(
                            "server「{name}」配了 headers，但 transport 是 \"stdio\"：headers 只对\
                             http 传输有效（子进程不经过 HTTP）。要连远程 server 请写\
                             transport = \"http\"，要跑本地 server 请删掉 headers"
                        ));
                    }
                }
                TransportKind::Http => {
                    if !is_blank(server.command.as_deref()) {
                        return Err(format!(
                            "server「{name}」配了 command，但 transport = \"http\"：http 传输不启动\
                             子进程，command 无意义（它不会被用到）。删掉 command，改用 url"
                        ));
                    }
                    let url = server.url.as_deref().map(str::trim).unwrap_or("");
                    if url.is_empty() {
                        return Err(format!(
                            "server「{name}」缺少 url（transport = \"http\" 要一个 streamable HTTP \
                             端点，例如 https://mcp.example.com/mcp）"
                        ));
                    }
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(format!(
                            "server「{name}」的 url 必须以 http:// 或 https:// 开头：{url}"
                        ));
                    }
                    // args/env/cwd 在 http 下同样没有意义。这里只警告不报错：
                    // "从 stdio 配置改过来、忘了删 args" 很常见，为此挡住整个
                    // 模块启动不值当；但日志里必须能看见"我配的东西没生效"。
                    let ignored = [
                        (!server.args.is_empty()).then_some("args"),
                        (!server.env.is_empty()).then_some("env"),
                        (server.cwd.is_some()).then_some("cwd"),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                    if !ignored.is_empty() {
                        tracing::warn!(
                            server = name,
                            ignored = %ignored.join("/"),
                            "transport = \"http\" 不启动子进程，这些字段会被忽略"
                        );
                    }
                }
            }
            if server.call_timeout_secs == 0 {
                return Err(format!("server「{name}」的 call_timeout_secs 不能为 0"));
            }
        }
        if self.startup_budget_ms == 0 {
            return Err("startup_budget_ms 不能为 0（握手要给 server 一点时间）".into());
        }
        if self.max_result_bytes == 0 {
            return Err("max_result_bytes 不能为 0".into());
        }
        Ok(())
    }

    /// 换一份 server 清单并走与启动**同一套** `validate`（面板改清单用）。
    ///
    /// 只校验候选本身，不落盘、不改 `self`：落盘由调用方走宿主 `config` 服务
    /// （模块不能自己写覆盖层——那是宿主管理的数据目录文件）。
    pub fn with_servers(&self, servers: Vec<ServerSpec>) -> Result<Self, String> {
        let candidate = Self {
            servers,
            ..self.clone()
        };
        candidate.validate()?;
        Ok(candidate)
    }

    /// 启用的 server（`enabled = false` 的跳过）。
    pub fn active_servers(&self) -> impl Iterator<Item = &ServerSpec> {
        self.servers.iter().filter(|server| server.enabled)
    }
}

/// 解析一份 `servers` 数组（面板 `mcp.servers.set` 的入参形状）。
///
/// 只做单个元素的解析（未知字段会被 `deny_unknown_fields` 拒掉）；跨项的
/// 约束（重名 / transport 与字段互斥）由 [`ModuleConfig::with_servers`] 校验。
pub fn parse_servers(value: &serde_json::Value) -> Result<Vec<ServerSpec>, String> {
    serde_json::from_value::<Vec<ServerSpec>>(value.clone())
        .map_err(|error| format!("servers 解析失败：{error}"))
}

/// "没写"：缺失、空串、全空白都算（配置文件里手敲出一个空格很常见）。
fn is_blank(value: Option<&str>) -> bool {
    value.is_none_or(|text| text.trim().is_empty())
}

/// FNV-1a 64：只用来判"配置变了没有"，不用于安全用途。
fn fnv1a(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_minimal_config() {
        let config = ModuleConfig::parse(&json!({
            "servers": [{"name": "fs", "command": "npx", "args": ["-y", "server-filesystem"]}]
        }))
        .expect("最小配置应能解析");
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.startup_budget_ms, DEFAULT_STARTUP_BUDGET_MS);
        assert!(config.servers[0].enabled, "缺省启用");
        assert_eq!(config.servers[0].call_timeout_secs, DEFAULT_CALL_TIMEOUT_SECS);
    }

    /// `module`（归属模块）：配了就是「随该模块的人格勾选生效」；空串报错。
    #[test]
    fn owner_module_is_optional_but_must_not_be_blank() {
        let config = ModuleConfig::parse(&json!({
            "servers": [{"name": "prodoc", "command": "x", "module": "echo-agent.prodoc"}]
        }))
        .expect("归属模块合法");
        assert_eq!(config.servers[0].module.as_deref(), Some("echo-agent.prodoc"));

        let error = ModuleConfig::parse(&json!({
            "servers": [{"name": "prodoc", "command": "x", "module": "  "}]
        }))
        .unwrap_err();
        assert!(error.contains("module"), "{error}");
        assert!(error.contains("server「prodoc」"), "{error}");
    }

    /// 空配置不是错误：模块挂上但一个工具都不贡献，是合法部署。
    #[test]
    fn null_config_is_empty_not_error() {
        let config = ModuleConfig::parse(&serde_json::Value::Null).unwrap();
        assert!(config.servers.is_empty());
        assert_eq!(config.active_servers().count(), 0);
    }

    /// 拼错的键必须报错：静默忽略等于"工具莫名其妙不见了"。
    #[test]
    fn unknown_key_is_rejected() {
        let error = ModuleConfig::parse(&json!({"server": []})).unwrap_err();
        assert!(error.contains("解析失败"), "{error}");
    }

    #[test]
    fn duplicate_server_names_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [
                {"name": "fs", "command": "a"},
                {"name": "fs", "command": "b"}
            ]
        }))
        .unwrap_err();
        assert!(error.contains("重复"), "{error}");
    }

    #[test]
    fn missing_command_rejected() {
        let error =
            ModuleConfig::parse(&json!({"servers": [{"name": "fs", "command": "  "}]})).unwrap_err();
        assert!(error.contains("缺少 command"), "{error}");
    }

    /// 存量配置（只有 `name` + `command`）必须原样可用：`transport` 缺省 stdio、
    /// `url` 缺省为空。这条测试是"升级不咬人"的回归线。
    #[test]
    fn legacy_stdio_config_without_transport_still_parses() {
        let config =
            ModuleConfig::parse(&json!({"servers": [{"name": "fs", "command": "npx"}]})).unwrap();
        let server = &config.servers[0];
        assert_eq!(server.transport, TransportKind::Stdio, "缺省必须是 stdio");
        assert_eq!(server.command.as_deref(), Some("npx"));
        assert!(server.url.is_none());
        assert!(server.headers.is_empty());
        assert!(server.args.is_empty());
        assert_eq!(config.active_servers().count(), 1);
    }

    /// http 传输要 url，不给 url 是硬错误（点名是哪个 server）。
    #[test]
    fn http_missing_url_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [{"name": "notion", "transport": "http"}]
        }))
        .unwrap_err();
        assert!(error.contains("server「notion」"), "{error}");
        assert!(error.contains("缺少 url"), "{error}");
    }

    /// http 传输配了 command 是硬错误：http 不启动子进程，command 不会被用到，
    /// 静默忽略会让用户以为"我配的命令生效了"。
    #[test]
    fn http_with_command_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [{
                "name": "notion",
                "transport": "http",
                "command": "npx",
                "url": "https://mcp.notion.example/mcp"
            }]
        }))
        .unwrap_err();
        assert!(error.contains("server「notion」"), "{error}");
        assert!(error.contains("无意义"), "{error}");
    }

    /// 反过来也要拦：stdio 配置里写 url 同样是"配了不会生效的东西"。
    #[test]
    fn stdio_with_url_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [{"name": "fs", "command": "npx", "url": "https://x/mcp"}]
        }))
        .unwrap_err();
        assert!(error.contains("transport 是 \"stdio\""), "{error}");
    }

    /// headers 只对 http 有意义：stdio 配置里写它同样是"配了不生效的东西"。
    #[test]
    fn stdio_with_headers_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [{"name": "fs", "command": "npx", "headers": {"Authorization": "Bearer x"}}]
        }))
        .unwrap_err();
        assert!(error.contains("headers 只对"), "{error}");
    }

    /// url 必须是 http(s)：`mcp.notion.com` 这种少写 scheme 的写法要当场报，
    /// 而不是等到握手失败时说一句"invalid URL"。
    #[test]
    fn http_url_without_scheme_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [{"name": "notion", "transport": "http", "url": "mcp.notion.com/mcp"}]
        }))
        .unwrap_err();
        assert!(error.contains("http://"), "{error}");
    }

    /// 拼错的传输名不能悄悄退化成 stdio（那会变成"凭空去拉起一个不存在的进程"）。
    #[test]
    fn unknown_transport_value_rejected() {
        let error = ModuleConfig::parse(&json!({
            "servers": [{"name": "x", "transport": "sse", "url": "https://x/mcp"}]
        }))
        .unwrap_err();
        assert!(error.contains("解析失败"), "{error}");
    }

    /// http 配置能解析，字段都到位（含 headers）。
    #[test]
    fn parses_http_server() {
        let config = ModuleConfig::parse(&json!({
            "servers": [{
                "name": "linear",
                "transport": "http",
                "url": "https://mcp.linear.example/mcp",
                "headers": {"Authorization": "Bearer sk-1"},
                "call_timeout_secs": 30
            }]
        }))
        .expect("http 配置应能解析");
        let server = &config.servers[0];
        assert_eq!(server.transport, TransportKind::Http);
        assert_eq!(
            server.url.as_deref(),
            Some("https://mcp.linear.example/mcp")
        );
        assert_eq!(
            server.headers.get("Authorization").map(String::as_str),
            Some("Bearer sk-1")
        );
        assert!(server.command.is_none());
    }

    /// 指纹随命令 / 参数 / 环境 / cwd 变化——缓存按它失效。
    #[test]
    fn fingerprint_tracks_the_launch_shape() {
        let base: ServerSpec = serde_json::from_value(json!({
            "name": "fs", "command": "npx", "args": ["-y", "pkg"]
        }))
        .unwrap();
        let same: ServerSpec = serde_json::from_value(json!({
            "name": "fs", "command": "npx", "args": ["-y", "pkg"], "call_timeout_secs": 999
        }))
        .unwrap();
        assert_eq!(
            base.fingerprint(),
            same.fingerprint(),
            "超时不是启动形状，改它不该让工具表缓存失效"
        );
        let other_args: ServerSpec = serde_json::from_value(json!({
            "name": "fs", "command": "npx", "args": ["-y", "pkg2"]
        }))
        .unwrap();
        assert_ne!(base.fingerprint(), other_args.fingerprint());
        let other_env: ServerSpec = serde_json::from_value(json!({
            "name": "fs", "command": "npx", "args": ["-y", "pkg"], "env": {"A": "1"}
        }))
        .unwrap();
        assert_ne!(base.fingerprint(), other_env.fingerprint());
    }

    /// **改了地址必须换指纹**：否则 http server 换了 endpoint 还在用旧工具表
    /// 缓存（这正是加 fingerprint 时最容易漏的一项）。
    #[test]
    fn fingerprint_tracks_url_and_transport() {
        let base: ServerSpec = serde_json::from_value(json!({
            "name": "linear", "transport": "http", "url": "https://a.example/mcp"
        }))
        .unwrap();
        let other_url: ServerSpec = serde_json::from_value(json!({
            "name": "linear", "transport": "http", "url": "https://b.example/mcp"
        }))
        .unwrap();
        assert_ne!(
            base.fingerprint(),
            other_url.fingerprint(),
            "换地址必须换指纹"
        );

        // 只换了鉴权头：看到的工具可能变（权限不同），缓存也得失效。
        let other_headers: ServerSpec = serde_json::from_value(json!({
            "name": "linear", "transport": "http", "url": "https://a.example/mcp",
            "headers": {"Authorization": "Bearer sk-2"}
        }))
        .unwrap();
        assert_ne!(base.fingerprint(), other_headers.fingerprint());

        // 同样的 url 换个名字/不相关的字段不变指纹。
        let same: ServerSpec = serde_json::from_value(json!({
            "name": "linear", "transport": "http", "url": "https://a.example/mcp",
            "call_timeout_secs": 7
        }))
        .unwrap();
        assert_eq!(base.fingerprint(), same.fingerprint());
    }

    /// 面板改清单（`with_servers`）：与启动同一套校验——重名 / stdio 缺 command /
    /// http 带 command 都要在落盘**之前**被拒掉（否则重载后模块起不来）。
    #[test]
    fn with_servers_reuses_startup_validation() {
        let base = ModuleConfig::default();
        let servers = parse_servers(&json!([
            {"name": "fs", "command": "npx", "args": ["-y", "pkg"]},
            {"name": "web", "transport": "http", "url": "https://mcp.example/mcp"}
        ]))
        .expect("合法清单应能解析");
        let candidate = base.with_servers(servers).expect("合法清单应通过校验");
        assert_eq!(candidate.servers.len(), 2);
        // 其它字段来自当前配置（只换 servers）。
        assert_eq!(candidate.startup_budget_ms, base.startup_budget_ms);
        assert_eq!(candidate.tool_prefix, base.tool_prefix);

        let duplicate = parse_servers(&json!([
            {"name": "fs", "command": "a"},
            {"name": "fs", "command": "b"}
        ]))
        .unwrap();
        assert!(base.with_servers(duplicate).unwrap_err().contains("重复"));

        let missing = parse_servers(&json!([{"name": "fs", "command": "  "}])).unwrap();
        assert!(base
            .with_servers(missing)
            .unwrap_err()
            .contains("缺少 command"));

        let mixed = parse_servers(&json!([
            {"name": "web", "transport": "http", "url": "https://x/mcp", "command": "npx"}
        ]))
        .unwrap();
        assert!(base.with_servers(mixed).unwrap_err().contains("command"));
    }

    /// `ServerSpec` 可序列化回 JSON（面板写覆盖层要用完整形状）：写出去再读回来
    /// 必须等价——多一个 `null` / 少一个缺省键都会让 `deny_unknown_fields` 或
    /// 校验翻脸。
    #[test]
    fn server_spec_round_trips_through_json() {
        let specs = parse_servers(&json!([
            {"name": "fs", "command": "npx", "args": ["-y", "pkg"], "env": {"A": "1"}},
            {"name": "web", "transport": "http", "url": "https://x/mcp",
             "headers": {"Authorization": "Bearer t"}, "enabled": false,
             "call_timeout_secs": 30}
        ]))
        .unwrap();
        let written = serde_json::to_value(&specs).expect("序列化 servers");
        let back = parse_servers(&written).expect("写出去的形状必须还能读回来");
        let config = ModuleConfig::default()
            .with_servers(back)
            .expect("读回来仍合法");
        assert_eq!(config.servers.len(), 2);
        assert_eq!(config.servers[0].args, vec!["-y", "pkg"]);
        assert_eq!(config.servers[1].transport, TransportKind::Http);
        assert!(!config.servers[1].enabled);
        assert_eq!(config.servers[1].call_timeout_secs, 30);
        assert_eq!(
            config.servers[1]
                .headers
                .get("Authorization")
                .map(String::as_str),
            Some("Bearer t")
        );
    }

    /// 未知字段必须拒（否则面板表单的拼写错误会被静默吞掉）。
    #[test]
    fn parse_servers_rejects_unknown_fields() {
        let error =
            parse_servers(&json!([{"name": "fs", "command": "npx", "status": {}}])).unwrap_err();
        assert!(error.contains("servers 解析失败"), "{error}");
    }
}

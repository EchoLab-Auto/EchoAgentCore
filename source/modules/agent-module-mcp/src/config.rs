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

use serde::Deserialize;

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

/// 一个 MCP server 的启动方式。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSpec {
    /// server 名：参与工具名（`mcp__<name>__<tool>`），必须唯一且能进工具名。
    pub name: String,
    /// 可执行文件（绝对路径或 PATH 里的名字）。
    pub command: String,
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
    /// 配置指纹：命令 / 参数 / 环境 / 工作目录任一变化就算"另一个 server"，
    /// 缓存必须失效——否则改了命令却还在用旧 server 的工具表。
    pub fn fingerprint(&self) -> String {
        let mut parts = vec![self.command.clone()];
        parts.extend(self.args.iter().cloned());
        for (key, value) in &self.env {
            parts.push(format!("{key}={value}"));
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
            if server.command.trim().is_empty() {
                return Err(format!("server「{name}」缺少 command"));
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

    /// 启用的 server（`enabled = false` 的跳过）。
    pub fn active_servers(&self) -> impl Iterator<Item = &ServerSpec> {
        self.servers.iter().filter(|server| server.enabled)
    }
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
}

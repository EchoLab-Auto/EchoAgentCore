//! 出口代理（ChatGPT / OpenAI 需要出境）的**跨模块契约**。
//!
//! # 为什么放在定义层
//!
//! 生产方是网络代理模块（`echo-agent.proxy`），消费方是 LLM provider 与
//! 组合根。三者互不认识对方 crate——按本仓的依赖纪律（模块之间零 Cargo 边），
//! 契约只能住在词汇层。
//!
//! # 为什么不是「一个字符串常量」
//!
//! 代理地址是**运行期**事实：面板换节点、改端口、重启代理之后，下游必须看到
//! 新值。所以这里是一个 trait（可查询）而不是一个静态字符串。
//!
//! # 语义边界
//!
//! 只回答「现在该用哪个 URL」。**不**负责：读写配置、启动进程、健康检查——
//! 那些是代理模块自己的事。判定 `None` 表示"没有可用代理"，下游据此回落
//! 环境变量（`ECHO_CHATGPT_PROXY` / `HTTPS_PROXY`），与模块未启用时的行为
//! 完全一致。

use serde::{Deserialize, Serialize};

/// 代理地址来源。
///
/// 实现方必须**廉价且无副作用**：每次建立 HTTP 客户端都会问一次，实现里
/// 不该发起网络请求或落盘。
pub trait ProxyUrlSource: Send + Sync {
    /// 当前生效的代理 URL（形如 `http://127.0.0.1:17897`）。
    ///
    /// - `Some(url)`：使用它
    /// - `None`：本模块没有提供可用代理（未启用 / 未就绪 / 被关闭），
    ///   下游回落环境变量
    fn url(&self) -> Option<String>;
}

/// 一个 provider 通道**要不要**走出口代理。
///
/// # 为什么需要三态而不是一个 bool
///
/// 现状是"隐式规则"：只有 `openai-chatgpt` 通道用代理（写死在
/// `create_provider` 的 match 分支里），其余一律直连。这个默认值对国内部署是
/// 对的——deepseek / kimi 走国内直连更快，绕出去反而慢，有些国内中转还会因
/// 出口 IP 变化拒绝请求。
///
/// 但"对多数情况正确"不等于"对所有情况正确"：第三方 OpenAI 兼容网关可能在
/// 境外，Ollama 可能在另一台机器上但要经代理才够得着。于是需要显式开关；
/// 而如果只给 bool，`false` 与"没配"就无法区分——老配置一律变成"直连"，
/// 会让 ChatGPT 用户升级后立刻连不上。
///
/// 三态把"没配"独立出来，`Auto` 保持既有行为：
///
/// | 值 | chatgpt 通道 | 其它通道 |
/// |---|---|---|
/// | `Auto`（默认） | 走代理 | 直连 |
/// | `Always` | 走代理 | **走代理** |
/// | `Never` | **直连** | 直连 |
///
/// `Never` 用在"我要验证直连能不能通"或"这个网关明确不喜欢代理出口 IP"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum ProxyMode {
    /// 默认：只有必须出境的通道（`openai-chatgpt`）走代理，其余直连。
    #[default]
    Auto,
    /// 所有通道都走代理。
    Always,
    /// 所有通道都不走代理（连环境变量回落也一并抑制）。
    Never,
}

impl ProxyMode {
    /// 面板与日志用的稳定标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// 从字符串解析（面板载荷 / 配置手写）；认不出时回 `None` 而不是猜。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "always" | "on" | "true" => Some(Self::Always),
            "never" | "off" | "false" => Some(Self::Never),
            _ => None,
        }
    }

    /// 这个模式下的**该通道**是否走代理。
    ///
    /// `channel_requires_proxy` 是"这条通道没有代理就无法工作"（目前只有
    /// `openai-chatgpt`）——它只在 `Auto` 下起作用，因为显式的
    /// `Always` / `Never` 优先级更高：用户说了算。
    pub fn uses_proxy(self, channel_requires_proxy: bool) -> bool {
        match self {
            Self::Auto => channel_requires_proxy,
            Self::Always => true,
            Self::Never => false,
        }
    }
}

/// 代理 URL 来源的服务键（`Ctx` 服务表）。
///
/// 组合根在**任何模块 mount 之前**不需要它（它由模块在 mount 时 provide），
/// 但消费方必须在拿到 `None` 时能继续工作——"没有代理模块"是合法状态。
pub const PROXY_URL_SERVICE_KEY: &str = "echo-agent.host.proxy";

#[cfg(test)]
mod tests {
    use super::*;

    /// 三态的真值表——它是"哪些通道走代理"的唯一判据，错了就是整条通道
    /// 连不上或悄悄绕到境外。
    #[test]
    fn proxy_mode_truth_table() {
        // Auto：只有"必须走代理"的通道走（现状语义，必须逐字保持）
        assert!(!ProxyMode::Auto.uses_proxy(false));
        assert!(ProxyMode::Auto.uses_proxy(true));
        // Always：全部走，与通道是否"需要"无关
        assert!(ProxyMode::Always.uses_proxy(false));
        assert!(ProxyMode::Always.uses_proxy(true));
        // Never：全部直连，包括本来需要代理的通道（用户要验证直连）
        assert!(!ProxyMode::Never.uses_proxy(false));
        assert!(!ProxyMode::Never.uses_proxy(true));
    }

    /// 默认值必须是 `Auto`：老配置没这个字段时，行为要与引入它之前一致。
    #[test]
    fn default_is_auto() {
        assert_eq!(ProxyMode::default(), ProxyMode::Auto);
        // TOML 缺字段 → Auto（`#[serde(default)]` + `#[default]`）
        let parsed: Wrapper = toml::from_str("other = 1").unwrap();
        assert_eq!(parsed.proxy, ProxyMode::Auto);
    }

    #[derive(serde::Deserialize)]
    struct Wrapper {
        #[serde(default)]
        proxy: ProxyMode,
    }

    /// 线上是 `lowercase`：面板传 `"always"` 要能解析成 `Always`。
    #[test]
    fn wire_format_is_lowercase() {
        let parsed: Wrapper = toml::from_str(r#"proxy = "always""#).unwrap();
        assert_eq!(parsed.proxy, ProxyMode::Always);
        let parsed: Wrapper = toml::from_str(r#"proxy = "never""#).unwrap();
        assert_eq!(parsed.proxy, ProxyMode::Never);
    }

    /// `parse` 认常见别名（手写配置里 true/false/on/off 很自然），
    /// 但认不出时回 `None` ——**不猜**，否则拼错会静默变成某个模式。
    #[test]
    fn parse_accepts_aliases_but_not_garbage() {
        for (text, want) in [
            ("auto", ProxyMode::Auto),
            ("AUTO", ProxyMode::Auto),
            (" always ", ProxyMode::Always),
            ("on", ProxyMode::Always),
            ("true", ProxyMode::Always),
            ("never", ProxyMode::Never),
            ("off", ProxyMode::Never),
            ("false", ProxyMode::Never),
        ] {
            assert_eq!(ProxyMode::parse(text), Some(want), "「{text}」");
        }
        assert_eq!(ProxyMode::parse("proxied"), None);
        assert_eq!(ProxyMode::parse(""), None);
    }

    /// `as_str` 与 serde 的线格式必须一致（面板把它当稳定标识用）。
    #[test]
    fn as_str_matches_wire_format() {
        for mode in [ProxyMode::Auto, ProxyMode::Always, ProxyMode::Never] {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{}\"", mode.as_str()));
        }
    }
}

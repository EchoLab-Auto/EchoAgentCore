//! LLM 供应商**通道能力表**的线格式（`ApiChannels` 事件的载荷）。
//!
//! ## 为什么这张表在协议里（2026-12）
//!
//! 用户报障：「把 api 分类成几大类，否则我在使用某一类型的订阅的时候一些功能
//! 比如查余额等就无法使用，而且配置字段里也会有无效字段」。
//!
//! 事实是 Core **按通道分流**读配置（`create_provider` 的 match、余额查询的
//! `fetch_balance`）：ChatGPT 订阅忽略 `base_url` / `api_key` / `thinking`，
//! Ollama 忽略 `api_key` / `thinking` / `reasoning`。设置页原本把这 9 个通道当
//! 成同一种东西（恒定渲染 7 个字段、"查余额"写死 `provider == "deepseek"`），
//! 于是同一份知识在 Panel 里被抄了四遍，且抄漏了订阅通道的额度查询。
//!
//! 上移到线的顺序是：**表 → 投影（provider 模块）→ 事件（这里）→ 渲染（Panel）**。
//! Panel 不再认识任何通道名，只认识字段 `used` / `balance` 这种形状。
//!
//! ## 为什么类型在这里、常量表不在这里
//!
//! 本 crate 是**纯 wire**（见 crate 文档）：它只描述形状，不含"哪家通道支持
//! 什么"的领域知识——那是 provider 工厂的事（`agent-module-provider-llm::
//! channels`）。文案（`hint` / `note`）属于领域知识，和 `probe_result` 的
//! 人话回执同一层，因此也跟着表走、不在这里。

use serde::{Deserialize, Serialize};

/// 供应商**大类**（表单顶部 tab，也是快速模板的分组）。
///
/// `id` 是稳定键（`official` / `subscription` / `gateway` / `local`），会写进
/// [`ApiChannelInfo::category`]；`label` / `hint` 是给人看的文案。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiChannelCategory {
    /// 稳定键（Panel 按它分组与高亮）。
    pub id: String,
    /// 展示名（如「官方按量」）。
    pub label: String,
    /// 这一类的共同前提（一句话）。
    #[serde(default)]
    pub hint: String,
}

/// 一个配置字段在某条通道上**是否真的生效**。
///
/// `used = false` 的字段不该渲染：Core 不读它，让用户填只会得到"填了却没效果"
/// 的怀疑。`note` 用来解释原因（"凭据是 OAuth 登录态"等），出现在字段原位置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiFieldRule {
    /// Core 是否真的读这个字段。
    pub used: bool,
    /// 无效 / 语义有偏差时的解释（空 = 无需解释）。
    #[serde(default)]
    pub note: String,
}

/// 余额 / 额度 / 用量查询能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ApiBalanceCapability {
    /// 账户金额（DeepSeek `/user/balance`）。
    Money,
    /// 订阅配额（ChatGPT `/backend-api/codex/usage`，不是钱）。
    Quota,
    /// 多窗口订阅用量（OpenCode Go `/inference/go/v1/usage`：5 小时 / 周 / 月）。
    Usage,
    /// 没有查询接口。
    None,
}

/// 新建该通道时的默认值（快速模板一键填充）。
///
/// 放在表里而不是 Panel：这些默认值就是"Core 认得的写法"（`kimi` 的
/// `/coding` 归一、`opencode-go` 的 `/go/openai/v1` 形态），抄到 Panel 会漂移。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiChannelDefaults {
    /// 默认模型名。
    pub model: String,
    /// 默认端点（空 = 由 Core 按 provider 取缺省 / 该通道无端点）。
    #[serde(default)]
    pub base_url: String,
    /// 默认思考模式。
    #[serde(default)]
    pub thinking: echo_defs::mode::ThinkingMode,
    /// 默认推理强度。
    #[serde(default)]
    pub reasoning_effort: echo_defs::mode::ReasoningEffort,
}

/// 一条 LLM 通道的完整规格（能力表的一行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiChannelInfo {
    /// 写进 `core.toml` 的 provider 名（Core 分支的匹配键）。
    pub provider: String,
    /// 展示名。
    pub label: String,
    /// 所属大类（取 [`ApiChannelCategory::id`] 之一）。
    pub category: String,
    /// 同义写法：Core 走同一分支，旧配置里可能还是这些值。
    #[serde(default)]
    pub aliases: Vec<String>,
    /// 一行说明（模板卡片上显示）。
    #[serde(default)]
    pub hint: String,
    /// 默认值。
    pub defaults: ApiChannelDefaults,
    /// `base_url` 是否被读取。
    pub base_url: ApiFieldRule,
    /// `api_key` 是否被读取。
    pub api_key: ApiFieldRule,
    /// `thinking` 是否被读取。
    pub thinking: ApiFieldRule,
    /// `reasoning_effort` 是否被读取。
    pub reasoning: ApiFieldRule,
    /// 余额能力。
    pub balance: ApiBalanceCapability,
    /// `base_url` 命中这些域时，**任何** provider 都能查金额余额。
    ///
    /// Core 的 `fetch_balance` 只按域名判定（`deepseek_balance_endpoint`），
    /// 所以把 DeepSeek 端点填进中转站确实能查余额。把域名放进表里，Panel 才
    /// 不用再抄一遍这条规则。
    #[serde(default)]
    pub balance_domains: Vec<String>,
    /// 需要额外渲染的登录块（当前只有 `Some("chatgpt")`）。
    #[serde(default)]
    pub login: Option<String>,
    /// Model 输入框占位（空 = 用 `defaults.model`）。
    #[serde(default)]
    pub model_placeholder: String,
    /// Base URL 输入框占位（空 = 用 `defaults.base_url`）。
    #[serde(default)]
    pub base_url_placeholder: String,
    /// 这条通道能接受的**推理强度档位**（顺序即下拉渲染顺序）。
    ///
    /// `reasoning.used = true` 只说明"这个字段会被读"，没有说明"哪些值算合法"：
    /// OpenAI 系的 Responses API 认完整的六档（none / minimal / low / medium /
    /// high / xhigh），Anthropic 系只认四档，DeepSeek 只有三档。把这份清单交给
    /// Core 下发，Panel 才不会把 `minimal` 渲染给一个会 400 的通道。
    ///
    /// 空数组 = 老 Core 不下发这个字段：Panel 按「全部档位」渲染。
    #[serde(default)]
    pub reasoning_options: Vec<echo_defs::mode::ReasoningEffort>,
    /// 这条通道能不能**列出可用模型**（`RefreshApiModels` 的可行性）。
    ///
    /// 面板据此决定要不要显示「刷新模型列表」按钮：ChatGPT 订阅的模型由订阅
    /// 档位决定，没有列表接口——让人点了再看到一句报错，不如一开始就不给按钮。
    ///
    /// `#[serde(default = "default_true_supports_models")]`：老 Core 不下发这个
    /// 字段时按"支持"处理（那时面板也没有刷新按钮，怎么都不会错）。
    #[serde(default = "default_true_supports_models")]
    pub supports_model_list: bool,
}

/// 老 Core / 老配置缺省：按"支持"处理（见字段文档）。
fn default_true_supports_models() -> bool {
    true
}

impl ApiChannelInfo {
    /// 该名字是否指向这条通道（provider 名或其别名）。
    pub fn matches(&self, provider: &str) -> bool {
        self.provider == provider || self.aliases.iter().any(|alias| alias == provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(balance: ApiBalanceCapability, domains: &[&str]) -> ApiChannelInfo {
        ApiChannelInfo {
            provider: "p".into(),
            label: "P".into(),
            category: "official".into(),
            aliases: vec!["alias".into()],
            hint: String::new(),
            defaults: ApiChannelDefaults {
                model: "m".into(),
                base_url: String::new(),
                thinking: echo_defs::mode::ThinkingMode::default(),
                reasoning_effort: echo_defs::mode::ReasoningEffort::default(),
            },
            base_url: ApiFieldRule {
                used: true,
                note: String::new(),
            },
            api_key: ApiFieldRule {
                used: true,
                note: String::new(),
            },
            thinking: ApiFieldRule {
                used: true,
                note: String::new(),
            },
            reasoning: ApiFieldRule {
                used: true,
                note: String::new(),
            },
            reasoning_options: Vec::new(),
            balance,
            balance_domains: domains.iter().map(|d| (*d).to_string()).collect(),
            login: None,
            model_placeholder: String::new(),
            base_url_placeholder: String::new(),
            supports_model_list: true,
        }
    }

    #[test]
    fn matches_accepts_provider_and_aliases() {
        let spec = channel(ApiBalanceCapability::None, &[]);
        assert!(spec.matches("p"));
        assert!(spec.matches("alias"));
        assert!(!spec.matches("other"));
    }

    /// 线上形状：`snake_case` 枚举 + 缺省字段可省略（老 Panel 与新 Core 双向兼容）。
    #[test]
    fn wire_shape_is_snake_case_and_defaultable() {
        let json = serde_json::to_value(channel(ApiBalanceCapability::Quota, &[])).unwrap();
        assert_eq!(json["balance"], "quota");
        assert_eq!(json["defaults"]["thinking"], "enabled");
        // 缺省字段（老版本事件里没有 aliases / placeholders）必须能解析。
        let minimal = serde_json::json!({
            "provider": "p",
            "label": "P",
            "category": "official",
            "defaults": { "model": "m" },
            "base_url": { "used": true },
            "api_key": { "used": false },
            "thinking": { "used": true },
            "reasoning": { "used": true },
            "balance": "none",
        });
        let parsed: ApiChannelInfo = serde_json::from_value(minimal).expect("缺省字段要能解析");
        assert!(parsed.aliases.is_empty());
        assert!(parsed.login.is_none());
        assert!(!parsed.api_key.used);
    }
}

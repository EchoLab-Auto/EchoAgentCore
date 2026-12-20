//! 供应商**通道能力表**——"每条通道真的读哪些配置字段、能不能查余额"的
//! 唯一真值（2026-12）。
//!
//! ## 为什么要有这张表
//!
//! 用户报障原话：「把 api 分类成几大类，否则我在使用某一类型的订阅的时候一些
//! 功能比如查余额等就无法使用，而且配置字段里也会有无效字段」。
//!
//! 这不是 UI 缺陷，是**知识放错了地方**。Core 的行为本来就是按通道分流的：
//!
//! | 通道 | `base_url` | `api_key` | `thinking` | `reasoning` | 余额 |
//! |---|---|---|---|---|---|
//! | DeepSeek | 读 | 读 | 读（专有字段） | 读 | 金额 |
//! | OpenAI / 中转站 | 读 | 读 | 仅作推理总闸 | 读 | 无 |
//! | Anthropic / Kimi / OpenCode | 读 | 读 | 读 | 读 | 无 |
//! | ChatGPT 订阅 | **忽略** | **忽略**（OAuth） | **忽略** | 读 | 订阅配额 |
//! | Ollama | 读 | **忽略** | **忽略** | **忽略** | 无 |
//!
//! 这张表此前只存在于 [`create_provider`](crate::create_provider) 的 match 分支里
//! ——那是**实现**，人和界面都读不到。于是 Panel 抄了一份，抄错了两处：ChatGPT
//! 订阅的额度查询没有入口（写死 `provider == "deepseek"`）、Ollama 让人填永远
//! 不会被读的 API Key。
//!
//! ## 现在的分工
//!
//! ```text
//! 本文件（表）            ──投影──▶  BackendEvent::ApiChannels  ──▶  Panel 只渲染
//!      ▲
//!      │ 防漂移测试（tests 模块）
//! create_provider / balance（实现）
//! ```
//!
//! ## 表与实现的一致性由测试守
//!
//! 表是**声明**，实现是**事实**，两者会漂移。`tests` 里三条测试各自锁一个方向：
//!
//! 1. 表里每个 provider（除需要 OAuth 的 ChatGPT）都必须能被 `create_provider`
//!    真正构造出来——名字写错会立刻失败，而不是等到用户点了保存；
//! 2. 表里登记的余额域名必须真的被 `balance` 模块认（`deepseek_balance_endpoint`）；
//! 3. 字段有效性与实现分支一致（ChatGPT / Ollama 的"不读"清单）。

use echo_defs::mode::{ReasoningEffort, ThinkingMode};
// 协议类型经 management 的 re-export 取（本 crate 不直接依赖 echo-protocol，
// 与 `api_admin.rs` 的 `use agent_module_management::protocol::event::…` 同一条边）。
use agent_module_management::protocol::{
    ApiBalanceCapability, ApiChannelCategory, ApiChannelDefaults, ApiChannelInfo, ApiFieldRule,
};

/// 声明期的字段规则：`note` 是 `&'static str`，于是整张表可以是 `const`
/// （`ApiFieldRule` 带 `String`，在投影时才构造）。
struct RuleSpec {
    used: bool,
    note: &'static str,
}

/// 字段"读了"（无附加说明）。
const USED: RuleSpec = RuleSpec {
    used: true,
    note: "",
};

/// 字段"读了，但语义有偏差"（说明为什么）。
const fn used_with(note: &'static str) -> RuleSpec {
    RuleSpec { used: true, note }
}

/// 字段"不读"（必须给原因，界面上原位显示）。
const fn unused(note: &'static str) -> RuleSpec {
    RuleSpec { used: false, note }
}

/// 声明期的规则 → 线上形状（唯一一次 `String` 分配）。
fn to_rule(rule: &RuleSpec) -> ApiFieldRule {
    ApiFieldRule {
        used: rule.used,
        note: rule.note.to_string(),
    }
}

/// 一条通道的声明式定义（构造 [`ApiChannelInfo`] 的中间形态）。
struct Spec {
    provider: &'static str,
    label: &'static str,
    category: &'static str,
    aliases: &'static [&'static str],
    hint: &'static str,
    model: &'static str,
    base_url: &'static str,
    thinking: ThinkingMode,
    reasoning: ReasoningEffort,
    /// 这条通道能接受的推理强度档位（`ApiChannelInfo::reasoning_options` 的真值）。
    reasoning_options: &'static [ReasoningEffort],
    base_url_rule: RuleSpec,
    api_key_rule: RuleSpec,
    thinking_rule: RuleSpec,
    reasoning_rule: RuleSpec,
    balance: ApiBalanceCapability,
    balance_domains: &'static [&'static str],
    login: Option<&'static str>,
    model_placeholder: &'static str,
    base_url_placeholder: &'static str,
}

/// 推理强度档位清单的三份形状（对应三类上游词汇）。
///
/// - `THREE`：DeepSeek 自己的三档（low / high / max）——它没有 medium；
/// - `FOUR`：Anthropic `output_config.effort` 的四档（low / medium / high / max）；
/// - `SIX`：OpenAI `reasoning.effort` 的完整六档（none / minimal / low / medium /
///   high / xhigh）。本仓统一档梯最高档叫 `Max`，发到 OpenAI 时映射为 `xhigh`。
const REASONING_THREE: &[ReasoningEffort] = &[
    ReasoningEffort::Low,
    ReasoningEffort::High,
    ReasoningEffort::Max,
];
const REASONING_FOUR: &[ReasoningEffort] = &[
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::Max,
];
const REASONING_SIX: &[ReasoningEffort] = &[
    ReasoningEffort::None,
    ReasoningEffort::Minimal,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::Max,
];

/// ChatGPT 通道只有 `chatgpt.com` 一个入口——`base_url` 由 Core 固定。
const CHATGPT_BASE_URL_NOTE: &str = "这条通道只有 chatgpt.com 一个入口，地址由 Core 固定。";

/// **全部通道**（顺序即模板排列顺序；大类之间按 [`categories`] 的顺序分组）。
///
/// 每一项的字段规则都能在实现里找到对应分支：
/// - [`create_provider`](crate::create_provider)：`match provider_kind`；
/// - [`balance::fetch_balance`](crate::balance::fetch_balance)：余额能力。
const SPECS: &[Spec] = &[
    // ── 官方按量 ────────────────────────────────────────────────────────────
    Spec {
        provider: "deepseek",
        label: "DeepSeek",
        category: "official",
        aliases: &[],
        hint: "Anthropic 端点（思考模式）；OpenAI 格式改 /v1 + deepseek-chat",
        model: "deepseek-v4-flash",
        base_url: "https://api.deepseek.com/anthropic",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::Max,
        reasoning_options: REASONING_THREE,
        base_url_rule: USED,
        api_key_rule: USED,
        thinking_rule: USED,
        reasoning_rule: USED,
        balance: ApiBalanceCapability::Money,
        // 余额接口按**域名**判定（`deepseek_balance_endpoint`）：把 DeepSeek
        // 端点填进中转站同样能查，所以域名登记在这里、由全表共享。
        balance_domains: &["deepseek.com"],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
    Spec {
        provider: "openai",
        label: "OpenAI",
        category: "official",
        aliases: &[],
        hint: "OpenAI 官方 API（按量计费）",
        model: "gpt-4o",
        base_url: "https://api.openai.com/v1",
        thinking: ThinkingMode::Disabled,
        reasoning: ReasoningEffort::Low,
        reasoning_options: REASONING_SIX,
        base_url_rule: USED,
        api_key_rule: USED,
        // 实现：`thinking == Enabled` 时才发 `reasoning_effort`——这条通道上
        // 思考模式不是模型开关，只是推理强度的总闸。
        thinking_rule: used_with("仅作推理强度总开关（不发 thinking 字段）"),
        reasoning_rule: USED,
        balance: ApiBalanceCapability::None,
        balance_domains: &[],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
    Spec {
        provider: "anthropic",
        label: "Anthropic",
        category: "official",
        aliases: &["claude"],
        hint: "原生 Messages API（按量计费）",
        model: "claude-sonnet-4-20250514",
        base_url: "https://api.anthropic.com",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::Max,
        reasoning_options: REASONING_FOUR,
        base_url_rule: USED,
        api_key_rule: USED,
        thinking_rule: USED,
        reasoning_rule: USED,
        balance: ApiBalanceCapability::None,
        balance_domains: &[],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
    // ── 订阅额度 ────────────────────────────────────────────────────────────
    Spec {
        provider: "kimi",
        label: "Kimi For Coding",
        category: "subscription",
        aliases: &["moonshot-coding"],
        hint: "Kimi Code 订阅；Key 在 Kimi Code Console 创建",
        model: "k3",
        base_url: "https://api.kimi.com/coding",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::High,
        reasoning_options: REASONING_FOUR,
        base_url_rule: USED,
        api_key_rule: USED,
        thinking_rule: USED,
        reasoning_rule: USED,
        balance: ApiBalanceCapability::None,
        balance_domains: &[],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
    Spec {
        provider: "opencode-go",
        label: "OpenCode Go（订阅）",
        category: "subscription",
        aliases: &[],
        hint: "Go $10/月订阅；Key 在 opencode.ai Console 创建（oc_sk_…）",
        model: "kimi-k3",
        base_url: "https://opencode.ai/inference/go/openai/v1",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::Max,
        reasoning_options: REASONING_SIX,
        base_url_rule: USED,
        api_key_rule: USED,
        thinking_rule: USED,
        reasoning_rule: USED,
        balance: ApiBalanceCapability::Usage,
        balance_domains: &[],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
    Spec {
        provider: "openai-chatgpt",
        label: "ChatGPT 订阅",
        category: "subscription",
        aliases: &["chatgpt"],
        hint: "用 Plus/Pro 订阅额度，不消耗 API 计费；凭据是 OAuth 登录态",
        model: "gpt-5-codex",
        // 实现忽略 base_url（`ChatGptProvider` 只有一个入口），默认值留空。
        base_url: "",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::Max,
        reasoning_options: REASONING_SIX,
        base_url_rule: unused(CHATGPT_BASE_URL_NOTE),
        api_key_rule: unused("凭据是 OAuth 登录态，不需要 API Key（留空即可）。"),
        // 实现只把 `reasoning_effort` 交给这条通道，`thinking` 完全不读。
        thinking_rule: unused("这条通道只用推理强度，没有思考模式开关。"),
        reasoning_rule: USED,
        balance: ApiBalanceCapability::Quota,
        balance_domains: &[],
        login: Some("chatgpt"),
        model_placeholder: "",
        base_url_placeholder: "",
    },
    // ── 中转网关 ────────────────────────────────────────────────────────────
    Spec {
        provider: "third-party",
        label: "中转站（OpenAI 兼容）",
        category: "gateway",
        aliases: &[],
        hint: "填中转站 /v1 地址与模型名（one-api / new-api 等）",
        model: "",
        base_url: "",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::Max,
        reasoning_options: REASONING_SIX,
        // 网关既可能只提供 OpenAI 兼容接口、也可能给出 `/anthropic` 端点
        // （Core 按 URL 结尾自动切客户端）——这条知识属于 Core，面板只显示它。
        base_url_rule: used_with("需为 OpenAI 兼容接口；若网关提供 /anthropic 端点也会自动识别。"),
        api_key_rule: USED,
        thinking_rule: used_with("仅作推理强度总开关（/anthropic 端点则作为思考开关）"),
        reasoning_rule: USED,
        balance: ApiBalanceCapability::None,
        balance_domains: &[],
        login: None,
        model_placeholder: "中转站模型名（如 gpt-4o / claude-sonnet-4）",
        base_url_placeholder: "https://你的网关/v1（OpenAI 兼容，如 one-api / new-api）",
    },
    Spec {
        provider: "opencode",
        label: "OpenCode Zen（按量）",
        category: "gateway",
        aliases: &[],
        hint: "Zen 按量付费（$20 起充）；与 Go 共用同一个 Console Key，端点少一层 /go 前缀",
        model: "kimi-k3",
        base_url: "https://opencode.ai/inference/openai/v1",
        thinking: ThinkingMode::Enabled,
        reasoning: ReasoningEffort::Max,
        reasoning_options: REASONING_SIX,
        base_url_rule: USED,
        api_key_rule: USED,
        thinking_rule: USED,
        reasoning_rule: USED,
        balance: ApiBalanceCapability::None,
        balance_domains: &[],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
    // ── 本地部署 ────────────────────────────────────────────────────────────
    Spec {
        provider: "ollama",
        label: "Ollama（本地）",
        category: "local",
        aliases: &[],
        hint: "本地模型，无需 API Key",
        model: "llama3.1",
        base_url: "http://localhost:11434/v1",
        thinking: ThinkingMode::Disabled,
        reasoning: ReasoningEffort::Low,
        reasoning_options: &[],
        base_url_rule: USED,
        api_key_rule: unused("本地服务不需要密钥（Core 不读该字段）。"),
        thinking_rule: unused("Ollama 通道不接受思考模式参数。"),
        reasoning_rule: unused("Ollama 通道不接受推理强度参数。"),
        balance: ApiBalanceCapability::None,
        balance_domains: &[],
        login: None,
        model_placeholder: "",
        base_url_placeholder: "",
    },
];

/// 供应商大类（表单 tab 与模板分组，顺序即展示顺序）。
///
/// `official → subscription → gateway → local`：从最常见的按量开始，
/// 到"本机跑的"结束。
pub fn categories() -> Vec<ApiChannelCategory> {
    vec![
        ApiChannelCategory {
            id: "official".into(),
            label: "官方按量".into(),
            hint: "按 token 计费：需要端点与 API Key。其中只有 DeepSeek 提供余额接口。".into(),
        },
        ApiChannelCategory {
            id: "subscription".into(),
            label: "订阅额度".into(),
            hint: "用月费 / 订阅额度：Kimi、OpenCode Go 用 Key；ChatGPT 用 OAuth 登录态。".into(),
        },
        ApiChannelCategory {
            id: "gateway".into(),
            label: "中转网关".into(),
            hint:
                "第三方 OpenAI / Anthropic 兼容网关（one-api / new-api 等），按网关自己的规则计费。"
                    .into(),
        },
        ApiChannelCategory {
            id: "local".into(),
            label: "本地部署".into(),
            hint: "本机或局域网的推理服务，通常无需密钥、也没有「账户余额」这个概念。".into(),
        },
    ]
}

/// 把一条声明投影成线上形状。
fn project(spec: &Spec) -> ApiChannelInfo {
    ApiChannelInfo {
        provider: spec.provider.to_string(),
        label: spec.label.to_string(),
        category: spec.category.to_string(),
        aliases: spec.aliases.iter().map(|a| (*a).to_string()).collect(),
        hint: spec.hint.to_string(),
        defaults: ApiChannelDefaults {
            model: spec.model.to_string(),
            base_url: spec.base_url.to_string(),
            thinking: spec.thinking,
            reasoning_effort: spec.reasoning,
        },
        base_url: to_rule(&spec.base_url_rule),
        api_key: to_rule(&spec.api_key_rule),
        thinking: to_rule(&spec.thinking_rule),
        reasoning: to_rule(&spec.reasoning_rule),
        reasoning_options: spec.reasoning_options.to_vec(),
        balance: spec.balance,
        balance_domains: spec
            .balance_domains
            .iter()
            .map(|d| (*d).to_string())
            .collect(),
        login: spec.login.map(str::to_string),
        model_placeholder: spec.model_placeholder.to_string(),
        base_url_placeholder: spec.base_url_placeholder.to_string(),
        // **不写进 Spec**：它是"能不能列模型"这一个事实的投影，真值在
        // `providers::models`（列模型的实现方）。写进表就等于同一件事有两份，
        // 而这两份一旦漂移，界面会出现一个点了必然报错的按钮。
        supports_model_list: crate::supports_listing(spec.provider),
    }
}

/// 一次取全（`QueryApiChannels` 的载荷）。
pub fn catalog() -> (Vec<ApiChannelCategory>, Vec<ApiChannelInfo>) {
    (categories(), channels())
}

/// 按 provider 名（含别名）找通道。
pub fn find(provider: &str) -> Option<ApiChannelInfo> {
    let key = provider.trim();
    if key.is_empty() {
        return None;
    }
    channels().into_iter().find(|channel| channel.matches(key))
}

/// 某条通道在给定 `base_url` 下的余额能力。
///
/// 与 [`balance::fetch_balance`](crate::balance::fetch_balance) 同口径：
///
/// 1. `provider == "openai-chatgpt"` → 订阅配额（按 provider 名，不看域名）；
/// 2. 否则看 `base_url` 是否命中**任一**通道登记的余额域名 → 金额；
/// 3. 其余 → 无。
///
/// 第 2 步是**全表**判定而不是只看本通道：域名是全局事实（`fetch_balance`
/// 只按域名分流），把 DeepSeek 端点填进中转站照样能查。
pub fn balance_capability(provider: &str, base_url: &str) -> ApiBalanceCapability {
    let all = channels();
    if let Some(channel) = all.iter().find(|c| c.matches(provider.trim())) {
        if channel.balance != ApiBalanceCapability::None {
            return channel.balance;
        }
    }
    let hits_domain = all.iter().any(|channel| {
        channel
            .balance_domains
            .iter()
            .any(|domain| !domain.is_empty() && base_url.contains(domain.as_str()))
    });
    if hits_domain {
        ApiBalanceCapability::Money
    } else {
        ApiBalanceCapability::None
    }
}

/// 全部通道（按 [`categories`] 的分组顺序、组内按声明顺序）。
pub fn channels() -> Vec<ApiChannelInfo> {
    let order: Vec<String> = categories().into_iter().map(|c| c.id).collect();
    let mut out: Vec<ApiChannelInfo> = SPECS.iter().map(project).collect();
    // `sort_by_key` 是**稳定**排序：同组内保持 SPECS 的声明顺序。
    out.sort_by_key(|channel| {
        order
            .iter()
            .position(|id| *id == channel.category)
            .unwrap_or(usize::MAX)
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create_provider, ProviderConfig};

    /// 表里的每个通道都必须能被 `create_provider` 真正构造出来。
    ///
    /// 这是**防漂移的主闸**：`create_provider` 的 `other =>` 分支会拒绝不认识的
    /// provider 名，所以表里写错一个字（或实现删了一个分支）立刻在这里失败，
    /// 而不是等用户在设置页点了保存才看到"不支持的 provider"。
    ///
    /// ChatGPT 跳过：它要 OAuth 登录态（`chatgpt::auth::load()`），在单测环境里
    /// 必然失败——它的名字由 `provider_requires_login` 那条测试守。
    #[test]
    fn every_channel_is_constructible() {
        for channel in channels() {
            if channel.login.is_some() {
                continue;
            }
            let cfg = ProviderConfig {
                provider: channel.provider.clone(),
                base_url: channel.defaults.base_url.clone(),
                model: channel.defaults.model.clone(),
                api_key: "test-key".into(),
                thinking: channel.defaults.thinking,
                reasoning_effort: channel.defaults.reasoning_effort,
                ..Default::default()
            };
            create_provider(&cfg).unwrap_or_else(|error| {
                panic!(
                    "通道 {} 无法被 create_provider 构造：{error:?}",
                    channel.provider
                )
            });
        }
    }

    /// 需要登录态的通道必须显式声明 `login`，且实现里确实走 OAuth 分支。
    ///
    /// 反过来也守：表里没写 login 的通道，其 provider 名不该是 ChatGPT 的别名
    /// ——否则面板不会渲染登录块，用户永远配不出可用配置。
    #[test]
    fn provider_requires_login_is_declared() {
        for channel in channels() {
            let is_chatgpt = channel.provider == "openai-chatgpt"
                || channel.aliases.iter().any(|alias| alias == "chatgpt");
            assert_eq!(
                is_chatgpt,
                channel.login.as_deref() == Some("chatgpt"),
                "通道 {} 的 login 声明与实现不一致",
                channel.provider
            );
        }
    }

    /// 「能不能列模型」这一列必须与列模型实现同口径。
    ///
    /// 它是 `supports_listing` 的投影，不是表里另写的一份：一旦漂移，界面就会
    /// 出现一个"点了必报错"的按钮（ChatGPT 订阅正是这种情况）。
    #[test]
    fn model_listing_flag_matches_the_implementation() {
        for channel in channels() {
            assert_eq!(
                channel.supports_model_list,
                crate::supports_listing(&channel.provider),
                "通道 {} 的 supports_model_list 与实现不一致",
                channel.provider
            );
        }
        // 至少要有两条真实取值各异的两侧（否则这个断言等于没测）。
        let chatgpt = channels()
            .into_iter()
            .find(|c| c.provider == "openai-chatgpt")
            .expect("ChatGPT 通道必须在表里");
        assert!(!chatgpt.supports_model_list, "订阅通道没有模型列表接口");
        let deepseek = channels()
            .into_iter()
            .find(|c| c.provider == "deepseek")
            .expect("DeepSeek 通道必须在表里");
        assert!(deepseek.supports_model_list);
    }

    /// 表里登记的余额域名必须真的被余额实现认。
    ///
    /// 背景：余额接口按域名分流（`deepseek_balance_endpoint`），表里写一个
    /// 它不认的域名，面板就会给用户一个"点了必失败"的查询按钮。
    #[test]
    fn balance_domains_are_recognised_by_the_balance_module() {
        let mut checked = 0;
        for channel in channels() {
            for domain in &channel.balance_domains {
                let probe = format!("https://{domain}");
                assert!(
                    crate::balance::deepseek_balance_endpoint(&probe).is_some(),
                    "余额实现不认表里的域名 {domain}（通道 {}）",
                    channel.provider
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "至少要有一条通道登记余额域名");
    }

    /// 余额口径：provider 优先，其次域名；ChatGPT 是配额。
    #[test]
    fn balance_capability_matches_implementation() {
        assert_eq!(
            balance_capability("deepseek", "https://api.deepseek.com/anthropic"),
            ApiBalanceCapability::Money
        );
        assert_eq!(
            balance_capability("openai-chatgpt", ""),
            ApiBalanceCapability::Quota
        );
        // 别名同口径
        assert_eq!(
            balance_capability("chatgpt", ""),
            ApiBalanceCapability::Quota
        );
        // OpenCode Go：多窗口用量（5 小时 / 周 / 月）；Zen（按量）没有用量窗口接口。
        assert_eq!(
            balance_capability("opencode-go", "https://opencode.ai/inference/go/openai/v1"),
            ApiBalanceCapability::Usage
        );
        assert_eq!(
            balance_capability("opencode", "https://opencode.ai/inference/openai/v1"),
            ApiBalanceCapability::None
        );
        // 域名特例：中转站填 DeepSeek 官方端点
        assert_eq!(
            balance_capability("third-party", "https://api.deepseek.com/v1"),
            ApiBalanceCapability::Money
        );
        assert_eq!(
            balance_capability("third-party", "https://one-api.example.com/v1"),
            ApiBalanceCapability::None
        );
        assert_eq!(
            balance_capability("ollama", "http://localhost:11434/v1"),
            ApiBalanceCapability::None
        );
    }

    /// 字段有效性：与 `create_provider` / `fetch_balance` 的分支一致。
    ///
    /// 这一条是用户报障的直接回归守护——ChatGPT 订阅不该让人填 base_url /
    /// key / thinking，Ollama 不该让人填 key / thinking / reasoning。
    #[test]
    fn field_rules_match_the_implementation_branches() {
        let chatgpt = find("openai-chatgpt").expect("ChatGPT 通道必须在表里");
        assert!(!chatgpt.base_url.used, "实现忽略 base_url");
        assert!(!chatgpt.api_key.used, "凭据是 OAuth 登录态");
        assert!(!chatgpt.thinking.used, "实现只读 reasoning_effort");
        assert!(chatgpt.reasoning.used);

        let ollama = find("ollama").expect("Ollama 通道必须在表里");
        assert!(ollama.base_url.used);
        assert!(!ollama.api_key.used);
        assert!(!ollama.thinking.used);
        assert!(!ollama.reasoning.used);

        // 全字段生效的通道：别被"一律隐藏"误伤
        for provider in ["deepseek", "anthropic", "kimi", "opencode-go", "opencode"] {
            let channel = find(provider).unwrap_or_else(|| panic!("{provider} 必须在表里"));
            for (field, rule) in [
                ("base_url", &channel.base_url),
                ("api_key", &channel.api_key),
                ("thinking", &channel.thinking),
                ("reasoning", &channel.reasoning),
            ] {
                assert!(rule.used, "{provider}.{field} 应该被读取");
            }
        }
    }

    /// 无效字段必须带解释——界面上原位显示，空白会让用户以为界面坏了。
    #[test]
    fn unused_fields_carry_a_note() {
        for channel in channels() {
            for (field, rule) in [
                ("base_url", &channel.base_url),
                ("api_key", &channel.api_key),
                ("thinking", &channel.thinking),
                ("reasoning", &channel.reasoning),
            ] {
                if !rule.used {
                    assert!(
                        !rule.note.trim().is_empty(),
                        "{}.{field} 不生效但没有 note",
                        channel.provider
                    );
                }
            }
        }
    }

    /// 别名唯一（两条通道登记同一个别名会让"按名字找通道"变成掷骰子）。
    #[test]
    fn aliases_are_unique_across_channels() {
        let mut seen = std::collections::HashMap::new();
        for channel in channels() {
            for name in std::iter::once(channel.provider.clone()).chain(channel.aliases.clone()) {
                if let Some(previous) = seen.insert(name.clone(), channel.provider.clone()) {
                    panic!("名字 {name} 同时属于 {previous} 与 {}", channel.provider);
                }
            }
        }
    }

    /// 每个通道的大类都必须真的在 `categories()` 里（否则面板分组时它是孤儿）。
    #[test]
    fn every_channel_belongs_to_a_declared_category() {
        let known: Vec<String> = categories().into_iter().map(|c| c.id).collect();
        for channel in channels() {
            assert!(
                known.contains(&channel.category),
                "通道 {} 的大类 {} 未声明",
                channel.provider,
                channel.category
            );
        }
    }

    /// 通道顺序 = 大类顺序（面板模板直接按收到的顺序渲染）。
    #[test]
    fn channel_order_follows_category_order() {
        let order: Vec<String> = categories().into_iter().map(|c| c.id).collect();
        let ranks: Vec<usize> = channels()
            .iter()
            .map(|channel| {
                order
                    .iter()
                    .position(|id| *id == channel.category)
                    .expect("大类必须存在")
            })
            .collect();
        assert!(
            ranks.windows(2).all(|pair| pair[0] <= pair[1]),
            "通道顺序必须与大类顺序一致，实际 {ranks:?}"
        );
    }

    /// 推理强度档位清单按通道的"上游词汇"来：GPT 系拿 OpenAI 的完整六档，
    /// DeepSeek 三档、Anthropic 系四档；且默认值必须落在自家清单里
    /// （否则下拉框会显示一个选项表里没有的当前值）。
    #[test]
    fn reasoning_options_follow_channel_vocabulary() {
        let by_name = |provider: &str| -> ApiChannelInfo {
            channels()
                .into_iter()
                .find(|c| c.provider == provider)
                .unwrap_or_else(|| panic!("无此通道 {provider}"))
        };

        for gpt in [
            "openai",
            "openai-chatgpt",
            "third-party",
            "opencode-go",
            "opencode",
        ] {
            assert_eq!(
                by_name(gpt).reasoning_options.len(),
                6,
                "{gpt} 应为完整六档"
            );
        }
        assert_eq!(by_name("deepseek").reasoning_options.len(), 3);
        assert_eq!(by_name("anthropic").reasoning_options.len(), 4);
        assert!(by_name("ollama").reasoning_options.is_empty());

        for channel in channels() {
            if !channel.reasoning.used {
                continue;
            }
            assert!(
                channel
                    .reasoning_options
                    .contains(&channel.defaults.reasoning_effort),
                "通道 {} 的默认推理强度 {:?} 不在它的档位清单里",
                channel.provider,
                channel.defaults.reasoning_effort
            );
        }
    }
}

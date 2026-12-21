//! # agent-module-provider-llm — LLM provider 模块（解耦计划 Phase 3 ①）
//!
//! 原 `echo-agent::packages::provider_llm` 的独立 crate 化。职责：
//!
//! - [`create_provider`]：按 [`ProviderConfig`] 构建具体 provider
//!   （OpenAI 兼容 / Anthropic Messages / Ollama），含 DeepSeek 的
//!   `/anthropic` 端点自动路由与 Kimi For Coding 的 base_url 归一化；
//! - [`wrap_metering`]：token 用量计量装饰器（余额/用量图表数据源）；
//! - [`wrap_redacting`]：LLM 请求出口脱敏装饰器（秘密不出本机）。
//!
//! **依赖纪律**：本 crate 只依赖定义层（`echo-defs`）与三个 provider 实现
//! crate——不依赖 `echo-agent`、不依赖配置/指标等业务 crate。宿主把
//! `[agent]` 配置投影成 [`ProviderConfig`]，把指标存储实现成
//! [`UsageRecorder`]，两者都是 5 行 glue，不进本 crate。
//!
//! 消息词汇与 [`LlmProvider`] 接缝仍由 `echo-defs` 定义；本 crate 一并
//! re-export，使调用方只需 `use agent_module_provider_llm::…`（原
//! `echo_agent::llm::…` 路径经宿主 shim 保持兼容）。

#![warn(missing_docs)]

use std::sync::Arc;

use echo_defs::llm::LlmError;

pub use echo_defs::llm::{LlmError as ProviderError, LlmProvider};
pub use echo_defs::message::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, ChatRole, ToolCall, ToolCallDelta, Usage,
};
pub use echo_defs::mode::{ReasoningEffort, ThinkingMode};
pub use echo_defs::token::{
    estimate_history_tokens, estimate_message_tokens, estimate_tokens, truncate,
    truncate_message_to_tokens, truncate_text_to_tokens,
};
pub use echo_defs::tool::ToolDefinition;

/// 全局供应商池的读取助手（`list_api_profiles` 工具与子代理 profile 解析共用）。
pub mod admin;
pub mod api_admin;
pub mod api_pool;
pub mod balance;
/// 供应商**通道能力表**（各通道读哪些字段、能不能查余额）——线上唯一真值。
pub mod channels;
pub mod chatgpt;
/// 供应商 / API 命令域（全模块化 S5：17 条命令的归属关系）。
pub mod commands;
pub mod host_keys;
pub mod metrics;
/// 各协议客户端（OpenAI 兼容 / Anthropic Messages / Ollama）。
///
/// 2026-11 合并进来的三个原独立 crate（`echo-llm-*`）——判据见该模块文档。
///
/// **私有模块**：它们是本模块对 `LlmProvider` 契约的**实现细节**，不是对外
/// API。外部只认 `create_provider(&ProviderConfig)`（返回 `Box<dyn LlmProvider>`），
/// 换实现不需要外部改任何代码——这正是 `LlmProvider` 在 `echo-defs` 的意义。
mod providers;

mod metering;
mod redacting;

pub use metering::{wrap_metering, UsageRecorder};
/// 「列出这家供应商有哪些模型」（设置页的刷新按钮与 `RefreshApiModels` 命令）。
pub use providers::models::{list_models, supports_listing};
pub use redacting::wrap_redacting;

/// 模块声明文件——身份、依赖、提供的服务键全在这里（单一真值）。
pub const MANIFEST_TOML: &str = include_str!("../module.toml");

/// 模块 id（`modules.toml` / Panel 模块清单同一口径）。
pub const MODULE_ID: &str = "echo-agent.provider.llm";

/// provider 实例的服务键（**别名**，真源在定义层）。
///
/// `Ctx["llm"]` = `Arc<dyn LlmProvider>`：由**组合根**注册，由
/// `agent-module-loop` 消费。本模块**不提供**它——提供的是命令域接缝
/// [`host_keys::PROVIDER_HOST`]。
///
/// ## 2026-11 更正
///
/// 这个常量此前叫 `SERVICE_KEY`、文档写"本模块贡献的服务键"。名字与文档把
/// ownership 指向了模块，而实际在宿主；`loop` 侧的 `Inject::new(["llm"])` 也
/// 是一份独立的字面量。三处各写一遍，只是这次三处恰好一致。
///
/// 现在键在 [`echo_defs::llm::LLM_PROVIDER_SERVICE_KEY`]，这里留别名是为了
/// "读本 crate 就能看到它依赖/涉及哪些键"的局部性。
pub const PROVIDER_KEY: &str = echo_defs::llm::LLM_PROVIDER_SERVICE_KEY;

/// 本模块消费的循环服务键。
pub const LOOP_SERVICE_KEY: &str = "loop";

/// 构建一个 provider 所需的配置投影。
///
/// 与宿主 `AgentConfig` 的同名子集一一对应，但**不含**任何业务字段
/// （无 pricing / profiles / teams）——本 crate 不认识配置文件的形状。
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderConfig {
    /// provider 种类：`openai` / `deepseek` / `third-party` / `anthropic` /
    /// `claude` / `kimi` / `moonshot-coding` / `opencode-go` / `ollama`。
    pub provider: String,
    /// API base url（`/anthropic` 结尾时自动走 Anthropic Messages 客户端）。
    pub base_url: String,
    /// 模型名。
    pub model: String,
    /// API key。
    pub api_key: String,
    /// 思考模式（DeepSeek 专有字段；词汇归定义层 `echo-defs`）。
    pub thinking: ThinkingMode,
    /// 推理强度（词汇归定义层 `echo-defs`）。
    pub reasoning_effort: ReasoningEffort,
    /// Anthropic 风格端点的 prompt cache 断点开关（默认开，见
    /// [`providers::anthropic::AnthropicProvider::with_prompt_cache`]）。
    pub prompt_cache: bool,
    /// 出口代理 URL（仅 `openai-chatgpt` 通道使用）。
    ///
    /// 由组合根在建 provider 时从 `echo-agent.host.proxy` 服务现读一次——
    /// 代理模块在跑的时候它才知道真实地址（端口可配、可停用），而环境变量
    /// 是进程启动时的快照。`None` = 没有代理模块，回落
    /// `ECHO_CHATGPT_PROXY` / `HTTPS_PROXY`（行为与加这个字段之前一致）。
    pub proxy_url: Option<String>,
    /// 这一路要不要走代理（三态）。与 `proxy_url` 一起决定实际行为。
    ///
    /// | `proxy_mode` | `proxy_url` | 结果 |
    /// |---|---|---|
    /// | `Never` | 任意 | 直连，**并抑制环境变量回落** |
    /// | `Always` | `Some(u)` | 所有通道经 `u` |
    /// | `Always` | `None` | 无处可走 → 回落环境变量（行为见各 provider） |
    /// | `Auto` | `Some(u)` | 只有 `openai-chatgpt` 经 `u`，其余直连 |
    /// | `Auto` | `None` | 与加这个字段之前完全一致 |
    pub proxy_mode: echo_defs::proxy::ProxyMode,
}

/// `prompt_cache` 默认 **true**：漏配时应落到"省钱"的一侧（缓存断点只在
/// Anthropic 风格端点生效，且非标准网关可用 `[agent] prompt_cache = false` 关掉）。
impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            provider: String::new(),
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            thinking: ThinkingMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            proxy_url: None,
            proxy_mode: echo_defs::proxy::ProxyMode::default(),
            prompt_cache: true,
        }
    }
}

/// 构造模块：命令域（17 条 API / provider 命令）。
///
/// **零参数**（全模块化 S6）：宿主能力经服务表解析（[`host_keys::PROVIDER_HOST`]），
/// 不再由组合根把 `Arc<dyn ProviderCommandHost>` 塞进来。于是"哪个模块需要
/// 宿主的什么"这件事，从**构造点**搬进了**模块自己的 mount**——目录那边只剩
/// `module(version)`。
///
/// `mount` 不注册任何运行期资源：provider 的**构造**仍由宿主在配置变更时调用
/// [`create_provider`]（它要 `AgentConfig`、要重建链、要广播——那些是宿主的
/// 动作）。本模块"启用"的含义是**它的命令域可以被派发**；禁用后这些命令回落
/// 到宿主的兜底分支并明确报"模块未启用"。
///
/// ## 登录槽归**模块实例**（不是进程）
///
/// ChatGPT 登录是跨命令的状态（`Start` 存投递端，`Submit`/`Cancel` 在**后来的
/// 命令**里取），而处理器是「一条命令 new 一个」。所以状态既不能挂在处理器上
/// （命令一返回就丢），也不能是进程级 `static`（第二套宿主会串到第一套的登录
/// 上，且被 P1 门禁拦下）。
///
/// 这里在构造模块时建**一份** [`commands::LoginSlots`]，命令闭包持有它、
/// 每条命令 clone 给处理器：同一模块实例（= 同一宿主）内跨命令可见，两个
/// 模块实例（= 两套宿主）互不可见。想由宿主自己持有槽（显式表达"登录归谁"）
/// 用 [`module_with_login_slots`]。
pub fn module(version: &str) -> Arc<dyn echo_module::Module> {
    module_with_login_slots(version, commands::LoginSlots::shared())
}

/// 与 [`module`] 相同，但**登录槽由调用方（宿主）持有**。
///
/// 两种用法都合法：
///
/// - 一个宿主一个模块实例（常规）：用 [`module`]，槽跟着模块实例走；
/// - 宿主想显式持有（同一进程里跑两套完整宿主、测试里要直接观测/预置槽）：
///   自己造 `Arc<LoginSlots>` 交进来——两套宿主各交各的，天然隔离。
pub fn module_with_login_slots(
    version: &str,
    login_slots: Arc<commands::LoginSlots>,
) -> Arc<dyn echo_module::Module> {
    use echo_module::{BuiltinModule, ModuleManifest, ServiceSlot};

    let host = ServiceSlot::<Arc<dyn commands::ProviderCommandHost>>::new();
    let bind = host.clone();
    let serve = host.clone();
    // 登录槽跟模块实例同寿命：它就是"这个宿主的登录状态"的owner。
    let slots = login_slots;
    let manifest = ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("agent-module-provider-llm 的 module.toml 解析失败");
    Arc::new(
        BuiltinModule::new(manifest, move |mctx| {
            // 缺宿主 = 挂载失败（比"挂着但每条命令都回不出东西"好）。
            let keep = bind.bind(mctx, &host_keys::PROVIDER_HOST)?;
            Ok(vec![keep])
        })
        .with_commands(commands::COMMANDS)
        .with_command_handler_async(move |name, payload| {
            let serve = serve.clone();
            // 每条命令 clone 一次：处理器只借，不拥有（见 `commands::LoginSlots`）。
            let slots = Arc::clone(&slots);
            Box::pin(async move {
                let Some(host) = serve.get() else {
                    return Err(format!(
                        "命令 {name} 到 {MODULE_ID} 时模块尚未挂载（宿主接缝未绑定）"
                    ));
                };
                commands::ProviderCommandHandler::with_login_slots(host, slots)
                    .handle(&name, payload)
                    .await
                    .unwrap_or_else(|| {
                        Err(format!(
                            "命令 {name} 被 {MODULE_ID} 声明，但 provider 处理器没有认领它"
                        ))
                    })
            })
        }),
    )
}

/// 出口代理地址的**实时**来源：调用时返回当前真值，而不是构建时快照。
///
/// ## 为什么需要它（2026-12 实际故障）
///
/// `ProviderConfig::proxy_url` 是**建 provider 那一刻**的快照。组合根建 agent
/// 早于模块挂载，而代理地址由 `echo-agent.proxy` 在 mount 时才登记进服务表——
/// 于是冷启动时快照**必然**是 `None`，ChatGPT 通道退化成直连、`auth.openai.com`
/// 回 `403 unsupported_country_region_territory`，而面板里代理明明在跑。
///
/// 快照过期还有第二种形态：代理换端口重启（面板可点），持有旧 URL 的 client
/// 打过去必然是连接失败。
///
/// 所以代理地址必须**在用到时**才解析。宿主把「怎么查」以闭包形式交进来，
/// 本 crate 不认识 `Ctx` / 服务表 / 模块，只认这个签名。
pub type ProxyResolver = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// 按配置构建一个 provider。
///
/// base_url 以 `/anthropic` 结尾时（如 DeepSeek 的 Anthropic 兼容端点
/// `https://api.deepseek.com/anthropic`）自动走 Anthropic Messages 格式客户端，
/// 即使 provider 名为 openai/deepseek。
pub fn create_provider(cfg: &ProviderConfig) -> Result<Box<dyn LlmProvider>, LlmError> {
    create_provider_with(cfg, None)
}

/// 同 [`create_provider`]，但带一个**实时代理地址来源**。
///
/// 只在"这一路本来就要走代理"（`ProxyMode` 与通道要求共同决定）时才把它交给
/// provider——`ProxyMode::Never` 是"连环境变量都别看"的明确意图，此时挂一个会
/// 返回地址的解析器等于反过来违背配置。
pub fn create_provider_with(
    cfg: &ProviderConfig,
    proxy_resolver: Option<ProxyResolver>,
) -> Result<Box<dyn LlmProvider>, LlmError> {
    let provider_kind = if cfg.provider.is_empty() {
        return Err(LlmError::Config(
            "no LLM provider configured — use /api in TUI or set [agent] provider in config".into(),
        ));
    } else {
        cfg.provider.as_str()
    };
    let anthropic_style = cfg.base_url.trim_end_matches('/').ends_with("/anthropic");
    let deepseek_reasoning = (provider_kind == "deepseek"
        || cfg.base_url.contains("api.deepseek.com"))
    .then_some((cfg.thinking, cfg.reasoning_effort));

    // 出口代理的三态投影（见 `ChannelProxy` 的文档：不能压成 Option）。
    //
    // `channel_requires_proxy` 只有一条：ChatGPT 订阅通道没有代理在国内基本
    // 无法工作。它是 **Auto 的事实来源**，不是写死的规则——用户仍可用
    // `Always` / `Never` 覆盖。
    let channel_requires_proxy = matches!(provider_kind, "openai-chatgpt" | "chatgpt");
    // 判定收在 `transport::choice` 里：列表模型请求走同一个口径，
    // 否则会出现"聊天正常、刷新模型超时"这种两条路不一致的故障。
    let proxy_choice = providers::transport::choice(
        cfg.proxy_mode,
        channel_requires_proxy,
        cfg.proxy_url.as_deref(),
    );

    match provider_kind {
        // OpenCode Go / Zen（订阅制网关，OpenAI 兼容）：网关把**身份与路由**
        // 放在请求头里，这是它比普通第三方便多出来的两件事（见
        // [`opencode_provider`]）。推理档位与其它 OpenAI 兼容端点同口径——
        // 不发 DeepSeek 专有的 `thinking`，见 [`apply_openai_reasoning`]。
        "opencode-go" | "opencode" => Ok(Box::new(opencode_provider(
            cfg,
            proxy_choice,
            deepseek_reasoning,
        ))),
        // Kimi For Coding（Kimi Code 订阅）：Anthropic 兼容端点
        //（`https://api.kimi.com/coding/v1/messages`），认证 = Kimi Code Console
        // 创建的 API Key（`x-api-key`），推理档位经 `output_config.effort`。
        "kimi" | "moonshot-coding" => {
            let base = kimi_base_url(&cfg.base_url);
            let provider =
                providers::anthropic::AnthropicProvider::new(&base, &cfg.api_key, &cfg.model)
                    .with_reasoning(cfg.thinking, cfg.reasoning_effort)
                    .with_prompt_cache(cfg.prompt_cache)
                    .with_proxy(proxy_choice);
            Ok(Box::new(provider))
        }
        "openai" | "deepseek" | "third-party" if anthropic_style => {
            // DeepSeek 的 /anthropic 端点只实现 Messages API（POST /v1/messages）
            let mut provider =
                providers::anthropic::AnthropicProvider::new(&cfg.base_url, &cfg.api_key, &cfg.model)
                    .with_prompt_cache(cfg.prompt_cache)
                    .with_proxy(proxy_choice);
            if let Some((thinking, effort)) = deepseek_reasoning {
                provider = provider.with_reasoning(thinking, effort);
            }
            Ok(Box::new(provider))
        }
        "openai" | "deepseek" | "third-party" => {
            let provider =
                providers::openai::OpenAiProvider::new(&cfg.base_url, &cfg.api_key, &cfg.model)
                    .with_proxy(proxy_choice);
            Ok(Box::new(apply_openai_reasoning(
                provider,
                deepseek_reasoning,
                cfg.thinking,
                cfg.reasoning_effort,
            )))
        }
        // 原生 Anthropic / Claude：`thinking` 与 `reasoning_effort` 过去在这里
        // **被整段丢弃**（配置项存在但不生效），现在与 Kimi 分支同口径传递——
        // 上游靠 `thinking` + `output_config.effort` 决定思考深度与计费档位。
        "anthropic" | "claude" => {
            let provider =
                providers::anthropic::AnthropicProvider::new(&cfg.base_url, &cfg.api_key, &cfg.model)
                    .with_reasoning(cfg.thinking, cfg.reasoning_effort)
                    .with_prompt_cache(cfg.prompt_cache)
                    .with_proxy(proxy_choice);
            Ok(Box::new(provider))
        }
        // ChatGPT 订阅（Plus / Pro）：凭据**不是** api_key，而是 OAuth 登录态。
        // 详见 `chatgpt` 模块头（事实来源、风险、为什么必须换协议）。
        //
        // `base_url` 忽略：这条通道只有 `https://chatgpt.com/backend-api/codex`
        // 一个入口，让用户可配只会配错。
        "openai-chatgpt" | "chatgpt" => {
            let auth = chatgpt::auth::load()
                .map_err(|error| LlmError::Config(format!("ChatGPT 登录态读取失败：{error}")))?
                .ok_or_else(|| {
                    LlmError::Config(
                        "ChatGPT 订阅未登录：先运行 `echo-agent-core login-chatgpt`，\
                         或在 Panel 的设置里点「登录 ChatGPT」。"
                            .into(),
                    )
                })?;
            if !auth.usable() {
                return Err(LlmError::Config(
                    "ChatGPT 登录态里没有账户 id（不是 ChatGPT 订阅账号？）。\
                     重新运行 `echo-agent-core login-chatgpt`。"
                        .into(),
                ));
            }
            // 三种路线各自对应一个显式参数：
            // - Direct：不给地址且禁止环境回落
            // - Url：给地址
            // - Environment：不给地址但允许回落
            let (proxy_url, allow_env) = match proxy_choice {
                providers::transport::ChannelProxy::Direct => (None, false),
                providers::transport::ChannelProxy::Url(url) => (Some(url), true),
                providers::transport::ChannelProxy::Environment => (None, true),
            };
            // 实时来源只在"这一路确实要走代理"时挂（见 [`create_provider_with`]）。
            // 快照有值也仍然挂：代理换端口后旧地址就是死的。
            // 走不走代理已经从 `proxy_choice` 读出来（`Direct` = 明确不走），
            // 所以这里不必再算一遍 `proxy_mode` 的三态。
            let live = if matches!(proxy_choice, providers::transport::ChannelProxy::Direct) {
                None
            } else {
                proxy_resolver
            };
            Ok(Box::new(
                chatgpt::ChatGptProvider::new_with_proxy_mode(
                    auth,
                    &cfg.model,
                    proxy_url,
                    allow_env,
                )?
                .with_reasoning(cfg.reasoning_effort)
                .with_proxy_resolver(live),
            ))
        }
        "ollama" => Ok(Box::new(
            providers::ollama::OllamaProvider::new(&cfg.base_url, &cfg.model)
                .with_proxy(proxy_choice),
        )),
        other => Err(LlmError::Config(format!(
            "不支持的 provider: {other} (可选: openai/deepseek/third-party/anthropic/kimi/opencode-go/openai-chatgpt/ollama)"
        ))),
    }
}

/// Kimi For Coding 的 base_url 归一化。
///
/// 官方文档给的是 `https://api.kimi.com/coding/`（Anthropic 兼容），而本项目
/// 的 Anthropic 客户端会自行拼接 `/v1/messages`——因此这里接受两种写法：
/// `https://api.kimi.com/coding` 与 `https://api.kimi.com/coding/v1`（也容忍
/// 结尾斜杠与 `/v1/messages`）。空值回退到官方端点。
pub fn kimi_base_url(configured: &str) -> String {
    const DEFAULT: &str = "https://api.kimi.com/coding";
    let trimmed = configured.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT.to_string();
    }
    let base = trimmed
        .strip_suffix("/v1/messages")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed);
    if base.is_empty() {
        DEFAULT.to_string()
    } else {
        base.to_string()
    }
}

/// OpenCode Go 的 base_url 归一化。
///
/// 官方给的是「base + API 路径」两级拼接：
/// - 按量付费：`https://opencode.ai/inference` + `/openai/v1/chat/completions`
/// - Go 订阅：`https://opencode.ai/inference/go` + 同一路径
///
/// 本项目的 OpenAI 客户端会自行追加 `/chat/completions`，因此这里接受四种
/// 写法并统一到「`…/v1` 结尾」：空值、只有 `/inference`、只有
/// `/inference/go`、以及已经写全的 `/openai/v1`（含误贴进来的
/// `/chat/completions` 尾巴）。
pub fn opencode_base_url(configured: &str) -> String {
    const DEFAULT: &str = "https://opencode.ai/inference/go/openai/v1";
    let trimmed = configured.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT.to_string();
    }
    let base = trimmed
        .strip_suffix("/chat/completions")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if base.is_empty() {
        return DEFAULT.to_string();
    }
    if base.ends_with("/inference") {
        // 只写了根：按 Go 订阅补全（订阅是本项目的目标场景）。
        return format!("{base}/go/openai/v1");
    }
    if base.ends_with("/inference/go") {
        return format!("{base}/openai/v1");
    }
    base.to_string()
}

/// 客户端自报 UA（OpenCode 官方要求"用自己的名字"，而不是通用 SDK 名）。
pub(crate) fn client_user_agent() -> String {
    format!("echo-agent/{}", env!("CARGO_PKG_VERSION"))
}

/// 生成一个 provider 实例级的会话 id（`ses_` 前缀 + 32 位十六进制）。
///
/// 两个消费者：OpenCode 网关的 `x-opencode-session` 头，以及 ChatGPT 订阅
/// 通道的 `session-id` 头（prompt cache 亲和路由，见 `chatgpt::responses`
/// 的 `ChatGptProvider::session_id`）。
///
/// **稳定性口径**：provider 实例级——同一次进程内、同一 profile 的所有请求
/// 共用一个 id，重启后换新。官方要的是"每个对话一个"，本项目的
/// `ChatRequest` 不携带对话身份，无法做到逐对话；共用 id 只影响网关侧的
/// 路由与 prompt cache 复用率（功能不受影响），比把对话 id 一路穿到
/// 35 处构造函数里划算。会话级 API 覆盖（`session_providers`）每个会话
/// 有独立 provider 实例，因此天然一对话一 id。
pub(crate) fn new_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = u128::from(SEQ.fetch_add(1, Ordering::Relaxed));
    let mixed = nanos ^ (u128::from(std::process::id()) << 64) ^ (seq << 32);
    format!("ses_echo_{mixed:032x}")
}

/// OpenCode Go / Zen（订阅制网关）的 provider 构造。
///
/// 与其它 OpenAI 兼容分支**共用**同一套推理档位规则（见
/// [`apply_openai_reasoning`]）——这一点曾经是错的：网关会把请求再译成
/// 上游自家方言，而 DeepSeek 专有的 `thinking` 块在那里**没有等价表示**。
/// 2026-12 实测 opencode.ai 转发 `gemini-4-argon` 到 Google Interactions 时
/// 回 400：`thinking: cannot be represented by google-interactions`；去掉该
/// 字段后同一请求 200。`thinking = "disabled"` 也救不了（照样发出去被拒）。
///
/// 网关另外把**身份与路由**放在请求头里，比普通第三方便多两件事：
///   * `x-opencode-session`：稳定会话 id。官方文档明说"每个对话发一个
///     稳定 session id"，缺了直接 400 MissingSessionID（先于认证校验）；
///   * `user-agent`：官方要求客户端**用自己的** UA 自报家门（而不是通用
///     SDK 名），并声明"流量会被监控滥用"。伪装成 opencode 只会更容易
///     被判定异常，所以这里如实报 echo-agent。
fn opencode_provider(
    cfg: &ProviderConfig,
    proxy_choice: providers::transport::ChannelProxy<'_>,
    deepseek_reasoning: Option<(ThinkingMode, ReasoningEffort)>,
) -> providers::openai::OpenAiProvider {
    let base = opencode_base_url(&cfg.base_url);
    let provider = providers::openai::OpenAiProvider::new(&base, &cfg.api_key, &cfg.model)
        .with_header("x-opencode-session", &new_session_id())
        .with_header("user-agent", &client_user_agent())
        .with_proxy(proxy_choice);
    apply_openai_reasoning(
        provider,
        deepseek_reasoning,
        cfg.thinking,
        cfg.reasoning_effort,
    )
}

/// OpenAI 兼容通道的推理档位注入（`openai` / `deepseek` / `third-party` /
/// `opencode` 共用一份规则）。
///
/// **只有目的地本身就是 DeepSeek 时才发 `thinking`**（`Some` 分支）：它是
/// DeepSeek 的专有字段，通用转发网关（OpenCode Go/Zen、one-api 之类）会把它
/// 译到上游方言，而那里没有等价表示——见 [`opencode_provider`] 的实测记录。
/// 其余端点只发标准的 `reasoning_effort`（OpenAI o 系列 / gpt-5 系口径，
/// DeepSeek 与第三方网关也都接受）；配置要求关闭思考时整段不发。
fn apply_openai_reasoning(
    provider: providers::openai::OpenAiProvider,
    deepseek: Option<(ThinkingMode, ReasoningEffort)>,
    thinking: ThinkingMode,
    effort: ReasoningEffort,
) -> providers::openai::OpenAiProvider {
    match deepseek {
        // DeepSeek：`thinking` + `reasoning_effort`（前者是它的专有字段）。
        Some((deepseek_thinking, deepseek_effort)) => {
            provider.with_reasoning(deepseek_thinking, deepseek_effort)
        }
        // 其它 OpenAI 兼容端点：只发标准 `reasoning_effort`。此前这里整段
        // 跳过，`provider = "openai"` 的档位配置完全不生效。
        None => {
            if thinking == ThinkingMode::Enabled {
                provider.with_effort_only(effort)
            } else {
                provider
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(provider: &str, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            provider: provider.into(),
            base_url: base_url.into(),
            model: "test-model".into(),
            api_key: "test-key".into(),
            ..Default::default()
        }
    }

    #[test]
    fn deepseek_anthropic_endpoint_routes_to_anthropic_client() {
        let p = create_provider(&cfg("deepseek", "https://api.deepseek.com/anthropic")).unwrap();
        assert_eq!(p.name(), "anthropic");
    }

    #[test]
    fn deepseek_openai_endpoint_routes_to_openai_client() {
        let p = create_provider(&cfg("deepseek", "https://api.deepseek.com")).unwrap();
        assert_eq!(p.name(), "openai");
        let p = create_provider(&cfg("deepseek", "")).unwrap();
        assert_eq!(p.name(), "openai");
    }

    #[test]
    fn third_party_provider_uses_openai_compatible_client() {
        let p = create_provider(&cfg("third-party", "https://one-api.example.com/v1")).unwrap();
        assert_eq!(p.name(), "openai");
        // anthropic-style URL switches to the Messages client.
        let p =
            create_provider(&cfg("third-party", "https://one-api.example.com/anthropic")).unwrap();
        assert_eq!(p.name(), "anthropic");
    }

    #[test]
    fn kimi_provider_uses_anthropic_client_and_normalizes_base_url() {
        // 官方写法（带 /v1）与不带 /v1 都归一到同一 Anthropic 端点。
        assert_eq!(
            kimi_base_url("https://api.kimi.com/coding/v1"),
            "https://api.kimi.com/coding"
        );
        assert_eq!(
            kimi_base_url("https://api.kimi.com/coding/"),
            "https://api.kimi.com/coding"
        );
        assert_eq!(
            kimi_base_url("https://api.kimi.com/coding/v1/messages"),
            "https://api.kimi.com/coding"
        );
        assert_eq!(kimi_base_url(""), "https://api.kimi.com/coding");
        assert_eq!(
            kimi_base_url("https://api.kimi.com/coding"),
            "https://api.kimi.com/coding"
        );

        let p = create_provider(&cfg("kimi", "https://api.kimi.com/coding/v1")).unwrap();
        assert_eq!(p.name(), "anthropic");
    }

    #[test]
    fn opencode_go_uses_openai_client_and_normalizes_base_url() {
        // 各种写法都归一到「…/inference/go/openai/v1」。
        for configured in [
            "",
            "https://opencode.ai/inference/go/openai/v1",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference",
            "https://opencode.ai/inference/go/openai/v1/chat/completions",
            "https://opencode.ai/inference/go/",
        ] {
            assert_eq!(
                opencode_base_url(configured),
                "https://opencode.ai/inference/go/openai/v1",
                "configured = {configured:?}"
            );
        }
        // 自建/镜像：原样保留（只去掉结尾斜杠）。
        assert_eq!(
            opencode_base_url("https://mirror.example.com/v1/"),
            "https://mirror.example.com/v1"
        );
        // 按量付费（Zen）走同一分支，只差 base_url。
        assert_eq!(
            opencode_base_url("https://opencode.ai/inference/openai/v1"),
            "https://opencode.ai/inference/openai/v1"
        );
        let p = create_provider(&cfg("opencode-go", "")).unwrap();
        assert_eq!(p.name(), "openai");
    }

    /// 通用转发网关**不得**收到 DeepSeek 专有的 `thinking` 字段。
    ///
    /// 回归（2026-12）：opencode.ai 把 `gemini-4-argon` 转发到 Google
    /// Interactions 时，见到 `thinking` 直接回 400：
    /// `thinking: cannot be represented by google-interactions; use scoped
    /// provider_options when the destination has an equivalent option`。
    /// 同一请求去掉该字段后 200（`reasoning_effort` 照发即可，网关认）。
    ///
    /// 此前 `opencode-go` 分支用的是 `with_reasoning`——那是 DeepSeek 口径，
    /// 会把 `thinking` 写进 body。现在它与 `third-party` 分支共用
    /// [`apply_openai_reasoning`]，只有目的地就是 DeepSeek 时才发。
    #[test]
    fn opencode_gateway_never_sends_deepseek_thinking() {
        for thinking in [ThinkingMode::Enabled, ThinkingMode::Disabled] {
            let mut c = cfg("opencode-go", "");
            c.thinking = thinking;
            let p = opencode_provider(&c, providers::transport::ChannelProxy::Direct, None);
            let (mode, effort, deepseek_thinking) = p.reasoning_knobs();
            assert!(
                !deepseek_thinking,
                "网关通道不得发 thinking 字段（thinking={thinking:?} 时仍被置位）"
            );
            assert_eq!(effort, c.reasoning_effort, "标准 effort 应保留");
            // `thinking = enabled` 才发 effort；`disabled` 时整段不发。
            assert_eq!(
                mode.is_some(),
                thinking == ThinkingMode::Enabled,
                "thinking={thinking:?} 时档位注入与配置不符"
            );
        }
    }

    /// 目的地**就是** DeepSeek 时仍然发 `thinking`（上游端点认这个字段，
    /// 关掉会篡改既有行为）。两个分支共用同一份规则，一处断言即可。
    #[test]
    fn deepseek_keeps_sending_its_thinking_field() {
        let mut c = cfg("deepseek", "https://api.deepseek.com");
        c.thinking = ThinkingMode::Enabled;
        let p = apply_openai_reasoning(
            providers::openai::OpenAiProvider::new(&c.base_url, &c.api_key, &c.model),
            Some((c.thinking, c.reasoning_effort)),
            c.thinking,
            c.reasoning_effort,
        );
        let (mode, effort, deepseek_thinking) = p.reasoning_knobs();
        assert!(deepseek_thinking, "DeepSeek 端点必须保留 thinking 字段");
        assert_eq!(mode, Some(ThinkingMode::Enabled));
        assert_eq!(effort, ReasoningEffort::Max);
    }

    /// session id 必须带 `ses_` 前缀（网关按前缀识别）、长度固定、且每次不同。
    #[test]
    fn session_ids_are_well_formed_and_unique() {
        let a = new_session_id();
        let b = new_session_id();
        assert!(a.starts_with("ses_"), "id: {a}");
        assert_eq!(a.len(), "ses_echo_".len() + 32);
        assert!(
            a.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "id: {a}"
        );
        assert_ne!(a, b);
    }

    /// UA 报自己的名字（官方要求"用自己的 user agent"），绝不自称 opencode。
    #[test]
    fn user_agent_identifies_the_client() {
        let ua = client_user_agent();
        assert!(ua.starts_with("echo-agent/"), "ua: {ua}");
        assert!(!ua.contains("opencode"), "不得伪装成 opencode: {ua}");
    }

    #[test]
    fn unknown_provider_is_config_error() {
        assert!(matches!(
            create_provider(&cfg("gpt-x", "")),
            Err(LlmError::Config(_))
        ));
    }

    #[test]
    fn empty_provider_is_config_error() {
        assert!(matches!(
            create_provider(&cfg("", "")),
            Err(LlmError::Config(_))
        ));
    }

    #[test]
    fn ollama_provider_is_ollama() {
        let p = create_provider(&cfg("ollama", "http://127.0.0.1:11434")).unwrap();
        assert_eq!(p.name(), "ollama");
    }

    #[test]
    fn provider_config_defaults_are_thinking_on_max_effort() {
        // 与定义层默认一致：启用思考、推理强度 max（宿主 AgentConfig 同口径）。
        let d = ProviderConfig::default();
        assert_eq!(d.thinking, ThinkingMode::Enabled);
        assert_eq!(d.reasoning_effort, ReasoningEffort::Max);
    }
}

/// 登录槽的**宿主隔离**：两个模块实例 = 两套宿主。
///
/// 这一组用例走**真实派发路径**（`Module::mount` → `with_command_handler_async`
/// → `ProviderCommandHandler::with_login_slots`），不是直接调处理器——因为要
/// 钉住的正是"槽归谁"这件事：进程级 `static`（改动前的实现）在这里必然
/// 串台，而实例级 `Arc<LoginSlots>` 不会。
///
/// 不读真实 OAuth 凭据、不发网络登录：需要"进行中的登录"的用例直接往宿主
/// 的槽里放投递端（等价于 `StartChatGptLogin` 做完的那一步）。
#[cfg(test)]
mod login_slot_owner_tests {
    use super::*;
    use agent_module_management::protocol::BackendEvent;
    use commands::{ApiUpdate, BoxFuture, LoginSlots, ProviderCommandHost};
    use echo_context::Disposer;
    use echo_module::{CommandFuture, Module, MountContext};
    use std::sync::Mutex;

    /// 只为收事件而存在的宿主接缝（其它接缝一律空实现）。
    #[derive(Default)]
    struct RecordingHost {
        events: Mutex<Vec<BackendEvent>>,
    }

    impl RecordingHost {
        fn events(&self) -> Vec<BackendEvent> {
            self.events.lock().unwrap().clone()
        }
        fn login_results(&self) -> Vec<(bool, Option<String>)> {
            self.events()
                .into_iter()
                .filter_map(|e| match e {
                    BackendEvent::ChatGptLoginResult { ok, error, .. } => Some((ok, error)),
                    _ => None,
                })
                .collect()
        }
    }

    impl ProviderCommandHost for RecordingHost {
        fn switch_model<'a>(&'a self, _model: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn switch_provider<'a>(&'a self, _provider: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn set_system_prompt<'a>(&'a self, _prompt: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn system_prompt(&self) -> BoxFuture<'_, String> {
            Box::pin(async { String::new() })
        }
        fn proxy_url(&self) -> BoxFuture<'_, Option<String>> {
            Box::pin(async { None })
        }
        fn update_api<'a>(&'a self, _update: ApiUpdate) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn switch_api<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn set_session_api<'a>(
            &'a self,
            _session_id: &'a str,
            _profile: &'a str,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn clear_session_api<'a>(&'a self, _session_id: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn remote_api_profiles<'a>(
            &'a self,
            _peer: &'a str,
        ) -> BoxFuture<'a, Result<(Option<serde_json::Value>, Vec<serde_json::Value>), String>>
        {
            Box::pin(async { Ok((None, Vec::new())) })
        }
        fn refresh_models<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn test_api<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn query_api_balance<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn query_api_metrics<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn delete_api<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, ()> {
            Box::pin(async {})
        }
        fn emit(&self, event: BackendEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    /// 起一套"宿主"：独立 `Ctx` + 独立宿主接缝 + 独立模块实例（独立登录槽）。
    ///
    /// 返回的 `Disposer` 必须活到用例结束——它 drop 就把服务槽清空
    /// （`ServiceSlot::bind` 的卸载语义），那时命令会被当成"模块未挂载"。
    fn boot(slots: Arc<LoginSlots>) -> (Arc<dyn Module>, Arc<RecordingHost>, Vec<Disposer>) {
        let ctx = Arc::new(echo_context::Ctx::default());
        let host = Arc::new(RecordingHost::default());
        let keep_service = ctx
            .provide(
                &host_keys::PROVIDER_HOST,
                Arc::clone(&host) as Arc<dyn ProviderCommandHost>,
            )
            .expect("宿主接缝注册");
        let module = module_with_login_slots("0.0.0-login-slot-test", slots);
        let mounted = module
            .mount(&MountContext::new().with_ctx(Arc::clone(&ctx)))
            .expect("mount 不得失败");
        let mut keep = vec![keep_service];
        keep.extend(mounted);
        (module, host, keep)
    }

    fn dispatch<'a>(
        module: &'a dyn Module,
        name: &'a str,
        payload: serde_json::Value,
    ) -> CommandFuture<'a> {
        module
            .handle_command_async(name, payload)
            .unwrap_or_else(|| panic!("{name} 应被 provider 模块认领"))
    }

    /// 一个新宿主**看不到**另一个宿主进行中的登录。
    #[tokio::test]
    async fn a_second_host_cannot_see_the_first_hosts_login() {
        let slots_a = LoginSlots::shared();
        let slots_b = LoginSlots::shared();
        let (module_a, host_a, _keep_a) = boot(Arc::clone(&slots_a));
        let (module_b, host_b, _keep_b) = boot(Arc::clone(&slots_b));

        // 宿主 A 的登录已走到"等用户粘码"这一步（不放网络登录，直接放投递端）。
        let (manual_tx, manual_rx) = tokio::sync::oneshot::channel();
        slots_a.set_manual(manual_tx).await;

        // 宿主 B 的提交：必须报"没有进行中的登录"，且事件只发到 B。
        let out = dispatch(
            module_b.as_ref(),
            "SubmitChatGptLoginCode",
            serde_json::json!({ "input": "http://localhost:1455/auth/callback?code=b&state=b" }),
        )
        .await;
        assert!(out.is_err(), "B 没有登录在跑，不能因为 A 有就成功: {out:?}");
        assert!(out.unwrap_err().contains("没有进行中的登录"));
        assert_eq!(
            host_b.login_results(),
            vec![(
                false,
                Some("当前没有进行中的登录：先点「登录 ChatGPT」拿到授权链接".to_string())
            )],
            "B 要广播 ChatGptLoginResult 让界面自愈"
        );
        assert!(host_a.events().is_empty(), "A 不该收到 B 的命令事件");

        // 宿主 B 的取消同理（也不能把 A 的取消端取走）。
        let out = dispatch(
            module_b.as_ref(),
            "CancelChatGptLogin",
            serde_json::Value::Null,
        )
        .await;
        assert!(out.is_err(), "B 没有登录在跑，取消必须报错: {out:?}");

        // A 的投递端还在 A 手上：A 自己的提交能送到。
        let url = "http://localhost:1455/auth/callback?code=a&state=a";
        let out = dispatch(
            module_a.as_ref(),
            "SubmitChatGptLoginCode",
            serde_json::json!({ "input": url }),
        )
        .await;
        assert!(out.is_ok(), "A 的提交应成功: {out:?}");
        assert_eq!(manual_rx.await.expect("A 的登录任务应收到码"), url);
    }

    /// 同一个宿主里跨命令可见（回归：曾经按命令 new 处理器导致槽丢失）。
    #[tokio::test]
    async fn commands_of_one_host_share_its_login_slots() {
        let slots = LoginSlots::shared();
        let (module, host, _keep) = boot(Arc::clone(&slots));
        let url = "http://localhost:1455/auth/callback?code=abc&state=xyz";

        // 第一条命令留下的状态（等价于 `StartChatGptLogin` 做完的那一步）。
        let (manual_tx, manual_rx) = tokio::sync::oneshot::channel();
        slots.set_manual(manual_tx).await;
        let cancel_rx = slots.reserve_cancel().await.expect("占取消槽");

        // 第二条命令（全新处理器）能取到它。
        let out = dispatch(
            module.as_ref(),
            "SubmitChatGptLoginCode",
            serde_json::json!({ "input": url }),
        )
        .await;
        assert!(out.is_ok(), "同宿主跨命令提交应成功: {out:?}");
        assert_eq!(manual_rx.await.expect("登录任务应收到用户粘的链接"), url);
        assert!(host.events().is_empty(), "成功的提交不该发错误事件");

        // 取消也跨命令可见。
        let out = dispatch(
            module.as_ref(),
            "CancelChatGptLogin",
            serde_json::Value::Null,
        )
        .await;
        assert!(out.is_ok(), "同宿主跨命令取消应成功: {out:?}");
        assert!(cancel_rx.await.is_ok(), "登录任务应收到取消信号");
    }

    /// 没登录时的两条命令都只**报错 + 广播自愈事件**（行为不变）。
    #[tokio::test]
    async fn no_login_in_progress_reports_and_heals_the_panel() {
        let slots = LoginSlots::shared();
        let (module, host, _keep) = boot(slots);

        let out = dispatch(
            module.as_ref(),
            "SubmitChatGptLoginCode",
            serde_json::json!({ "input": "code" }),
        )
        .await;
        assert!(out.is_err());
        let out = dispatch(
            module.as_ref(),
            "CancelChatGptLogin",
            serde_json::Value::Null,
        )
        .await;
        assert!(out.is_err());
        assert_eq!(
            host.login_results().len(),
            2,
            "两次都要发 ChatGptLoginResult"
        );
        assert!(host.login_results().iter().all(|(ok, _)| !ok));
    }
}

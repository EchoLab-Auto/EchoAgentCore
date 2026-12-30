//! Agent configuration.

use serde::{Deserialize, Serialize};

// `ThinkingMode` / `ReasoningEffort` are part of the frontend wire contract
// and are defined in the standalone `agent-module-management` crate; re-exported here
// so existing `echo_agent::config::…` paths keep working.
pub use agent_module_management::protocol::{ReasoningEffort, ThinkingMode};

/// A named LLM API profile (multi-API storage, switchable from the TUI).
///
/// **定义在 [`echo_defs::api_profile`]**（全模块化 S3）：它是跨边界词汇
/// ——写在 core.toml、由管理面增删改、被 provider 模块消费、被
/// `list_api_profiles` 投影给模型、被子代理 `profile` 解析。搬走它之后
/// API 管理面那一整块（1,208 行）才能离开宿主。这里保留路径别名。
pub use echo_defs::api_profile::{parse_ref, ApiProfile};

/// Default trunk token budget: 1M × 0.8 = 800,000 tokens.
pub const DEFAULT_MEMORY_LIMIT_TOKENS: usize = 1_000_000 * 8 / 10;

/// 模型定价（`[agent.pricing]`）**定义在 [`echo_defs::pricing`]**（全模块化
/// S3）：它是跨边界配置词汇——写在 core.toml、被计量存储用来估算成本、被
/// `QueryApiMetrics` 回执给面板。搬走它之后，计量与成本估算（716 行纯逻辑）
/// 才能独立于宿主。
pub use echo_defs::pricing::{default_pricing, ModelPrice};

fn is_default_pricing(pricing: &[ModelPrice]) -> bool {
    pricing == default_pricing()
}

/// 余额快照周期默认值（秒；= 10 分钟）。
pub const DEFAULT_BALANCE_SNAPSHOT_SECS: u64 = 600;

fn default_balance_snapshot_secs() -> u64 {
    DEFAULT_BALANCE_SNAPSHOT_SECS
}

/// prompt cache 缺省**开**：漏配时落到省钱的一侧（见 `AgentConfig::prompt_cache`）。
fn default_prompt_cache() -> bool {
    true
}

/// 技能正文内联上限缺省 4000 字符（见 `AgentConfig::skill_inline_max_chars`）。
///
/// 取值依据：人格与对话风格类技能通常 < 3 KB，全文内联值得；编程规范、
/// 长任务效率这类 10–20 KB 的清单式技能索引化——它们真正被用到时模型
/// 会调 `read_skill`，而不是每步都重发一遍。
fn default_skill_inline_max_chars() -> usize {
    4000
}

/// 流式输出缺省开：出问题时可在配置中关闭（重启生效）快速回退整段路径。
fn default_stream_output() -> bool {
    true
}

/// 搜索后端的出厂默认：Bing（无密钥依赖，任何环境都能用）。
fn default_web_search_engine() -> String {
    "bing".to_string()
}

/// A team member (`[agent.teams.{id}]`, legacy `[agent.profiles.{id}]`).
///
/// Each member is instantiated as an independent `Agent` with its own
/// trunk memory, session log and system prompt. Version 1: shared
/// provider/model; per-member LLM config is Phase 2.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct TeamMember {
    /// Display name (e.g. "写作助理").
    pub name: String,
    /// Short description shown in the Panel agent picker.
    #[serde(default)]
    pub description: String,
    /// Persona system prompt (replaces the global prompt for this agent).
    #[serde(default)]
    pub system_prompt: String,
    /// Whether to instantiate this agent at startup (runtime toggling
    /// persists separately via `disabled_agents`).
    pub enabled: bool,
    /// 该 agent 系统提示词由哪些 skill 组成（名字引用，热重载即生效）。
    /// 非空时优先于 system_prompt 字段；为空回退 system_prompt（兼容）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_skills: Vec<String>,
    /// Per-persona disabled tools (by tool name, e.g. "bash").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    /// Per-persona disabled skills (by skill name).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_skills: Vec<String>,
    /// Per-persona **allowlist** of modules: when non-empty, ONLY these
    /// modules are enabled for this agent (everything else is hidden).
    /// Empty = all modules enabled（唯一名单；黑名单已移除）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_modules: Vec<String>,
    /// Per-persona allowlist of tools: non-empty = only these tools visible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_tools: Vec<String>,
    /// Per-persona allowlist of skills: non-empty = only these skills active.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_skills: Vec<String>,
    /// Per-persona trunk token budget. `None` = 继承全局
    /// `[agent].memory_limit_tokens`（或默认 800k）。每个 agent 的上下文
    /// 裁剪互不影响。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_tokens: Option<usize>,
    /// Per-persona model context window cap. `None` = 继承全局
    /// `[agent].context_window_tokens`。设置后该 agent 的有效预算被
    /// `window × 0.8` 封顶。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<usize>,
    /// Persona 级 API 供应商引用：`Some(name)` = 使用全局供应商池
    /// （`[agent].api_profiles`）中该名字的 profile（运行期即时生效，
    /// 重建该 persona 自己的 provider）；`None` = 跟随全局默认配置
    /// （顶层 + active_api）。供应商池、默认配置与 profile 的增删改
    /// 都在设置视图「API」分类维护；本字段只做引用，不内嵌值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_profile: Option<String>,
}

impl Default for TeamMember {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            system_prompt: String::new(),
            enabled: true,
            system_skills: Vec::new(),
            disabled_tools: Vec::new(),
            disabled_skills: Vec::new(),
            enabled_modules: Vec::new(),
            enabled_tools: Vec::new(),
            enabled_skills: Vec::new(),
            memory_limit_tokens: None,
            context_window_tokens: None,
            api_profile: None,
        }
    }
}

/// Configuration for the agent framework (the `[agent]` TOML section).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Mandatory request budgeting; per-route limits and optional result folding.
    #[serde(
        default,
        skip_serializing_if = "crate::context::ContextConfig::is_default"
    )]
    pub context: crate::context::ContextConfig,
    /// 顶层默认 provider / model / base_url / api_key（active_api 为空时生效）。
    pub provider: String,
    pub model: String,
    /// 顶层默认配置的**可用模型清单**（与 `ApiProfile::models` 同义，只是
    /// 这条配置没有 `name`）。
    ///
    /// 为什么顶层默认也要清单：全新部署还没建任何 profile 时，用户在设置页
    /// 编的就是这条配置——没有清单，模型那一格只能是个文本框。空清单是合法
    /// 状态（还没拉过），落盘时会省略（`skip_serializing_if`），老配置因此
    /// 一个字节都不变。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    pub base_url: String,
    /// Excluded from generic serialization. Agent persistence preserves the
    /// on-disk value or writes an explicitly supplied replacement.
    #[serde(skip_serializing, default)]
    pub api_key: String,
    /// DeepSeek thinking mode (enabled by default).
    pub thinking: ThinkingMode,
    /// DeepSeek reasoning effort (max by default).
    pub reasoning_effort: ReasoningEffort,
    /// 技能正文内联上限（字符）。超过的技能只在系统提示里留索引 +
    /// 开头预览，完整正文由 `read_skill` 工具按需读取。
    ///
    /// 为什么：系统提示每一步模型往返都重发一次，长技能正文会被重复计费
    /// 几十次。`0` = 回到旧行为（全部全文内联，排障用）。
    #[serde(default = "default_skill_inline_max_chars")]
    pub skill_inline_max_chars: usize,
    /// Anthropic 风格端点的 prompt cache 断点开关（默认开）。
    ///
    /// 关掉的唯一理由是某个非标准 Anthropic 兼容网关不认 `cache_control`。
    /// 打开时请求会在 `tools` 末尾与 `system` 末尾各打一个断点——这两段
    /// 每步逐字节相同，是"每步全量重发"里唯一能被打折的部分。
    #[serde(default = "default_prompt_cache")]
    pub prompt_cache: bool,
    /// 出口代理 URL（**运行期注入，不进配置文件**）。
    ///
    /// 来源是 `echo-agent.host.proxy` 服务（网络代理模块）。组合根在构造
    /// agent 之前把它写进来，于是所有 provider 构建路径（初始构建、切换
    /// profile、会话覆盖、余额查询）自动拿到同一个值——不需要给每个调用点
    /// 加参数。
    ///
    /// `#[serde(skip)]`：它不是用户配置。落盘会让"面板里改了端口"与
    /// "配置文件里的旧端口"打架，而真相只有一个——模块当前的状态。
    #[serde(skip)]
    pub proxy_url: Option<String>,
    /// 这一路 provider 要不要走出口代理（三态）。
    ///
    /// 与 [`Self::proxy_url`] 分开是刻意的：
    /// - `proxy_url` 是**环境事实**（代理模块在不在跑、端口多少），运行期注入；
    /// - `proxy_mode` 是**用户意图**（这一家我想不想绕出去），配置里可存。
    ///
    /// 合成"用不用、用哪个"发生在 provider 构建时（`ProviderConfig`）。
    /// `serde(default)` 保持老配置语义：没写的 profile 一律 `auto`，即
    /// "只有 ChatGPT 通道走代理"，与引入这个字段之前逐字一致。
    #[serde(default)]
    pub proxy_mode: echo_defs::proxy::ProxyMode,
    /// 多 API 配置列表。
    pub api_profiles: Vec<ApiProfile>,
    /// 当前激活的 profile 名；为空使用顶层字段。
    pub active_api: String,
    /// System prompt describing the bot's personality and rules.
    ///
    /// In Core this is owned by `[modules.system_prompt]` and therefore
    /// excluded from generic agent-config serialization.
    #[serde(skip_serializing)]
    pub system_prompt: String,
    /// Maximum number of tool-call iterations in one agent turn.
    pub max_tool_iterations: usize,
    /// 单次请求输出预算：0 = 无上限（后端回退到 128K 实用上限）。
    pub max_tokens: usize,
    /// Per-tool-call timeout in seconds. A tool that exceeds this is aborted
    /// and the LLM receives an error result. `None` disables the timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_secs: Option<u64>,
    /// 子代理（`spawn_subagent`）的默认墙钟上限，单位秒。
    ///
    /// - `None`：用内置默认 600（10 分钟）——保持历史行为；
    /// - `Some(0)`：**不设墙钟上限**。慢模型（长思考 + 十几轮检索）不会再被
    ///   一个固定时长砍掉，适合 kimi 这类每次往返都慢的供应商；
    /// - `Some(n)`：n 秒（调用方显式传 `timeout_secs` 时仍以显式值为准）。
    ///
    /// 「不设上限」不等于没有守卫：子任务还挂着**无进展看门狗**——连续
    /// `SUBAGENT_IDLE_TIMEOUT_SECS`（1800s）没有任何推进（既没有 LLM 返回、
    /// 也没有工具调用完成）就中止。卡死的任务照样会被发现并回报，只是判据
    /// 从「总时长」换成「有没有在往前走」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_timeout_secs: Option<u64>,
    /// Directory containing `SKILL.md` definitions.
    /// 技能**写入目录**：Save/DeleteSkill 与 Git 安装技能都落在这里
    /// （用户数据目录，自更新不触碰）。
    pub skills_dir: String,
    /// 附加的**只读技能目录**（出厂技能层，如安装流程拷出的
    /// `~/.local/share/echo-agent-core/skills-builtin/`）。发现时与本目录
    /// 合并：同名技能以 `skills_dir`（用户层）覆盖——用户可以对出厂
    /// 技能做同名替换，升级后仍以自己的版本为准（2026-10 技能分层）。
    #[serde(default)]
    pub skills_dirs: Vec<String>,
    /// Directory containing external module manifests (`module.toml`).
    /// Discovered data modules (skills/tools) hot-reload here.
    #[serde(default)]
    pub modules_dir: String,
    /// Skills disabled at runtime (survives restarts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_skills: Vec<String>,
    /// Tools disabled at runtime (survives restarts).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    /// **会话懒加载**（2026-11，默认开）。
    ///
    /// 关闭时启动期对每个人格全量读 `echo-sessions-<team>.json`（旧行为）：
    /// 一份实测 20+ MB、上万条事件，全部常驻 `Arc<Mutex<Vec<SessionEvent>>>`。
    /// 打开后启动只读元信息（身份 + 头部，用 `IgnoredAny` 跳过 body），
    /// 事件日志在首次聊天 / 首次看历史时才读。
    ///
    /// 留这个开关是为了**可回退**：懒加载改变了"什么时候读盘"，出问题时
    /// 一行配置就能回到旧行为，不必重编二进制。
    #[serde(default = "default_true")]
    pub lazy_sessions: bool,
    /// Team members. Empty = single default agent (legacy behavior).
    #[serde(default)]
    pub teams: std::collections::BTreeMap<String, TeamMember>,
    /// **已废弃（2026-11）**：人格启停单轨到 `teams.<id>.enabled`。
    ///
    /// 保留字段只为**读**旧配置：`AgentManager::build` 会把这里的 id 迁移成
    /// `teams.<id>.enabled = false`，此后不再写回（`skip_serializing_if`
    /// 让空列表不出现在 TOML 里）。
    ///
    /// 为什么收敛：`enabled` 与它表达同一件事，`build` 的判定因此写成
    /// `!profile.enabled || disabled.contains(id)`，`set_enabled` 每次改要
    /// 手工同步三处（profile / 本列表 / 运行时 map），注释里写着 "Keep in
    /// lockstep"——靠人记住的同步迟早漂。单轨后运行时 map 回归纯运行态。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_teams: Vec<String>,
    /// Token budget for the global conversation trunk (the context fed to the
    /// LLM). `None` falls back to [`DEFAULT_MEMORY_LIMIT_TOKENS`]
    /// (1M × 0.8 = 800,000 tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit_tokens: Option<usize>,
    /// Model context window in tokens. When set, the effective trunk budget is
    /// capped at `window × 0.8` so the request always fits the model window
    /// (leaving room for the system prompt and the completion). `None` keeps
    /// the trunk budget unclamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_tokens: Option<usize>,
    /// 余额快照周期（秒；0 = 关闭）。默认 600（10 分钟）——周期任务把每个
    /// 可查询（DeepSeek 端点）profile 的余额写入本地 `echo-balances.jsonl`。
    #[serde(default = "default_balance_snapshot_secs")]
    pub balance_snapshot_secs: u64,
    /// 关闭则退回整段到达（客户端动画）。仅主对话 turn 生效——子代理 /
    /// 上下文摘要等内部调用始终非流式。
    #[serde(default = "default_stream_output")]
    pub stream_output: bool,
    /// 网页搜索后端引擎：`"bing"`（默认，公开 RSS、无需密钥）或 `"deepseek"`
    /// （DeepSeek 官方 Search & Fetch API，需 `[agent].api_key` 或某个
    /// `provider = "deepseek"` 的 profile 带密钥）。
    ///
    /// `"deepseek"` 时 `web_search` 走官方 Search API，失败回落 Bing（原因写在
    /// 结果尾部）；`read_url` 工具恒用官方 Fetch API。未知值按 `"bing"` 处理——
    /// 配置写错不该让搜索能力整体消失。
    #[serde(default = "default_web_search_engine")]
    pub web_search_engine: String,
    /// 模型定价表（费用估算用；缺省 = 内置默认价 [`default_pricing`]）。
    /// 自定义后（含显式清空 `pricing = []` 禁用估算）会随配置持久化。
    #[serde(
        default = "default_pricing",
        skip_serializing_if = "is_default_pricing"
    )]
    pub pricing: Vec<ModelPrice>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            // 默认 API 配置为空，由用户通过 TUI /api 或配置文件提供。
            context: crate::context::ContextConfig::default(),
            provider: String::new(),
            model: String::new(),
            models: Vec::new(),
            base_url: String::new(),
            api_key: String::new(),
            thinking: ThinkingMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            skill_inline_max_chars: default_skill_inline_max_chars(),
            prompt_cache: true,
            proxy_url: None,
            proxy_mode: echo_defs::proxy::ProxyMode::default(),
            api_profiles: Vec::new(),
            active_api: String::new(),
            system_prompt: "You are a helpful assistant. Respond concisely and clearly.".into(),
            max_tool_iterations: 5,
            max_tokens: 0,
            tool_timeout_secs: Some(120),
            subagent_timeout_secs: None,
            skills_dir: "skills".into(),
            skills_dirs: Vec::new(),
            modules_dir: "modules".into(),
            disabled_skills: Vec::new(),
            disabled_tools: Vec::new(),
            lazy_sessions: true,
            teams: std::collections::BTreeMap::new(),
            disabled_teams: Vec::new(),
            memory_limit_tokens: None,
            context_window_tokens: None,
            balance_snapshot_secs: default_balance_snapshot_secs(),
            stream_output: true,
            web_search_engine: default_web_search_engine(),
            pricing: default_pricing(),
        }
    }
}

impl AgentConfig {
    /// 激活的 profile（`active_api` 命中的那个）。
    ///
    /// `active_api` 允许写成 `供应商:模型`（[`parse_ref`]）：此时命中的仍是
    /// 那条供应商配置，`:模型` 只是**这次生效的模型覆盖**。
    pub fn active_profile(&self) -> Option<&ApiProfile> {
        if self.active_api.trim().is_empty() {
            return None;
        }
        let (name, _) = parse_ref(&self.active_api);
        self.api_profiles.iter().find(|p| p.name == name)
    }

    /// 把一条 profile 合入顶层字段。只有非空值才会覆盖顶层。
    ///
    /// `model_override` 是引用里的 `:模型` 段（persona / 会话 / 全局激活都可能
    /// 带它）——它只改**这一次生效的模型名**，不回写配置条目。
    fn apply_profile_fields(&mut self, profile: &ApiProfile, model_override: Option<&str>) {
        if !profile.provider.is_empty() {
            self.provider = profile.provider.clone();
        }
        if let Some(model) = model_override.map(str::trim).filter(|m| !m.is_empty()) {
            self.model = model.to_string();
        } else if !profile.model.is_empty() {
            self.model = profile.model.clone();
        }
        if !profile.base_url.is_empty() {
            self.base_url = profile.base_url.clone();
        }
        if !profile.api_key.is_empty() {
            self.api_key = profile.api_key.clone();
        }
        self.thinking = profile.thinking;
        self.reasoning_effort = profile.reasoning_effort;
        // proxy_mode 无"空值"可言（三态里没有"未设置"），所以无条件覆盖：
        // 否则切到一个 never 的 profile 后，上一个 profile 的 always 会残留
        // ——用户看到的配置与生效的不一致，这是最难查的一类 bug。
        self.proxy_mode = profile.proxy_mode;
    }

    /// 将激活 profile 的值合入顶层字段（`active_api` 可带 `:模型` 覆盖）。
    pub fn apply_active_profile(&mut self) {
        let (_, override_model) = parse_ref(&self.active_api);
        let Some(profile) = self.active_profile().cloned() else {
            return;
        };
        self.apply_profile_fields(&profile, override_model.as_deref());
    }

    /// 将**指定引用**（`供应商[:模型]`）的值合入顶层字段（persona 级 API 用）。
    /// 语义与 [`Self::apply_active_profile`] 一致（非空覆盖），但不依赖
    /// `active_api`；找不到该 profile 时返回 false（配置保持不变）。
    pub fn apply_named_profile(&mut self, reference: &str) -> bool {
        let (name, override_model) = parse_ref(reference);
        let Some(profile) = self.api_profiles.iter().find(|p| p.name == name).cloned() else {
            return false;
        };
        self.apply_profile_fields(&profile, override_model.as_deref());
        true
    }

    /// Resolve the effective API key: explicit config, then env var by provider.
    pub fn effective_api_key(&self) -> String {
        if !self.api_key.is_empty() {
            return self.api_key.clone();
        }
        let env_var = match self.provider.as_str() {
            "anthropic" | "claude" => "ANTHROPIC_API_KEY",
            "deepseek" => "DEEPSEEK_API_KEY",
            "ollama" => "",
            _ => "OPENAI_API_KEY",
        };
        if env_var.is_empty() {
            String::new()
        } else {
            std::env::var(env_var).unwrap_or_else(|_| {
                // deepseek 也允许用通用的 OPENAI_API_KEY
                if env_var == "DEEPSEEK_API_KEY" {
                    std::env::var("OPENAI_API_KEY").unwrap_or_default()
                } else {
                    String::new()
                }
            })
        }
    }

    /// Effective base URL, falling back to the provider default.
    pub fn effective_base_url(&self) -> String {
        if !self.base_url.is_empty() {
            return self.base_url.clone();
        }
        match self.provider.as_str() {
            "anthropic" | "claude" => "https://api.anthropic.com".into(),
            "deepseek" => "https://api.deepseek.com".into(),
            "ollama" => "http://localhost:11434".into(),
            _ => "https://api.openai.com/v1".into(),
        }
    }

    /// Resolve the effective token budget for trunk trimming.
    ///
    /// - Explicit `memory_limit_tokens` wins (minimum 200 tokens).
    /// - Otherwise the default budget is [`DEFAULT_MEMORY_LIMIT_TOKENS`]
    ///   (1M × 0.8 = 800,000 tokens). The legacy `memory_limit`
    ///   message-count field is deprecated and no longer participates.
    /// - When `context_window_tokens` is set, the result is capped at
    ///   `window × 0.8` so the prompt never exceeds the model window.
    ///   单次请求输出预算：0 = 无上限（None）；否则 Some(value)。
    ///   与 Anthropic/OpenAI 兼容端点的默认行为对齐（None 时后端回退 128K）。
    pub fn effective_max_tokens(&self) -> Option<u32> {
        if self.max_tokens == 0 {
            None
        } else {
            Some(self.max_tokens.min(u32::MAX as usize) as u32)
        }
    }

    pub fn effective_memory_limit_tokens(&self) -> usize {
        let limit = if let Some(tokens) = self.memory_limit_tokens {
            tokens.max(200)
        } else {
            DEFAULT_MEMORY_LIMIT_TOKENS
        };
        match self.context_window_tokens {
            Some(window) if window > 0 => limit.min(window.saturating_mul(8) / 10).max(200),
            _ => limit,
        }
    }

    /// Effective per-tool timeout (seconds), defaulting to 120 when unset.
    /// 子代理默认墙钟上限（秒；`0` = 不限制）。`None` → 内置 600。
    ///
    /// 与 [`Self::tool_timeout_secs`] 分开：工具的守卫是"单次调用"，子代理
    /// 是"整条委派"——后者本来就需要长得多的预算，混用一个值只能二选一。
    pub fn effective_subagent_timeout_secs(&self) -> u64 {
        self.subagent_timeout_secs
            .unwrap_or(crate::subagent::DEFAULT_SUBAGENT_TIMEOUT_SECS)
    }

    pub fn effective_tool_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.tool_timeout_secs.unwrap_or(120))
    }
}

/// Back-compat alias: TeamMember was previously named AgentProfile.
pub type AgentProfile = TeamMember;

/// serde 默认：`true`（新增的开关一律"默认开、显式关"）。
fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_profile(name: &str, provider: &str, model: &str) -> AgentConfig {
        let mut cfg = AgentConfig::default();
        cfg.api_profiles
            .push(ApiProfile::new(name, provider, model));
        cfg
    }

    /// 顶层默认配置也能有模型清单；老配置不写 `models` 时它是空的（不报错）。
    #[test]
    fn top_level_models_list_is_optional() {
        let cfg: AgentConfig = toml::from_str(
            r#"
                provider = "deepseek"
                model = "deepseek-v4-flash"
            "#,
        )
        .unwrap();
        assert!(cfg.models.is_empty(), "没写 models = 空清单，不是错误");

        let with_list: AgentConfig = toml::from_str(
            r#"
                provider = "deepseek"
                model = "deepseek-v4-flash"
                models = ["deepseek-v4-flash", "deepseek-v4-pro"]
            "#,
        )
        .unwrap();
        assert_eq!(with_list.models.len(), 2);
    }

    /// 空清单不落盘（`skip_serializing_if`）：老配置序列化后逐字不变。
    #[test]
    fn empty_models_list_is_not_serialized() {
        let cfg = AgentConfig {
            provider: "deepseek".into(),
            model: "m".into(),
            ..Default::default()
        };
        let text = toml::to_string(&cfg).expect("serialize");
        assert!(!text.contains("models"), "{text}");
    }

    /// 引用写成 `供应商:模型` 时，模型只覆盖**这一次生效值**。
    #[test]
    fn apply_named_profile_honours_model_segment() {
        let mut cfg: AgentConfig = toml::from_str(
            r#"
                provider = "top"
                model = "top-model"

                [[api_profiles]]
                name = "kimi"
                provider = "kimi"
                model = "k3"
            "#,
        )
        .unwrap();

        assert!(cfg.apply_named_profile("kimi"));
        assert_eq!(cfg.provider, "kimi");
        assert_eq!(cfg.model, "k3", "不带模型段 = 用配置当前值");

        assert!(cfg.apply_named_profile("kimi:k3-turbo"));
        assert_eq!(cfg.model, "k3-turbo", "带模型段 = 覆盖生效值");

        // 悬空引用不改配置（与 Core 的回落口径一致）。
        let before = cfg.model.clone();
        assert!(!cfg.apply_named_profile("gone:k1"));
        assert_eq!(cfg.model, before);
    }

    /// `active_api` 同样支持 `供应商:模型`（全局激活到模型级）。
    #[test]
    fn apply_active_profile_honours_model_segment() {
        let mut cfg: AgentConfig = toml::from_str(
            r#"
                [[api_profiles]]
                name = "kimi"
                provider = "kimi"
                model = "k3"
            "#,
        )
        .unwrap();
        cfg.active_api = "kimi:k3-turbo".into();
        cfg.apply_active_profile();
        assert_eq!(cfg.provider, "kimi");
        assert_eq!(cfg.model, "k3-turbo");
    }

    #[test]
    fn active_profile_returns_none_when_empty() {
        let cfg = AgentConfig::default();
        assert!(cfg.active_profile().is_none());
        assert_eq!(cfg.thinking, ThinkingMode::Enabled);
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::Max);
    }

    #[test]
    fn legacy_config_defaults_to_enabled_max_reasoning() {
        let cfg: AgentConfig = toml::from_str(
            r#"
                provider = "deepseek"
                model = "deepseek-v4-flash"
                [[api_profiles]]
                name = "legacy"
                provider = "deepseek"
                model = "deepseek-v4-flash"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.thinking, ThinkingMode::Enabled);
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::Max);
        assert_eq!(cfg.api_profiles[0].thinking, ThinkingMode::Enabled);
        assert_eq!(cfg.api_profiles[0].reasoning_effort, ReasoningEffort::Max);
    }

    #[test]
    fn active_profile_finds_by_name() {
        let mut cfg = cfg_with_profile("deepseek", "deepseek", "ds-v4");
        cfg.active_api = "deepseek".into();
        let p = cfg.active_profile().expect("profile found");
        assert_eq!(p.provider, "deepseek");
        assert_eq!(p.model, "ds-v4");
    }

    #[test]
    fn active_profile_miss_returns_none() {
        let mut cfg = cfg_with_profile("a", "openai", "m");
        cfg.active_api = "missing".into();
        assert!(cfg.active_profile().is_none());
    }

    #[test]
    fn apply_active_profile_merges_nonempty_values() {
        let mut cfg = AgentConfig {
            provider: "openai".into(),
            model: "old-model".into(),
            ..Default::default()
        };
        cfg.api_profiles.push(ApiProfile {
            name: "p".into(),
            provider: "deepseek".into(),
            model: "new-model".into(),
            base_url: String::new(), // empty — must not override
            api_key: "sk".into(),
            thinking: ThinkingMode::Disabled,
            reasoning_effort: ReasoningEffort::High,

            proxy_mode: echo_defs::proxy::ProxyMode::default(),
            models: Vec::new(),
        });
        cfg.active_api = "p".into();
        cfg.apply_active_profile();
        assert_eq!(cfg.provider, "deepseek");
        assert_eq!(cfg.model, "new-model");
        assert_eq!(cfg.base_url, ""); // untouched
        assert_eq!(cfg.api_key, "sk");
        assert_eq!(cfg.thinking, ThinkingMode::Disabled);
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn apply_active_profile_noop_without_active() {
        let mut cfg = cfg_with_profile("p", "deepseek", "m");
        cfg.apply_active_profile();
        assert!(cfg.provider.is_empty(), "no active profile → no merge");
    }

    #[test]
    fn effective_api_key_prefers_explicit_value() {
        let cfg = AgentConfig {
            api_key: "explicit".into(),
            ..Default::default()
        };
        assert_eq!(cfg.effective_api_key(), "explicit");
    }

    #[test]
    fn effective_api_key_empty_without_env() {
        // No env var is set in tests — must resolve to empty, not panic.
        let cfg = AgentConfig {
            provider: "openai".into(),
            ..Default::default()
        };
        assert_eq!(cfg.effective_api_key(), "");
    }

    #[test]
    fn effective_base_url_uses_provider_defaults() {
        for (provider, expected) in [
            ("deepseek", "https://api.deepseek.com"),
            ("ollama", "http://localhost:11434"),
            ("anthropic", "https://api.anthropic.com"),
            ("anything-else", "https://api.openai.com/v1"),
        ] {
            let cfg = AgentConfig {
                provider: provider.into(),
                ..Default::default()
            };
            assert_eq!(cfg.effective_base_url(), expected, "provider {provider}");
        }
    }

    #[test]
    fn effective_base_url_prefers_explicit() {
        let cfg = AgentConfig {
            base_url: "http://custom:8080".into(),
            ..Default::default()
        };
        assert_eq!(cfg.effective_base_url(), "http://custom:8080");
    }

    #[test]
    fn config_roundtrips_through_toml() {
        let mut cfg = AgentConfig {
            provider: "deepseek".into(),
            model: "deepseek-v4-flash".into(),
            ..Default::default()
        };
        cfg.api_profiles
            .push(ApiProfile::new("p1", "openai", "gpt-4o"));
        let toml_str = toml::to_string(&cfg).unwrap();
        let parsed: AgentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.provider, "deepseek");
        assert_eq!(parsed.api_profiles.len(), 1);
        assert_eq!(parsed.api_profiles[0].name, "p1");
        // api_key is skipped in serialisation but defaults to empty on load.
        assert!(parsed.api_key.is_empty());
    }

    #[test]
    fn effective_tokens_default_is_1m_times_0_8() {
        assert_eq!(DEFAULT_MEMORY_LIMIT_TOKENS, 800_000);
        assert_eq!(DEFAULT_MEMORY_LIMIT_TOKENS, 1_000_000 * 8 / 10);
        let default = AgentConfig::default();
        assert_eq!(default.effective_memory_limit_tokens(), 800_000);
    }

    #[test]
    fn effective_tokens_floor_is_200() {
        let cfg = AgentConfig {
            memory_limit_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(cfg.effective_memory_limit_tokens(), 200);
    }

    #[test]
    fn context_window_clamps_effective_budget() {
        // Explicit 800k budget + 128k window → capped at 128k × 0.8.
        let cfg = AgentConfig {
            memory_limit_tokens: Some(800_000),
            context_window_tokens: Some(128_000),
            ..Default::default()
        };
        assert_eq!(cfg.effective_memory_limit_tokens(), 102_400);

        // Window larger than the budget → budget wins.
        let cfg = AgentConfig {
            memory_limit_tokens: Some(10_000),
            context_window_tokens: Some(1_000_000),
            ..Default::default()
        };
        assert_eq!(cfg.effective_memory_limit_tokens(), 10_000);

        // No window → default budget.
        let cfg = AgentConfig {
            context_window_tokens: None,
            ..Default::default()
        };
        assert_eq!(cfg.effective_memory_limit_tokens(), 800_000);

        // Zero window is ignored (treat as unset).
        let cfg = AgentConfig {
            context_window_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(cfg.effective_memory_limit_tokens(), 800_000);

        // Tiny window still respects the 200-token floor.
        let cfg = AgentConfig {
            context_window_tokens: Some(100),
            ..Default::default()
        };
        assert_eq!(cfg.effective_memory_limit_tokens(), 200);
    }

    #[test]
    fn context_window_and_tool_timeout_roundtrip_through_toml() {
        let cfg = AgentConfig {
            context_window_tokens: Some(131_072),
            tool_timeout_secs: Some(30),
            ..Default::default()
        };
        let toml_str = toml::to_string(&cfg).unwrap();
        assert!(toml_str.contains("context_window_tokens = 131072"));
        assert!(toml_str.contains("tool_timeout_secs = 30"));
        let parsed: AgentConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.context_window_tokens, Some(131_072));
        assert_eq!(parsed.tool_timeout_secs, Some(30));
        let default_str = toml::to_string(&AgentConfig::default()).unwrap();
        assert!(!default_str.contains("context_window_tokens"));
    }

    #[test]
    fn tool_timeout_defaults_to_120_seconds() {
        let cfg = AgentConfig::default();
        assert_eq!(
            cfg.effective_tool_timeout(),
            std::time::Duration::from_secs(120)
        );
        let cfg = AgentConfig {
            tool_timeout_secs: Some(5),
            ..Default::default()
        };
        assert_eq!(
            cfg.effective_tool_timeout(),
            std::time::Duration::from_secs(5)
        );
    }

    /// `subagent_timeout_secs` 的三态语义（2026-10 用户诉求：kimi 太慢，
    /// 想要"没有时间限制"）。`0` 必须能被序列化/反序列化保留下来 ——
    /// `skip_serializing_if = "Option::is_none"` 下 `Some(0)` 正常写出，
    /// 但一旦有人改成 `is_none_or_zero` 之类的写法，`0` 会静默消失、退回 600，
    /// 于是"关掉超时"变成"还是 10 分钟"。
    #[test]
    fn subagent_timeout_three_states_roundtrip() {
        // 未配置 → 模块内置默认
        let cfg = AgentConfig::default();
        assert_eq!(
            cfg.effective_subagent_timeout_secs(),
            crate::subagent::DEFAULT_SUBAGENT_TIMEOUT_SECS
        );

        // Some(0) → 不限制（0 原样保留，不被当成"未设置"）
        let cfg = AgentConfig {
            subagent_timeout_secs: Some(0),
            ..Default::default()
        };
        assert_eq!(cfg.effective_subagent_timeout_secs(), 0);
        let toml_str = toml::to_string(&cfg).expect("serialize");
        assert!(
            toml_str.contains("subagent_timeout_secs = 0"),
            "0 必须写出：{toml_str}"
        );
        let parsed: AgentConfig = toml::from_str(&toml_str).expect("parse");
        assert_eq!(parsed.subagent_timeout_secs, Some(0));
        assert_eq!(parsed.effective_subagent_timeout_secs(), 0);

        // Some(n) → n
        let cfg = AgentConfig {
            subagent_timeout_secs: Some(1800),
            ..Default::default()
        };
        assert_eq!(cfg.effective_subagent_timeout_secs(), 1800);
    }

    #[test]
    fn team_member_budget_roundtrips_through_toml() {
        let mut cfg = AgentConfig::default();
        cfg.teams.insert(
            "alix".into(),
            TeamMember {
                name: "Alix".into(),
                memory_limit_tokens: Some(100_000),
                context_window_tokens: Some(64_000),
                ..Default::default()
            },
        );
        let toml_str = toml::to_string(&cfg).unwrap();
        assert!(toml_str.contains("memory_limit_tokens = 100000"));
        assert!(toml_str.contains("context_window_tokens = 64000"));
        let parsed: AgentConfig = toml::from_str(&toml_str).unwrap();
        let member = &parsed.teams["alix"];
        assert_eq!(member.name, "Alix");
        assert_eq!(member.memory_limit_tokens, Some(100_000));
        assert_eq!(member.context_window_tokens, Some(64_000));
    }

    #[test]
    fn team_member_budget_defaults_to_inherit_global() {
        // 未配置预算字段时 None 不序列化；反序列化后仍为 None（继承全局）。
        let cfg = AgentConfig::default();
        let toml_str = toml::to_string(&cfg).unwrap();
        assert!(!toml_str.contains("memory_limit_tokens"));
        let member = TeamMember::default();
        assert_eq!(member.memory_limit_tokens, None);
        assert_eq!(member.context_window_tokens, None);
    }
}

//! Events emitted by the agent backend to subscribers (TUI, API, ...).

use serde::{Deserialize, Serialize};

/// 文件附件（平台上传 / 面板拖入）的线格式类型。
///
/// 真值在 `echo_defs::chat::IncomingFile`——QQ 模块收文件已经在用它，
/// 这里只做一次 re-export：同一份字段名（`name` / `path` / `size` / `error`）
/// 同时服务 ws 协议与平台入站，改名不会有编译错误的那类漂移因此不存在。
pub use echo_defs::chat::IncomingFile;

pub use crate::federation::{FederatedNodeInfo, FederationLinkState, FederationPeerInfo};

/// 状态快照 → 线上事件的构造器。
///
/// 工具用 `Tool::state_key` 声明"我执行完有可见状态"，而**这状态长什么线上
/// 事件**是协议形状——由绑定该工具的模块给出，不由执行链按工具名猜。
///
/// 参数是 `(归属会话, 状态快照)`：状态是 per-session 的（清单按会话隔离），
/// 线上事件必须带上归属会话，否则面板会把 A 会话的状态挂到 B 会话上。
pub type ToolStateEventBuilder =
    std::sync::Arc<dyn Fn(&str, &serde_json::Value) -> BackendEvent + Send + Sync>;

/// 技能来源信息（外部 Git 仓库安装）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct SkillSourceInfo {
    pub url: String,
    pub rev: String,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub branch: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub installed_at: Option<String>,
}

/// ModuleInstance status reported to the TUI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct InstanceStatus {
    pub name: String,
    pub display_name: String,
    pub connected: bool,
    pub running: bool,
    pub self_id: Option<String>,
    pub bind_address: String,
    pub started_at: Option<i64>,
    /// 归属人格 id（概念中立；2026-09 多实例）。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub persona: Option<String>,
    /// 平台自有展示型字段的通用 KV 承载。
    ///
    /// **当前恒为空**（2026-10 去适配器化）：平台展示字段改由模块自己的
    /// **UI 描述符**声明（字段绑定 `instance.*`，Panel 通用渲染器按 `bind`
    /// 取值）——单一来源，Core 不必逐键命名再配中文标签。字段保留不改线协议。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metadata: Vec<InstanceMetadataEntry>,
    /// 平台标识（如 `"qq"`；来自 `InstanceInfo.platform`）。Panel 会话分组 /
    /// 通用化寻址需要它上线（W2.3 泛化 Core-1，2026-10）；旧 Panel 忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub platform: Option<String>,
    /// UI 描述符（`InstanceContribution.ui` 原样透传；Panel 通用渲染器按
    /// `ui.version` 选择渲染方案）。None = 模块未声明 UI。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub ui: Option<serde_json::Value>,
    /// 会话标签（`InstanceContribution.session_labels` 原样透传；如
    /// `{"dm":"私聊","group":"群聊"}`）。None = 未声明。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub session_labels: Option<serde_json::Value>,
}

/// 模块实例展示型元数据条目（通用 KV 承载）。
///
/// **当前恒为空**：平台自有的展示字段改由模块自己的 **UI 描述符**声明
/// （字段绑定 `instance.*`，Panel 的通用渲染器按 `bind` 取值）——那是单一
/// 来源，Core 不必再逐键命名「容器 / WebUI / OneBot API」再配中文标签
/// （2026-10 去适配器化）。字段保留是为了不改线协议：将来若有「不适合进
/// 描述符」的只读展示值，仍可走这里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct InstanceMetadataEntry {
    /// 稳定键（程序消费）。
    pub key: String,
    /// 展示标签（UI 渲染）。
    pub label: String,
    /// 展示值（字符串化）。
    pub value: String,
}

/// 后台 shell 会话摘要（前端可视化终端）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ShellSessionInfo {
    pub session_id: String,
    /// 归属 team（persona）。面板按当前 agent 过滤，不串显其他 agent 的 shell。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub team_id: Option<String>,
    /// 启动时的工作目录。
    pub workdir: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at_ms: i64,
    /// 最后活动时间（Unix 毫秒）。
    pub last_active_ms: i64,
    /// 已执行命令数。
    pub exec_count: u64,
    /// 会话是否处于运行态。
    pub running: bool,
    /// 最近一次执行结果（截断到 4096 字符，供列表预览）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub last_output: Option<String>,
}

/// Snapshot of a conversation session, for the TUI session list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct SessionInfo {
    pub id: String,
    /// 来源节点身份（federation NodeId，`node-<ulid>`）。多节点聚合客户端据此
    /// 区分同名会话（`local:tui::local_user` 在每个 Core 上都相同）。中继
    /// 聚合视图另有来源 core 名（信封），两者可对照。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub node_id: Option<String>,
    /// 运行区域展示名（`[core].region_name`；空 = 回退 NodeId）。与 node_id
    /// 共同构成 agent 的「运行区域」属性。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub region_name: Option<String>,
    /// Owning team id (None = default/legacy single agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub team_id: Option<String>,
    /// Platform identifier (e.g., "qq", "local").
    pub platform: String,
    /// Scope within the platform ("dm", "group", "tui").
    pub scope: String,
    /// Platform user ID as a string.
    pub user_id: String,
    pub nickname: String,
    /// Group name when the session is group-scoped, None for direct chat.
    pub group_name: Option<String>,
    pub last_active: i64,
    pub last_message: String,
}

/// One message inside the trunk context snapshot (`/context`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ContextMessageInfo {
    /// "user" | "assistant" | "tool" | "system".
    pub role: String,
    /// Full message content.
    pub content: String,
    /// Estimated token count of this message.
    pub tokens: usize,
    /// Structured message_sequence embedded in the content, if any.
    pub sequence: Option<u64>,
}

/// One visual block of the trunk context (`/context`).
///
/// The system prompt is decomposed into named blocks (base prompt, skill
/// metadata, per-skill injections, orchestration, per-input boundary rules)
/// so the panel can visualize where tokens are spent; conversation history is
/// aggregated per role.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ContextBlockInfo {
    /// Stable identifier, e.g. "base", "skills", "skill:alix-persona",
    /// "triggered:web-search", "boundary:qq_hook",
    /// "history:user".
    pub key: String,
    /// Human-readable label for the block list.
    pub label: String,
    /// Category: "base" | "skills" | "skill" | "triggered"
    /// | "boundary" | "history".
    pub kind: String,
    /// Estimated token count of this block.
    pub tokens: usize,
    /// Character count of this block.
    pub chars: usize,
    /// Full block text (prompt sections) or a per-message summary (history).
    pub content: String,
}

/// Source provenance of a timeline user message (mirrors `MessageReceived`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct TimelineSource {
    pub instance_name: String,
    pub platform: String,
    pub user_id: String,
    pub user_name: String,
    /// Channel descriptor: "direct" or "group:{group_id}".
    pub channel: String,
    pub group_name: Option<String>,
    pub received_at_ms: i64,
    pub message_sequence: u64,
}

/// Tool-call details of a timeline tool message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct TimelineTool {
    pub name: String,
    pub input: String,
    pub output: Option<String>,
    pub failed: bool,
    /// Provider-issued tool-call id; empty = legacy entry.
    /// 前端据此精确配对/就地修补（同名并行调用不再配错对）。
    #[serde(default)]
    pub tool_call_id: String,
    /// 执行被外圈超时守卫中止。
    #[serde(default)]
    pub timed_out: bool,
    /// 工具开始执行的 epoch 毫秒时间戳（面板「运行中实时计时」用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub started_at_ms: Option<i64>,
    /// 工具执行总耗时（毫秒；中断场景 = 开始到中断判定为止）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub elapsed_ms: Option<u64>,
}

/// One persisted trunk timeline entry. The timeline is a *display* history
/// (up to `TRUNK_TIMELINE_MAX` entries) that survives TUI restarts; it is
/// independent of the LLM-facing trunk context, which is token-bounded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct TimelineMessage {
    /// "user" | "backend" | "tool" | "system".
    pub kind: String,
    pub content: String,
    /// Owning session key (e.g. "local:tui::local_user", "qq:dm::123",
    /// "qq:group:456:123"). Empty = global/unknown (legacy entries).
    #[serde(default)]
    pub session_id: String,
    /// Unix seconds.
    pub time: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub source: Option<TimelineSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub reasoning: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub tool: Option<TimelineTool>,
    /// Multimodal media attached to the message (URLs / data URIs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub images: Option<Vec<String>>,
    /// 随消息落盘的文件附件（面板拖入 / 平台上传）。
    ///
    /// 面板据此在用户气泡下方显示「📎 报告.pdf · 1.2 MB」——没有它，刷新后
    /// 附件只剩 agent 上下文里的路径，用户看不到自己发过什么。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub files: Option<Vec<IncomingFile>>,
    /// 本条目对应的**压缩前归档**文件名（只有压缩提示行会带）。
    ///
    /// 面板据此在"上下文已压缩"那一行给出「查看压缩前的历史」入口——
    /// 没有它就只能猜"哪份归档对应这次压缩"（同一天可能有多次压缩）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub archive: Option<String>,
    /// 条目级单调序号（push 与就地更新都会推进）；0 = 旧版/重启前条目。
    /// 增量同步（since_seq）按此过滤，就地更新的工具条目会被重新投递。
    #[serde(default)]
    pub seq: u64,
    /// **位置序号**（push 时分配，此后永不改变；0 = 旧版/未赋值的条目）。
    ///
    /// 与 `seq` 的分工：`seq` 服务于**增量同步**（就地更新会推进它，因此
    /// 非单调）；`ord` 服务于**分页锚点**（永不变更，严格随 push 递增）。
    ///
    /// 为什么分页不能复用 `seq`：运行中的工具条目会被就地更新并推进 `seq`
    /// （位置不变、序号变大），于是缓冲区里存在 seq 乱序——实测 1024 条里有
    /// 46 处非单调。按 seq 定位锚点会过早截断并**漏条目**。按"已加载条数"
    /// 定位同样不行：分页期间的新增会让窗口错位。只有「永不变更的 push 序号」
    /// 才是稳定锚点。
    #[serde(default)]
    pub ord: u64,
}

impl TimelineMessage {
    /// A user message with provenance and optional images.
    pub fn user(
        content: impl Into<String>,
        session_id: impl Into<String>,
        time: i64,
        source: Option<TimelineSource>,
        images: Vec<String>,
    ) -> Self {
        Self {
            kind: "user".into(),
            content: content.into(),
            session_id: session_id.into(),
            time,
            source,
            reasoning: None,
            tool: None,
            images: (!images.is_empty()).then_some(images),
            files: None,
            archive: None,
            seq: 0,
            ord: 0,
        }
    }

    /// 附加文件附件。
    ///
    /// 链式而非加参数：`user()` 有多个既有调用点（transcript / session / 测试），
    /// 给它们统一加一个 `Vec<IncomingFile>` 参数会让每个调用点都得写
    /// `vec![]`——那是纯粹的噪声，且新增参数与既有 5 个参数没有语义关联。
    pub fn with_files(mut self, files: Vec<IncomingFile>) -> Self {
        self.files = (!files.is_empty()).then_some(files);
        self
    }

    /// An assistant/backend output.
    pub fn backend(
        content: impl Into<String>,
        session_id: impl Into<String>,
        time: i64,
        reasoning: Option<Vec<String>>,
    ) -> Self {
        Self {
            kind: "backend".into(),
            content: content.into(),
            session_id: session_id.into(),
            time,
            source: None,
            reasoning,
            tool: None,
            images: None,
            files: None,
            archive: None,
            seq: 0,
            ord: 0,
        }
    }

    /// A tool-call/result entry.
    pub fn tool(
        tool_name: impl Into<String>,
        session_id: impl Into<String>,
        time: i64,
        tool: TimelineTool,
    ) -> Self {
        Self {
            kind: "tool".into(),
            content: tool_name.into(),
            session_id: session_id.into(),
            time,
            source: None,
            reasoning: None,
            tool: Some(tool),
            images: None,
            files: None,
            archive: None,
            seq: 0,
            ord: 0,
        }
    }

    /// A system notice (e.g. timer summary).
    pub fn system(content: impl Into<String>, session_id: impl Into<String>, time: i64) -> Self {
        Self {
            kind: "system".into(),
            content: content.into(),
            session_id: session_id.into(),
            time,
            source: None,
            reasoning: None,
            tool: None,
            images: None,
            files: None,
            archive: None,
            seq: 0,
            ord: 0,
        }
    }
}

/// Events flowing from the backend to the TUI.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum BackendEvent {
    // ---- ModuleInstance lifecycle ----
    /// An instance's connection state changed.
    InstanceStateChanged {
        instance_name: String,
        connected: bool,
        self_id: Option<String>,
    },

    // ---- Incoming messages ----
    /// A message was received from any platform.
    MessageReceived {
        session_id: String,
        instance_name: String,
        platform: String,
        user_id: String,
        user_name: String,
        /// Channel descriptor: "direct" or "group:{group_id}"
        channel: String,
        group_name: Option<String>,
        content: String,
        /// Multimodal media attached to the message (URLs / data URIs).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
        /// 已落盘的文件附件（面板拖入 / 平台上传）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<IncomingFile>,
        /// Source/platform timestamp in Unix seconds.
        timestamp: i64,
        /// Core receive timestamp in Unix milliseconds.
        received_at_ms: i64,
        /// Monotonic sequence assigned by this Core process.
        message_sequence: u64,
        /// Owning team id (empty/None = default). Lets the panel filter
        /// realtime events to the active team.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
    },

    // ---- Agent processing (platform-agnostic) ----
    /// Agent began processing (LLM call pending).
    AgentThinking {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
    },
    /// LLM request was sent.
    LlmRequest {
        session_id: String,
        model: String,
    },
    /// LLM response completed.
    LlmResponse {
        session_id: String,
        model: String,
        prompt_tokens: u32,
        completion_tokens: u32,
    },
    /// Model reasoning content returned before the visible answer.
    AgentReasoning {
        session_id: String,
        /// 归属 team（多 persona 场景由 annotate_team 注入，前端据此过滤
        /// 实时事件，避免跨 agent 串显）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// Reply branch that owns this reasoning fragment.
        branch_id: String,
        content: String,
    },
    /// An isolated subagent started processing a task for the parent agent.
    SubagentStarted {
        session_id: String,
        /// 子任务 id（= 受理回执里的 id；面板按它精确配对 Started / Completed）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        subagent_id: Option<String>,
        task: String,
        /// 委派的 API profile 名（`spawn_subagent.profile`；未指定 = 继承）。
        /// 用于面板详情头展示「运行 API · 模型」。serde(default) 保旧 Core 兼容。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        profile: Option<String>,
        /// 实际生效的模型名（解析后；继承场景也填，来自解析后的请求模型）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        model: Option<String>,
        /// 归属人格（emit 时由宿主统一注入）。serde(default) 保旧 Core 兼容。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
    },
    SubagentCompleted {
        session_id: String,
        /// 子任务 id（与 SubagentStarted 同值；并行子代理不再"配最近一条"）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        subagent_id: Option<String>,
        success: bool,
        /// 归属人格（emit 时由宿主统一注入）。serde(default) 保旧 Core 兼容。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
    },
    /// Agent invoked a tool.
    ToolCall {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        tool_name: String,
        arguments: String,
        /// Provider-issued tool-call id; empty = legacy peer (pre-id protocol).
        /// 前端据此精确配对 ToolResult（同名并行调用不再配错对）。
        #[serde(default)]
        tool_call_id: String,
        /// Owning reply branch (empty for pre-branch legacy paths).
        #[serde(default)]
        branch_id: String,
        /// 工具开始执行的 epoch 毫秒时间戳（面板「运行中实时计时」用）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        started_at_ms: Option<i64>,
    },
    /// Tool execution completed.
    ToolResult {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        tool_name: String,
        result: String,
        /// Provider-issued tool-call id; empty = legacy peer.
        #[serde(default)]
        tool_call_id: String,
        /// 执行被外圈超时守卫中止（notice 语义：不算 error，但也不算成功）。
        /// 前端据此把该工具渲染为失败而非成功。
        #[serde(default)]
        timed_out: bool,
        /// Owning reply branch (empty for pre-branch legacy paths).
        #[serde(default)]
        branch_id: String,
        /// 工具执行总耗时（毫秒；中断场景 = 开始到中断判定为止）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        elapsed_ms: Option<u64>,
    },
    /// 流式回复正文增量（`AgentOutput` 的逐段版本）。
    ///
    /// provider 在生成过程中实时发出（合并节流后每 ~40ms 一批）；终值仍以
    /// `AgentOutput`（全量）收敛——消费端按 (core, session, branch) 对账，
    /// 全量到达时用其替换流式消息内容（丢帧/乱序可自愈）。
    AgentContentDelta {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 归属分支（与本 turn 的 `AgentReasoning` 同值）。
        #[serde(default)]
        branch_id: String,
        /// 本段增量文本（上游已脱敏）。
        delta: String,
    },
    /// 流式推理增量（`AgentReasoning` 的逐段版本）。
    ///
    /// 与正文增量同构；终值以 `AgentReasoning`（全量）收敛。
    AgentReasoningDelta {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        #[serde(default)]
        branch_id: String,
        delta: String,
    },
    /// 一步的「中间叙述」全量文本（同一步里模型既输出正文又发起工具调用）。
    ///
    /// 与 `AgentContentDelta`（同段的逐段版本）对账：终值到达时按 `entry`
    /// 精确命中并替换流式行内容。它与 `AgentOutput`（回合最终回答的终值）
    /// 同构，但属于**中间步**——收到它不改变活动相位（回合还没结束），
    /// 紧接着的 `ToolCall` 封口这一行、下一步的增量开新行。
    ///
    /// 必须落进事件日志（`SessionEvent::Narration`）并进时间线投影：否则
    /// 叙述只活在实时流式窗口，刷新后派生历史与时间线里整条消失（气泡
    /// 没了），原先被气泡隔开的工作行连成大组、越过 `WorkRunGroup` 的
    /// 折叠阈值，看上去像「输出被隐藏」（2026-12 根治）。
    AgentNarration {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 归属分支（与本 turn 的 `AgentReasoning` 同值）。
        #[serde(default)]
        branch_id: String,
        /// 全量正文（= 该步模型输出的 text content）。
        content: String,
        /// 产出时刻（Unix 秒）：时间线投影与历史派生共用同一值，保证两侧
        /// `(role, time)` 一致（面板据此把两条认成同一条、不重复显示）。
        #[serde(default)]
        timestamp: i64,
    },
    /// Agent generated backend output. This is never sent to a platform
    /// automatically; platform delivery requires an explicit tool call.
    /// `branch_id` links the output to the temporary snapshot branch that
    /// produced it (QQ reply branches, backend/timer turns). It is `None`
    /// for detached emissions such as `send_backend_message` deliveries.
    AgentOutput {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        content: String,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        branch_id: Option<String>,
    },
    /// The agent turn finished, including turns whose backend output is empty.
    AgentCompleted {
        session_id: String,
    },
    /// A session was created or updated.
    SessionUpdated {
        session: SessionInfo,
    },
    /// 活跃 turn 快照（刷新恢复用，2026-10）：Core 在响应
    /// `RequestTrunkTimeline` 之后补发——运行状态（thinking/tool/subagent）
    /// 本是瞬时事件流，前端刷新重连后只能拿到历史快照，若无本事件，
    /// 正在运行的会话的活动浮条/取消按钮会丢失直到下一个瞬时事件。
    /// 前端处理：清空本地全部 activity，按本列表重建 running 集合。
    ActiveTurnsSnapshot {
        /// 当前正在执行 turn 的会话 id 列表。
        session_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
    },

    /// 自更新状态（`RequestSelfUpdate` 受理回执 / `RequestSelfUpdateStatus`
    /// 查询响应 / 状态变更广播）。`state` 取自 update-status 文件
    /// （running/restarting/updated/failed/rolled_back/idle）。
    SelfUpdateStatus {
        /// 当前状态（`update-status` 文件的 state 字段；无文件 = `idle`）。
        state: String,
        /// 当前阶段（update-status 的 phase：initializing/building/
        /// installing/restarting/verifying；细粒度进度反馈）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        phase: Option<String>,
        /// 目标版本/说明（update-status 的 revision/message，原样透传）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        revision: Option<String>,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        message: Option<String>,
        /// 时间戳（update-status 的 updated_at，原样透传）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        updated_at: Option<String>,
    },
    /// 本机邀请串（`RequestFederationInvite` 响应）。
    FederationInvite {
        invite: String,
    },
    /// 联邦状态（`RequestFederationStatus` 响应 / 状态变更广播）。
    FederationStatus {
        enabled: bool,
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        node_name: Option<String>,
        #[serde(default)]
        listen: String,
        #[serde(default)]
        peers: Vec<FederationPeerInfo>,
        #[serde(default)]
        panel_ready: bool,
        #[serde(default)]
        panel_access: String,
    },
    /// 联邦目录（`RequestFederationDirectory` 响应）。
    FederationDirectory {
        #[serde(default)]
        node_id: String,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        node_name: Option<String>,
        #[serde(default)]
        listen: String,
        #[serde(default)]
        panel_ready: bool,
        #[serde(default)]
        panel_access: String,
        #[serde(default)]
        nodes: Vec<FederatedNodeInfo>,
    },
    /// 会话迁移结果（`MigrateSession` 响应）。
    SessionMigrated {
        session_id: String,
        target_peer: String,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        new_session_id: Option<String>,
        message: String,
        #[serde(default)]
        success: bool,
    },
    /// 独立归档的进度。保留原事件名；工作上下文精简仅刷新快照并发 Notice。
    CompactionProgress {
        /// 归属 team（persona）。多上游面板据此把进度归到对应 agent。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 当前操作的会话；仅该会话的窗口展示进度。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        session_id: Option<String>,
        /// 阶段：`archive` / `done` / `failed`。
        phase: String,
        /// 已完成步数。
        #[serde(default)]
        done: usize,
        /// 总步数（0 = 该阶段长度不确定）。
        #[serde(default)]
        total: usize,
        /// 本次操作涉及的会话数。
        #[serde(default)]
        sessions: usize,
        /// 面向用户的一句话（面板直接显示）。
        message: String,
    },
    /// The current conversation context snapshot (`RequestContext` response).
    ContextSnapshot {
        /// 快照归属的**人格**（2026-10 作用域普查）。
        ///
        /// 面板按 `(core, team, session)` 归档快照：同一个 core 内多个人格都可能
        /// 有 `local:tui::local_user` 这个会话 id，只按 `(core, session)` 存会让
        /// A 人格的快照覆盖 B 人格的（切人格后上下文面板显示别人的 tokens/消息）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 快照归属的会话 id（多会话，2026-09；None = 未指定会话的回退口径）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        session_id: Option<String>,
        /// Every message currently in the context (oldest first).
        messages: Vec<ContextMessageInfo>,
        /// Decomposed context blocks for visualization (system prompt
        /// sections + per-role history aggregates).
        #[serde(default)]
        blocks: Vec<ContextBlockInfo>,
        /// Estimated total tokens of the trunk.
        total_tokens: usize,
        /// Effective token budget for the trunk.
        limit_tokens: usize,
    },
    /// 后台 shell 会话列表（响应 RequestShellSessions）。
    ShellSessionsList {
        sessions: Vec<crate::event::ShellSessionInfo>,
        /// 列表归属 team（与请求一致；无归属（缺省）时前端不过滤）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
    },
    /// 新建 shell 会话成功。
    ShellSessionStarted {
        session: crate::event::ShellSessionInfo,
    },
    /// 一次命令执行开始（面板据此显示运行态/回显命令）。
    ShellExecStarted {
        session_id: String,
        seq: u64,
        command: String,
    },
    /// 命令输出的增量块（stdout/stderr 合并，按到达顺序分块）。
    ShellExecOutput {
        session_id: String,
        seq: u64,
        chunk: String,
    },
    /// 一次命令执行结束。
    ShellExecDone {
        session_id: String,
        seq: u64,
        success: bool,
        elapsed_ms: u64,
    },
    /// shell 会话被销毁（停止/空闲回收/进程退出）。
    ShellSessionClosed {
        session_id: String,
        reason: String,
    },
    /// The persisted display timeline (response to `RequestTrunkTimeline`).
    /// Sent on TUI startup so historical messages survive restarts.
    TrunkTimeline {
        messages: Vec<TimelineMessage>,
        /// 该 agent timeline 的最新单调序号（每次新增条目递增）。
        /// 前端据此缓存与增量请求（since_seq），避免每次切换全量传输。
        #[serde(default)]
        seq: u64,
        /// 响应归属：= 请求的 team_id（None = 主/默认 agent）。
        /// 前端必须按此路由缓存——绝不能拿当前 activeTeamId 猜测，
        /// 否则其他 agent 的兜底请求会污染当前视图（串显 alix 会话）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// true = 完整快照（替换缓存）；false = 相对 since_seq 的增量
        /// （追加/就地修补）。前端不再凭 seq 大小猜测，避免把全量快照
        /// 误当增量追加导致整段历史重复。
        #[serde(default)]
        full: bool,
        /// 本次快照是否**被窗口上限截断**（还有更早的条目可翻）。
        ///
        /// 只在 `RequestTrunkTimeline { limit: Some(n) }` 时可能为 true；
        /// 缺省 false = 已含全部（旧版 Core / 未截断），前端不需要翻页。
        #[serde(default)]
        has_more: bool,
    },
    /// 更早的一页时间线（`RequestTimelineEarlier` 的响应；2026-10 分页）。
    ///
    /// 前端把 `messages` **前插**到已加载列表头部（不动同步游标）；`has_more`
    /// 为 false 表示已到时间线开头（再往上翻没有更多了）。
    TimelineEarlier {
        /// 响应归属：= 请求的 team_id（None = 主/默认 agent）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 时间升序的更早条目（`seq` 均小于请求的 `before_seq`）。
        messages: Vec<TimelineMessage>,
        /// 是否还有更早的条目。
        #[serde(default)]
        has_more: bool,
    },
    /// 某会话的显示历史（`RequestSessionHistory` 的响应；2026-10）。
    /// 从事件日志按会话派生（镜像显示时间线的形状），时间升序。
    SessionHistory {
        /// 响应归属：= 请求的 team_id（None = 主/默认 agent）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// = 请求的 session_id（回显）。
        session_id: String,
        messages: Vec<TimelineMessage>,
        /// 派生出的条目总数（截断前）。
        total: usize,
        /// true = 因 limit 只含最近 limit 条。
        truncated: bool,
        /// 派生时该会话在显示时间线中的最大 seq（**合并水位线**：面板据此
        /// 跳过窗口里已被快照覆盖的条目；0 = 该会话不在窗口内）。
        #[serde(default)]
        max_seq: u64,
        /// 上面还有更早的历史**没展开**（日志里存在压缩边界 `Compaction`，
        /// 其归档还读得到）。面板据此在分隔行上给「展开压缩前的历史」，
        /// 而不是让人反复点「加载更早」——归档不参与分页（一次一层）。
        #[serde(default)]
        has_older: bool,
        /// 上面确实还有历史，但归档已被轮转清理（`archives/` 只保留最近
        /// 20 份），读不到了。面板据此显示「更早的归档已清理」并停止展开。
        #[serde(default)]
        older_unavailable: bool,
    },
    /// API configuration changed (for TUI settings form).
    ApiConfigUpdated {
        provider: String,
        model: String,
        /// 顶层默认配置的可用模型清单（`[agent].models`；空 = 还没拉过）。
        ///
        /// 与 `profiles[].models` 同源语义：设置页在"默认配置"这一档也要能
        /// 给出模型下拉，不能只有 profile 有清单。
        #[serde(default)]
        models: Vec<String>,
        base_url: String,
        api_key_set: bool,
        #[serde(default)]
        thinking: echo_defs::mode::ThinkingMode,
        #[serde(default)]
        reasoning_effort: echo_defs::mode::ReasoningEffort,
        system_prompt: String,
        /// Currently active profile name (empty = top-level default).
        active_api: String,
        /// All saved API profiles.
        profiles: Vec<ApiProfileInfo>,
    },
    /// **会话级 API 覆盖**（`session_id → profile`）：该会话的 LLM 请求走这个
    /// profile 的 provider，其余会话不受影响。
    ///
    /// ## 为什么要下发
    ///
    /// Core 的路由依据是 `session_providers`。此前 Panel 看不到它：
    ///
    /// | 通道 | Core 内存 | Panel 可见性 |
    /// |---|---|---|
    /// | `local:workspace:*` | 有，且写进工作区对话文档 | 能从 `WorkspaceSessions` 读到 |
    /// | 其它（TUI / QQ / shell …） | 有，重启即失 | **完全看不到** |
    ///
    /// 于是 Panel 自己在 localStorage 里记了一份、连上 Core 时重放——那是第二
    /// 份真相：两个浏览器同时开，A 设 deepseek、B 拿旧缓存回放 kimi，谁也没错，
    /// 但 Core 的路由只可能是其中一个。
    ///
    /// 现在 Core **持久化全部通道的覆盖**并随本事件下发，Panel 只读不写。
    SessionApiOverrides {
        /// 归属人格（会话 id 已含通道前缀，这里只用于 Panel 过滤）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 当前全部覆盖（只含有覆盖的会话；空 = 没有任何会话被覆盖）。
        overrides: Vec<SessionApiOverrideEntry>,
    },
    /// API profile list changed (emitted together with ApiConfigUpdated).
    /// 联邦远端节点的脱敏供应商池（`RequestRemoteApiProfiles` 响应；
    /// 失败时 `profiles` 为空、`error` 带原因——peer 离线/未实现查询）。
    RemoteApiProfiles {
        peer: String,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        active: Option<serde_json::Value>,
        #[serde(default)]
        profiles: Vec<serde_json::Value>,
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    ApiProfilesUpdated {
        active_api: String,
        profiles: Vec<ApiProfileInfo>,
    },
    /// **供应商通道能力表**（`QueryApiChannels` 的应答；2026-12）。
    ///
    /// ## 为什么走线而不是在 Panel 写死
    ///
    /// "哪条通道读哪些配置字段、能不能查余额"是 provider 工厂的实现事实
    /// （`create_provider` 的 match 分支、`fetch_balance` 的域名判定）。此前
    /// Panel 抄了一份，于是同一份知识两处维护：抄漏的结果是 ChatGPT 订阅的
    /// 额度查询没有入口、Ollama 让人填永远不会被读的 API Key。
    ///
    /// 现在表只有一份（`agent-module-provider-llm::channels`），本条事件把它
    /// 原样送到面板；Panel 只按 `used` / `balance` 渲染，不再认识任何通道名。
    ///
    /// 老 Core 不会发这条事件——Panel 在收到之前用最小兜底（字段全显示），
    /// 两侧都不因版本差异报错。
    ApiChannels {
        /// 大类（表单 tab 与模板分组，顺序即展示顺序）。
        categories: Vec<super::ApiChannelCategory>,
        /// 全部通道（顺序即模板排列顺序）。
        channels: Vec<super::ApiChannelInfo>,
    },
    /// Full list of discovered skills (response to `RequestSkillsList`).
    SkillsList {
        skills: Vec<SkillInfo>,
    },
    /// Full list of registered tools (response to `RequestToolsList`).
    ToolsList {
        tools: Vec<ToolInfo>,
    },
    /// Full list of mounted modules (response to `RequestModulesList`).
    ModulesList {
        modules: Vec<ModuleInfo>,
    },
    /// **模块操作回执**（`RestartModule` 的结构化结果）。
    ///
    /// 为什么需要：此前成功与失败都走 `Error { message }`——面板无法把
    /// 「操作成功」与「真错误」分开渲染，只能靠文案猜。现在按操作回一条
    /// 结构化回执，`ModulesList` 紧跟着刷新（状态以列表为准，回执只管
    /// 这一次操作的成败与原因）。
    ModuleOpResult {
        /// 目标模块 id。
        id: String,
        /// 操作：`enable` / `disable` / `restart`。
        op: String,
        /// 是否成功。
        ok: bool,
        /// 人读说明（成功也带一句，便于 toast 直接显示）。
        message: String,
    },
    /// **模块安装任务进度**（`InstallModule`；后台执行）。
    ///
    /// 安装可能数分钟（git clone + cargo build），而 `Notice` 只在结束时发
    /// 一条——面板靠这条事件显示「现在走到哪一步」。`done = true` 表示本次
    /// 任务结束（`ok` 给出成败），之后照旧有一条 `Notice` 作为全局回执。
    ModuleInstallProgress {
        /// 节点内唯一的任务号，所有阶段保持不变。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional))]
        task_id: Option<String>,
        /// 解析到模块身份后填入。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional))]
        module_id: Option<String>,
        /// 仅用于展示，任务按节点与 task_id 配对。
        source: String,
        /// 阶段标识：`resolve` / `clone` / `build` / `verify` / `install` /
        /// `reload` / `done`。
        stage: String,
        /// 人读进度说明。
        message: String,
        /// 是否已结束（成功或失败）。
        done: bool,
        /// 结束时的成败（`done = false` 时恒为 true）。
        ok: bool,
    },
    /// **通用模块调用回执**（`InvokeModuleOp` 的结构化结果）。
    ///
    /// 为什么单开一个变体而不是扩 `ModuleOpResult`：那个是启停/重启的**宿主
    /// 操作**回执（`op` 只有三种），携带的是"这次操作成不成"；本变体是**模块
    /// 自己方法的返回值**，携带的是数据（`data` 形状由模块定义）。混在一起
    /// 会让"成功的重启"和"成功的读取"长得一样，前端还得按 `op` 再分叉。
    ///
    /// 与 [`Self::ModuleEvent`] 的分工：那条是模块**主动广播**（无请求方、
    /// 投递即忘），这条是**对某次调用的应答**（有请求方、带 method 回显，
    /// 前端可精确配对）。两者都不让宿主解释 payload。
    ModuleInvokeResult {
        /// 目标模块 id（回显请求里的 `module`）。
        module: String,
        /// 方法名（回显请求里的 `method`，前端据此配对并发调用）。
        method: String,
        /// 是否成功。
        ok: bool,
        /// 返回值（失败时为 `null`，原因在 `error`）。
        #[serde(default)]
        data: serde_json::Value,
        /// 失败原因（成功时缺省）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    /// **面板服务调用回执**（`InvokeService` 的结构化结果）。
    ///
    /// 与 [`Self::ModuleInvokeResult`] 的差别只有寻址维度（服务名 vs 模块 id）
    /// 与 `request_id`：
    ///
    /// - `request_id` 由调用方生成并**原样带回**，是前端唯一的配对依据。
    ///   不能靠 `(service, method)` 配对——同一个服务允许并发调用同一方法
    ///   （工作区面板刷新与预取就会撞在一起），那时候回执分不清是谁的。
    /// - 失败**也带** `request_id`。这是 2026-11 `InvokeModuleOp` 的教训：
    ///   失败回执里没有配对 id，前端只能一路等到超时，排查时也看不出
    ///   "是没发出去、还是发了被拒"。
    ServiceInvokeResult {
        /// 服务名（回显请求里的 `service`）。
        service: String,
        /// 方法名（回显请求里的 `method`）。
        method: String,
        /// 调用方生成的配对 id（回显请求里的 `request_id`）。
        request_id: String,
        /// 是否成功。
        ok: bool,
        /// 返回值（失败时为 `null`，原因在 `error`）。
        #[serde(default)]
        data: serde_json::Value,
        /// 失败原因（成功时缺省）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    /// **模块事件**（echo-fabric-arch v0.7 的事件通道出口）。
    ///
    /// 模块在运行期 `emit` 的东西（注册表自己也会发 `module.mounted` /
    /// `module.unmounted`）经这里到前端。`name` / `payload` 是**模块与宿主
    /// 自行约定**的词汇，Core 不解释——所以协议只搬三个字段，新产品加事件
    /// 不必改 Core 协议。
    ///
    /// 面板把它当"模块活动日志"用：谁挂上了、谁发了个通知。**不是**领域
    /// 事件（会话/工具那些有各自的强类型变体）。
    ModuleEvent {
        /// 来源模块 id（宿主自身发出的为空串）。
        #[serde(default)]
        module: String,
        /// 事件名（点分小写约定）。
        name: String,
        /// 载荷（自由 JSON）。
        #[serde(default)]
        payload: serde_json::Value,
        /// 服务端时间戳（毫秒；面板排序用，不信任客户端时钟）。
        #[serde(default)]
        at_ms: u64,
    },
    /// Full list of team members (response to `RequestTeamsList`).
    TeamsList {
        teams: Vec<TeamInfo>,
    },
    // ---- ChatGPT 订阅登录（响应 StartChatGptLogin / RequestChatGptStatus）----
    /// 授权 URL 已就绪：请用户在**任意**浏览器里打开它。
    ///
    /// 为什么把 URL 交给前端而不是 Core 自己开浏览器：Core 常跑在无桌面
    /// 环境（服务器 / 容器 / 另一台机器），`webbrowser` 在那只会静默失败。
    /// 而回调必须打到 **Core 这台** 的 1455 端口——URL 由用户浏览器打开、
    /// 回调由 Core 接收，这个组合在远程部署下也成立。
    ChatGptLoginPending {
        /// 完整的授权 URL（含 PKCE challenge 与一次性 state）。
        url: String,
        /// 回调地址（展示用：让用户知道浏览器要跳回哪里）。
        redirect_uri: String,
    },
    /// 登录结束（成功或失败）。
    ChatGptLoginResult {
        ok: bool,
        /// 成功时的账户邮箱（Core 侧解析自 id_token）。
        #[serde(default)]
        email: String,
        /// 失败原因；`ok == true` 时为空。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    /// 登录态快照（响应 `RequestChatGptStatus`）。
    ChatGptStatus {
        logged_in: bool,
        #[serde(default)]
        email: String,
        /// access token 到期时刻（Unix 毫秒；0 = 未知）。
        #[serde(default)]
        expires_at_ms: i64,
        /// 是否有可用的 refresh_token（false = 过期后必须重新登录）。
        #[serde(default)]
        refreshable: bool,
    },
    /// 一次凭证索取已就绪（响应 `RequestCredential`）。
    ///
    /// 面板据此渲染弹层。**这条事件里没有任何凭证值**——值只在相反方向
    /// （`SubmitCredential`）流动，因此不必担心回推时泄漏。
    CredentialRequested {
        request: echo_defs::credential::CredentialRequest,
    },
    /// 一次凭证提交 / 取消有了结果。
    ///
    /// 提交失败时 `error` 说明原因（缺必填项、已过期、id 不存在）。三种都要
    /// 回——**失败不回落**的话面板会一直停在"提交中"，用户只能刷新页面。
    CredentialResolved {
        id: String,
        target: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    /// 已存凭证的元信息清单（响应 `RequestCredentialList` / 提交成功后）。
    CredentialList {
        items: Vec<echo_defs::credential::CredentialSummary>,
    },
    /// API connectivity test result (response to `TestApi`).
    ApiTestResult {
        /// Tested config name (empty = top-level default).
        name: String,
        ok: bool,
        /// Human-readable message (error detail or success note).
        message: String,
        /// Round-trip latency of the probe request, ms.
        latency_ms: u64,
    },
    /// 某条供应商配置的**可用模型清单**（`RefreshApiModels` 的应答）。
    ///
    /// ## 为什么失败也回这条
    ///
    /// 刷新模型失败的原因有一大半是**用户能立刻处理的**：没填 key、那条通道
    /// 不提供列表接口、上游 404。把它们塞进 `Error` 会让面板弹一条红色 toast，
    /// 而实际上"这家没有列表接口"是在设置页里应该**原位说明**的信息。所以
    /// `models` 空 + `error` 非空 = 拿不到，界面照 `error` 显示提示，配置不变。
    ///
    /// 成功时 `models` 是**合并后**的清单（上游新项 + 保留的手填项），与随后
    /// `ApiProfilesUpdated` 里的那份一致——面板两条路都能拿到同一结果。
    ApiModels {
        /// 刷新的配置名（空 = 顶层默认配置）。
        name: String,
        #[serde(default)]
        models: Vec<String>,
        /// 失败原因（空 = 成功）。可直接展示给用户。
        #[serde(default)]
        error: String,
    },
    /// API account balance (response to `QueryApiBalance`；目前仅 DeepSeek
    /// 官方端点支持 `/user/balance`）。
    ApiBalanceResult {
        /// Queried config name (empty = top-level default).
        name: String,
        ok: bool,
        /// 账户是否可用（is_available）。
        #[serde(default)]
        available: bool,
        /// 总余额（含赠送），如 "110.00"；失败时为空串。
        #[serde(default)]
        total: String,
        /// 赠送余额（granted_balance），如 "0.00"；失败时为空串。
        #[serde(default)]
        granted: String,
        /// 充值余额（topped_up_balance），如 "110.00"；失败时为空串。
        #[serde(default)]
        topped_up: String,
        /// 币种，如 "CNY"；失败时为空串。
        #[serde(default)]
        currency: String,
        /// Human-readable message (error detail or success note).
        #[serde(default)]
        message: String,
        /// 订阅配额明细（只有 `openai-chatgpt` 通道有；金额类通道为 null）。
        ///
        /// 为什么不复用上面那五个字段：`total` / `granted` / `topped_up`
        /// 是**金额**语义，ChatGPT 通道一直在借位（百分比塞 `total`、套餐名
        /// 塞 `currency`）。配额窗口与重置卡塞不进去，硬塞会让每个消费方都要
        /// 先判断"这个 `total` 到底是钱还是百分比"。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        quota: Option<ApiQuota>,
        /// 多窗口用量（OpenCode Go 的 5 小时 / 周 / 月窗口）；空 = 该通道不用窗口计量。
        ///
        /// 与 `quota` 分开：`ApiQuota` 的形状是 ChatGPT 专属（套餐类型、重置卡、
        /// 付费余额），窗口列表塞进去只会让每个消费方先判断"这份配额是不是 ChatGPT"。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        usage_windows: Vec<ApiUsageWindow>,
    },
    /// API profile 指标时间序列（响应 `QueryApiMetrics`）：Core 本地积累的
    /// 余额快照（`balance_snapshot_secs` 周期采样）与 token 用量（每次 LLM
    /// 调用记录、按小时 × 模型聚合）。窗口 = 近 7 天。
    ApiMetrics {
        /// 每个被查询目标一条（默认配置 + 全部 profile 或指定 profile）。
        #[serde(default)]
        entries: Vec<ApiMetricsEntry>,
    },
    /// Current system prompt module text.
    SystemPrompt {
        text: String,
    },
    /// Backend error (also used for info toasts).
    Error {
        session_id: Option<String>,
        message: String,
    },
    /// 会话级**操作回执**（清理 / 归档 / 压缩 / 会话 API 切换的结果）。
    ///
    /// 为什么不复用 [`Self::Error`]（2026-10 作用域普查）：
    /// - `Error{session_id: Some(..), ..}` 在面板语义里是"该会话出错"——面板会
    ///   冻结该会话的流式行、收尾正在跑的工具行。压缩/归档这类**后台维护操作**
    ///   的回执走它，会把正在输出的回答"冻住"；
    /// - `Error{session_id: None, ..}` 又会被**所有窗口**弹成 toast，用户会以为
    ///   自己的会话也被改了（用户报告的直接诱因）。
    ///
    /// 回执带 `session_id` + `ok`：面板据此只在本窗口、且只对本窗口正在看的
    /// 会话展示，并按 `ok` 选成功/失败样式。真正的回合错误仍走 `Error`。
    Notice {
        /// 归属人格（多上游面板据此归到对应 agent）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        /// 归属会话。`None` = 人格级/全局操作（此时所有窗口都该看到）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        session_id: Option<String>,
        /// 操作是否成功（面板据此选 toast 配色，不解析文案）。
        #[serde(default = "default_true")]
        ok: bool,
        /// 面向用户的一句话。
        message: String,
    },

    // ---- ModuleInstance management ----
    InstanceList {
        instances: Vec<InstanceStatus>,
    },
    /// 模块实例管理方法调用结果（W2.1，2026-10 模块实例管理通道；
    /// [`crate::command::BackendCommand::InvokeInstanceOp`] 的响应）。
    InstanceOpResult {
        /// 模块实例名（回显请求值）。
        instance: String,
        /// 方法名（回显请求值）。
        method: String,
        /// 成功时的结构化结果（方法自定义；如 `{"mode":"allowlist"}`）。
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        result: serde_json::Value,
        /// 失败原因（成功为 None）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    /// 模块实例状态推送（W2.1，2026-10）：模块/模块实例主动上报（含
    /// `report_ui_state` 与下次拉取状态的刷新触发）；`state` 为
    /// `InstanceManagement::cached_state` 同构文档（epoch 版本化由宿主缓存管理）。
    InstanceState {
        /// 模块实例名。
        instance: String,
        /// 状态文档（平台自定义；约定键见 `InstanceManagement::cached_state`）。
        state: serde_json::Value,
    },

    // ---- 工作区会话（workspace 模块）----
    /// 工作区会话列表快照（含激活会话标记）。
    WorkspaceSessions {
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        sessions: Vec<WorkspaceSessionInfo>,
        /// 当前激活会话 id（None = 未激活）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        active: Option<String>,
        /// 当前激活对话 id（2026-10 多对话；`active` 仍为工作区 id）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        active_conversation: Option<String>,
    },
    /// 某会话各工作区目录的 git 状态（`RequestWorkspaceGitStatus` 响应）。
    WorkspaceGitStatus {
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        session_id: String,
        directories: Vec<WorkspaceGitInfo>,
    },
    /// 某工作区目录下的文件列表（`RequestWorkspaceFiles` 响应；只读浏览）。
    WorkspaceFiles {
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        team_id: Option<String>,
        session_id: String,
        /// 被列出的目录绝对路径（回显请求值）。
        path: String,
        entries: Vec<WorkspaceFileEntry>,
        /// 列目录失败的原因（路径越界 / 不存在等；成功时为 None）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
    /// 目录选择器浏览结果（`RequestBrowseDirectories` 响应，2026-10）。
    BrowseDirectories {
        /// 被浏览的位置（回显请求值；None = 根列表）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        path: Option<String>,
        /// 浏览根（path=None 时列出）：label（展示名，如「家目录 (~)」）+
        /// path。远程节点浏览时 roots 来自对端。
        #[serde(default)]
        roots: Vec<BrowseRoot>,
        /// 目录条目（`path` 非空时；已过滤为子目录——选择器只选目录）。
        #[serde(default)]
        entries: Vec<WorkspaceFileEntry>,
        /// 失败原因（越界 / 不存在 / 对端离线等；成功为 None）。
        #[serde(default)]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        error: Option<String>,
    },
}

/// 目录选择器的浏览根（可进入浏览的位置）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct BrowseRoot {
    /// 展示名（Panel 主标签），如「家目录」「<工作区名>」。
    pub label: String,
    /// 绝对路径（本机）或 `node://<peer>/<abs>`（远程）。
    pub path: String,
}

/// One discovered skill with its full instructions (for panel display).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub always: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// UI grouping category (from SKILL.md metadata; empty = "未分类").
    #[serde(default)]
    pub category: String,
    /// Owning package id (from SKILL.md frontmatter `package:`); None = standalone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub package: Option<String>,
    /// Full instructions body of `SKILL.md`.
    #[serde(default)]
    pub content: String,
    /// 系统提示词 skill（system: true）：内容注入 base 区。
    #[serde(default)]
    pub system: bool,
    /// 外部 Git 来源（安装的 skill；内置技能为 None）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub source: Option<SkillSourceInfo>,
}

fn default_true() -> bool {
    true
}

/// One registered tool definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub parameters: serde_json::Value,
    /// UI grouping category.
    #[serde(default)]
    pub category: String,
    /// Runtime enable/disable state.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Owning package id (e.g. "echo-agent.instance.qq"); None = standalone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub package: Option<String>,
    /// 归属模块 id：非 None = 该工具**随这个模块的人格勾选**生效（模块附带
    /// 接入的 MCP server）——面板不出独立开关，折叠显示在模块名下；门控只看
    /// `enabled_modules`（不看 `enabled_tools` / `disabled_tools`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub module: Option<String>,
}

/// One team member (frontend display).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct TeamInfo {
    pub id: String,
    /// 来源节点身份（federation NodeId）。多节点聚合时人格身份 = (node_id, id)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub node_id: Option<String>,
    /// 运行区域展示名（`[core].region_name`；空 = 回退 NodeId）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub region_name: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// **配置态**：该人格是否被启用（`teams.<id>.enabled`）。
    ///
    /// 与 [`Self::running`] 分开（2026-11）：此前这里上报的是"运行时 map 里
    /// 有没有它"，于是任何**没能启动**的原因（模块装配失败、工厂报错）都会
    /// 被面板显示成"已禁用"——用户在配置里点一次保存，就把一次临时故障
    /// 固化成了持久的 `enabled = false`。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// **运行态**：该人格现在是否有活着的实例。
    ///
    /// `enabled = true` 且 `running = false` = 启动失败（或正在重建），
    /// 面板据此显示"未运行"，而不是谎报"已禁用"。
    #[serde(default)]
    pub running: bool,
    /// 该 agent 系统提示词由哪些 skill 组成（空 = 回退 system_prompt 字段）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_skills: Vec<String>,
    /// Number of active sessions owned by this agent.
    #[serde(default)]
    pub sessions: usize,
    /// Persona system prompt (empty = inherits global prompt/skills).
    #[serde(default)]
    pub system_prompt: String,
    /// Per-persona disabled tool/skill ids（模块黑名单已移除：白名单单轨）。
    #[serde(default)]
    pub disabled_tools: Vec<String>,
    #[serde(default)]
    pub disabled_skills: Vec<String>,
    /// Per-persona allowlists (empty = everything enabled).
    #[serde(default)]
    pub enabled_modules: Vec<String>,
    #[serde(default)]
    pub enabled_tools: Vec<String>,
    #[serde(default)]
    pub enabled_skills: Vec<String>,
    /// **该人格实际启用的模块 id（判定结果，不是配置输入）**。
    ///
    /// 与 [`Self::enabled_modules`] 的分工：那个是用户在配置里写的白名单
    /// （可能含旧 id、可能是空 = 全启用），这个是 Core 按自己的规则算完之后
    /// 的结论（旧前缀已归一为现役形态）。
    ///
    /// ## 为什么必须下发结果
    ///
    /// 前端要判断「某个模块对这个人格是否生效」（决定实例面板、管理面入口、
    /// subagent 入口的显隐）。此前它拿 `enabled_modules` 自己做字面量比较，
    /// 于是两处漂移**都不报错**：
    ///
    /// | 场景 | Core | 前端字面量比较 |
    /// |---|---|---|
    /// | 名单写旧 id `echo-agent.adapter.qq` | 认（已归一） | 不认 |
    /// | 名单为空 = 全部启用 | 全部启用 | 全部启用（这条恰好一致） |
    ///
    /// 后端权威的归一规则（`canonical_module_id`）只该有一份实现。
    ///
    /// **空数组 = 该人格未限制模块**（与 [`Self::enabled_modules`] 的空语义
    /// 一致，这是**协议契约**：Core 与消费方都按它解读）。
    ///
    /// 换句话说：本字段改变的是**值的形态**（旧 id 已归一、重复已去掉），
    /// 不是**判据**。消费方仍然要认识"空 = 不限制"这一条——它不是 Core 的
    /// 内部规则，而是这条线格式自身的语义。
    #[serde(default)]
    pub available_modules: Vec<String>,
    /// **该人格实际可用的工具名（判定结果）。**
    ///
    /// 与 [`Self::enabled_tools`] / [`Self::disabled_tools`] 的分工同上：
    /// 那两个是配置输入，这个是结论。前端判断「工具行要不要显示折叠箭头」
    /// 「清单面板是否可用」时直接查这个表。
    ///
    /// **空数组 = 该人格未限制工具**（协议契约，同上）。
    ///
    /// **不含进程级全局禁用**：那一层是实时状态（`ToggleTool` 会改），由
    /// `ToolsList` 的 [`ToolInfo::enabled`] 携带。前端判断"这个工具现在能不
    /// 能用"时两者相与——两个都是结论，前端不需要认识名单语义。
    ///
    /// 与 [`Self::enabled_tools`] 的差别只在**形态**（去重、去空串），加这个
    /// 字段的目的是让消费方不必直接读用户配置：配置里可能写空格、写重复、
    /// 未来可能加归一规则，那些都不该成为前端的行为差异。
    ///
    /// [`ToolInfo::enabled`]: crate::protocol::ToolInfo
    #[serde(default)]
    pub available_tools: Vec<String>,
    /// Per-agent trunk token budget (None = 继承全局 [agent].memory_limit_tokens)。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub memory_limit_tokens: Option<usize>,
    /// Per-agent context window cap (None = 继承全局 [agent].context_window_tokens)。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub context_window_tokens: Option<usize>,
    /// Persona 级 API 供应商引用（None = 跟随全局默认配置；
    /// Some(name) = 使用全局供应商池中该名字的 profile）。
    /// 与 Profile 池、全局默认的展示组合见 API 设置页。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub api_profile: Option<String>,
}

/// 管理清单的一行：安装、配置和运行状况分别报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ModuleInfo {
    /// 是否启用；旧节点没有此字段时清单只含启用项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub enabled: Option<bool>,
    /// 登记状态：active / disabled / unconfigured / pending（待恢复）/ conflict。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub registration: Option<String>,
    /// 归属：builtin / framework / panel / unmanaged（仅有外部配置）/ unknown。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub manager: Option<String>,
    /// 安装记录与入口匹配且允许卸载。管理身份与最新磁盘状态仍由服务端复核。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub can_uninstall: Option<bool>,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    /// 分类标签（`inner` / `outside`）：面板据此**分组展示**。
    ///
    /// 与 `kind` 正交——`kind` 说"哪类能力"，`tag` 说"从哪来"。旧 Core
    /// 缺失该字段 = 空串，面板归入「未标注」。
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub author: String,

    /// Whether the module ships inside the binary.
    ///
    /// **来源**维度：门控 manifest 编译在 Core 里，但实现可能在独立进程
    /// （QQ 模块实例即是；见 `runtime`）。
    #[serde(default = "default_true")]
    pub builtin: bool,
    /// 运行形态：`in_process`（实现编译在 Core 进程内）/ `subprocess`
    /// （实现由独立子进程提供，Core 侧只有启停门控）。
    ///
    /// 旧 Core 不发该字段 → 空串，Panel 按 `in_process` 兼容。
    #[serde(default)]
    pub runtime: String,
    /// **代码归属的仓库**：`self` = 本仓（EchoAgentCore，`source/modules/*`）；
    /// `external` = 仓库外（独立仓）。
    ///
    /// 与 `builtin`（manifest 是否编译进本二进制）、`runtime`（实现在不在本进程）
    /// 是三个正交维度，不能互相推断（2026-12「外部来源」判据改口径）：
    /// - `echo-agent.mcp`：本仓代码，但走 `modules.toml` stdio 条目 →
    ///   `builtin=false`、`runtime=subprocess`、`repo_origin=self`；
    /// - `echo-agent.workspace` / `.prodoc` / `.subagent`：独立仓的 crate 以
    ///   git 依赖编进二进制 → `builtin=true`、`runtime=in_process`、
    ///   `repo_origin=external`；
    /// - `echo-agent.panel.web`：EchoAgentPanel 仓的 agent-module-panel 编进来；
    /// - `echo-agent.instance.<平台>`：门控壳在本仓，实现进程 `echo-adapter-*`
    ///   在独立仓；
    /// - `echo-agent.checklist`：独立仓 + stdio 条目。
    ///
    /// 面板「外部来源」徽标读它（此前读 `builtin`——把本仓的 mcp 客户端也
    /// 标成了外部来源）。旧 Core 不发该字段 → 空串，Panel 回落 `builtin` 判据。
    #[serde(default)]
    pub repo_origin: String,
    /// 所属包 id（横跨 module+tool+skill 的组合标签；未声明 = 模块 id）。
    #[serde(default)]
    pub package: String,
    /// 作用域：**谁能决定这个模块在某份人格里生效**。
    ///
    /// - `persona`：能力型（向模型暴露工具/技能）。出现在「启用模块」勾选区，
    ///   勾选写 `enabled_modules` 白名单；
    /// - `process`：进程级/基础设施。勾选区**不显示**（勾了也不生效），
    ///   要关就卸载模块或在 `modules.toml` 里停用。
    ///
    /// ## 为什么由 Core 下发，而不是 Panel 自己算
    ///
    /// Panel 与 Core 跨仓库，各写一份判据必然漂移——Core 的
    /// `GATED_MODULE_IDS` 与 Panel 的 `PACKAGE_GATED_MODULE_IDS` 已经错过两轮
    /// （`shell` 在 Panel 漏列 → 面板上没有 shell 开关；`session`/`transcript`
    /// 在 Panel 多列 → 两个勾了不生效的假开关）。现在 Core 按 manifest 的
    /// `kind` 算一次（`echo_agent::modules::scope::KIND_SCOPE`），Panel 只显示。
    ///
    /// 旧 Core 不发该字段 → 空串，Panel 按"可显示"兼容（宁可多显示一个开关，
    /// 也不要让老 Core 的模块在 UI 里凭空消失）。
    #[serde(default)]
    pub gating: String,
    /// 挂载失败原因（`enabled == false` 且是内置模块时可能有值）。
    ///
    /// 面板据此区分「用户主动禁用」与「装配失败被跳过」——此前协议不带
    /// 该字段（`ModuleDescriptor::error` 有、`ModuleInfo` 丢了），失败原因
    /// 只能翻日志。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub error: Option<String>,
    /// 声明该模块的配置层（`modules.toml` / `bundle:base.toml` …）；
    /// 空 = 配置未提及（编译内置的缺省行为）。
    #[serde(default)]
    pub config_origin: String,
    /// **运行态**（子进程模块）：`pending` / `ready` / `draining` /
    /// `stopped` / `failed`。空 = 进程内实现（没有独立生命周期）。
    ///
    /// 与 `enabled` 正交：`enabled = true` + `state = failed` 是「配置开了、
    /// 进程起不来」——三种组合面板要能分辨。
    #[serde(default)]
    pub state: String,
    /// 崩溃后已自动重启次数（子进程模块）。
    #[serde(default)]
    pub restarts: u32,
    /// 连接代际（每次就绪自增；子进程模块）。
    #[serde(default)]
    pub generation: u64,
    /// 模块定义文件路径（`modules.toml` / 数据模块的 `module.toml`）；
    /// 空 = 编译内置（无外部定义文件）。
    #[serde(default)]
    pub source_path: String,
    /// 子进程启动命令（空 = 进程内实现）。
    #[serde(default)]
    pub command: String,
    /// 启动参数。
    #[serde(default)]
    pub args: Vec<String>,
    /// 环境变量**键名**（值不下发——常含 token / 密钥）。
    #[serde(default)]
    pub env_keys: Vec<String>,
    /// 本模块**要求的服务键**（`Inject::required`；空 = 无要求）。
    ///
    /// 与 `error` 一起回答「为什么不挂载」：Core 挂载前逐个校验，缺失即拒绝。
    #[serde(default)]
    pub required_services: Vec<String>,
    /// 本模块**提供**的服务键（`Ctx::provide` 注册进服务表的键；空 = 不提供服务）。
    ///
    /// 依赖树的另一半：`required_services` 是"我需要谁"，`provides_services`
    /// 是"我贡献了什么"。两者合起来，Panel 才能画出**模块 → 服务 → 模块**的
    /// 有向图（否则只能画出"所有模块都依赖宿主服务表"这棵两层星型，没有树形
    /// 依赖关系可言）。
    ///
    /// 大多数模块不提供任何服务（它们只消费宿主接缝），所以字段常为空；
    /// 提供服务的模块（如 `agent-module-session` 的 `echo-agent.session.factory`、
    /// `agent-module-loop` 的 `loop`）是依赖树的**中间节点**。
    #[serde(default)]
    pub provides_services: Vec<String>,
    /// 软依赖（`Inject::optional`；缺失不阻止挂载）。
    #[serde(default)]
    pub optional_services: Vec<String>,
    /// 眼下**还缺**的硬依赖（空 = 不缺）。
    ///
    /// 与 `error` 的区别：`error` 是「上次挂载尝试的结果」，这里是「此刻的
    /// 事实」——依赖到位后 Core 会自动挂上并清空它。
    #[serde(default)]
    pub pending_services: Vec<String>,
    /// 订阅的事件名（`Contribution::Events` 的进程内等价物；空 = 不订阅）。
    #[serde(default)]
    pub subscribed_events: Vec<String>,
    /// 已核对的安装来源；缺失不代表可接管，管理归属见 manager。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub install: Option<ModuleInstallInfo>,
}

/// 面板或框架安装信息（`ModuleInfo.install`）——`install.json` 的线协议投影。
///
/// 回答「这个模块是怎么装进来的」：框架源码或发行包、本地文件夹 / Git 仓库 / 二进制包（路径或
/// 上传），以及什么时候装的。`install.json` 在模块包存储区
/// （`<data>/echo-agent-core/module-store/<id>/install.json`），由 Core 的
/// `ModulePackageService` 写入、`modules_list` 投影到这里。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ModuleInstallInfo {
    /// 安装方式：`framework_source` / `framework_binary` / `dir`（本地文件夹）/ `git`（Git 仓库）/ `package`（二进制包
    /// 路径）/ `upload`（上传的二进制包）。
    pub kind: String,
    /// 来源详情：本地路径 / 仓库 URL / 包路径 / 上传文件名。
    #[serde(default)]
    pub detail: String,
    /// git 分支 / 标签（仅 `kind = "git"` 有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub branch: Option<String>,
    /// 安装时间（unix 秒）。
    #[serde(default)]
    pub installed_at: u64,
}

/// 工作区内的一条对话（2026-10 多对话）：名称 + 通道 id 派生标记。
///
/// 每条对话对应一条独立的本地通道会话（独立上下文/预算/压缩清理）：
/// - `legacy = true`：存量通道 id `local:workspace:<ws>:local_user`（每工作区
///   至多一条；旧数据的首条对话——事件日志 append-only，id 不可改写）；
/// - 其余对话：`local:workspace:<ws>/<conv>:local_user`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct WorkspaceConversationInfo {
    /// 稳定 id（slug；工作区内唯一，不含 `/`）。
    #[serde(default)]
    pub id: String,
    pub name: String,
    /// 通道 id 是否为存量裸 ws 格式（见类型注释）。
    #[serde(default)]
    pub legacy: bool,
    /// 会话级 API 覆盖（2026-10）：`Some(name)` = 该对话的 LLM 请求走
    /// 全局供应商池中该 profile 的 provider；`None` = 跟随 persona 级。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub api_profile: Option<String>,
}

/// 一个工作区会话（workspace 模块）：名称 + 多个工作区目录。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct WorkspaceSessionInfo {
    /// 稳定 id（空 = 由 Core 依名称生成）。
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 工作区目录（绝对路径列表，一个会话可含多个）。
    ///
    /// federation Phase 0：元素从纯字符串升级为 [`WorkspaceDirectory`]
    /// （untagged：线格式与持久化仍接受纯字符串数组，读旧写新自动迁移）。
    #[serde(default)]
    pub directories: Vec<WorkspaceDirectory>,
    /// 工作区内的对话列表（2026-10 多对话）。空 = 仅存量主对话
    /// （读取期惰性补位 `{id:"main", legacy:true}`，不落盘）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conversations: Vec<WorkspaceConversationInfo>,
    /// 最后使用的对话 id（激活工作区不带对话时进入它）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub last_conversation: Option<String>,
}

/// 工作区目录条目（federation Phase 0）。
///
/// serde untagged：旧格式 `"\/abs\/path"`（本机）与新格式
/// `{ "path": "...", "node": "node-..." }`（声明远程归属）均可反序列化；
/// 序列化时本机条目仍写纯字符串（线格式不变），仅带 `node`
/// 的条目写表形式。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum WorkspaceDirectory {
    /// 本机目录（线格式：纯字符串）。
    Local(String),
    /// 带节点归属的目录；`node: None` 等价于本机。
    Qualified {
        path: String,
        /// 归属节点（federation Phase 0 仅解析与保留；远程目录在
        /// Phase 2 之前不可用于工具执行）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
        node: Option<String>,
    },
}

impl WorkspaceDirectory {
    /// 本机目录条目。
    pub fn local(path: impl Into<String>) -> Self {
        Self::Local(path.into())
    }

    /// 目录路径（不含节点维度）。
    pub fn path(&self) -> &str {
        match self {
            Self::Local(p) => p,
            Self::Qualified { path, .. } => path,
        }
    }

    /// 归属节点；`None` = 本机。
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::Local(_) => None,
            Self::Qualified { node, .. } => node.as_deref(),
        }
    }

    /// 是否声明了远程归属。
    pub fn is_remote(&self) -> bool {
        self.node().is_some()
    }
}

impl From<String> for WorkspaceDirectory {
    fn from(path: String) -> Self {
        Self::Local(path)
    }
}

impl From<&str> for WorkspaceDirectory {
    fn from(path: &str) -> Self {
        Self::Local(path.to_string())
    }
}

impl std::fmt::Display for WorkspaceDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.node() {
            // 单斜杠统一（2026-10）：`node://<peer>/<绝对路径>`——与提示词
            // 教模型的写法、coding 工具解析器（`node://<peer>/<路径>`）
            // 及 git 状态标注完全一致。path 以 `/` 开头，故这里去掉前导
            // 斜杠再拼（此前产生 `node://peer//srv` 双斜杠，解析侧会得到
            // `//srv` 路径）。
            Some(node) => write!(f, "node://{node}/{}", self.path().trim_start_matches('/')),
            None => f.write_str(self.path()),
        }
    }
}
/// 一个工作区目录的 git 状态快照（只读采集）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct WorkspaceGitInfo {
    pub directory: String,
    /// 是否是 git 仓库（工作树内）。
    pub is_repo: bool,
    /// 当前分支（detached 时为 `HEAD`）。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub branch: Option<String>,
    /// 相对上游的领先/落后提交数（无上游时为 0）。
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    /// 上游引用全名（`origin/main` 这类）；`None` = 没配上游。
    ///
    /// ## 为什么 `ahead` / `behind` 需要它作注解
    ///
    /// 没配上游时那两个数**恒为 0**，与"和上游同步"的 0 长得一模一样。
    /// 面板据此决定要不要画箭头：`upstream` 为 `None` 就一个箭头都不画，
    /// 而不是给用户一个"永远同步"的假安心。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub upstream: Option<String>,
    /// `ahead` / `behind` 的**基准时刻**（unix 秒；取不到为 `None`）。
    ///
    /// ## 为什么必须回传它
    ///
    /// 这两个数字算的是 `HEAD` 与**本地记录的远端**之差，而那条记录只有
    /// `git fetch` 才更新。不标明基准时间，一条陈旧的记录会长期伪装成
    /// 「5 个提交没推上去」——2026-11 现场：`origin` 指向的镜像挂了几天，
    /// `origin/main` 停在旧提交，卡片一直显示 ↑5，而远端其实早就收到了。
    ///
    /// 面板据此写「相对于 X 分钟前的远端」，超过阈值时提示点一下刷新。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub fetched_at: Option<i64>,
    /// 已暂存（索引区）文件数。
    #[serde(default)]
    pub staged: u32,
    /// 工作区已修改（未暂存）文件数。
    #[serde(default)]
    pub modified: u32,
    /// 未跟踪文件数。
    #[serde(default)]
    pub untracked: u32,
    /// 变更文件路径（`git status --porcelain` 前若干条，供 UI 展示）。
    ///
    /// 与 `changed_entries` 由同一次采集派生；保留扁平表是为了老前端能照常
    /// 显示 chip（新增字段对老代码是纯增量）。
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// 变更文件明细（路径 + 两列状态字符，2026-10）。
    ///
    /// 为什么要有它：UI 要能按「已暂存 / 已修改 / 未跟踪」**分组展开**具体
    /// 文件，而扁平路径表不带状态，分组无从谈起。保留原始两列字符而不在协议
    /// 侧归类——一个文件可以同时属于两类（`MM` = 已暂存且工作区又改了），
    /// 归类是展示侧的决定，协议只传事实。
    ///
    /// 老 Core 不发送此字段（`#[serde(default)]` → 空表），前端退回
    /// `changed_files` 的扁平显示。
    #[serde(default)]
    pub changed_entries: Vec<WorkspaceChangedEntry>,
    /// 最近一次提交的摘要（`<short-hash> <subject>`）。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub last_commit: Option<String>,
    /// 最近一次提交的**提交者时间**（RFC 3339，如 `2026-10-19T10:23:45+08:00`）。
    ///
    /// 与 `last_commit` 分开传而不是塞进那个字符串：面板要算"3 分钟前"这类
    /// 相对时间，塞进摘要就只能靠解析字符串——一改摘要格式就静默失效。
    /// 取不到（老 git / 无提交）时为 None，面板不显示时间而不是显示假时间。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub last_commit_time: Option<String>,
    /// stash 条目数（`git stash list` 的行数；没有 stash 时为 0）。
    ///
    /// 为什么单独一列：stash 是"我以为处理了、其实还挂在那儿"的东西，
    /// 攒到十几个才发现通常已经忘了哪个是哪个。只读计数，不碰内容。
    #[serde(default)]
    pub stash: u32,
    /// 采集失败原因（目录不存在 / git 不可用等；非仓库时为 None）。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub error: Option<String>,
}

/// 一条工作区变更（`git status --porcelain` v1 的两列状态 + 路径）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct WorkspaceChangedEntry {
    /// 仓库相对路径：porcelain 原样，重命名/复制形态是 `旧 -> 新`。
    pub path: String,
    /// 索引区（第 1 列）状态字符：`M`/`A`/`D`/`R`/`C`/`U`；空格 = 索引区无变更。
    #[serde(default)]
    pub index: String,
    /// 工作区（第 2 列）状态字符；`?` = 未跟踪。
    #[serde(default)]
    pub worktree: String,
}

/// 文件浏览器中的一个条目（文件或子目录）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct WorkspaceFileEntry {
    pub name: String,
    /// 绝对路径（目录条目可继续下钻）。
    pub path: String,
    pub is_dir: bool,
    /// 文件字节数（目录为 0）。
    #[serde(default)]
    pub size: u64,
}

/// 一条会话级 API 覆盖。
///
/// ## 为什么有 `origin` 与 `set_at_ms`（2026-12）
///
/// 覆盖曾经只是 `{session_id: profile}`，于是三件事分不清：**从未设过**
/// （继承）、**设成某 profile**、**用户明确选择跟随**。前两者都是"没有键"，
/// 第三者在用户点「跟随 agent 默认」后也只表现为"没有键"——而工作区对话
/// 文档里的旧 `api_profile` 会在下一次工作区变更时把它迁回来。字段补上后
/// 三种状态各自可表达，迁移也有时间戳可判先后。
///
/// `set_at_ms` / `origin` 对旧 Core/Panel 是可选字段（`serde(default)`），
/// 线格式向前兼容。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct SessionApiOverrideEntry {
    /// 会话 id（含通道前缀，如 `local:tui::local_user`）。
    pub session_id: String,
    /// profile 名。
    ///
    /// **空串 = 用户显式选择「跟随 agent 默认」**（显式继承），与"键不存在"
    /// （从未设过）不同：后者允许工作区对话文档里的 `api_profile` 迁入，
    /// 前者禁止任何来源把它复活。Panel 展示上两者都回落到同一层，差别只在
    /// 迁移与清除的判定。
    pub profile: String,
    /// 设置时间（epoch 毫秒）。旧文件缺省 = 0；冲突合并时较新的胜。
    #[serde(default)]
    pub set_at_ms: i64,
    /// 出处：`user`（用户在面板/TUI 选择）/ `migrated`（从工作区对话文档
    /// 迁入）/ 空串（旧数据，无出处）。
    #[serde(default)]
    pub origin: String,
}

/// API profile summary (for TUI list display).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiProfileInfo {
    pub name: String,
    pub provider: String,
    /// 当前选中的模型（这条供应商配置此刻用哪个）。
    pub model: String,
    /// 该供应商的可用模型清单（拉取或手填；空 = 还没拉过，界面退化为文本输入）。
    ///
    /// 面板据此渲染模型下拉。空数组不是错误——离线部署与不提供列表接口的
    /// 网关永远不会有内容，那种情况下把 `model` 当成唯一选项。
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub base_url: String,
    pub api_key_set: bool,
    #[serde(default)]
    pub thinking: echo_defs::mode::ThinkingMode,
    #[serde(default)]
    pub reasoning_effort: echo_defs::mode::ReasoningEffort,
    /// 这一家走不走出口代理（面板据此渲染三态选择）。
    #[serde(default)]
    pub proxy: echo_defs::proxy::ProxyMode,
}

/// 订阅配额明细（[`BackendEvent::ApiBalanceResult`] 的 `quota`）。
///
/// 全部字段都是**原始值**，不做单位换算与本地化：谁展示谁负责格式化
/// （面板按用户的时区/语言决定"8 小时 22 分钟后"还是时间戳）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiQuota {
    /// 套餐类型（`prolite` / `pro` / `plus` / `free` …）。
    pub plan_type: String,
    /// 当前窗口已用百分比（0-100）。
    pub used_percent: u32,
    /// 主配额窗口长度（秒）；0 = 上游没给。
    pub window_seconds: u64,
    /// 下次重置的 Unix 秒；0 = 未知。
    pub reset_at: u64,
    /// 距离重置还有多少秒；0 = 未知或立即可用。
    pub reset_after_seconds: u64,
    /// 重置卡总张数（`rate_limit_reset_credits.available_count`）。
    pub reset_credits: u32,
    /// 其中当前窗口适用的张数。
    pub applicable_reset_credits: u32,
    /// 付费余额原样字符串（`credits.balance`；空 = 上游没给）。
    pub credits_balance: String,
    /// 是否有付费余额。
    pub has_credits: bool,
    /// 是否无限量（企业账号）。
    pub unlimited: bool,
    /// 消费控制是否已触顶。
    pub spend_control_reached: bool,
}

/// 一条用量窗口（[`BackendEvent::ApiBalanceResult`] 的 `usage_windows`）。
///
/// 目前只有 OpenCode Go 订阅通道用：`rolling`（5 小时）/ `weekly` / `monthly`。
/// 全部字段都是**原始值**：`id` 是上游的窗口名、`used_percent` 是已用百分比；
/// 中文标签与重置文案由消费方（面板）负责。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiUsageWindow {
    /// 窗口标识（上游原文：`rolling` / `weekly` / `monthly`）。
    pub id: String,
    /// 已用百分比（0-100）。
    pub used_percent: u32,
    /// 是否已触顶（上游 `status = "rate-limited"`）。
    pub reached: bool,
    /// 下次重置的 Unix 秒；0 = 未知。
    pub reset_at: u64,
    /// 距离重置还有多少秒；0 = 未知或已到期。
    pub reset_after_seconds: u64,
}

/// 单个 API profile 的指标序列（[`BackendEvent::ApiMetrics`] 元素）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiMetricsEntry {
    /// 配置名（空 = 顶层默认配置）。
    pub name: String,
    /// 余额快照序列（成功快照；近 7 天，时间升序）。
    #[serde(default)]
    pub balance: Vec<ApiBalancePoint>,
    /// token 用量序列（按小时 × 模型聚合；近 7 天，时间升序）。
    #[serde(default)]
    pub usage: Vec<ApiUsagePoint>,
    /// 费用估算币种（如 "CNY"；无任何可估算用量时为空串）。
    #[serde(default)]
    pub cost_currency: String,
}

/// 单条余额快照（金额单位 = `currency`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiBalancePoint {
    /// 采样时间戳（Unix 毫秒）。
    pub ts_ms: i64,
    /// 总余额（含赠送）。
    pub total: f64,
    /// 赠送余额。
    pub granted: f64,
    /// 充值余额。
    pub topped_up: f64,
    /// 币种，如 "CNY"。
    #[serde(default)]
    pub currency: String,
}

/// 单条 token 用量（小时桶 × 模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct ApiUsagePoint {
    /// 小时桶起点（Unix 毫秒）。
    pub ts_ms: i64,
    /// 模型名（请求所用 model）。
    pub model: String,
    /// 输入（prompt）token 数。
    pub prompt_tokens: u64,
    /// 输出（completion）token 数。
    pub completion_tokens: u64,
    /// 缓存命中 tokens（prompt 内子集；DeepSeek 口径；旧数据缺省 0）。
    #[serde(default)]
    pub cache_hit_tokens: u64,
    /// 该桶内调用次数。
    pub calls: u64,
    /// 估算费用（按 `[agent.pricing]` 定价表；无匹配价格 = None）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub est_cost: Option<f64>,
}

/// `BackendEvent` is dispatchable on the harness event bus: the enum derives
/// Clone + Debug + Send + Sync, this impl declares the membership so
/// listeners can subscribe by event type (dsh typed events).
impl BackendEvent {
    /// 变体名的**零分配**取值（等于 serde 的线上 tag）。
    ///
    /// `BackendEvent` 没有 `rename_all`，所以线上 tag 就是 Rust 变体名——
    /// 本函数返回的字符串与 `serde_json::to_value(&event)` 的第一个键逐字
    /// 相同。（有测试守着这条等价关系。）
    ///
    /// 为什么需要它：模块事件通道要**先按名字判断有无订阅者，再决定要不要
    /// 序列化载荷**。流式事件（`AgentContentDelta` 等）每个 token 一条，若为了
    /// 拿名字而先 `to_value` 一遍，等于给热路径加一次全量序列化。这里是一次
    /// 无分配的 match。
    ///
    /// **穷举 match，没有 `_` 分支**：新增变体时编译器会逼你在这里起名——
    /// 忘了起名会让模块永远收不到该事件，而这种静默失败比编译错误难查得多。
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::InstanceStateChanged { .. } => "InstanceStateChanged",
            Self::MessageReceived { .. } => "MessageReceived",
            Self::AgentThinking { .. } => "AgentThinking",
            Self::LlmRequest { .. } => "LlmRequest",
            Self::LlmResponse { .. } => "LlmResponse",
            Self::AgentReasoning { .. } => "AgentReasoning",
            Self::SubagentStarted { .. } => "SubagentStarted",
            Self::SubagentCompleted { .. } => "SubagentCompleted",
            Self::ToolCall { .. } => "ToolCall",
            Self::ToolResult { .. } => "ToolResult",
            Self::AgentContentDelta { .. } => "AgentContentDelta",
            Self::AgentNarration { .. } => "AgentNarration",
            Self::AgentReasoningDelta { .. } => "AgentReasoningDelta",
            Self::AgentOutput { .. } => "AgentOutput",
            Self::AgentCompleted { .. } => "AgentCompleted",
            Self::SessionUpdated { .. } => "SessionUpdated",
            Self::ActiveTurnsSnapshot { .. } => "ActiveTurnsSnapshot",
            Self::FederationStatus { .. } => "FederationStatus",
            Self::FederationDirectory { .. } => "FederationDirectory",
            Self::SessionMigrated { .. } => "SessionMigrated",
            Self::SelfUpdateStatus { .. } => "SelfUpdateStatus",
            Self::FederationInvite { .. } => "FederationInvite",
            Self::CompactionProgress { .. } => "CompactionProgress",
            Self::ContextSnapshot { .. } => "ContextSnapshot",
            Self::ShellSessionsList { .. } => "ShellSessionsList",
            Self::ShellSessionStarted { .. } => "ShellSessionStarted",
            Self::ShellExecStarted { .. } => "ShellExecStarted",
            Self::ShellExecOutput { .. } => "ShellExecOutput",
            Self::ShellExecDone { .. } => "ShellExecDone",
            Self::ShellSessionClosed { .. } => "ShellSessionClosed",
            Self::TrunkTimeline { .. } => "TrunkTimeline",
            Self::TimelineEarlier { .. } => "TimelineEarlier",
            Self::SessionHistory { .. } => "SessionHistory",
            Self::ApiConfigUpdated { .. } => "ApiConfigUpdated",
            Self::SessionApiOverrides { .. } => "SessionApiOverrides",
            Self::RemoteApiProfiles { .. } => "RemoteApiProfiles",
            Self::ApiProfilesUpdated { .. } => "ApiProfilesUpdated",
            Self::ApiChannels { .. } => "ApiChannels",
            Self::SkillsList { .. } => "SkillsList",
            Self::ToolsList { .. } => "ToolsList",
            Self::ModulesList { .. } => "ModulesList",
            Self::ModuleOpResult { .. } => "ModuleOpResult",
            Self::ModuleInstallProgress { .. } => "ModuleInstallProgress",
            Self::ModuleInvokeResult { .. } => "ModuleInvokeResult",
            Self::ServiceInvokeResult { .. } => "ServiceInvokeResult",
            Self::ModuleEvent { .. } => "ModuleEvent",
            Self::TeamsList { .. } => "TeamsList",
            Self::ApiModels { .. } => "ApiModels",
            Self::ApiTestResult { .. } => "ApiTestResult",
            Self::ChatGptLoginPending { .. } => "ChatGptLoginPending",
            Self::ChatGptLoginResult { .. } => "ChatGptLoginResult",
            Self::ChatGptStatus { .. } => "ChatGptStatus",
            Self::ApiBalanceResult { .. } => "ApiBalanceResult",
            Self::ApiMetrics { .. } => "ApiMetrics",
            Self::SystemPrompt { .. } => "SystemPrompt",
            Self::Error { .. } => "Error",
            Self::Notice { .. } => "Notice",
            Self::InstanceList { .. } => "InstanceList",
            Self::InstanceOpResult { .. } => "InstanceOpResult",
            Self::InstanceState { .. } => "InstanceState",
            Self::WorkspaceSessions { .. } => "WorkspaceSessions",
            Self::WorkspaceGitStatus { .. } => "WorkspaceGitStatus",
            Self::WorkspaceFiles { .. } => "WorkspaceFiles",
            Self::BrowseDirectories { .. } => "BrowseDirectories",
            Self::CredentialRequested { .. } => "CredentialRequested",
            Self::CredentialResolved { .. } => "CredentialResolved",
            Self::CredentialList { .. } => "CredentialList",
        }
    }
}

impl echo_context::Event for BackendEvent {}

#[cfg(test)]
mod workspace_directory_tests {
    use super::*;

    /// 旧格式（纯字符串数组）与新格式（表数组）均可反序列化（untagged）。
    #[test]
    fn directories_accept_legacy_strings_and_qualified_tables() {
        let legacy = r#"{
            "name": "proj",
            "directories": ["/srv/a", "/srv/b/"]
        }"#;
        let info: WorkspaceSessionInfo = serde_json::from_str(legacy).unwrap();
        assert_eq!(info.directories.len(), 2);
        assert!(info.directories.iter().all(|d| !d.is_remote()));
        assert_eq!(info.directories[0].path(), "/srv/a");

        let qualified = r#"{
            "name": "proj",
            "directories": [
                "/srv/local",
                {"path": "/srv/remote", "node": "node-abc"}
            ]
        }"#;
        let info: WorkspaceSessionInfo = serde_json::from_str(qualified).unwrap();
        assert_eq!(info.directories[0].node(), None);
        assert_eq!(info.directories[1].node(), Some("node-abc"));
        assert!(info.directories[1].is_remote());
    }

    /// 序列化：本机条目仍写纯字符串（线格式不变）；带 node 的
    /// 条目写表形式。
    #[test]
    fn directories_serialize_local_as_string_remote_as_table() {
        let info = WorkspaceSessionInfo {
            id: "p".into(),
            name: "proj".into(),
            description: String::new(),
            directories: vec![
                WorkspaceDirectory::local("/srv/local"),
                WorkspaceDirectory::Qualified {
                    path: "/srv/remote".into(),
                    node: Some("node-abc".into()),
                },
            ],
            conversations: vec![],
            last_conversation: None,
        };
        let v = serde_json::to_value(&info).unwrap();
        assert_eq!(v["directories"][0], serde_json::json!("/srv/local"));
        assert_eq!(
            v["directories"][1],
            serde_json::json!({"path": "/srv/remote", "node": "node-abc"})
        );
    }

    #[test]
    fn display_qualifies_remote_paths() {
        assert_eq!(WorkspaceDirectory::local("/srv/a").to_string(), "/srv/a");
        // 单斜杠统一：与提示词/工具解析器一致（2026-10）
        assert_eq!(
            WorkspaceDirectory::Qualified {
                path: "/srv/r".into(),
                node: Some("node-x".into()),
            }
            .to_string(),
            "node://node-x/srv/r"
        );
    }
}

#[cfg(test)]
mod instance_status_tests {
    use super::*;

    fn status_with_ui() -> InstanceStatus {
        InstanceStatus {
            name: "qq-default".into(),
            display_name: "QQ / OneBot".into(),
            connected: true,
            running: true,
            self_id: Some("10001".into()),
            bind_address: "127.0.0.1:3100".into(),
            started_at: Some(1),
            persona: None,
            metadata: vec![],
            platform: Some("qq".into()),
            ui: Some(serde_json::json!({"version": 1, "panels": []})),
            session_labels: Some(serde_json::json!({"dm": "私聊", "group": "群聊"})),
        }
    }

    /// S1：新三字段 round-trip（线上形状：platform / ui / session_labels）。
    #[test]
    fn instance_status_round_trips_ui_fields() {
        let status = status_with_ui();
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["platform"], serde_json::json!("qq"));
        assert_eq!(value["ui"]["version"], serde_json::json!(1));
        assert_eq!(value["session_labels"]["dm"], serde_json::json!("私聊"));
        let back: InstanceStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back.platform.as_deref(), Some("qq"));
        assert_eq!(back.ui.unwrap()["version"], serde_json::json!(1));
        assert_eq!(
            back.session_labels.unwrap()["group"],
            serde_json::json!("群聊")
        );
    }

    /// S1：旧 JSON（缺三字段）可解；None 时序列化省略（旧 Panel 无感）。
    #[test]
    fn legacy_instance_status_json_without_new_fields_decodes() {
        let legacy = r#"{
            "name": "qq-default", "display_name": "QQ / OneBot",
            "connected": true, "running": true, "self_id": null,
            "bind_address": "127.0.0.1:3100", "started_at": null
        }"#;
        let status: InstanceStatus = serde_json::from_str(legacy).unwrap();
        assert!(status.platform.is_none());
        assert!(status.ui.is_none());
        assert!(status.session_labels.is_none());
        let value = serde_json::to_value(&status).unwrap();
        assert!(value.get("platform").is_none(), "None 不序列化");
        assert!(value.get("ui").is_none());
        assert!(value.get("session_labels").is_none());
    }
}

#[cfg(test)]
mod session_history_tests {
    use super::*;

    /// `SessionHistory` 线格式（2026-10 会话显示历史通道）：序列化含
    /// messages / total / max_seq，可完整往返（team_id / max_seq 缺省可解）。
    #[test]
    fn session_history_serde_roundtrip() {
        let event = BackendEvent::SessionHistory {
            team_id: Some("t".into()),
            session_id: "s".into(),
            messages: vec![TimelineMessage::user("你好", "s", 1700000000, None, vec![])],
            total: 42,
            truncated: true,
            max_seq: 7,
            has_older: true,
            older_unavailable: false,
        };
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(
            value["SessionHistory"]["session_id"],
            serde_json::json!("s")
        );
        assert_eq!(value["SessionHistory"]["team_id"], serde_json::json!("t"));
        assert_eq!(value["SessionHistory"]["total"], serde_json::json!(42));
        assert_eq!(
            value["SessionHistory"]["truncated"],
            serde_json::json!(true)
        );
        assert_eq!(value["SessionHistory"]["max_seq"], serde_json::json!(7));
        assert!(value["SessionHistory"]["messages"].is_array());
        match serde_json::from_value::<BackendEvent>(value).unwrap() {
            BackendEvent::SessionHistory {
                team_id,
                session_id,
                messages,
                total,
                truncated,
                max_seq,
                has_older,
                older_unavailable,
            } => {
                assert_eq!(team_id.as_deref(), Some("t"));
                assert_eq!(session_id, "s");
                assert_eq!(messages.len(), 1);
                assert_eq!(messages[0].kind, "user");
                assert_eq!(total, 42);
                assert!(truncated);
                assert_eq!(max_seq, 7);
                assert!(has_older);
                assert!(!older_unavailable);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// 旧版/最小形态：team_id 与 max_seq 缺失时解码为 None / 0。
    #[test]
    fn session_history_defaults_decode() {
        let bare: BackendEvent = serde_json::from_str(
            r#"{"SessionHistory":{"session_id":"s","messages":[],"total":0,"truncated":false}}"#,
        )
        .unwrap();
        match bare {
            BackendEvent::SessionHistory {
                team_id, max_seq, ..
            } => {
                assert!(team_id.is_none());
                assert_eq!(max_seq, 0);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `kind_name()` 必须与 serde 的线上 tag 逐字相同。
    ///
    /// 为什么值得一条测试：模块按 `kind_name()` 的名字订阅，而面板与子进程
    /// 模块按 serde 的 tag 匹配——两者一旦分叉，同一条事件在两条通路上会被
    /// 认成两件事，且**没有任何一方报错**。这里用手头几个代表变体做交叉校验
    /// （含一个流式变体、一个带 Option 字段的、一个新加的）。
    #[test]
    fn kind_name_matches_the_serde_tag() {
        let samples = [
            BackendEvent::AgentContentDelta {
                session_id: "s".into(),
                team_id: None,
                branch_id: String::new(),
                delta: "x".into(),
            },
            BackendEvent::Error {
                session_id: None,
                message: "boom".into(),
            },
            BackendEvent::ModuleEvent {
                module: "p".into(),
                name: "x".into(),
                payload: serde_json::Value::Null,
                at_ms: 1,
            },
            BackendEvent::ModuleOpResult {
                id: "p".into(),
                op: "restart".into(),
                ok: true,
                message: "ok".into(),
            },
            BackendEvent::ModuleInvokeResult {
                module: "p".into(),
                method: "m".into(),
                ok: true,
                data: serde_json::Value::Null,
                error: None,
            },
        ];
        for event in &samples {
            let value = serde_json::to_value(event).expect("serialize");
            let tag = value
                .as_object()
                .and_then(|m| m.keys().next())
                .expect("externally tagged enum: 顶层只有一个键");
            assert_eq!(
                tag,
                event.kind_name(),
                "kind_name 与 serde tag 分叉（订阅侧会收不到）"
            );
        }
    }

    /// 变更明细的**线格式**是对面板的契约（`changed_entries[{path,index,worktree}]`，
    /// 两列状态字符原样传）：字段名一改，面板就退回扁平路径表而不报错——静默
    /// 降级最难发现，故在此锁死。
    #[test]
    fn workspace_changed_entry_wire_shape_is_stable() {
        let info = WorkspaceGitInfo {
            directory: "/srv/repo".into(),
            is_repo: true,
            branch: Some("main".into()),
            ahead: 1,
            behind: 2,
            upstream: Some("origin/main".into()),
            fetched_at: Some(1_762_000_000),
            staged: 1,
            modified: 1,
            untracked: 1,
            changed_files: vec!["a.rs".into()],
            changed_entries: vec![WorkspaceChangedEntry {
                path: "a.rs".into(),
                index: "M".into(),
                worktree: "M".into(),
            }],
            last_commit: Some("abc1234 init".into()),
            last_commit_time: Some("2026-10-19T10:23:45+08:00".into()),
            stash: 2,
            error: None,
        };
        let value = serde_json::to_value(&info).expect("serialize");
        let entry = &value["changed_entries"][0];
        assert_eq!(entry["path"], "a.rs");
        assert_eq!(entry["index"], "M", "索引列字符原样（空格 = 无变更）");
        assert_eq!(entry["worktree"], "M", "工作区列字符原样");
        // 新增的两列（2026-11）：提交时间与 stash 数。面板靠它们显示相对时间
        // 与「stash 2」，字段名一改就静默变成"没有时间 / 没有 stash"。
        assert_eq!(value["last_commit_time"], "2026-10-19T10:23:45+08:00");
        assert_eq!(value["stash"], 2);
        // 再新增两列（2026-11 晚）：上游引用与 ahead/behind 的基准时刻。少了它们，
        // 面板无法区分「没配上游」与「同步」，也判断不出这条基准有多旧。
        assert_eq!(value["upstream"], "origin/main");
        assert_eq!(value["fetched_at"], 1_762_000_000_i64);
        // 老载荷（无 changed_entries）必须仍能反序列化：跨机对端可能还是旧版。
        let legacy: WorkspaceGitInfo = serde_json::from_value(serde_json::json!({
            "directory": "/srv/old",
            "is_repo": true,
        }))
        .expect("legacy payload");
        assert!(legacy.changed_entries.is_empty());
        assert!(legacy.changed_files.is_empty());
        // 老对端不发这几列 → 缺省 0 / None（不是解析失败）
        assert_eq!(legacy.stash, 0);
        assert_eq!(legacy.last_commit_time, None);
        assert_eq!(legacy.upstream, None, "老对端：按「没配上游」处理");
        assert_eq!(legacy.fetched_at, None, "老对端：基准时刻未知");
    }

    /// 单目录刷新的载荷：`directories` 缺省 = 全部目录（老前端 / 手写帧兼容）。
    #[test]
    fn request_git_status_accepts_optional_directory_filter() {
        use crate::command::BackendCommand;
        let all: BackendCommand = serde_json::from_value(serde_json::json!({
            "RequestWorkspaceGitStatus": { "session_id": "core" }
        }))
        .expect("legacy payload");
        match all {
            BackendCommand::RequestWorkspaceGitStatus { directories, .. } => {
                assert_eq!(directories, None, "缺省 = 全部目录");
            }
            other => panic!("unexpected: {other:?}"),
        }
        let some: BackendCommand = serde_json::from_value(serde_json::json!({
            "RequestWorkspaceGitStatus": {
                "session_id": "core",
                "directories": ["/srv/repo", "node://gpu/root/repo"],
            }
        }))
        .expect("filtered payload");
        match some {
            BackendCommand::RequestWorkspaceGitStatus { directories, .. } => {
                assert_eq!(
                    directories,
                    Some(vec![
                        "/srv/repo".to_string(),
                        "node://gpu/root/repo".to_string()
                    ])
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}

#[cfg(test)]
mod notice_tests {
    use super::BackendEvent;

    /// 会话级操作回执的线上形状（2026-10 作用域普查）。
    ///
    /// 契约：变体名 `Notice`（面板按这个名字分流）；`ok` 缺省为 `true`
    /// （老 Core/手写帧只带 message 时按成功展示，不误报红字）；
    /// `session_id`/`team_id` 缺省省略，不占带宽也不改变语义。
    #[test]
    fn notice_roundtrips_with_minimal_fields() {
        let event = BackendEvent::Notice {
            team_id: Some("alix".into()),
            session_id: Some("local:workspace:proj/conv:local_user".into()),
            ok: true,
            message: "已压缩 12 条历史事件".into(),
        };
        let json = serde_json::to_value(&event).expect("serialize");
        assert!(json.get("Notice").is_some(), "变体名必须是 Notice：{json}");
        let parsed: BackendEvent = serde_json::from_value(json).expect("deserialize");
        match parsed {
            BackendEvent::Notice {
                team_id,
                session_id,
                ok,
                message,
            } => {
                assert_eq!(team_id.as_deref(), Some("alix"));
                assert_eq!(
                    session_id.as_deref(),
                    Some("local:workspace:proj/conv:local_user")
                );
                assert!(ok);
                assert_eq!(message, "已压缩 12 条历史事件");
            }
            other => panic!("反序列化成了别的变体：{other:?}"),
        }
    }

    #[test]
    fn notice_defaults_to_ok_and_omits_absent_scope() {
        let parsed: BackendEvent =
            serde_json::from_str(r#"{"Notice":{"message":"已归档"}}"#).expect("deserialize");
        match parsed {
            BackendEvent::Notice {
                team_id,
                session_id,
                ok,
                message,
            } => {
                assert!(ok, "缺省 ok 必须是 true（不误报红字）");
                assert!(team_id.is_none() && session_id.is_none());
                assert_eq!(message, "已归档");
            }
            other => panic!("反序列化成了别的变体：{other:?}"),
        }
        let json = serde_json::to_string(&BackendEvent::Notice {
            team_id: None,
            session_id: None,
            ok: false,
            message: "压缩失败".into(),
        })
        .expect("serialize");
        assert!(
            !json.contains("team_id") && !json.contains("session_id"),
            "{json}"
        );
    }

    #[test]
    fn notice_kind_name_is_stable() {
        let event = BackendEvent::Notice {
            team_id: None,
            session_id: None,
            ok: true,
            message: String::new(),
        };
        assert_eq!(event.kind_name(), "Notice");
    }
}

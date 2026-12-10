//! EchoAgentCore agent framework.
//!
//! Core abstractions: [`LlmProvider`], [`Tool`], [`Skill`], and the [`Agent`]
//! loop that composes them.
//!
//! 物理布局：框架核心在 `agent/` 等顶层模块；各「包」（模块）的实现按模块名
//! 收拢在 `packages/`（见该模块文档的目录 ↔ 模块 id 映射表）。
//!
//! Communicates with the outside world (TUI, API) through the
//! [`BackendBridge`] / [`BackendHandle`] mpsc channel pair.
//!
//! Platform instances are managed through [`echo_defs::module_instance::InstanceRegistry`].

/// 节点身份词汇已下沉到 `echo-defs`（会话模块也要用它，而模块不能依赖宿主）。
pub use echo_defs::node::NodeIdentity;

// 原通用循环驱动与模块装配：现在与 Agent 业务同 crate 发布。
pub mod compaction;
pub mod loop_event;
pub mod loop_module;
pub mod pipeline;
pub mod runner;

pub use loop_event::{
    AgentPreStep, AgentRequest, ModelResponse, StepEnd, StepStart, ToolCallRequested, ToolResult,
    TurnEnd, TurnStart, TurnStopping,
};
pub use loop_module::{
    declarations, modules, REMOVED_PARALLEL_MODULE_ID, SERVICE_KEY, SINGLE_MODULE_ID,
};
pub use pipeline::{ToolPipeline, ToolPipelineResult};
pub use runner::{ChatExecutor, LoopError, LoopOptions, ToolExecutor, ToolOutcome, TurnRunner};

pub mod adapter;
pub mod agent;
pub mod agent_manager;
pub mod api_pool;
pub mod bridge;
pub mod command;
pub mod config;
pub mod event;
pub mod input_marker;
pub mod llm;
pub mod metrics;
/// 模型出口服务（S4a）：provider / 配置 / 模型名 / profile 覆盖的唯一持有者。
pub mod model_service;
/// 模块宿主**已独立成 crate**（`agent-module-host`）。
///
/// 2026-11 之前它是本 crate 的 `modules` 模块——那个 crate 名字叫 loop，
/// 实际装着全进程共用的模块宿主（`modules.rs` 2771 行 + `scope.rs` 241 行），
/// 而真正跟"循环与 Agent"有关的代码只有约 1500 行。搬出去之后本 crate 只留
/// 循环与 Agent，宿主反向不再认识 `Agent`（见 `agent_module_host` 的 crate 文档）。
///
/// 这里保留 `pub use` 是为了**路径兼容**：`agent-module-loop::modules::X` 与
/// crate 内部的 `crate::modules::X` 仍然解析到同一份东西。新代码请直接用
/// `agent_module_host::X`——路径少一跳，也少一次"这东西到底在哪"的疑问。
pub use agent_module_host as modules;
/// 进程级命令（团队 CRUD）：不属于任何人格，命令泵在路由前先问这里。
/// 进程级命令（团队 CRUD）：不属于任何人格，命令泵在路由前先问这里。
pub mod process_commands;
/// 提示词服务（S4c）：技能表 + 装配缓存 + 按会话的最近快照。
pub mod prompt_service;
pub mod session;
pub mod shell;
pub mod shims_tool;
pub mod timeline;

/// 各「包」（模块）实现的聚合目录（按模块名分目录，2026-09-28 重组；
/// 物理组织，不新增公开路径——见下方兼容 re-export 与模块自身文档）。
mod packages;

// ── 包（模块）实现的兼容 re-export：公开路径保持重组前原样，避免破坏
//    core 组合根与既有引用（`echo_agent::subagent::…` 等）。──
pub use agent_module_skills as skill;
pub use agent_module_skills::install as skill_install;
pub use agent_module_subagent as subagent;
pub use agent_module_workspace as workspace;
pub use packages::federation;
pub use packages::instance_ops::bridge as instance_bridge;
pub use shims_tool as tool;

pub use agent::{Agent, EventSink};
pub use agent_manager::AgentManager;
pub use agent_module_skills::{Skill, SkillRegistry};
pub use bridge::{create_bridge, BackendBridge, BackendHandle, FanoutHandle};
pub use command::BackendCommand;
pub use config::{AgentConfig, AgentProfile, ReasoningEffort, TeamMember, ThinkingMode};
pub use event::{
    ApiProfileInfo, BackendEvent, ContextMessageInfo, SessionInfo, TimelineMessage, TimelineSource,
    TimelineTool,
};
pub use llm::LlmProvider;
pub use packages::instance_ops::bridge::AgentMessageHook;
pub use session::{Session, SessionKey, TrunkStore};
pub use tool::{ModuleTool, ModuleToolRegistration, Tool, ToolRegistry};

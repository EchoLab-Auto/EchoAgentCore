//! The agent loop: LLM + tools + skills + memory composed into one reply.

mod api_admin;
pub(crate) mod boundary;
pub mod builder;
mod commands;
mod compact;
mod gating;
pub(crate) mod groups;
mod inbound;
mod module_reload;
pub mod persona_hosts;
pub(crate) mod prompt;
pub mod provider_host;
pub mod registry;
pub mod session_api_store;
pub mod session_commands_host;
pub mod session_query;
pub mod session_view_host;
pub mod shell_host;
pub mod skills_host;
mod streaming;
pub mod subagent_host;
mod subagent_runtime;
mod tool_dispatch;
mod tool_exec;
pub mod tools_host;
mod turn;
pub mod upgrade;
mod workspace_commands;
pub mod workspace_mirror;
pub mod workspace_tool;
pub mod writer_pause;
// 命令域按包拆分：QQ 侧在 `crate::packages::instance_ops::commands`，
// 工作区侧在本目录 `workspace_commands.rs`（模块实现已外迁到
// `agent-module-workspace`，此处只留 Agent 接线）。

use boundary::PromptBlock;

use std::sync::atomic::Ordering;

/// 进程级事件汇聚点：任意 persona 的 `emit` 都投递到此，组合根保证
/// 所有人格（含运行期新建）共享同一汇聚点，Panel 单连接即可看到全部活动。
pub type EventSink = std::sync::Arc<dyn Fn(BackendEvent) + Send + Sync>;
use std::sync::Arc;

use anyhow::Result;

// `Mutex` 只被下面 `#[cfg(test)]` 的 `skills()` 访问器用到。放在无条件导入位置
// 会被非测试构建判为 unused（`cargo clippy --fix` 正是这么删掉的，删完 lib test
// 就在 `skills()` 里找不到 `Mutex` 了）。
#[cfg(test)]
use tokio::sync::Mutex;

use echo_defs::module_instance::InstanceRegistry;

use crate::bridge::BackendHandle;
use crate::command::BackendCommand;
use crate::config::{AgentConfig, ApiProfile};
use crate::event::BackendEvent;
use crate::llm::{ChatChunk, ChatMessage, ChatRequest, LlmProvider, ToolCall};
use crate::session::{Session, TrunkStore};
// 会话工厂契约（解耦计划 S6）：`Agent::new` 经它要 trunk，而不是直接构造。
use crate::skill::SkillRegistry;
use crate::tool::ToolRegistry;
use agent_module_session::SessionFactory as _;

/// 「本轮被调用方取消」的错误文案（口径单源 = `echo_defs::llm`）。
///
/// 取消不是故障：主 turn / 子 agent / 会话排空主动中止时一律用这一句，
/// 上层按字符串识别（`inbound.rs` 的 `is_cancelled_error`）。
pub(crate) use echo_defs::llm::TURN_CANCELLED;
/// Graceful-shutdown drain window: how long to wait for in-flight turns to
/// finish before force-cancelling (self-update interruption guard).
const SHUTDOWN_DRAIN_SECS: u64 = 120;
/// 人格退场：等**所有登记/排队 turn 退出**（含 commit / cleanup）的上限。
///
/// 超时 ≠ "大概跑完了"：收尾会明确返回失败——最终快照不写，retirement 保持
/// 未完成（沿用同一把判断，禁止新一代重建）。这是"真等待"与"sleep 猜"的
/// 分界线（2026-11 C 复审）。
const RETIRE_TURN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// 收尾时等后台任务退出的上限（超过 → 显式 abort + join，绝不 drop 到 detach）。
const BACKGROUND_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// abort 之后再等它退出的上限（仍不退出 = 真停不下来 → 收尾判失败）。
const BACKGROUND_ABORT_JOIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MAX_CONCURRENT_REPLY_BRANCHES: usize = 8;

/// 收尾时"排不干净"的处理口径（见 [`Agent::drain_and_stop`]）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum FlushMode {
    /// 人格退场：没排干净 = 收尾未完成——不写最终快照，且调用方禁止新代重建。
    Strict,
    /// 进程退出：尽力而为（写完最后一次就退出，问题只记日志）。
    BestEffort,
}

/// 循环模块 id（见 modules.rs）。只有一个模式：每会话一条时间线。
///
/// 这里保留再导出是因为 `enabled_modules` 白名单里会出现它（历史配置与
/// 人格能力清单都按模块 id 表达），别名让调用点不必知道它来自哪个 crate。
pub use crate::modules::SINGLE_LOOP_MODULE_ID;

/// 一个正在执行的入站 turn。
///
/// 只留三项：会话身份（活动浮条按会话聚合）、请求序号（取消时"取最新"）、
/// 取消令牌。并行模式删掉后，不再需要分支身份与任务摘要——一条会话永远只有
/// 一个 turn 在跑，浮条显示的也就是那一条。
#[derive(Debug, Clone)]
pub(crate) struct ActiveInboundTurn {
    session_id: String,
    message_sequence: u64,
    cancel: tokio_util::sync::CancellationToken,
}

pub(crate) struct InboundTurnRegistration {
    pub id: String,
    pub cancel: tokio_util::sync::CancellationToken,
}

/// The agent：per-persona 的**作用域**（对应 Cordis 的 `ctx.fork()`），不是模块。
///
/// ## 字段按"谁拥有谁"分组（2026-11 S9）
///
/// 从 32 个平铺字段降到 12 个。分组不是审美：每组的成员**必须一起变**，
/// 拆开就会出现"改了 A 忘了 B"的 bug（历史上真实发生过：切 provider 忘了
/// 同步 persona 标记；模块停用忘了撤销远程面声明）。分组把这类不变式写进
/// 类型，不变式与文档都在 [`groups`]。
///
/// | 字段 | 是什么 | 为什么在这一层 |
/// |---|---|---|
/// | `model` | 服务（S4a） | provider/配置/模型名/profile 一起变 |
/// | `prompt` | 服务（S4c） | 素材/缓存/上次结果一起变 |
/// | `tools` | **真句柄** | 独立所有权，联邦泵与管理面直接用 |
/// | `trunk` | **真句柄** | 会话唯一真源 |
/// | `instances` | **真句柄** | 平台实例注册表（外部注册） |
/// | `identity` | 组 | 「我是谁」 |
/// | `egress` | 组 | 「事件怎么出去」 |
/// | `turns` | 组 | 「谁在跑」 |
/// | `instrumentation` | 组 | 脱敏 / 指标 / 日志去重 |
/// | `modules` | 组 | 模块子系统 |
/// | `ports` | 组 | 模块装上来的接口 |
/// | `manager` | 组 | 反向弱引用 |
///
/// 三个真句柄没有并进任何组：往定位器里塞真句柄只会多一层解引用，而不变式
/// 收益为零。
pub struct Agent {
    /// 模型出口（S4a）：provider / 配置 / 模型名 / profile 与会话级覆盖。
    ///
    /// 这四件事必须**一起变**（切 provider 要同时改实例与配置；切 profile 要
    /// 同时改 persona 标记与会话覆盖），所以它们有一个共同的持有者而不是
    /// 散在 `Agent` 的 8 个字段里。不变式表见 [`crate::model_service`]。
    pub(crate) model: Arc<crate::model_service::ModelService>,
    pub tools: Arc<ToolRegistry>,
    /// 提示词服务（S4c）：技能表 + 装配缓存 + 按会话的最近快照。
    ///
    /// 这三样描述同一件事的三个时刻（素材 / 缓存 / 上次结果），且"什么时候
    /// 该失效缓存"这条知识原先散在 4 个调用点。收进服务后失效与装配同处一地
    /// （见 [`crate::prompt_service`]）。
    pub(crate) prompt: Arc<crate::prompt_service::PromptService>,
    pub trunk: TrunkStore,
    /// Platform instances managed externally (registered by main / config).
    pub instances: Arc<InstanceRegistry>,
    /// 「我是谁」（team_id / node_identity / capabilities）。
    pub(crate) identity: groups::Identity,
    /// 「事件怎么出去」（四条出口 + 状态事件绑定表）。
    pub(crate) egress: groups::EventEgress,
    /// 「谁在跑」（turn 驱动 / 并发闸 / 在飞表 / 序号 / 退出）。
    pub(crate) turns: groups::TurnState,
    /// 横切仪表（脱敏 / 指标 / 门控日志去重）。
    pub(crate) instrumentation: groups::Instrumentation,
    /// 模块子系统（宿主 / 全局策略 / 重载闸）。
    pub(crate) modules: groups::ModuleSubsystem,
    /// 模块装上来的接口（workspace / shell / subagent / federation）。
    pub(crate) ports: groups::ModulePorts,
    /// 反向弱引用（我在哪个 manager 里 + 告警去重）。
    pub(crate) manager: groups::ManagerLink,
    /// 本代的后台任务（周期保存 / 模块热重载）与它们的取消令牌。
    ///
    /// 2026-11 C：此前 `tokio::spawn` 的返回值直接丢弃、任务内部持有
    /// `Arc<Agent>`——人格被禁用/删除后**没有**任何东西能让它停下（它自己
    /// 也不会退出），于是旧实例永久驻留、继续周期落盘（与重建出来的新一代
    /// 形成"两代写者"）。收进这里之后：句柄可 join、令牌可取消、退场可等。
    pub(crate) background: BackgroundTasks,
    /// 是否已经进入退场（禁用/删除）。置位后不再接新输入、不再起后台任务。
    pub(crate) retired: std::sync::atomic::AtomicBool,
}

/// 一代人格实例的后台任务册（见 [`Agent::background`]）。
pub(crate) struct BackgroundTasks {
    /// 本代后台任务的退出令牌。与 `turns.cancel`（在飞 turn）分开：
    /// 取消在飞 turn 不该顺手把周期保存也停掉，反之亦然。
    cancel: tokio_util::sync::CancellationToken,
    /// 周期保存是否已经起过（幂等闸）。
    save_started: std::sync::atomic::AtomicBool,
    /// 已登记的任务句柄（退场时取走并 join）。
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl BackgroundTasks {
    fn new() -> Self {
        Self {
            cancel: tokio_util::sync::CancellationToken::new(),
            save_started: std::sync::atomic::AtomicBool::new(false),
            tasks: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// 登记一个任务句柄（同步锁，绝不跨 await 持有）。
    fn register(&self, handle: tokio::task::JoinHandle<()>) {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
    }

    /// 取走全部句柄（之后由调用方逐个 await，锁已释放）。
    fn take(&self) -> Vec<tokio::task::JoinHandle<()>> {
        std::mem::take(
            &mut *self
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// 当前还挂在册上的任务数（测试用：验证退场后任务已收走）。
    #[cfg(test)]
    fn len(&self) -> usize {
        self.tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// spawn 执行闭包类型（子任务拉起）。
pub(crate) type SubagentSpawnFn =
    std::sync::Arc<dyn Fn(crate::subagent::SpawnRequest) + Send + Sync>;

/// Subagent 模块注入 Agent 的运行态（见 [`crate::subagent`]）。
pub(crate) struct SubagentRuntime {
    pub store: std::sync::Arc<crate::subagent::SubagentStore>,
    pub spawn: SubagentSpawnFn,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("active_model", &self.model.active_model)
            .field("adapters", &self.instances.names())
            .finish_non_exhaustive()
    }
}

/// 进程级全局策略（`[agent]` 层的工具/技能启停）：全局开关不属于任何人格，
/// 组合根注入一次，所有 persona 重算门控时读取同一份事实。
#[derive(Debug, Default)]
pub struct GlobalPolicy {
    disabled_tools: std::sync::RwLock<Vec<String>>,
    disabled_skills: std::sync::RwLock<Vec<String>>,
}

impl GlobalPolicy {
    pub fn new(disabled_tools: Vec<String>, disabled_skills: Vec<String>) -> Self {
        Self {
            disabled_tools: std::sync::RwLock::new(disabled_tools),
            disabled_skills: std::sync::RwLock::new(disabled_skills),
        }
    }

    pub fn disabled_tools(&self) -> Vec<String> {
        self.disabled_tools
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn disabled_skills(&self) -> Vec<String> {
        self.disabled_skills
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// 全局启停某工具（enabled=false 记入禁用表）。
    pub fn set_tool_enabled(&self, name: &str, enabled: bool) {
        if let Ok(mut list) = self.disabled_tools.write() {
            list.retain(|n| n != name);
            if !enabled {
                list.push(name.to_string());
            }
        }
    }

    /// 全局启停某技能。
    pub fn set_skill_enabled(&self, name: &str, enabled: bool) {
        if let Ok(mut list) = self.disabled_skills.write() {
            list.retain(|n| n != name);
            if !enabled {
                list.push(name.to_string());
            }
        }
    }
}

// ── 联邦命令处理器（federation Phase 4）──
//
/// 单步推理落盘上限（字符）。超出截断并标注——推理正文只在面板里读，
/// 而事件日志是**整份 JSON、30 秒一次整体重写**：不设上限时少数几步超长
/// 推理就能把日志撑到几十 MB（推理体积通常是正文的数倍）。
///
/// 线上传输另有更激进的瘦身（`timeline.rs::elide_reasoning_for_wire`：
/// 只有最近 40 条保留全文，更早的截成 240 字），所以这里的 2 万字只影响
/// "保留全文"的那批条目。
const MAX_REASONING_EVENT_CHARS: usize = 20_000;

/// 按 [`MAX_REASONING_EVENT_CHARS`] 截断推理正文（保留头部 + 明确标注）。
fn cap_reasoning_for_log(content: &str) -> String {
    let total = content.chars().count();
    if total <= MAX_REASONING_EVENT_CHARS {
        return content.to_string();
    }
    let head: String = content.chars().take(MAX_REASONING_EVENT_CHARS).collect();
    format!("{head}…（推理过长已截断：原文 {total} 字）")
}

impl Agent {
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        config: AgentConfig,
        #[allow(unused_variables)] skills: SkillRegistry,
        tools: ToolRegistry,
        instances: Arc<InstanceRegistry>,
    ) -> Self {
        // The agent owns exactly ONE conversation context: the trunk. Every
        // inbound message forks a temporary branch from a trunk snapshot and
        // merges back in append-only order (see `process_message`).
        //
        // 会话子系统的**实现归属是 `agent-module-session`**（解耦计划 S6）：
        // 这里经 `SessionFactory` 契约要一个 trunk，而不是直接 `TrunkStore::new`。
        // 好处是换实现只需在组合根换一份工厂；`new` 保持原签名不动，因此
        // 现有调用点（含测试）零改动。
        let trunk = agent_module_session::DefaultSessionFactory
            .create(config.effective_memory_limit_tokens(), None);
        let eviction_trunk = trunk.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let eviction_cancel = cancel.clone();
        let event_bus: std::sync::Arc<echo_context::EventBus> =
            std::sync::Arc::new(echo_context::EventBus::default());
        // The display timeline is a projection of emitted events; subscribe
        // the projector as an observe listener so `emit` fans out to it. The
        // returned disposer must be held for the agent's lifetime, or the
        // subscription unwinds immediately.
        // **投影策略在模块里**（`agent_module_transcript::timeline`）：哪些
        // 事件进面板、字段怎么映射、工具完成态怎么合并。宿主只提供端口
        // （`TrunkTimelineHost`：push / next_seq / complete_running_tool）。
        let timeline_host: std::sync::Arc<crate::timeline::TrunkTimelineHost> =
            std::sync::Arc::new(crate::timeline::TrunkTimelineHost::new(trunk.clone()));
        let timeline_projector: std::sync::Arc<
            agent_module_transcript::timeline::TimelineProjector<
                crate::timeline::TrunkTimelineHost,
            >,
        > = std::sync::Arc::new(agent_module_transcript::timeline::TimelineProjector::new(
            timeline_host,
        ));
        let _timeline_projection = timeline_projector.subscribe(&event_bus);
        // 通用提示词贡献：直接构造的 Agent 也能使用 skills 模块，无需在 Agent
        // 中保留技能匹配逻辑。正式组合根随后注入进程级 ModuleHost，覆盖此测试宿主。
        let prompt = Arc::new(crate::prompt_service::PromptService::new());
        #[cfg(test)]
        {
            struct TestHost {
                dir: String,
                dirs: Vec<String>,
            }
            impl agent_module_skills::commands::SkillsCommandHost for TestHost {
                fn skills_dir(&self) -> String {
                    self.dir.clone()
                }
                fn skill_dirs(&self) -> Vec<String> {
                    self.dirs.clone()
                }
                fn emit(&self, _: BackendEvent) {}
                fn persist_enabled(
                    &self,
                    _: String,
                    _: bool,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>
                {
                    Box::pin(async {})
                }
                fn attach_prompt_pipeline(
                    &self,
                    _: echo_defs::prompt::SharedPromptRefresher,
                    _: Arc<dyn echo_defs::prompt::NamedCapabilityController>,
                ) {
                }
            }
            let host: Arc<dyn agent_module_skills::commands::SkillsCommandHost> =
                Arc::new(TestHost {
                    dir: config.skills_dir.clone(),
                    dirs: config.skills_dirs.clone(),
                });
            *prompt.skills.try_lock().expect("fresh skill registry") = skills;
            let runtime = agent_module_skills::runtime::SkillsRuntime::with_registry(
                host,
                prompt.clone(),
                prompt.skills.clone(),
            );
            prompt.set_refresher(runtime.prompt.clone());
            prompt.set_capability_controller(runtime);
        }

        let module_host =
            std::sync::Arc::new(crate::modules::ModuleHost::new_without_skill_prompt());
        let agent = Self {
            model: Arc::new(crate::model_service::ModelService::new(provider, config)),
            tools: Arc::new(tools),
            prompt,
            trunk,
            instances,
            identity: groups::Identity::default(),
            egress: groups::EventEgress {
                sink: std::sync::RwLock::new(None),
                handle: tokio::sync::RwLock::new(None),
                bus: event_bus,
                timeline_projection: _timeline_projection,
                state_events: std::sync::RwLock::new(std::collections::HashMap::new()),
            },
            turns: groups::TurnState::new(MAX_CONCURRENT_REPLY_BRANCHES, cancel),
            instrumentation: groups::Instrumentation::default(),
            modules: groups::ModuleSubsystem::new(module_host),
            ports: groups::ModulePorts::unlinked(),
            manager: groups::ManagerLink::default(),
            background: BackgroundTasks::new(),
            retired: std::sync::atomic::AtomicBool::new(false),
        };
        // Spawn periodic identity eviction (every 5 minutes). Only stale
        // source labels are dropped; the trunk history is never evicted.
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(300));
            loop {
                tokio::select! {
                    _ = interval.tick() => eviction_trunk.evict_idle(),
                    _ = eviction_cancel.cancelled() => break,
                }
            }
        });
        agent
    }

    /// Graceful shutdown: stop background tasks and flush sessions to disk.
    ///
    /// 进程退出路径：先让在飞 turn 收尾（自更新重启不该切断正在生成的
    /// 回复），再统一停后台任务 + 最终保存。与人格退场（[`Self::retire`]）
    /// 共用 [`Self::drain_and_stop`]，区别只在"排不干净时是否仍写最终快照"。
    pub async fn shutdown(&self) {
        // Graceful drain: reject new work, let in-flight turns finish so a
        // self-update restart does not cut off an ongoing reply.
        self.turns.draining.store(true, Ordering::Release);
        self.emit(BackendEvent::Error {
            session_id: None,
            message: "Core 正在重启：等待当前回复完成…".into(),
        });
        // 真等待（watch 计数），不再 sleep 轮询猜"大概跑完了吧"（2026-11 C 复审）。
        let window = std::time::Duration::from_secs(SHUTDOWN_DRAIN_SECS);
        if let Err(left) = self.wait_inbound_turns_idle(window).await {
            tracing::warn!(
                team = ?self.team_id(),
                left,
                "shutdown drain window elapsed; in-flight turns still running"
            );
        }
        // 进程要退出了：数据比"绝对不与写者竞态"更重要，排不干净也写一次
        // （best-effort，异常都在 drain_and_stop 里告警）。
        if let Err(error) = self.drain_and_stop(FlushMode::BestEffort).await {
            tracing::warn!(team = ?self.team_id(), %error, "shutdown flush incomplete");
        }
        // 停过的一代不可再启动：迟到的 `start_background_tasks` 必须被拒绝，
        // 否则退出过程中会凭空多出一个写者。
        self.retired.store(true, Ordering::Release);
    }

    /// 停后台任务 → 等 turn 排空 → 最终保存（`shutdown` / `retire` 的共同收尾）。
    ///
    /// 顺序刻意是"先停写者、再等读者、最后写一次"：
    /// 1. 取消在飞 turn / 后台任务的令牌；
    /// 2. join 后台任务——**超时也 abort + join**，绝不让 JoinHandle 在 drop
    ///    时 detach（detach = 任务继续跑，最终保存和它赛跑）；
    /// 3. 真等所有登记/排队 turn 退出（含 commit / cleanup），不是 sleep 猜；
    /// 4. 以上都干净（或调用方接受 best-effort）之后才写最终快照。
    ///
    /// 返回 `Err` = 收尾**没有**完成：`FlushMode::Strict` 下最终快照不写
    /// （或写了但失败），由调用方保持"retirement 未完成"以禁止新一代重建。
    async fn drain_and_stop(&self, mode: FlushMode) -> Result<(), String> {
        self.cancel_all_inbound_turns();
        if let Ok(guard) = self.ports.subagent.read() {
            if let Some(runtime) = guard.as_ref() {
                runtime.store.cancel_all();
            }
        }
        self.turns.cancel.cancel();
        self.background.cancel.cancel();
        let background = self.join_background_tasks().await;
        let turns = self
            .wait_inbound_turns_idle(RETIRE_TURN_DRAIN_TIMEOUT)
            .await;
        // 严格模式（人格退场）：任何一处没停干净都不写最终快照——只要还有
        // 写者可能落在后面，写下去就是"旧快照后落地盖掉新数据"。
        if mode == FlushMode::Strict {
            if let Err(error) = &background {
                return Err(format!("后台任务未停干净，跳过最终保存：{error}"));
            }
            if let Err(left) = turns {
                return Err(format!("{left} 个 turn 在排空窗口内未退出，跳过最终保存"));
            }
        } else {
            if let Err(error) = &background {
                tracing::warn!(team = ?self.team_id(), %error, "background task did not stop");
            }
            if let Err(left) = turns {
                tracing::warn!(team = ?self.team_id(), left, "turns still running at flush");
            }
        }
        // 最终快照必须**带结果**（2026-11 跨组闭环）：旧接口 `save_now()`
        // 无论拒写（加载失败 / 陈旧快照 / 已有档未加载）还是 IO 失败
        // （锁/指纹/写 tmp/rename）都返回 `()`，Strict 退休会把"没写成"
        // 当成成功并放开重建屏障——重启后这段对话却不存在。
        match self.trunk.save_now_checked().await {
            Ok(()) => Ok(()),
            Err(error) if mode == FlushMode::Strict => Err(format!(
                "最终保存失败，retirement 未完成（rebuild stays blocked）：{error}"
            )),
            Err(error) => {
                // 进程退出（BestEffort）：数据比"绝对成功"更重要，已经尽力；
                // 失败只记日志，不阻断退出。
                tracing::warn!(
                    team = ?self.team_id(),
                    %error,
                    "final session save failed at shutdown"
                );
                Ok(())
            }
        }
    }

    /// join 全部已登记的后台任务（超时 → 显式 abort → 再 join）。
    ///
    /// `timeout(d, handle)` 在超时那一刻会**消费**句柄：直接 drop 等于 detach
    /// ——任务继续持有 `Arc<Agent>` 跑，最终保存与它竞态。所以这里对 `&mut`
    /// 句柄设超时，超时后 `abort()` 再等一次；仍不退出才算"真停不下来"
    /// （返回 Err，由调用方决定不写最终快照 / 保持 retirement 未完成）。
    async fn join_background_tasks(&self) -> Result<(), String> {
        let handles = self.background.take();
        let mut stuck = 0usize;
        for mut handle in handles {
            match tokio::time::timeout(BACKGROUND_JOIN_TIMEOUT, &mut handle).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) if error.is_cancelled() => {}
                Ok(Err(error)) => {
                    tracing::warn!(%error, team = ?self.team_id(), "background task ended abnormally")
                }
                Err(_) => {
                    tracing::warn!(
                        team = ?self.team_id(),
                        "background task did not stop in time; aborting and joining"
                    );
                    handle.abort();
                    match tokio::time::timeout(BACKGROUND_ABORT_JOIN_TIMEOUT, &mut handle).await {
                        Ok(_) => {}
                        Err(_) => stuck += 1,
                    }
                }
            }
        }
        if stuck == 0 {
            Ok(())
        } else {
            Err(format!("{stuck} 个后台任务 abort 后仍未退出"))
        }
    }

    // ── 生命周期（2026-11 C）───────────────────────────────────────────

    /// **同步**标记"这一代开始退场"：立刻不接新输入、后台任务收到取消。
    ///
    /// 供 `AgentManager` 在同步上下文里调用（`set_enabled` 是同步 API，
    /// 且当时正持有注册表写锁——绝不能在锁内 await）。真正的收尾
    /// （join 任务 + 等 turn 排空 + 最终保存）由 [`Self::finish_retire`]
    /// 异步完成。
    pub fn begin_retire(&self) {
        // 先置 retired 再取消：`try_register_inbound_turn` 的入口检查与入表
        // 复查都以它为准，顺序反了会漏掉"刚登记、令牌还没人取消"的 turn。
        self.retired.store(true, Ordering::Release);
        self.turns.draining.store(true, Ordering::Release);
        // 新的一轮入站消息在 draining 检查处被挡下；已在飞的由取消令牌停掉。
        self.cancel_all_inbound_turns();
        self.background.cancel.cancel();
        self.turns.cancel.cancel();
        tracing::info!(
            team = ?self.team_id(),
            "persona retiring: no new input, background tasks stopping"
        );
    }

    /// 异步收尾：停后台任务 → 等 turn 排空 → 最终保存。幂等（可重复调用）。
    ///
    /// 返回 `Err` = 没排干净（见 [`Self::drain_and_stop`]）：调用方必须把这次
    /// 退场视为**未完成**，继续禁止该 id 重建（否则新一代会和上一代的残留
    /// 写者 / 迟到 commit 互踩）。
    pub async fn finish_retire(&self) -> Result<(), String> {
        let result = self.drain_and_stop(FlushMode::Strict).await;
        match &result {
            Ok(()) => tracing::info!(
                team = ?self.team_id(),
                "persona retired: background stopped, turns drained, sessions flushed"
            ),
            Err(error) => tracing::error!(
                team = ?self.team_id(),
                %error,
                "persona retirement incomplete: final save skipped, rebuild stays blocked"
            ),
        }
        result
    }

    /// 退场一步到位（进程内的"禁用/删除"）；同步 + 异步两段合起来。
    ///
    /// 失败只记日志：调用点通常是进程收尾，已无补救动作（`finish_retire` 里
    /// 已经 error 级记录）。需要感知结果的调用方直接用 `begin/finish` 两段。
    pub async fn retire(&self) {
        self.begin_retire();
        let _ = self.finish_retire().await;
    }

    /// 是否已进入退场（禁用/删除/已 shutdown 之后不再接受任何新工作）。
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    /// 启动本代人格的**全部**后台任务（周期保存 + 模块热重载）。
    ///
    /// **唯一启动入口，且必须在"最终配置"之后调用**：构造
    /// （`RunningAgent::bound`）只负责把实例接起来，不替组合根决定"配置齐了
    /// 没有"。启动期由组合根在 `apply_capabilities` + `set_loop_runner` 之后
    /// 调用；运行期重建由 `process_commands` 在同样的"应用能力之后"调用
    /// （2026-11 C 复审）。
    ///
    /// **停止状态不可重启**：已退场的一代直接拒绝——退场后还有迟到路径来
    /// 启动任务，等于给最终保存再造一个写者。
    pub fn start_background_tasks(self: &Arc<Self>) {
        if self.is_retired() {
            tracing::warn!(
                team = ?self.team_id(),
                "refusing to start background tasks on a retired persona"
            );
            return;
        }
        self.start_session_save_task();
        let agent = Arc::clone(self);
        // 模块热重载要先读配置（async）；起它不需要阻塞调用方。
        // **句柄在拉起处就登记**：让模块重载任务自己登记的话，"还在读配置"
        // 的那一小段不在册——退场 `take()` 会漏 join，它随后可能挂载模块。
        let handle = tokio::spawn(async move { agent.run_module_reload_task().await });
        self.background.register(handle);
    }

    /// 已在册的后台任务数（测试用）。
    #[cfg(test)]
    pub(crate) fn background_task_count(&self) -> usize {
        self.background.len()
    }

    /// Set the TOML config file that `[agent]` changes are persisted to.
    ///
    /// 仅设置配置持久化路径（`ConfigStore::patch` 读写的 TOML）；
    /// 会话（trunk）持久化路径必须用 [`Self::set_session_persist_path`]
    /// 单独设置——两者文件格式不同（TOML vs JSON 事件溯源），
    /// 绝不可共用同一路径，否则 patch 读 JSON 会 TOML 解析失败。
    pub fn set_config_path(&self, path: impl Into<std::path::PathBuf>) {
        let p: std::path::PathBuf = path.into();
        self.set_config_store(echo_config::ConfigStore::new(p));
    }

    /// Attach a shared [`echo_config::ConfigStore`] for `[agent]` persistence.
    ///
    /// 只接管 TOML 配置持久化，不动会话路径（会话路径由
    /// [`Self::set_session_persist_path`] 独立设置）。Called once at startup —
    /// uses try_lock since no concurrent access exists yet.
    pub fn set_config_store(&self, store: echo_config::ConfigStore) {
        if let Ok(mut slot) = self.model.config_store.try_lock() {
            *slot = Some(store);
        } else {
            tracing::warn!("config store slot busy, ignoring set_config_store");
        }
    }

    /// 注入脱敏器（组合根装配期；`AgentBuilder::redactor` 调用）。
    ///
    /// 只写一次（装配期无并发）；重复调用以最后一次为准。
    pub(crate) fn set_redactor(&self, redactor: Arc<dyn echo_defs::sanitize::Redactor>) {
        if let Ok(mut slot) = self.instrumentation.redactor.write() {
            *slot = Some(redactor);
        } else {
            tracing::warn!("redactor slot poisoned, ignoring set_redactor");
        }
    }

    /// 当前脱敏器（未注入 / 锁中毒 = None，全部脱敏路径按透传处理）。
    pub(crate) fn redactor(&self) -> Option<Arc<dyn echo_defs::sanitize::Redactor>> {
        self.instrumentation
            .redactor
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// 注入指标存储（组合根装配期；`AgentBuilder::metrics` 调用）。
    ///
    /// 只写一次（装配期无并发）；重复调用以最后一次为准。
    pub(crate) fn set_metrics(&self, store: Arc<crate::metrics::MetricsStore>) {
        if let Ok(mut slot) = self.instrumentation.metrics.write() {
            *slot = Some(store);
        } else {
            tracing::warn!("metrics slot poisoned, ignoring set_metrics");
        }
    }

    /// 当前指标存储（未注入 / 锁中毒 = None，记录与查询路径按跳过处理）。
    pub(crate) fn metrics(&self) -> Option<Arc<crate::metrics::MetricsStore>> {
        self.instrumentation
            .metrics
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// 注入出口代理地址的**实时**来源（组合根装配期；`AgentBuilder::proxy_resolver`）。
    pub(crate) fn set_proxy_resolver(&self, resolver: crate::llm::ProxyResolver) {
        if let Ok(mut slot) = self.ports.proxy.write() {
            *slot = Some(resolver);
        } else {
            tracing::warn!("proxy resolver slot poisoned, ignoring set_proxy_resolver");
        }
    }

    /// 当前出口代理地址来源（未接线 / 锁中毒 = None）。
    pub(crate) fn proxy_resolver(&self) -> Option<crate::llm::ProxyResolver> {
        self.ports.proxy.read().ok().and_then(|slot| slot.clone())
    }

    /// 建一个 provider：**带上实时代理来源**。
    ///
    /// 所有宿主侧的 provider 构建都必须走这里（`rebuild_provider` / 会话
    /// profile 覆盖 / persona 应用 / 压缩备用出口 / 探活）。直接用
    /// `llm::create_provider(&cfg)` 会退回"只认快照"，也就是冷启动那条
    /// 403 路径（见 [`crate::llm::create_provider_with_lookup`]）。
    pub(crate) fn build_provider(
        &self,
        cfg: &crate::config::AgentConfig,
    ) -> Result<Box<dyn crate::llm::LlmProvider>, crate::llm::LlmError> {
        crate::llm::create_provider_with_lookup(cfg, self.proxy_resolver())
    }

    /// 文本脱敏：无脱敏器或未命中时返回原文副本。
    ///
    /// 性能：脱敏器内部为 Aho-Corasick 单遍扫描；未注入时仅一次锁读。
    pub(crate) fn redact_text(&self, text: &str) -> String {
        match self.redactor() {
            Some(redactor) => redactor.redact(text).text,
            None => text.to_string(),
        }
    }

    /// 带命中计数的脱敏（审计日志用）：返回（脱敏后文本，命中数）。
    pub(crate) fn redact_text_tracked(&self, text: &str) -> (String, usize) {
        match self.redactor() {
            Some(redactor) => {
                let report = redactor.redact(text);
                let count = report.hits.len();
                (report.text, count)
            }
            None => (text.to_string(), 0),
        }
    }

    /// Set the session (trunk) persistence path.
    ///
    /// 组合根按 persona 构造 `echo-sessions-{id}.json`（default 沿用
    /// `echo-sessions.json`）；与配置 TOML 分开，避免 JSON/TOML 互写。
    pub fn set_session_persist_path(&self, path: impl Into<std::path::PathBuf>) {
        self.trunk.set_persist_path(path);
    }

    /// Load persisted sessions from disk.
    pub async fn load_sessions(&self) -> usize {
        self.trunk.load_from_file().await
    }

    /// Spawn a periodic session save task.
    pub fn start_session_save_task(self: &Arc<Self>) {
        // 已退场的一代绝不再起写者（否则禁用后又被某个迟到路径启动）。
        // 检查放在**幂等闸之前**：退场后的一次拒绝不该把 `save_started`
        // 永久占住（否则"检查通过 → 恰好退场"那条竞态会顺带把闸门关上）。
        if self.is_retired() {
            tracing::warn!(
                team = ?self.team_id(),
                "refusing to start session save task on a retired persona"
            );
            return;
        }
        // 幂等（2026-11 C）：重复调用不会再起第二个写者。
        if self
            .background
            .save_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            tracing::debug!(team = ?self.team_id(), "session save task already running");
            return;
        }
        let agent = Arc::clone(self);
        // 本代后台任务的**独立**令牌（与在飞 turn 的取消分开）。
        let cancel = self.background.cancel.clone();
        let handle = tokio::spawn(async move {
            // 拉起与退场撞车时（令牌已取消）：一次都不写，避免与最终保存
            // 抢同一份快照。
            if cancel.is_cancelled() || agent.is_retired() {
                return;
            }
            // 本轮写操作的共享读锁（升级 pause 拿写锁）。只在本轮 tick 内持有，
            // 绝不跨空闲持有——否则升级永远等不到 writer pause。
            let writers = Arc::clone(&agent.turns.upgrade_writers);
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            let mut ticks: u64 = 0;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        // 等读锁也可能被 pause 挡住：同时等取消令牌，退场时能退出。
                        // guard 持有到本轮 save + probe（含可能的 emit）全部结束。
                        let _writers = tokio::select! {
                            guard = writers.read() => guard,
                            _ = cancel.cancelled() => break,
                        };
                        agent.trunk.maybe_save().await;
                        // 时间线探针（2026-10）：每 10 分钟采样一次时间线窗口
                        // 状态，供"面板历史无声消失"类事故定位——见
                        // `TrunkStore::probe_timeline`。
                        if ticks.is_multiple_of(20) {
                            agent.trunk.probe_timeline();
                        }
                        ticks += 1;
                    }
                    _ = cancel.cancelled() => break,
                }
            }
        });
        self.background.register(handle);
    }

    /// 热重载技能：合并发现「出厂层（skills_dirs）+ 用户层（skills_dir，
    /// 同名覆盖）」。传入的 `write_dir` 仅用于判断用户层是否存在（不存在
    /// 只意味着没有用户技能，出厂层仍照常加载）。
    pub(crate) async fn reload_skills(&self, _write_dir: &str) -> Result<bool, String> {
        if let Some(controller) = self.prompt.capability_controller() {
            controller.reload().await
        } else {
            Ok(false)
        }
    }

    /// Assign the team id and tag the trunk (sessions created later carry
    /// it in SessionInfo). Call once at boot before any message arrives.
    /// 注入共享 turn 驱动（agent-module-loop TurnRunner；组合根装配时调用）。
    pub fn set_loop_runner(&self, runner: std::sync::Arc<crate::runner::TurnRunner>) {
        if let Ok(mut slot) = self.turns.runner.try_write() {
            *slot = Some(runner);
        } else {
            tracing::warn!("loop runner slot busy, ignoring set_loop_runner");
        }
    }

    pub fn set_team_id(&self, team_id: Option<String>) {
        *self
            .identity
            .team_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = team_id.clone();
        self.trunk.set_team_id(team_id);
    }

    pub fn team_id(&self) -> Option<String> {
        self.identity
            .team_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 注入节点身份（组合根装配期；`AgentBuilder::node_identity` 调用）。
    ///
    /// 幂等覆盖（可在运行期重新注入，例如测试或多节点聚合场景切身份）——
    /// 与旧 kernel cell 的"首次生效"不同：那是全局槽位的约束，这里是实例
    /// 字段，后者更直观。
    pub fn set_node_identity(&self, identity: crate::NodeIdentity) {
        *self
            .identity
            .node_identity
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = identity;
    }

    /// 当前节点身份（未注入 = 全空）。
    pub fn node_identity(&self) -> crate::NodeIdentity {
        self.identity
            .node_identity
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 本 agent 与其它**已运行人格**的会话身份列表。
    ///
    /// ## 为什么跨人格
    ///
    /// 面板的会话切换器只显示当前 agent（按 `team_id` 过滤），但另外两处要看
    /// 全部：侧边栏标签的"会话还活着吗"判断，以及「当前会话」卡片。只回当前
    /// agent 会让它们把别的 agent 的会话误判成"已消失"。（2026-11 前这份逻辑
    /// 只存在于 `session_view_host::state_snapshot`，抽取到这里是为了让面板
    /// 服务的 `list` 与 `RequestState` 用**同一份**遍历，而不是各写一遍——
    /// 两份的字段口径迟早分叉。）
    ///
    /// ## 调用方负责先 `ensure_metadata()`
    ///
    /// 那是异步 IO（读落盘元信息），不能藏在同步方法里。没有它时
    /// `trunk.all()` 只回内存里已有的会话（重启后通常是空的）。
    pub fn collect_sessions(&self) -> Vec<crate::event::SessionInfo> {
        let mut out = Vec::new();
        let identity = self.node_identity();
        for session in self.trunk.all() {
            out.push(session_view_row(&session, &identity));
        }
        if let Some(manager) = self.registry() {
            for running in manager.all() {
                if running.agent.team_id() == self.team_id() {
                    continue; // 已由上方覆盖
                }
                let identity = running.agent.node_identity();
                for session in running.agent.trunk.all() {
                    out.push(session_view_row(&session, &identity));
                }
            }
        }
        out
    }

    /// 注入联邦出口集合（组合根装配期；`AgentBuilder::federation` 调用）。
    pub fn set_federation(&self, ports: std::sync::Arc<crate::federation::FederationPorts>) {
        *self
            .ports
            .federation
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = ports;
    }

    /// 当前联邦出口集合（未注入 = 全部为空，即联邦未接线）。
    pub fn federation(&self) -> std::sync::Arc<crate::federation::FederationPorts> {
        self.ports
            .federation
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Number of active sessions (for the Panel agent overview).
    pub fn session_count(&self) -> usize {
        self.trunk.all().len()
    }

    pub fn attach(&self, handle: Arc<BackendHandle>) {
        if let Ok(mut h) = self.egress.handle.try_write() {
            *h = Some(handle);
        } else {
            tracing::warn!("handle slot busy, ignoring attach");
        }
    }

    /// 进程级模块宿主（组合根注入；未注入时为该 agent 自带的空宿主，
    /// 便于单元测试）。
    /// 通用提示词刷新入口：本轮输入作为自由上下文交给 skills 模块。
    pub(crate) async fn refresh_prompt_contributions(&self, session_id: &str, content: &str) {
        let persona_system_skills = self
            .identity
            .capabilities
            .lock()
            .ok()
            .and_then(|cap| cap.as_ref().map(|c| c.system_skills.clone()))
            .unwrap_or_default();
        // 技能正文内联上限（2026-11 用量修复）：模块不知道宿主配置形状，
        // 由这里把生效值塞进自由上下文。`0` = 全部全文（旧行为）。
        let skill_inline_max_chars = self.model.config.read().await.skill_inline_max_chars;
        let refresher = self
            .prompt
            .refresher
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(refresher) = refresher {
            refresher.refresh(&serde_json::json!({
                "session_id": session_id, "content": content,
                "persona_system_skills": persona_system_skills,
                "skill_inline_max_chars": skill_inline_max_chars,
            }));
        }
    }

    pub fn attach_prompt_pipeline(
        &self,
        refresher: echo_defs::prompt::SharedPromptRefresher,
        controller: Arc<dyn echo_defs::prompt::NamedCapabilityController>,
    ) {
        self.prompt.set_refresher(refresher);
        self.prompt.set_capability_controller(controller);
    }

    pub fn prompt_store(&self) -> echo_defs::prompt::SharedPromptStore {
        self.prompt.clone()
    }

    pub fn module_host(&self) -> std::sync::Arc<crate::modules::ModuleHost> {
        self.modules
            .host
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| std::sync::Arc::new(crate::modules::ModuleHost::new()))
    }

    /// 注入共享的进程级模块宿主（组合根对每个 persona 调用一次）。
    pub fn set_module_host(&self, host: std::sync::Arc<crate::modules::ModuleHost>) {
        if let Ok(mut slot) = self.modules.host.write() {
            *slot = host;
        } else {
            tracing::warn!("module host slot busy, ignoring set_module_host");
        }
    }

    /// 注入**人格宿主适配器的注册者**（组合根在 `Arc::new(agent)` 之后调用）。
    ///
    /// 为什么不是 `Agent::new` 的入参：provider 要捕获 `Arc<Agent>`（四个
    /// `Agent*CommandHost` 都持有它），而 `new` 时还没有 `Arc`。
    ///
    /// 注入后该 agent 才会有**自己那层**模块作用域；未注入时条条命令走进程级
    /// （单测 / 裸装配的既有行为，不变）。
    pub fn set_persona_hosts(&self, provider: std::sync::Arc<crate::modules::PersonaHostProvider>) {
        if let Ok(mut slot) = self.modules.persona_hosts.write() {
            *slot = Some(provider);
        } else {
            tracing::warn!("persona_hosts slot busy, ignoring set_persona_hosts");
        }
    }

    /// 造一份"把本 agent 的四个宿主适配器注册进人格作用域"的提供者。
    ///
    /// `AgentBuilder` 在 `Arc::new(agent)` 之后自动调用
    /// [`Self::set_persona_hosts`] 注入它——组合根不需要记得做这件事，
    /// 也就不会出现"某条构造路径忘了注入 → 那个人的命令作用到了别人身上"。
    pub fn persona_host_provider(
        agent: &std::sync::Arc<Agent>,
    ) -> std::sync::Arc<crate::modules::PersonaHostProvider> {
        let agent = std::sync::Arc::clone(agent);
        std::sync::Arc::new(move |ctx: &std::sync::Arc<echo_context::Ctx>| {
            crate::agent::persona_hosts::provide(ctx, &agent)
        })
    }

    /// 取（必要时建立）本 agent 的模块作用域。
    ///
    /// 宿主需要的是「令牌 + 这一层怎么注册适配器」，而不是 `Agent` 本身——
    /// 见 `agent-module-host` 的 crate 文档。未注入 provider / 没有 team_id
    /// （进程级核心服务代理不属于任何人格）时返回 `None`，调用方回落进程级。
    pub fn ensure_persona_scope(&self) -> Option<std::sync::Arc<crate::modules::PersonaScope>> {
        let team_id = self.team_id()?;
        let provider = self.modules.persona_hosts.read().ok()?.clone()?;
        self.module_host()
            .persona_scope(&team_id, &self.modules.persona_key, provider.as_ref())
    }

    /// 注入全局禁用策略（组合根对每个 persona 调用一次）。
    pub fn set_global_policy(&self, policy: std::sync::Arc<GlobalPolicy>) {
        if let Ok(mut slot) = self.modules.global_policy.write() {
            *slot = Some(policy);
        } else {
            tracing::warn!("global policy slot busy, ignoring set_global_policy");
        }
    }

    /// 绑定兄弟 agent 的查询面（组合根 / `AgentManager::bound` 调用一次）。
    ///
    /// 收窄成 `&dyn AgentRegistry`：调用方传 `&AgentManager`（它实现了该 trait）
    /// 即可，而 `Agent` 侧不需要知道具体类型。
    pub fn set_registry(
        &self,
        registry: &std::sync::Arc<dyn crate::agent::registry::AgentRegistry>,
    ) {
        if let Ok(mut slot) = self.manager.registry.write() {
            *slot = Some(std::sync::Arc::downgrade(registry));
        } else {
            tracing::warn!("agent registry slot busy, ignoring set_registry");
        }
    }

    /// 技能注册表（`PromptService` 的素材来源）。
    ///
    /// 为什么暴露成方法而不是让调用方碰 `self.prompt.skills`：`prompt` 是
    /// `pub(crate)`，而**集成测试**（crate 外）要注册技能并断言启停效果。
    /// 这层访问器是它们唯一需要的入口。
    #[cfg(test)]
    pub fn skills(&self) -> &Arc<Mutex<SkillRegistry>> {
        &self.prompt.skills
    }

    /// 兄弟 agent 的查询面（未绑定 / 已被回收 = `None`）。
    ///
    /// **不要在新代码里用它**：直接用 [`Self::require_registry`]，让"未绑定"
    /// 变成显式错误而不是静默降级——这正是 2026-10-20 事故的教训
    /// （`None => {}` 让 Panel 收到空清单而日志里什么也没有）。
    pub fn registry(&self) -> Option<std::sync::Arc<dyn crate::agent::registry::AgentRegistry>> {
        let found = self
            .manager
            .registry
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(|weak| weak.upgrade()));
        if found.is_none()
            && !self
                .manager
                .warned
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                "agent has no registry bound; sibling lookup (TeamsList / command \
                 forwarding / cross-persona broadcast) will fail explicitly"
            );
        }
        found
    }

    /// 取查询面，未绑定即**明确错误**（fail-closed）。
    ///
    /// 与 [`Self::registry`] 的区别就是"失败时怎么办"：这里返回 `Err` 让调用方
    /// 必须处理（通常是回一条可见的 `Error` 事件），而不是 `if let Some(..)`
    /// 静默跳过。原 `manager()` 是后者，那让漏绑藏了很久。
    pub fn require_registry(
        &self,
    ) -> Result<std::sync::Arc<dyn crate::agent::registry::AgentRegistry>, String> {
        self.registry().ok_or_else(|| {
            "agent registry unavailable（该 agent 未被装入 AgentManager）".to_string()
        })
    }

    /// Shell 子系统句柄（见字段文档）。
    pub fn shell(&self) -> &agent_module_shell::ShellHandle {
        &self.ports.shell
    }

    /// 本 agent 的全局禁用策略（未注入 = None，调用方回退自身配置快照）。
    pub fn global_policy(&self) -> Option<std::sync::Arc<GlobalPolicy>> {
        self.modules
            .global_policy
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// 注入进程级事件汇聚点（组合根对每个 persona 调用一次）。
    /// 汇聚点优先于 `handle`：设置后 `emit` 只投递汇聚点，避免双投。
    pub fn attach_event_sink(&self, sink: EventSink) {
        if let Ok(mut slot) = self.egress.sink.write() {
            *slot = Some(sink);
        } else {
            tracing::warn!("event sink slot busy, ignoring attach_event_sink");
        }
    }

    /// 接线工作区状态镜像（`echo-agent.workspace` 模块推送的快照）。
    ///
    /// 与迁移前的 `set_workspace_store` 相比少了两条钩子：store 已经不在宿主
    /// 里了（模块自己拥有、自己落盘、自己发 `workspace.changed` 事件），宿主
    /// 只接收快照并跑会话子系统的那半段（确保通道 + 广播）。启动补注册仍然
    /// 需要——面板连上之前模块可能已经发过快照。
    pub fn set_workspace_mirror(
        self: &std::sync::Arc<Self>,
        mirror: std::sync::Arc<crate::agent::workspace_mirror::WorkspaceMirror>,
    ) {
        match self.ports.workspace_mirror.write() {
            Ok(mut slot) => *slot = Some(mirror),
            Err(_) => {
                tracing::warn!("workspace mirror slot busy, ignoring set_workspace_mirror");
                return;
            }
        }
        // 启动补注册：模块推送过的 active → 通道会话常驻（幂等）。
        self.ensure_workspace_channel_for_active();
    }

    /// 当前 persona 的工作区状态镜像（None = 模块未挂载）。
    pub fn workspace_mirror(
        &self,
    ) -> Option<std::sync::Arc<crate::agent::workspace_mirror::WorkspaceMirror>> {
        self.ports
            .workspace_mirror
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// 收下模块推来的工作区快照并跑完宿主的后半段（确保通道 + 广播）。
    ///
    /// 由组合根的模块事件桥在收到 `workspace.changed` 时调用；`spawn` 是因为
    /// 事件桥是同步闭包，而续接会话级 provider 需要 `await`。
    pub fn apply_workspace_snapshot(
        self: &std::sync::Arc<Self>,
        snapshot: crate::agent::workspace_mirror::WorkspaceSnapshot,
    ) {
        let Some(mirror) = self.workspace_mirror() else {
            return;
        };
        mirror.replace(snapshot);
        let agent = std::sync::Arc::clone(self);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                agent.workspace_after_change().await;
            });
        } else {
            tracing::debug!("no tokio runtime; workspace change broadcast skipped");
        }
    }

    /// Non-blocking poll for a frontend command (used by the command pump).
    pub fn try_recv_command(&self) -> Option<BackendCommand> {
        self.egress
            .handle
            .try_read()
            .ok()?
            .as_ref()
            .and_then(|h| h.try_recv_command())
    }

    /// Emit an event to subscribers (TUI, ...). No-op when unattached.
    ///
    /// The event is broadcast through the [`EventBus`](echo_context::EventBus) first (observe mode):
    /// the timeline projector and any other listeners consume it before the
    /// frontend hand-off, so the persisted display timeline and the wire both
    /// derive from the same emission.
    /// 提取一个可克隆、`'static` 的事件出口（联邦命令处理器等需跨
    /// await 边界发事件的调用方使用；语义与 `emit` 完全一致——
    /// annotate_team + 总线 + 汇聚点）。
    pub fn emit_handle(&self) -> std::sync::Arc<dyn Fn(BackendEvent) + Send + Sync> {
        // 安全前提：Agent 本身以 Arc 持有于进程级（supervisor/manager），
        // 其生命周期 ≥ 任何借用它的命令处理。在创建时快照出口。
        let bus = self.egress.bus.clone();
        let sink = self.egress.sink.read().ok().and_then(|g| g.clone());
        let handle = self.egress.handle.try_read().ok().and_then(|g| g.clone());
        // 模块事件出口的快照（与 bus/sink 同口径：创建时快照，避免跨 await
        // 边界持锁）。`None` = 当时未注入宿主。
        let host_handle = self.modules.host.read().ok().map(|g| g.clone());
        let team = self.team_id();
        std::sync::Arc::new(move |event| {
            // 与 emit 同口径（2026-10 修复）：此前本路径绕过 annotate_team
            // 且留了 `let _ = &team` 死代码——经它发射的事件若携带会话归属
            // 会静默漏标 team（Panel 按 team 过滤时串显）。现共享
            // annotate_team_for（team 快照于创建时，与 sink/handle 一致）。
            let event = Self::annotate_team_for(event, team.clone());
            if let Some(host) = host_handle.as_ref() {
                if host.has_event_subscribers() {
                    host.deliver_backend_event(&event);
                }
            }
            bus.emit_sync(event.clone(), echo_context::DispatchMode::Observe);
            if let Some(sink) = &sink {
                sink(event);
                return;
            }
            if let Some(h) = &handle {
                h.emit(event);
            }
        })
    }

    pub fn emit(&self, event: BackendEvent) {
        // 中心化注入 team_id：多 team 场景下 Panel 需要知道事件归属哪个
        // team，才能过滤实时消息（避免串线）。
        let event = self.annotate_team(event);
        self.deliver_event_to_modules(&event);
        self.egress
            .bus
            .emit_sync(event.clone(), echo_context::DispatchMode::Observe);
        // 汇聚点优先：组合根把所有 persona 都接到同一个进程级汇聚点，
        // 「谁挂到 Panel」不再取决于是否为默认人格。
        if let Some(sink) = self.egress.sink.read().ok().and_then(|g| g.clone()) {
            sink(event);
            return;
        }
        if let Some(h) = self
            .egress
            .handle
            .try_read()
            .ok()
            .as_ref()
            .and_then(|g| g.as_ref())
        {
            h.emit(event);
        }
    }

    /// 把一条领域事件投给订阅了它的已挂载模块（echo-fabric-arch v0.7 事件通道）。
    ///
    /// **热路径**：`emit` 会被流式正文逐 token 调用，所以门槛是
    /// `has_event_subscribers()`——**一次原子 load**，无人订阅就立刻返回。
    /// 当前所有部署都属这一类（没有任何内置模块声明 `subscribed_events`），
    /// 因此这次接线不增加可测开销；有人订阅才继续走名字判定与序列化
    /// （三层保护见 `ModuleHost::deliver_backend_event`）。
    ///
    /// 为什么 `emit` 与 `emit_handle` **都**调它：两条都是"事件出口"
    /// （后者给联邦命令处理器这类跨 await 的调用方）。只在一条上投递，会让
    /// "模块能看到哪些事件"取决于 Core 内部走了哪条路——那种不一致没法从
    /// 模块侧解释。
    fn deliver_event_to_modules(&self, event: &BackendEvent) {
        let host = self.module_host();
        if host.has_event_subscribers() {
            host.deliver_backend_event(event);
        }
    }

    /// 为携带 session 的实时事件标注 team_id（本 agent 的 team id）。
    fn annotate_team(&self, event: BackendEvent) -> BackendEvent {
        Self::annotate_team_for(event, self.team_id())
    }

    /// 把 `team_id` 标注进带会话归属的事件变体（emit 与 emit_handle
    /// 共用；2026-10：emit_handle 此前绕过标注且有死代码）。
    fn annotate_team_for(event: BackendEvent, team_id: Option<String>) -> BackendEvent {
        match event {
            BackendEvent::MessageReceived {
                session_id,
                instance_name,
                platform,
                user_id,
                user_name,
                channel,
                group_name,
                content,
                images,
                files,
                timestamp,
                received_at_ms,
                message_sequence,
                ..
            } => BackendEvent::MessageReceived {
                session_id,
                instance_name,
                platform,
                user_id,
                user_name,
                channel,
                group_name,
                content,
                images,
                files,
                timestamp,
                received_at_ms,
                message_sequence,
                team_id,
            },
            BackendEvent::AgentOutput {
                session_id,
                content,
                branch_id,
                ..
            } => BackendEvent::AgentOutput {
                session_id,
                team_id,
                content,
                branch_id,
            },
            BackendEvent::ToolCall {
                session_id,
                tool_name,
                arguments,
                tool_call_id,
                branch_id,
                started_at_ms,
                ..
            } => BackendEvent::ToolCall {
                session_id,
                team_id,
                tool_name,
                arguments,
                tool_call_id,
                branch_id,
                started_at_ms,
            },
            BackendEvent::ToolResult {
                session_id,
                tool_name,
                result,
                tool_call_id,
                timed_out,
                branch_id,
                elapsed_ms,
                ..
            } => BackendEvent::ToolResult {
                session_id,
                team_id,
                tool_name,
                result,
                tool_call_id,
                timed_out,
                branch_id,
                elapsed_ms,
            },
            BackendEvent::AgentThinking { session_id, .. } => BackendEvent::AgentThinking {
                session_id,
                team_id,
            },
            BackendEvent::AgentReasoning {
                session_id,
                branch_id,
                content,
                ..
            } => BackendEvent::AgentReasoning {
                session_id,
                team_id,
                branch_id,
                content,
            },
            BackendEvent::AgentContentDelta {
                session_id,
                branch_id,
                delta,
                ..
            } => BackendEvent::AgentContentDelta {
                session_id,
                team_id,
                branch_id,
                delta,
            },
            BackendEvent::AgentReasoningDelta {
                session_id,
                branch_id,
                delta,
                ..
            } => BackendEvent::AgentReasoningDelta {
                session_id,
                team_id,
                branch_id,
                delta,
            },
            BackendEvent::AgentNarration {
                session_id,
                branch_id,
                content,
                timestamp,
                ..
            } => BackendEvent::AgentNarration {
                session_id,
                team_id,
                branch_id,
                content,
                timestamp,
            },
            BackendEvent::SubagentStarted {
                session_id,
                subagent_id,
                task,
                profile,
                model,
                ..
            } => BackendEvent::SubagentStarted {
                session_id,
                subagent_id,
                task,
                profile,
                model,
                team_id,
            },
            BackendEvent::SubagentCompleted {
                session_id,
                subagent_id,
                success,
                ..
            } => BackendEvent::SubagentCompleted {
                session_id,
                subagent_id,
                success,
                team_id,
            },
            other => other,
        }
    }

    fn emit_reasoning(&self, session_id: &str, branch_id: &str, reasoning: &Option<String>) {
        if let Some(content) = reasoning
            .as_deref()
            .filter(|content| !content.trim().is_empty())
        {
            // 落 durable 事件（2026-10 根治）：推理进事件日志后，显示历史
            // 派生才与实时投影同形状（推理与工具调用真实交错），前端不再
            // 需要为推理走"只存在于实时窗口"的特殊路径。
            //
            // 模型不可见：`project_messages` 跳过该变体（见 derive.rs）。
            // 时间在此定格——派生条目与实时 timeline 条目据此对齐。
            //
            // 落盘上限见 [`MAX_REASONING_EVENT_CHARS`]：单步推理异常长时截断，
            // 否则事件日志（整份 JSON、30s 一次整体重写）会被少数几步撑爆。
            self.trunk
                .append_event(echo_session::SessionEvent::Reasoning(
                    echo_session::event::ReasoningEvent {
                        content: cap_reasoning_for_log(content),
                        timestamp: chrono::Utc::now().timestamp(),
                        session: Some(session_id.to_string()),
                    },
                ));
            self.emit(BackendEvent::AgentReasoning {
                session_id: session_id.to_string(),
                team_id: None, // 由 annotate_team 统一注入
                branch_id: branch_id.to_string(),
                content: content.to_string(),
            });
        }
    }

    /// 一步的中间叙述（同一步里模型既输出正文又发起工具调用时的正文）：
    /// 落 durable 事件（`SessionEvent::Narration`）+ 发 `AgentNarration` 终值。
    ///
    /// 为什么两侧都要（2026-12 根治）：
    /// - 实时：`AgentContentDelta` 的流式行要靠 `AgentNarration` 对账收敛
    ///   （与 `AgentOutput` 同构）；`ToolCall` 到达时该行已收尾、不再被冻结；
    /// - 刷新后：事件日志派生的显示历史（`history.rs`）与时间线投影
    ///   （`timeline.rs`）都要有这一条——否则叙述只活在实时窗口，刷新后
    ///   气泡消失、原先被它隔开的工作行连成大组并被 `WorkRunGroup` 折叠，
    ///   看上去像「输出被隐藏」。
    ///
    /// 模型不可见：`project_messages` 跳过该变体（见 derive.rs）。
    /// 时间在此定格——派生条目与实时 timeline 条目据此对齐。
    fn emit_narration(&self, session_id: &str, branch_id: &str, content: &str) {
        if content.trim().is_empty() {
            return;
        }
        let timestamp = chrono::Utc::now().timestamp();
        self.trunk
            .append_event(echo_session::SessionEvent::Narration(
                echo_session::event::NarrationEvent {
                    content: content.to_string(),
                    timestamp,
                    session: Some(session_id.to_string()),
                },
            ));
        self.emit(BackendEvent::AgentNarration {
            session_id: session_id.to_string(),
            team_id: None, // 由 annotate_team 统一注入
            branch_id: branch_id.to_string(),
            content: content.to_string(),
            timestamp,
        });
    }

    pub async fn active_model(&self) -> String {
        let model = self.model.active_model.read().await.clone();
        if model.is_empty() {
            self.model.provider.read().await.default_model().to_string()
        } else {
            model
        }
    }

    /// 会话级 provider 解析（2026-10 会话粒度模型）：有覆盖 → 专用
    /// provider；无覆盖 → persona 级（`self.model.provider`）。
    ///
    /// 覆盖的 provider 在首次使用时按 profile 惰性构建（含计量 + 脱敏
    /// 装饰器）；构建失败时回退 persona 级（记日志，不中断 turn）。
    ///
    /// 请求模型必须经 [`Self::session_model`] **成对**解析——覆盖 provider
    /// 是其 profile 构建的（模型可能不同），两者不一致会打到覆盖端点报
    /// model_not_found（2026-10 用户报障）。
    pub async fn resolve_session_provider(&self, session_id: &str) -> Arc<dyn LlmProvider> {
        // 快路径：已缓存的覆盖直接命中。
        if let Some(entry) = self.model.session_providers.get(session_id) {
            return Arc::clone(&entry.1);
        }
        // 中路径：持久化表里有覆盖但还没构建 provider（进程刚起来，或该会话
        // 第一次被用到）→ 补建。这是**跨重启生效**的关键一步：没有它，重启后
        // 所有非工作区会话都会静默回落成 persona 配置。
        if self.model.session_api.profile(session_id).is_some() {
            self.ensure_session_override(session_id).await;
            if let Some(entry) = self.model.session_providers.get(session_id) {
                return Arc::clone(&entry.1);
            }
        }
        // 慢路径：无覆盖 → 跟随 persona 级。
        Arc::clone(&*self.model.provider.read().await)
    }

    /// 会话级模型解析（与 [`Self::resolve_session_provider`] **成对**使用）：
    /// 有覆盖 → 覆盖 provider 的 profile 模型；无覆盖 → persona 级
    /// `active_model`。
    ///
    /// 请求模型与 provider 必须同源——覆盖 provider 是其 profile 构建的，
    /// 模型可能不同；若请求仍用 persona active_model，覆盖端点会按该模型
    /// 报错（2026-10 用户报障：uuapi 返回 404 model_not_found
    /// "deepseek-v4-flash is not supported"，而该会话的 profile 模型是
    /// gemini-4-argon）。
    pub async fn session_model(&self, session_id: &str) -> String {
        if let Some(entry) = self.model.session_providers.get(session_id) {
            return entry.1.default_model().to_string();
        }
        // 与 `resolve_session_provider` **成对**：它恢复覆盖后这里必须看到同一个
        // provider，否则请求会打到"覆盖 provider + persona 模型"的组合上（2026-10
        // 的 404 model_not_found 就是这么来的）。两者共用同一条惰性恢复路径。
        if self.model.session_api.profile(session_id).is_some() {
            self.ensure_session_override(session_id).await;
            if let Some(entry) = self.model.session_providers.get(session_id) {
                return entry.1.default_model().to_string();
            }
        }
        self.active_model().await
    }

    /// 一轮对话使用的完整模型路由（Provider + 模型名）。
    ///
    /// 必须在 turn 开始时**一次解析并绑定**：Provider 和模型如果分别在"每 step
    /// 请求"与"turn 开始"解析，用户在工具执行期间切换 API 就会出现
    /// 新 Provider + 旧模型（或反过来的）错配。返回后本轮内不再重读路由。
    pub async fn resolve_session_route(
        &self,
        session_id: &str,
    ) -> (Arc<dyn LlmProvider>, String) {
        if let Some(entry) = self.model.session_providers.get(session_id) {
            return (
                Arc::clone(&entry.1),
                entry.1.default_model().to_string(),
            );
        }
        if self.model.session_api.profile(session_id).is_some() {
            self.ensure_session_override(session_id).await;
            if let Some(entry) = self.model.session_providers.get(session_id) {
                return (
                    Arc::clone(&entry.1),
                    entry.1.default_model().to_string(),
                );
            }
        }
        (
            Arc::clone(&*self.model.provider.read().await),
            self.active_model().await,
        )
    }

    /// 设置/清除会话级 provider 覆盖（管理命令入口）。
    /// `profile_name` 空串 = 清除覆盖（回到跟随 persona 级）；非空 =
    /// 按全局供应商池构建该 profile 的 provider 并缓存。构建失败时
    /// 返回 false（旧覆盖/无覆盖保持）。
    pub async fn set_session_provider(&self, session_id: &str, profile_name: &str) -> bool {
        if profile_name.is_empty() {
            self.model.session_providers.remove(session_id);
            self.model.session_provider_locks.remove(session_id);
            // **显式继承**，不是删除（2026-12 单一权威改造）。
            //
            // 删除会让这条会话回到"从未设过"态，而工作区对话文档里的旧
            // `api_profile` 正是靠"从未设过"才允许迁入——用户点了「跟随
            // agent 默认」，下一次工作区变更就把旧值搬回来了。留下一条
            // `profile: None` 的条目同时满足两件事：重启后不回退（落盘），
            // 迁移不许复活（判定见 `adopt_workspace_api_profile`）。
            self.model.session_api.set_explicit_inherit(session_id);
            return true;
        }
        // 构建锁：同一会话的并发 set 串行（防重复构建）。
        let lock = self
            .model
            .session_provider_locks
            .entry(session_id.to_string())
            .or_insert_with(|| tokio::sync::Mutex::new(()));
        let _guard = lock.lock().await;
        if let Some(entry) = self.model.session_providers.get(session_id) {
            if entry.0 == profile_name {
                return true; // 已是目标 profile
            }
        }
        // 供应商池以共享 ConfigStore（core.toml）为首选事实源：本 agent
        // （persona）持有的配置克隆可能落后于管理面——管理面新增的
        // profile 在 persona 快照里不存在，直接读本快照会误报
        // "profile not found"（2026-10 用户报障）。读不到时回退本快照。
        let mut config = self.model.config.read().await.clone();
        config.api_profiles = self.api_pool_snapshot().await;
        let probe = match crate::agent::api_admin::resolve_probe_config(&config, profile_name) {
            Ok(p) => p,
            Err(message) => {
                // 2026-10 scope audit: a failed switch is a receipt, not a turn
                // error. `Error{session_id}` makes the panel freeze that
                // session's streaming rows; the running turn still uses the old
                // provider, so nothing is actually broken.
                self.emit(BackendEvent::Notice {
                    team_id: self.team_id(),
                    session_id: Some(session_id.to_string()),
                    ok: false,
                    message: format!("session profile resolve failed: {message}"),
                });
                return false;
            }
        };
        // 计量归属：profile 名（与全局/persona 级同口径）。
        let provider = match self.build_provider(&probe) {
            Ok(p) => Arc::from(p),
            Err(e) => {
                self.emit(BackendEvent::Notice {
                    team_id: self.team_id(),
                    session_id: Some(session_id.to_string()),
                    ok: false,
                    message: format!("session profile provider build failed: {e}"),
                });
                return false;
            }
        };
        let provider = match self.metrics() {
            Some(store) => crate::llm::wrap_metering(provider, store, profile_name.to_string()),
            None => provider,
        };
        let provider = match self.redactor() {
            Some(redactor) => crate::llm::wrap_redacting(provider, redactor),
            None => provider,
        };
        // 安全：登记该 profile 的密钥（幂等）。
        self.register_config_secrets(&probe);
        self.model
            .session_providers
            .insert(session_id.to_string(), (profile_name.to_string(), provider));
        // 持久化放在**构建成功之后**：写进文件的必须是能解析的 profile，
        // 否则下次启动会反复报 profile not found（2026-10 用户报障）。
        self.model.session_api.set(session_id, profile_name);
        true
    }

    /// 从工作区对话文档**采纳**会话级 API 覆盖（单向迁移，2026-12）。
    ///
    /// ## 为什么需要它
    ///
    /// 覆盖有两处载体：Core 的 `SessionApiStore`（所有通道）与 workspace 模块
    /// 对话文档里的 `api_profile`（只有工作区通道，Panel 的 JSON 编辑与 ProDoc
    /// 视图会读它）。两处并列就是两份真相，任一方写回都能覆盖另一方——2026-12
    /// 用户报障就是这个形态。
    ///
    /// ## 规则（单向，不可逆）
    ///
    /// | store 里 | 文档里 | 动作 |
    /// |---|---|---|
    /// | 有条目（profile 或显式继承） | 任意 | **以 store 为准**，不动 |
    /// | 无条目 | 有 profile | 迁入 store（`origin = migrated`） |
    /// | 无条目 | 无 | **什么都不做**（旧实现在这里清除覆盖——正是根因） |
    ///
    /// "无条目 + 文档无值"不清除，是因为"没意见"不等于"要清除"：文档没值
    /// 可能只是这次快照没带、模块还没落盘，或用户在别的通道设过。清除只能由
    /// 用户的显式动作（`ClearSessionApi` / 删除对话）触发。
    ///
    /// 迁移建 provider 与 `set_session_provider` 同路径，失败时留给下次——
    /// 这只是一次采纳，不该让工作区变更报错。
    pub(crate) async fn adopt_workspace_api_profile(
        &self,
        session_id: &str,
        profile: Option<&str>,
    ) -> bool {
        // store 已有决定 → 不碰（含显式继承：用户手点的"跟随"优先于文档旧值）。
        if self.model.session_api.override_of(session_id).is_some() {
            return false;
        }
        let Some(profile) = profile.map(str::trim).filter(|p| !p.is_empty()) else {
            return false;
        };
        if !self.set_session_provider(session_id, profile).await {
            tracing::warn!(
                session = %session_id,
                %profile,
                "工作区对话的 API 覆盖无法解析，本次不采纳（会话回落到 agent 默认）"
            );
            return false;
        }
        // 标记出处：`set_session_provider` 写的是 `origin = user`，这里改成
        // `migrated`，便于排障时区分"谁设的"。
        let changed = self.model.session_api.set_migrated(session_id, profile);
        tracing::info!(
            session = %session_id,
            %profile,
            changed,
            "工作区对话的 API 覆盖已迁入会话级存储（此后 store 是唯一权威）"
        );
        true
    }

    ///
    /// ## 为什么惰性而不是启动时全量恢复
    ///
    /// 恢复一条覆盖要按 profile 构建 provider（读配置、建 HTTP 客户端）。启动期
    /// 做全量恢复有两个问题：那时 `api_pool`（共享 ConfigStore）可能还没就绪，
    /// 会把能解析的 profile 误判成"不存在"；而绝大多数会话在本次进程生命周期
    /// 里根本不会被用到。惰性恢复把成本摊到真正需要的那一次。
    ///
    /// ## 失败时**不删除**持久化条目（2026-12 修正）
    ///
    /// 旧实现在这里 `session_api.remove(session_id)` 并落盘。那次"删除"把两种
    /// 情况混为一谈：
    ///
    /// | 情况 | 该不该清掉用户的选择 |
    /// |---|---|
    /// | profile 真被删了 / 改名了 | 该（但删除 profile 的路径已经在清，见 [`Self::drop_session_providers_of`]） |
    /// | 构建暂时失败（代理未就绪、池还没加载、端点网络不通） | **不该** |
    ///
    /// 第二类会让"一次网络故障"变成"用户的会话级选择永久消失"，而用户在面板
    /// 上看到的正是"刷新后自己切回默认了"（2026-12 用户报障的形态之一）。
    /// 现在条目保留，下次真正用到该会话时重试；失败只在**首次**告警（见
    /// `ModelService::session_override_failures`），避免每个 turn 刷屏。
    pub async fn ensure_session_override(&self, session_id: &str) {
        if self.model.session_providers.contains_key(session_id) {
            return;
        }
        let Some(profile) = self.model.session_api.profile(session_id) else {
            return;
        };
        if self.set_session_provider(session_id, &profile).await {
            self.model.session_override_failures.remove(session_id);
            return;
        }
        if self
            .model
            .session_override_failures
            .insert(session_id.to_string(), ())
            .is_none()
        {
            tracing::warn!(
                session = %session_id,
                profile = %profile,
                "会话级 API 覆盖暂时无法构建（保留持久化条目，下次使用时重试）"
            );
            // 不静默跨供应商：保留用户选择，但明确告知本次已回退到 Agent 默认。
            self.emit(BackendEvent::Notice {
                team_id: self.team_id(),
                session_id: Some(session_id.to_string()),
                ok: false,
                message: format!(
                    "会话指定的模型「{profile}」暂时不可用，本次已回退 Agent 默认配置；选择已保留，将在下次重试"
                ),
            });
        }
    }

    /// 本 agent 的会话级覆盖（自己的内存表）。
    pub fn session_api_overrides(
        &self,
    ) -> Vec<agent_module_management::protocol::SessionApiOverrideEntry> {
        self.model.session_api.snapshot()
    }

    /// **全进程**的会话级覆盖：本 agent + 全部在案人格（含未运行）。
    ///
    /// `SessionApiOverrides` 事件在 Panel 侧是「整体替换」语义（某会话不再出现
    /// = 它已经没有覆盖），所以载荷必须是**全量**的。只发自己那一份时，处理
    /// `RequestState` 的 agent 若碰巧没有任何覆盖，面板刷新就会把整张表替成空
    /// ——「换完会话模型一刷新就变回去」（2026-11 用户报障）。
    ///
    /// ## 为什么未运行的人格也要读盘
    ///
    /// 只枚举 `registry().all()`（运行中）时，一个人格退休后它的覆盖就从事件里
    /// 消失，而**持久化文件还在**（`echo-session-api-{persona}.json`，下次该会话
    /// 被唤醒时 Core 会照它路由）。结果是"面板显示跟随 persona、实际走覆盖"
    /// ——又一处显示与路由不一致（2026-11 用户报障的形态之一）。这里对有配置
    /// 但没在跑的人格直接读旁路文件，与路由的持久化同源。
    ///
    /// 只读**在案**人格（`infos()`）：已删除人格残留的文件不参与，否则死会话
    /// 的覆盖会被永久下发。
    pub async fn all_session_api_overrides(
        &self,
    ) -> Vec<agent_module_management::protocol::SessionApiOverrideEntry> {
        let mut slices = vec![(
            self.team_id().unwrap_or_else(|| "__core".into()),
            self.session_api_overrides(),
        )];
        let Some(mgr) = self.registry() else {
            return crate::agent::session_api_store::merge_overrides(slices);
        };
        let running = mgr.all();
        for entry in &running {
            if entry.agent.team_id() == self.team_id() {
                continue; // 已由上面覆盖
            }
            slices.push((entry.id.clone(), entry.agent.session_api_overrides()));
        }
        if let Some(dir) = self.session_api_dir().await {
            for info in mgr.infos() {
                if running.iter().any(|entry| entry.id == info.id) {
                    continue; // 运行中：内存表是本次进程的最新决定
                }
                let file = dir.join(format!("echo-session-api-{}.json", info.id));
                slices.push((
                    info.id.clone(),
                    crate::agent::session_api_store::read_override_file(&file),
                ));
            }
        }
        crate::agent::session_api_store::merge_overrides(slices)
    }

    /// 会话级覆盖旁路文件所在目录（与 `echo-session-api-{persona}.json` 同目录）。
    ///
    /// 首选共享配置目录（`core.toml` 的父目录）——组合根就是这么派生的；读不到
    /// 时退回本 agent 自己挂的路径。都没有（测试 / 纯内存）→ `None`。
    async fn session_api_dir(&self) -> Option<std::path::PathBuf> {
        if let Some(store) = self.model.config_store.lock().await.clone() {
            if let Some(dir) = store.path().parent() {
                return Some(dir.to_path_buf());
            }
        }
        self.model
            .session_api
            .path()
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
    }

    /// 装配期注入覆盖的持久化文件（不注入 = 纯内存）。
    pub fn set_session_api_path(&self, path: impl Into<std::path::PathBuf>) {
        self.model.session_api.attach(path);
    }

    /// API profile 改名传播（2026-10）：把会话级覆盖表里引用 `from` 的条目
    /// 重绑到 `to`——经 [`Self::set_session_provider`] 重建 provider（计量
    /// 归属名在构建时烘焙，必须重建而非改字符串）。返回成功重绑的会话数。
    ///
    /// 覆盖既有已缓存的 `session_providers`，也有尚未加载的持久化条目
    /// （`session_api`）；只扫内存表会让重启前没被用到的会话在改名后仍引用
    /// 旧名。`profile:model` 的模型段原样保留。
    pub(crate) async fn rebind_session_providers(&self, from: &str, to: &str) -> usize {
        let mut targets: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for entry in self.model.session_api.snapshot() {
            if entry.profile.trim().is_empty() {
                continue;
            }
            let (name, model) = echo_defs::api_profile::parse_ref(&entry.profile);
            if name == from {
                let target = match model {
                    Some(model) => format!("{to}:{model}"),
                    None => to.to_string(),
                };
                targets.insert(entry.session_id, target);
            }
        }
        for entry in self.model.session_providers.iter() {
            let (name, model) = echo_defs::api_profile::parse_ref(&entry.value().0);
            if name == from {
                let target = match model {
                    Some(model) => format!("{to}:{model}"),
                    None => to.to_string(),
                };
                targets.entry(entry.key().clone()).or_insert(target);
            }
        }
        let mut rebound = 0usize;
        for (sid, target) in targets {
            if self.set_session_provider(&sid, &target).await {
                rebound += 1;
                tracing::info!(session = %sid, %from, %to, "session API override rebound after rename");
            } else {
                // 构建失败不等于用户取消选择：保留改写后的引用，下次惰性重试。
                self.model.session_providers.remove(&sid);
                self.model.session_provider_locks.remove(&sid);
                self.model.session_api.set(&sid, &target);
                tracing::warn!(session = %sid, %from, %to, "session API override rebind deferred (rebuild failed)");
            }
        }
        rebound
    }

    /// Drop session-level API overrides that point at a deleted profile
    /// (2026-10 scope audit).
    ///
    /// Pairs with [`Self::rebind_session_providers`]: a rename rebinds, a
    /// delete must clear — otherwise the session keeps resolving a profile
    /// that no longer exists ("会话 X 切换 API 失败" on every request) even
    /// though the user deleted it. The persisted workspace-conversation
    /// `api_profile` is cleared too, so a restart cannot resurrect it.
    pub(crate) async fn drop_session_providers_of(
        self: &std::sync::Arc<Self>,
        profile: &str,
    ) -> usize {
        let mut sids: std::collections::BTreeSet<String> = self
            .model
            .session_providers
            .iter()
            .filter(|entry| echo_defs::api_profile::parse_ref(&entry.value().0).0 == profile)
            .map(|entry| entry.key().clone())
            .collect();
        // 尚未构建缓存、只在持久化表里的覆盖同样必须处理；否则重启后还会
        // 解析已删除的 profile，面板也会一直显示悬空引用。
        for entry in self.model.session_api.snapshot() {
            if !entry.profile.trim().is_empty()
                && echo_defs::api_profile::parse_ref(&entry.profile).0 == profile
            {
                sids.insert(entry.session_id);
            }
        }
        let mut dropped = 0usize;
        for sid in sids {
            self.model.session_providers.remove(&sid);
            self.model.session_provider_locks.remove(&sid);
            // 持久化表也要清：只清内存会让旁路文件继续引用这个已经不存在的
            // profile——重启后惰性恢复解析失败、丢弃，面板则在本进程内一直显示
            // 一个悬空覆盖（`profileMissing` 兜底提示"回落顶层默认"，但仍会
            // 出现在选择器里）。
            self.model.session_api.remove(&sid);
            self.persist_session_api_profile(&sid, None);
            dropped += 1;
            tracing::info!(session = %sid, %profile, "session API override dropped after profile delete");
        }
        dropped
    }

    pub async fn set_model(&self, model: String) {
        *self.model.active_model.write().await = model;
    }

    /// 同步版 [`Self::set_model`]：供组合根启动期（make_agent 为同步闭包）调用。
    pub fn set_model_now(&self, model: String) {
        if let Ok(mut slot) = self.model.active_model.try_write() {
            *slot = model;
        }
    }

    /// 工作区会话（workspace 模块）注入提示词的文本：模块对该 persona 启用
    /// 且存在激活会话时返回 Some（名称 + 工作目录清单），否则 None。
    /// 构建系统提示词块（无输入相关区块的代表性构建，供 `/context` 在无
    /// 最近 turn 时回退使用）。
    async fn build_prompt_blocks(&self) -> Vec<PromptBlock> {
        let base = self.model.config.read().await.system_prompt.clone();
        // 没有指定会话 → 上下文为空。模块负责决定"空上下文下有没有内容"
        // （如工作区模块在无 active 会话时不贡献块）。
        let module_blocks = self.collect_module_text_blocks("", "").await;
        crate::agent::prompt::build_prompt_blocks(
            &base,
            None,
            &module_blocks,
            self.prompt.contributed_blocks(),
        )
        .await
    }

    /// 收集模块贡献的文本块，上下文带**本次 turn 的会话 id 与人格 id**。
    ///
    /// 为什么这两个键：`Contribution::Text` 的 `text_block_content` 会拿到它们
    /// （框架只透传，不解释）。`session_id` 让模块按会话给不同文本——这正是
    /// 2026-10 多窗口问题的修法（全局 active 是 per-persona 单槽，另一个窗口
    /// 激活工作区后会被注入到这里）；`team_id` 让进程级模块服务多个人格时能
    /// 找到"当前这个 agent 的那一份状态"。
    /// **异步**：外部模块（独立产物）的块内容只能经协议取，那必然是异步的。
    /// 进程内模块走同步路径，包一个 ready future 而已，没有额外开销。
    pub(crate) async fn collect_module_text_blocks(
        &self,
        session_id: &str,
        content: &str,
    ) -> Vec<(echo_module::ModuleTextBlock, String)> {
        // **persona 白名单仍然生效**：模块挂载是进程级的，但"这个人格能不能
        // 看到它的内容"是 per-persona 的（`enabled_modules`）。过滤钩子在这里，
        // 判断逻辑在 `profile_allows_module`——框架只提供"按 id 过滤"。
        let capabilities = self
            .identity
            .capabilities
            .lock()
            .ok()
            .and_then(|cap| cap.clone());
        self.module_host()
            .collect_text_blocks_async(
                &serde_json::json!({
                    "session_id": session_id,
                    "team_id": self.team_id().unwrap_or_default(),
                    "content": content,
                    "persona_system_skills": self.identity.capabilities.lock().ok()
                        .and_then(|cap| cap.as_ref().map(|c| c.system_skills.clone()))
                        .unwrap_or_default(),
                    // 与 prompt store 路径同源：模块据此决定内联还是索引。
                    "skill_inline_max_chars": self.model.config.read().await.skill_inline_max_chars,
                }),
                |module_id| match &capabilities {
                    Some(cap) => {
                        crate::modules::profile_allows_module(&cap.enabled_modules, module_id)
                    }
                    // 没注入能力表 = 不启用任何人格级限制（单测/裸装配）。
                    None => true,
                },
            )
            .await
    }
    /// Decomposed context blocks for `/context`: the prompt sections of the
    /// most recent turn (falling back to a boundary-free build) plus the
    /// conversation history aggregated per role. The trunk history holds user
    /// / assistant / tool messages only — the system prompt is rebuilt every
    /// turn and is represented by the prompt blocks above.
    pub async fn context_blocks(
        &self,
        session_id: Option<&str>,
        history: &[ChatMessage],
    ) -> Vec<crate::event::ContextBlockInfo> {
        let prompt = match session_id.and_then(|id| self.prompt.last_blocks(id)) {
            Some(blocks) => blocks,
            // No turn has run yet for this session in this process — build a
            // representative set without input-specific sections.
            None => self.build_prompt_blocks().await,
        };
        let mut blocks: Vec<crate::event::ContextBlockInfo> = prompt
            .iter()
            .map(|block| crate::event::ContextBlockInfo {
                key: block.key.clone(),
                label: block.label.clone(),
                kind: block.kind.clone(),
                tokens: crate::llm::estimate_message_tokens(&ChatMessage::system(
                    block.content.clone(),
                )),
                chars: block.content.chars().count(),
                content: block.content.clone(),
            })
            .collect();
        // Aggregate the history per role.
        let mut by_role: std::collections::BTreeMap<&str, Vec<&ChatMessage>> =
            std::collections::BTreeMap::new();
        for message in history {
            by_role
                .entry(match message.role {
                    crate::llm::ChatRole::System => "system",
                    crate::llm::ChatRole::User => "user",
                    crate::llm::ChatRole::Assistant => "assistant",
                    crate::llm::ChatRole::Tool => "tool",
                })
                .or_default()
                .push(message);
        }
        for (role, messages) in by_role {
            let tokens: usize = messages
                .iter()
                .map(|message| crate::llm::estimate_message_tokens(message))
                .sum();
            let content = messages
                .iter()
                .map(|message| {
                    let preview = message
                        .content
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let preview: String = preview.chars().take(120).collect();
                    format!(
                        "[{}] {}t {}",
                        role,
                        crate::llm::estimate_message_tokens(message),
                        preview
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            blocks.push(crate::event::ContextBlockInfo {
                key: format!("history:{role}"),
                label: format!("对话历史 · {}", role_label(role)),
                kind: "history".into(),
                tokens,
                chars: content.chars().count(),
                content,
            });
        }
        blocks
    }

    /// System prompt string (tests only; the turn loop uses blocks).
    #[cfg(test)]
    async fn build_system_prompt(&self, content: &str) -> String {
        let base = self.model.config.read().await.system_prompt.clone();
        self.refresh_prompt_contributions("", content).await;
        let module_blocks = self.collect_module_text_blocks("", content).await;
        let blocks = crate::agent::prompt::build_prompt_blocks(
            &base,
            None,
            &module_blocks,
            self.prompt.contributed_blocks(),
        )
        .await;
        crate::agent::prompt::join_prompt_blocks(&blocks)
    }
}

/// 实例清单事件（`RequestState` 全量快照与测试共用**同一份**投影入口）。
///
/// 投影逻辑在模块里（`agent_module_tools::instance_commands::instance_list`）
/// ——读哪些访问器、线上形状怎么填是适配器能力的知识；这里只是"装成事件"。
pub(crate) fn instance_list_event(agent: &Agent) -> BackendEvent {
    BackendEvent::InstanceList {
        instances: agent_module_tools::instance_commands::instance_list(&agent.instances),
    }
}

fn role_label(role: &str) -> &'static str {
    match role {
        "system" => "系统",
        "user" => "用户",
        "assistant" => "助手",
        "tool" => "工具",
        _ => "其他",
    }
}

/// Extract the structured `message_sequence` from a marked input, if any.
/// Parsing is delegated to [`crate::input_marker`] (single source of truth).
pub(crate) fn structured_message_sequence(content: &str) -> Option<u64> {
    crate::input_marker::structured_message_sequence(content)
}

/// 单张图片（URL 或 data URI 字符串）进入持久化/模型请求的上限。
///
/// 上限对齐各入口的内嵌上限：QQ 模块实例按解码后 ≤10MB 内嵌
/// （`MAX_EMBEDDED_IMAGE_BYTES`，base64 后约 13.4M 字符），Panel 把 data URL
/// 压到 ≤1.5M 字符。这里留一档余量兜底，只拦真正的异常负载——图片本身
/// 走 image 块，体积不影响 token，超限只发生在编码前的极端输入上。
const MAX_INPUT_IMAGE_CHARS: usize = 16 * 1024 * 1024;

/// 从结构化输入的 payload 里抽出图片，随 `UserMessage` 事件落库。
///
/// 图片必须进 durable 事件（而不是只存在于当次请求）：不这样做，session
/// replay 就重建不出多模态内容，历史里的图片会变成一句空文本。
/// 纯文本输入返回空 `Vec`。
///
/// 信封与 payload 的构造在 [`echo_defs::input_marker::format_instance_hook`]
/// （定义层，构造与解析同一处）；这里只做"取出来 + 限长"。
pub(crate) fn extract_input_images(content: &str) -> Vec<String> {
    let Some(payload) = crate::input_marker::hook_payload(content) else {
        return Vec::new();
    };
    let value: serde_json::Value = match serde_json::from_str(&payload) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    value["images"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    m.as_str()
                        .filter(|s| s.len() <= MAX_INPUT_IMAGE_CHARS)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 从结构化输入的 payload 里抽出文件附件，随 `UserMessage` 事件落库。
///
/// 与 [`extract_input_images`] 同理：文件路径必须进 durable 事件，否则
/// 刷新后从事件日志重建时间线时附件会静默消失（实时投影有、回放没有，
/// 这类"只有刷新才出现"的差异最难查）。
///
/// 与图片的区别在**谁负责落盘**：图片在入站时落盘、这里是读已有引用；
/// 文件由入站方（面板命令 / 平台实例）落盘后才写进 payload，所以这里
/// 只做反序列化，不碰磁盘。
pub(crate) fn extract_input_files(content: &str) -> Vec<echo_defs::chat::IncomingFile> {
    let Some(payload) = crate::input_marker::hook_payload(content) else {
        return Vec::new();
    };
    let value: serde_json::Value = match serde_json::from_str(&payload) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    // **逐元素**解析而不是整段 `from_value`：一个形状不对的元素（比如旧版
    // Panel 发的、缺了后加的必填字段）只该丢掉它自己，不能让同一条消息里
    // 另外三个好好的文件一起消失。
    value["files"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    serde_json::from_value::<echo_defs::chat::IncomingFile>(item.clone())
                        .map_err(|error| {
                            tracing::warn!(%error, "skip malformed file attachment in payload");
                        })
                        .ok()
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod reasoning_cap_tests {
    use super::{cap_reasoning_for_log, MAX_REASONING_EVENT_CHARS};

    #[test]
    fn short_reasoning_is_stored_verbatim() {
        let text = "简短思考";
        assert_eq!(cap_reasoning_for_log(text), text);
    }

    #[test]
    fn long_reasoning_is_capped_with_marker() {
        let text = "字".repeat(MAX_REASONING_EVENT_CHARS + 50);
        let capped = cap_reasoning_for_log(&text);
        assert!(capped.starts_with(&"字".repeat(MAX_REASONING_EVENT_CHARS)));
        assert!(capped.contains("推理过长已截断"));
        assert!(capped.contains(&format!("原文 {}", MAX_REASONING_EVENT_CHARS + 50)));
        // 截断后长度有界（标记本身十几字）
        assert!(capped.chars().count() < MAX_REASONING_EVENT_CHARS + 40);
    }

    #[test]
    fn exactly_at_limit_is_stored_verbatim() {
        let text = "字".repeat(MAX_REASONING_EVENT_CHARS);
        assert_eq!(cap_reasoning_for_log(&text), text);
    }
}

#[cfg(test)]
pub mod tests;

#[cfg(test)]
mod session_api_persistence_tests {
    /// 覆盖必须落盘并在**新进程**（新 store）里读回来。
    ///
    /// 这条测的是本轮改造的核心承诺：非工作区通道的会话级覆盖跨重启存活。
    /// 修复前它只活在 `session_providers` 内存表里，重启即失——Panel 因此被迫
    /// 自己用 localStorage 记一份。
    #[test]
    fn override_survives_a_fresh_store() {
        let path = std::env::temp_dir().join(format!(
            "echo-session-api-agent-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let store = crate::agent::session_api_store::SessionApiStore::open(&path);
            store.set("local:tui::local_user", "deepseek");
        }
        let reopened = crate::agent::session_api_store::SessionApiStore::open(&path);
        assert_eq!(
            reopened.profile("local:tui::local_user").as_deref(),
            Some("deepseek")
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 晚绑定不能覆盖已有内存条目。
    ///
    /// 装配顺序是 `Agent::new`（空表）→ 组合根接线。若接线时无条件用文件内容
    /// 覆盖内存表，接线前做出的决定会被静默丢弃。
    #[test]
    fn attach_keeps_entries_set_before_wiring() {
        let path = std::env::temp_dir().join(format!(
            "echo-session-api-attach-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, r#"{"old:session":"from-disk"}"#).unwrap();
        let store = crate::agent::session_api_store::SessionApiStore::in_memory();
        store.set("new:session", "from-memory");
        store.attach(&path);
        assert_eq!(
            store.profile("new:session").as_deref(),
            Some("from-memory"),
            "接线前设的条目必须保留（它是本次进程已做出的决定）"
        );
        assert_eq!(
            store.profile("old:session").as_deref(),
            Some("from-disk"),
            "磁盘上的旧条目必须被读进来"
        );
        let _ = std::fs::remove_file(&path);
    }
}

/// 一个会话的 `SessionInfo` 投影（列表展示只需要"最后一句"）。
///
/// 单独抽出来的理由：`collect_sessions` 要在两条遍历路径上用**同一条**规则
/// ——同一份逻辑抄两遍的话，某天给 `SessionInfo` 加字段时只会改一处。
fn session_view_row(
    session: &Session,
    identity: &crate::NodeIdentity,
) -> crate::event::SessionInfo {
    let last = session
        .history
        .lock()
        .last()
        .cloned()
        .map(|message| message.content)
        .unwrap_or_default();
    session.info(last, identity)
}

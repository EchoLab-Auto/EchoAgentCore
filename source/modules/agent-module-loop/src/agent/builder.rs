//! `Agent` 装配 Builder（框架优化议题 2：装配期/运行期分离）。
//!
//! ## 动机
//!
//! 历史上 `Agent::new` 返回"半装配"对象，随后由组合根顺序调用
//! 13 个 setter/attach 填满槽位——非法状态（没装 module_host 的 Agent）
//! 在类型系统里完全合法，装配顺序是只能靠读源码确认的隐性知识，
//! 且 `set_*_now`（装配期专用）与 async 运行期版本共享命名空间。
//!
//! `AgentBuilder` 把"启动期一次性写入、之后不再变"的槽收进一次声明式
//! 装配：`build()` 返回完整装配的 `Agent`。此后：
//!
//! - **必填槽**（[`AgentBuilder::module_host`] / [`AgentBuilder::event_sink`]）：
//!   缺失即 bug——`build()` 直接 panic（fail-fast，不静默降级）。
//! - **可选槽**（workspace_mirror / team_id / persona_api / config_store /
//!   session_persist_path / subagent_store）：None 是合法运行时状态
//!   （如未启用 QQ 工作区模块）。
//! - **不进 Builder 的运行期接线**：`attach`（BackendHandle 桥）、
//!   `set_loop_runner` / `set_use_agent_module_loop`（agent-module-loop 驱动注入时机晚于
//!   装配）、`set_model` / `set_persona_api`（async 运行期版本）——
//!   保留在 `Agent` 上。
//!
//! 原 13 个 setter 全部保留但收敛为 `pub(crate)` 装配出口（Builder 与
//! 既有组合根同 crate；外部唯一生产调用方就是 core 的 make_agent）。

use std::sync::Arc;

use echo_config::ConfigStore;
use echo_defs::module_instance::InstanceRegistry;

use crate::agent::{Agent, EventSink};
use crate::config::AgentConfig;
use crate::llm::LlmProvider;
use crate::skill::SkillRegistry;
use crate::tool::ToolRegistry;

/// `Agent` 的声明式装配器（必填槽见模块文档）。
pub struct AgentBuilder {
    provider: Arc<dyn LlmProvider>,
    config: AgentConfig,
    skills: SkillRegistry,
    tools: ToolRegistry,
    instances: Arc<InstanceRegistry>,
    // ── 必填槽（build 时校验）──
    module_host: Option<Arc<crate::modules::ModuleHost>>,
    event_sink: Option<EventSink>,
    // ── 可选槽 ──
    team_id: Option<String>,
    workspace_mirror: Option<Arc<crate::agent::workspace_mirror::WorkspaceMirror>>,
    /// 进程级 Shell 会话句柄（2026-11）：面板的 `*Shell*` 命令域经
    /// `Agent::shell()` 访问它。
    ///
    /// ## 为什么必须有这个槽
    ///
    /// `Agent::new` 里 `ports.shell` 是一个**空的** `ShellHandle::new()`。
    /// 组合根在 main 里 bind 的是另一个句柄（工具注册时用的那个），两者不是
    /// 同一份内里——于是 `ShellCommandHost::manager()` 恒为 `None`，面板的
    /// Shell 面板每条命令都回「shell manager unavailable」，而**模型侧的
    /// `bash-*` 工具是好的**（它用的是工具注册时传进去的那份句柄）。
    ///
    /// 同一能力两条路径两种行为，是纯粹的漏接线。这里补上唯一正确的来源。
    shell: Option<agent_module_shell::ShellHandle>,
    persona_api: Option<String>,
    active_model: Option<String>,
    archive_budget: agent_module_session::ArchiveCacheBudget,
    config_store: Option<ConfigStore>,
    session_persist_path: Option<std::path::PathBuf>,
    /// 会话级 API 覆盖的持久化路径（`None` = 纯内存）。
    session_api_path: Option<std::path::PathBuf>,
    subagent_store: Option<Arc<crate::subagent::SubagentStore>>,
    subagent_remote_sink: Option<Arc<dyn crate::subagent::RemoteDelegationSink>>,
    /// 节点身份（可选；缺省空 = 线格式不带 node_id / region_name）。
    node_identity: Option<crate::NodeIdentity>,
    /// 联邦出口集合（可选；缺省 = 联邦未接线，远程功能 fail-closed）。
    federation: Option<std::sync::Arc<crate::federation::FederationPorts>>,
    /// 全局禁用策略（可选；缺省 = 回退本 agent 的配置快照）。
    global_policy: Option<std::sync::Arc<crate::agent::GlobalPolicy>>,
    /// 敏感信息脱敏器（可选；注入后 Agent 各出口统一脱敏）。
    redactor: Option<Arc<dyn echo_defs::sanitize::Redactor>>,
    /// API 指标存储（可选；余额/用量时间序列的记录与查询）。
    metrics: Option<Arc<crate::metrics::MetricsStore>>,
    /// 出口代理地址的**实时**来源（可选；缺省 = provider 只认配置快照）。
    proxy_resolver: Option<crate::llm::ProxyResolver>,
}

impl AgentBuilder {
    /// 装配的起点：`Agent::new` 的五个构造参数原样成为 Builder 入参。
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        config: AgentConfig,
        skills: SkillRegistry,
        tools: ToolRegistry,
        instances: Arc<InstanceRegistry>,
    ) -> Self {
        Self {
            provider,
            config,
            skills,
            tools,
            instances,
            module_host: None,
            event_sink: None,
            team_id: None,
            workspace_mirror: None,
            shell: None,
            persona_api: None,
            active_model: None,
            config_store: None,
            session_persist_path: None,
            session_api_path: None,
            subagent_store: None,
            subagent_remote_sink: None,
            node_identity: None,
            federation: None,
            archive_budget: Default::default(),
            global_policy: None,
            redactor: None,
            metrics: None,
            proxy_resolver: None,
        }
    }

    /// 注入宿主的归档缓存预算，在巡检任务克隆 trunk 之前生效。
    pub fn archive_budget(mut self, budget: agent_module_session::ArchiveCacheBudget) -> Self {
        self.archive_budget = budget;
        self
    }

    /// 注入进程级 Shell 句柄（与工具注册用的是**同一份**）。
    pub fn shell(mut self, handle: agent_module_shell::ShellHandle) -> Self {
        self.shell = Some(handle);
        self
    }

    /// 进程级模块宿主（必填；所有人格共享同一个宿主实例）。
    pub fn module_host(mut self, host: Arc<crate::modules::ModuleHost>) -> Self {
        self.module_host = Some(host);
        self
    }

    /// 进程级事件汇聚点（必填；Panel 单连接看全部人格活动）。
    pub fn event_sink(mut self, sink: EventSink) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// 人格身份（`__core` 服务代理为 None）。
    /// 节点身份（federation NodeId + 运行区域名）：组合根构造一份，所有
    /// persona 共用。缺省空 = 线格式不带这两个字段（嵌入式/测试用法）。
    pub fn node_identity(mut self, identity: crate::NodeIdentity) -> Self {
        self.node_identity = Some(identity);
        self
    }

    /// 联邦出口集合（组合根装配联邦后注入；所有 persona 共用一份，
    /// 因为它们看的是同一个聚合器与同一组链路出口）。
    /// 注入全局禁用策略（`[agent].disabled_tools/disabled_skills`）。
    ///
    /// 进程级开关不属于任何人格：组合根构造**一份**、注入每个 persona，
    /// 运行期开关变化只需改这份的字段（内部 RwLock）。
    pub fn global_policy(mut self, policy: std::sync::Arc<crate::agent::GlobalPolicy>) -> Self {
        self.global_policy = Some(policy);
        self
    }

    pub fn federation(mut self, ports: std::sync::Arc<crate::federation::FederationPorts>) -> Self {
        self.federation = Some(ports);
        self
    }

    pub fn team_id(mut self, id: Option<String>) -> Self {
        self.team_id = id;
        self
    }

    /// 工作区状态镜像（`echo-agent.workspace` 模块推送的快照；未挂载 = None）。
    pub fn workspace_mirror(
        mut self,
        mirror: Arc<crate::agent::workspace_mirror::WorkspaceMirror>,
    ) -> Self {
        self.workspace_mirror = Some(mirror);
        self
    }

    /// Persona 级 API 供应商引用（None = 跟随全局默认）。
    pub fn persona_api(mut self, name: Option<String>) -> Self {
        self.persona_api = name;
        self
    }

    /// 启动期已按 persona profile 解析好的生效 model（不经 provider 重建）。
    pub fn active_model(mut self, model: String) -> Self {
        self.active_model = Some(model);
        self
    }

    /// 共享配置存储（`[agent]` TOML 持久化）。
    pub fn config_store(mut self, store: ConfigStore) -> Self {
        self.config_store = Some(store);
        self
    }

    /// 会话持久化路径（`echo-sessions-{id}.json`）。
    pub fn session_persist_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.session_persist_path = Some(path.into());
        self
    }

    /// 会话级 API 覆盖的持久化文件（`None` = 纯内存）。
    ///
    /// 与会话事件日志分开的文件：那份是 append-only 事件溯源格式，覆盖是
    /// "少量、可变、与历史无关"的键值对，塞进去要么破格式要么写迁移。
    /// 组合根按 `echo-session-api-{persona}.json` 派生（与会话文件同目录）。
    pub fn session_api_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.session_api_path = Some(path.into());
        self
    }

    /// Subagent 模块运行态所需的子任务注册表。
    pub fn subagent_store(mut self, store: Arc<crate::subagent::SubagentStore>) -> Self {
        self.subagent_store = Some(store);
        self
    }

    /// 远程委派的聚合登记接缝（联邦子系统注入；`None` = 单机部署）。
    pub fn subagent_remote_sink(
        mut self,
        sink: Arc<dyn crate::subagent::RemoteDelegationSink>,
    ) -> Self {
        self.subagent_remote_sink = Some(sink);
        self
    }

    /// 敏感信息脱敏器（可选；组合根注入后 Agent 的入站内容、工具事件 /
    /// 结果、错误消息等出口统一脱敏——见 `document/core/security-redaction.md`）。
    pub fn redactor(mut self, redactor: Arc<dyn echo_defs::sanitize::Redactor>) -> Self {
        self.redactor = Some(redactor);
        self
    }

    /// API 指标存储（可选；余额快照 / token 用量的记录与查询）。
    pub fn metrics(mut self, store: Arc<crate::metrics::MetricsStore>) -> Self {
        self.metrics = Some(store);
        self
    }

    /// 出口代理地址的**实时**来源（可选）。
    ///
    /// 注入后每次建 provider 都会现查一次，而不是用装配时的快照——代理模块
    /// 的 mount 晚于 agent 构造，冷启动快照必然为空（见
    /// `crate::llm::create_provider_with_lookup` 的说明）。
    pub fn proxy_resolver(mut self, resolver: crate::llm::ProxyResolver) -> Self {
        self.proxy_resolver = Some(resolver);
        self
    }

    /// 完成装配，返回 `Arc<Agent>`（组合根本来就以 Arc 持有；subagent
    /// 运行态装配需要 `&Arc<Self>`）。必填槽缺失 = 装配 bug，fail-fast
    /// panic（消息指明缺哪个）。
    pub fn build(self) -> Arc<Agent> {
        // `self.config` 下面会被 move 进 `Agent::new`，需要的派生值先取出来。
        let subagent_timeout_secs = self.config.effective_subagent_timeout_secs();
        let mut agent = Agent::with_session_factory(
            self.provider,
            self.config,
            self.skills,
            self.tools,
            self.instances,
            &self.archive_budget,
        );
        // Shell 句柄必须在 `Arc` 化之前写进去（`ports.shell` 是普通字段）。
        if let Some(shell) = self.shell {
            agent.ports.shell = shell;
        }
        // 必填槽：缺了就是组合根写错了，尽早炸。
        let module_host = self
            .module_host
            .expect("AgentBuilder: module_host is required (装配 bug)");
        let event_sink = self
            .event_sink
            .expect("AgentBuilder: event_sink is required (装配 bug)");
        agent.set_module_host(module_host);
        agent.attach_event_sink(event_sink);
        // 可选槽：按槽位语义装配。
        if self.team_id.is_some() {
            agent.set_team_id(self.team_id);
        }
        if self.persona_api.is_some() {
            agent.set_persona_api_now(self.persona_api);
        }
        if let Some(model) = self.active_model {
            agent.set_model_now(model);
        }
        if let Some(store) = self.config_store {
            agent.set_config_store(store);
        }
        if let Some(path) = self.session_persist_path {
            agent.set_session_persist_path(path);
        }
        if let Some(path) = self.session_api_path {
            agent.set_session_api_path(path);
        }
        let agent = Arc::new(agent);
        // 人格作用域：把"这一层的适配器怎么注册"交回 agent 自己。
        // 必须在 `Arc::new` 之后——provider 要捕获 `Arc<Agent>`。
        agent.set_persona_hosts(Agent::persona_host_provider(&agent));
        if let Some(policy) = self.global_policy {
            agent.set_global_policy(policy);
        }
        if let Some(mirror) = self.workspace_mirror {
            agent.set_workspace_mirror(mirror);
        }
        if let Some(store) = self.subagent_store {
            // 默认墙钟上限取配置（`0` = 不限制）。捕获时机必须在 `Agent::new`
            // 之前 —— `self.config` 在那里被 move 掉了。
            agent.attach_subagent_runtime_with(
                store,
                self.subagent_remote_sink,
                subagent_timeout_secs,
            );
        }
        if let Some(identity) = self.node_identity {
            agent.set_node_identity(identity);
        }
        if let Some(ports) = self.federation {
            agent.set_federation(ports);
        }
        if let Some(redactor) = self.redactor {
            agent.set_redactor(redactor);
        }
        if let Some(store) = self.metrics {
            agent.set_metrics(store);
        }
        if let Some(resolver) = self.proxy_resolver {
            agent.set_proxy_resolver(resolver);
        }
        agent
    }
}

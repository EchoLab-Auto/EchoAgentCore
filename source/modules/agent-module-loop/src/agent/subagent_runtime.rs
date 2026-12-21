//! Subagent 模块运行态管理：装配 / 取句柄 / hook 派发（宿主侧接线）。
//!
//! **执行体已搬进模块**（全模块化 S3，见 [`agent_module_subagent::execution`]）：
//! 受理、上下文装配、超时/取消、终态三分支、hook 文本构造共 280 行搬走，
//! 这里是 95 行——三件宿主才该做的事：
//!
//! | 本文件 | 为什么在宿主 |
//! |---|---|
//! | `attach_subagent_runtime` | 模块 `mount` 时由组合根调用，把 store 与 spawn 闭包接进 `Agent` |
//! | `spawn_subagent_execution` | 造 [`AgentSubagentHost`](crate::agent::subagent_host::AgentSubagentHost) 并递过去（端口实现需要 `&Arc<Agent>`） |
//! | `dispatch_subagent_hook` | 把 hook 文本变成主会话的**新入站分支**——走的是核心入站生命周期，不是子代理能力 |
//!
//! 远程委派的聚合登记经 `RemoteDelegationSink` 注入（本层不依赖联邦实现）。

use super::*;

impl Agent {
    /// 装配 subagent 模块运行态（模块 mount 时由组合根调用）。
    ///
    /// 同时接线 spawn 执行闭包：子任务以隔离上下文后台执行，完成时经
    /// `<subagent_event>` hook（`crate::subagent::wrap_subagent_event`）作为
    /// 新入站分支通知主 agent——hook 机制由 agent-module-loop 的
    /// `SubagentToolHooks` 定义，QQ 消息等入站复用同一「结构化 hook →
    /// 新 turn」路径。
    pub fn attach_subagent_runtime(self: &Arc<Self>, store: Arc<crate::subagent::SubagentStore>) {
        // 不读配置：`model.config` 是 tokio RwLock，`blocking_read()` 在 runtime
        // 线程里会 panic，而本方法常被测试（`#[tokio::test]`）调用。要按配置
        // 定制就用 `attach_subagent_runtime_with`（组合根走 builder）。
        self.attach_subagent_runtime_with(
            store,
            None,
            crate::subagent::DEFAULT_SUBAGENT_TIMEOUT_SECS,
        )
    }

    /// 带远程委派聚合接缝的版本（组合根用：联邦要按父 turn 分组汇总）。
    ///
    /// `default_timeout_secs` 是「未显式传 `timeout_secs` 时的墙钟上限」，
    /// `0` = 不限制（配置项 `subagent_timeout_secs`，见 `AgentConfig`）。
    pub fn attach_subagent_runtime_with(
        self: &Arc<Self>,
        store: Arc<crate::subagent::SubagentStore>,
        remote_sink: Option<Arc<dyn crate::subagent::RemoteDelegationSink>>,
        default_timeout_secs: u64,
    ) {
        let agent = Arc::downgrade(self);
        let spawn: SubagentSpawnFn = Arc::new(move |request| {
            if let Some(agent) = agent.upgrade() {
                agent.spawn_subagent_execution(request);
            }
        });
        let spawn_for_tool = spawn.clone();
        if let Ok(mut slot) = self.ports.subagent.write() {
            *slot = Some(SubagentRuntime {
                store: store.clone(),
                spawn,
            });
        } else {
            tracing::warn!("subagent slot busy, ignoring attach_subagent_runtime");
            return;
        }
        // **注册工具**（模型可见的 schema 来源）+ 打模块包标签。
        //
        // 这两行取代了两处宿主特判：
        // - `allows_dynamic_tool` 里"按工具名判断模块是否装配"——现在工具就在
        //   注册表里，`set_package_enabled(SUBAGENT_MODULE_ID, …)` 直接管它；
        // - `run_orchestration` 里"按工具名找编排通道"——现在它走普通执行链，
        //   只是覆写了 `Tool::execute_in`。
        let tool = crate::subagent::SpawnSubagentTool::new(store.clone(), spawn_for_tool)
            .with_opt_remote_sink(remote_sink)
            .with_default_timeout_secs(default_timeout_secs);
        // 注册到**注册表寿命**（agent 消失时整表释放）：不用 `register_reversible`
        // ——它返回的 `Disposer` 一旦在这里被 drop，工具会当场注销。
        self.tools.register_shared(Arc::new(tool));
        self.tools.set_package(
            crate::subagent::SPAWN_SUBAGENT_TOOL,
            crate::modules::SUBAGENT_MODULE_ID,
        );
        store.spawn_sweeper(self.turns.cancel.clone());
    }

    /// subagent 运行态（None = 模块未启用）。
    pub(crate) fn subagent_runtime(
        &self,
    ) -> Option<(Arc<crate::subagent::SubagentStore>, SubagentSpawnFn)> {
        let guard = self.ports.subagent.read().ok()?;
        let runtime = guard.as_ref()?;
        Some((runtime.store.clone(), runtime.spawn.clone()))
    }

    /// 取消本地仍在运行的子任务（按任务 id；返回是否真的从 Running 迁移）。
    ///
    /// 用途：联邦对端拒绝远程委派（`SubagentSpawn` 回 `SubagentEvent(Failed)`）
    /// 时，本机子任务循环不能继续跑——`allow_subagent = false` 必须真的停下。
    pub fn cancel_subagent(&self, task_id: &str) -> bool {
        let Ok(guard) = self.ports.subagent.read() else {
            return false;
        };
        let Some(runtime) = guard.as_ref() else {
            return false;
        };
        runtime
            .store
            .finish_if_running(task_id, crate::subagent::SubagentStatus::Cancelled)
    }

    /// spawn 执行体：**实现已搬进 `agent-module-subagent`**（全模块化 S3）。
    ///
    /// 本方法只剩"把宿主端口实现递过去"——受理、上下文装配、超时/取消、
    /// 终态三分支、hook 文本构造全在模块里（`execution::spawn_execution`）。
    fn spawn_subagent_execution(self: &Arc<Self>, request: crate::subagent::SpawnRequest) {
        let Some((store, _)) = self.subagent_runtime() else {
            // 模块未挂载：没有 store 就没有"受理"可言。此处只记日志——调用方
            // 是模块自己的 spawn 闭包，未挂载时它不会产生请求。
            tracing::warn!(
                task_id = %request.task_id,
                "subagent runtime detached; dropping spawn request"
            );
            return;
        };
        let host = Arc::new(crate::agent::subagent_host::AgentSubagentHost::new(
            Arc::clone(self),
        ));
        crate::subagent::execution::spawn_execution(host, store, request);
    }

    /// 把子任务完成 hook 作为新入站分支注入主会话（内部复用
    /// `process_inbound_branch` 的完整生命周期；`group_id=None` = 后台来源，
    /// 回复只进后台，不推送外部平台）。
    pub(crate) async fn dispatch_subagent_hook(self: &Arc<Self>, session_id: &str, hook: String) {
        let Some(session) = self.trunk.get(session_id) else {
            tracing::warn!(session = %session_id, "subagent hook target session gone");
            return;
        };
        let message_sequence = self.next_message_sequence();
        self.emit(BackendEvent::MessageReceived {
            session_id: session_id.to_string(),
            instance_name: "subagent".into(),
            platform: "subagent".into(),
            user_id: "subagent".into(),
            user_name: "subagent".into(),
            channel: "direct".into(),
            group_name: None,
            content: hook.clone(),
            images: vec![],
            // subagent hook 由进程内生成，没有附件通道。
            files: vec![],
            timestamp: chrono::Utc::now().timestamp(),
            received_at_ms: chrono::Utc::now().timestamp_millis(),
            message_sequence,
            team_id: None,
        });
        self.process_inbound_branch(&session, &hook, message_sequence)
            .await;
    }
}

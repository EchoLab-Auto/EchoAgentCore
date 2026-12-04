//! Frontend command handling (`BackendCommand` → agent actions).
//!
//! Split out of `mod.rs` so the command dispatch — the largest single
//! function in the agent — lives in its own file.

use crate::agent::Agent;
use crate::command::BackendCommand;
use crate::event::BackendEvent;
use crate::session::SessionKey;

impl Agent {
    /// Emit the current trunk context snapshot (`BackendEvent::ContextSnapshot`).
    /// 发出**本地 TUI 会话**的上下文快照。
    ///
    /// 只用于确实没有会话维度的场景（启动期/嵌入式）。会话级命令一律用
    /// [`Self::emit_context_snapshot`] 显式传会话——`None` 口径会让一个窗口
    /// 收到别的会话的快照（2026-10 作用域普查）。
    pub async fn emit_context_snapshot_for(&self) {
        self.emit_context_snapshot(None).await;
    }

    /// 按会话发出上下文快照（多会话，2026-09）。
    ///
    /// `session_id` 缺省时**只**回退本地 TUI 会话（不存在则回空快照）——
    /// 不再退到"任一已有会话"：那是随机取值，会把别人的上下文发到当前窗口
    /// （2026-10 作用域普查）。
    pub(crate) async fn emit_context_snapshot(&self, session_id: Option<&str>) {
        for event in self.context_snapshot_events(session_id).await {
            self.emit(event);
        }
    }

    /// 上下文快照的**事件形态**（不发，只组装）。
    ///
    /// 拆出来供面板视图命令域（`agent-module-management::session_view`）按需
    /// 组装：命令层要知道"发几条、按什么顺序"，那属于线契约投影，不属于
    /// 会话存储。
    pub(crate) async fn context_snapshot_events(
        &self,
        session_id: Option<&str>,
    ) -> Vec<BackendEvent> {
        let resolved = match session_id {
            Some(id) => Some(id.to_string()),
            // Only the local TUI session, never "any existing session": a
            // random pick hands another window's context to this request.
            None => {
                let local = crate::session::SessionKey::local_tui().to_session_id();
                self.trunk.history_for(&local).map(|_| local)
            }
        };
        let history = match &resolved {
            Some(id) => self.trunk.snapshot_for(id).await,
            None => Vec::new(),
        };
        let total_tokens = crate::llm::estimate_history_tokens(&history);
        let messages = history
            .iter()
            .map(|message| crate::event::ContextMessageInfo {
                role: match message.role {
                    crate::llm::ChatRole::System => "system",
                    crate::llm::ChatRole::User => "user",
                    crate::llm::ChatRole::Assistant => "assistant",
                    crate::llm::ChatRole::Tool => "tool",
                }
                .into(),
                content: message.content.clone(),
                tokens: crate::llm::estimate_message_tokens(message),
                sequence: crate::agent::structured_message_sequence(&message.content),
            })
            .collect();
        let blocks = self.context_blocks(resolved.as_deref(), &history).await;
        vec![BackendEvent::ContextSnapshot {
            team_id: self.team_id(),
            session_id: resolved,
            messages,
            blocks,
            total_tokens,
            limit_tokens: self.trunk.memory_limit_tokens(),
        }]
    }

    /// 命令的目标 team_id（会话类命令；None = 未指定）。
    fn command_team_id(cmd: &BackendCommand) -> Option<&str> {
        match cmd {
            BackendCommand::SendMessage { team_id, .. }
            | BackendCommand::CancelRequestedWork { team_id, .. }
            | BackendCommand::RequestTrunkTimeline { team_id, .. }
            | BackendCommand::RequestTimelineEarlier { team_id, .. }
            | BackendCommand::RequestSessionHistory { team_id, .. }
            | BackendCommand::RequestContext { team_id, .. }
            | BackendCommand::ClearHistory { team_id, .. }
            | BackendCommand::ArchiveHistory { team_id, .. }
            | BackendCommand::CompactHistory { team_id, .. }
            | BackendCommand::RequestWorkspaceSessions { team_id }
            | BackendCommand::SaveWorkspaceSession { team_id, .. }
            | BackendCommand::DeleteWorkspaceSession { team_id, .. }
            | BackendCommand::ActivateWorkspaceSession { team_id, .. }
            | BackendCommand::RequestWorkspaceGitStatus { team_id, .. }
            | BackendCommand::FetchWorkspaceGit { team_id, .. }
            | BackendCommand::RequestWorkspaceFiles { team_id, .. }
            | BackendCommand::SetSessionApi { team_id, .. }
            | BackendCommand::ClearSessionApi { team_id, .. }
            | BackendCommand::ShellStart { team_id, .. }
            | BackendCommand::ShellExec { team_id, .. }
            | BackendCommand::ShellStop { team_id, .. } => team_id.as_deref(),
            _ => None,
        }
    }

    /// 会话类命令是否必须显式指定 team_id（去主智能体后没有"默认人格"）。
    fn requires_explicit_team(cmd: &BackendCommand) -> bool {
        matches!(
            cmd,
            BackendCommand::SendMessage { .. }
                | BackendCommand::CancelRequestedWork { .. }
                | BackendCommand::RequestTrunkTimeline { .. }
                | BackendCommand::RequestTimelineEarlier { .. }
                | BackendCommand::RequestContext { .. }
                | BackendCommand::ClearHistory { .. }
                | BackendCommand::ArchiveHistory { .. }
                | BackendCommand::CompactHistory { .. }
                | BackendCommand::RequestWorkspaceSessions { .. }
                | BackendCommand::SaveWorkspaceSession { .. }
                | BackendCommand::DeleteWorkspaceSession { .. }
                | BackendCommand::ActivateWorkspaceSession { .. }
                | BackendCommand::RequestWorkspaceGitStatus { .. }
                | BackendCommand::FetchWorkspaceGit { .. }
                | BackendCommand::RequestWorkspaceFiles { .. }
                | BackendCommand::SetSessionApi { .. }
                | BackendCommand::ClearSessionApi { .. }
        )
    }

    /// 会话级 API 覆盖的持久化（2026-10 用户报障修复）：把
    /// `local:workspace:` 通道的覆盖写入对应工作区对话（`profile` = `None`
    /// 清除）。非工作区会话直接跳过。
    ///
    /// ## 谁拥有这份数据（2026-12「单一权威」改造后）
    ///
    /// 会话级覆盖的**唯一权威**是 Core 的 `SessionApiStore`
    /// （`echo-session-api-{persona}.json`）。写进对话文档的 `api_profile`
    /// 只是给 Panel 的工作区视图 / JSON 编辑 / ProDoc 看的**投影**——读它
    /// 的地方（`adopt_workspace_api_profile`）只在 store 没有该会话的条目时
    /// 才采纳，所以这里失败不会改变路由，也不会让选择丢失。
    ///
    /// 但**失败必须可见**：旧实现把 `dispatch_raw` 的 `None`（没有模块认领）
    /// 当"没有 store 就跳过"直接 return，"选完过一会失效"在日志里一片空白，
    /// 只能靠翻源码定位（2026-12 排障耗时的主要来源）。
    pub(crate) fn persist_session_api_profile(
        self: &std::sync::Arc<Self>,
        session_id: &str,
        profile: Option<&str>,
    ) {
        // store 在模块里（独立仓库）——写入必须经命令通道回到**唯一写者**。
        // 宿主只持有镜像（只读），所以这里不能像迁移前那样直接改内存。
        if agent_module_workspace::store::parse_workspace_channel(session_id).is_none() {
            return;
        }
        let host = self.module_host();
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::debug!("no tokio runtime; workspace api profile persist skipped");
            return;
        };
        let agent = std::sync::Arc::clone(self);
        let team_id = self.team_id();
        let session_id = session_id.to_string();
        let profile = profile.map(str::to_string);
        handle.spawn(async move {
            let payload = serde_json::json!({
                "team_id": team_id,
                "session_id": session_id,
                "profile": profile,
            });
            // 三种结果都留痕：`Ok` 记 debug（正常），`Err` 与 `None` 各记一条
            // warn + Notice。回执而不是错误帧——持久化失败不该冻结该会话的
            // 流式行（2026-10 作用域普查结论），本次进程的路由仍然生效。
            match host
                .dispatch_raw(
                    agent_module_workspace::commands::SET_CONVERSATION_API_PROFILE,
                    payload,
                )
                .await
            {
                Some(Ok(_)) => {
                    tracing::debug!(
                        session = %session_id,
                        "workspace conversation api_profile persisted"
                    );
                }
                Some(Err(message)) => {
                    tracing::warn!(
                        session = %session_id,
                        %message,
                        "workspace conversation api_profile persist failed"
                    );
                    agent.emit(BackendEvent::Notice {
                        team_id: agent.team_id(),
                        session_id: Some(session_id.clone()),
                        ok: false,
                        message: format!("会话 {session_id} API 覆盖持久化失败：{message}"),
                    });
                }
                None => {
                    tracing::warn!(
                        session = %session_id,
                        command = agent_module_workspace::commands::SET_CONVERSATION_API_PROFILE,
                        "没有模块认领会话级 API 覆盖的持久化命令（workspace 未挂载？）"
                    );
                    agent.emit(BackendEvent::Notice {
                        team_id: agent.team_id(),
                        session_id: Some(session_id.clone()),
                        ok: false,
                        message: format!(
                            "会话 {session_id} 的 API 覆盖未能写入工作区对话（workspace 模块未挂载）；本次选择仍对当前进程生效"
                        ),
                    });
                }
            }
        });
    }

    /// 模块命令的**成功载荷**：能解成 `BackendEvent` 就发出去（否则什么也不做）。
    ///
    /// ## 为什么必须做这一步（2026-11：联邦全部命令静默无回执）
    ///
    /// `Contribution::Command` 的处理器签名是 `Result<Value, String>`。实测只有
    /// **联邦**把事件放在 `Ok` 里返回（`admin::handle_service` 结尾就是
    /// `serde_json::to_value(event)`）；其余命令域（session / shell / skills /
    /// provider / self-update / transcript）一律 `Ok(Null)`，事件由处理器自己
    /// 经宿主接缝发出。
    ///
    /// 此前这里写的是 `Ok(_) => {}`——载荷直接丢弃。于是联邦的命令**副作用照常
    /// 发生**（邀请 token 生成了、占位登记了、配置写回了），面板却收不到任何
    /// 回执：`RequestFederationInvite` 等 8 秒超时，向导只能报「未返回邀请串」。
    /// 这条链路上没有任何一处报错，所以它看起来像"联邦连不上"，实际是
    /// "结果没人转交"。
    ///
    /// 为什么不用"仅联邦特判"：`Ok(值)` 目前**没有任何消费方**（宿主一直丢弃），
    /// 所以把它统一解释成"要转发给前端的事件"不会影响既有模块（它们的值都是
    /// null，直接跳过）；而写成特判就得在宿主里维护一份联邦命令名清单，那正是
    /// 模块化想删掉的东西。
    ///
    /// 解不出 `BackendEvent` 时不吞掉：打一条 warn（模块与宿主的线格式漂移要
    /// 能看见），但也不 panic——一条命令的回执格式不对，不该带崩整个回合。
    pub(crate) fn emit_module_command_result(&self, payload: serde_json::Value) {
        if payload.is_null() {
            return;
        }
        match serde_json::from_value::<BackendEvent>(payload) {
            Ok(event) => self.emit(event),
            Err(error) => {
                tracing::warn!(
                    session = %self.team_id().unwrap_or_default(),
                    %error,
                    "模块命令返回的载荷不是合法的 BackendEvent（模块与宿主线格式漂移？）"
                );
            }
        }
    }

    pub async fn apply_command(self: &std::sync::Arc<Self>, cmd: BackendCommand) {
        // ---- 去主智能体：会话类命令按显式 team_id 路由 ----
        // 每个智能体一律平等；没有"默认人格"兜底，缺失 team_id 直接报错。
        if Self::requires_explicit_team(&cmd) {
            match Self::command_team_id(&cmd) {
                None => {
                    // **点名命令**（2026-11）：同一条规则管着 17 条命令，此前
                    // 一律回同一句话，"到底哪条命令没带 team_id" 只能靠猜
                    // （用户报障时连串命令同时被拒，看不出源头）。命令名进
                    // 回执与日志，界面上看得见、事后 journalctl 也查得到。
                    let command = cmd.kind_name();
                    tracing::warn!(command, "拒绝会话命令：缺少 team_id（本部署没有默认人格）");
                    self.emit(BackendEvent::Error {
                        session_id: None,
                        message: format!(
                            "命令 {command} 缺少 team_id：本部署没有默认智能体，请先在面板选择/创建智能体"
                        ),
                    });
                    return;
                }
                Some(target_id) => {
                    let current = self.team_id();
                    if current.as_deref() != Some(target_id) {
                        // 转发给目标人格（未知 team_id → 明确报错，不再回退默认）。
                        match self.registry().and_then(|r| r.resolve(target_id)) {
                            Some(agent) => {
                                Box::pin(agent.apply_command(cmd)).await;
                                return;
                            }
                            None => {
                                self.emit(BackendEvent::Error {
                                    session_id: None,
                                    message: format!("智能体 {target_id} 不存在"),
                                });
                                return;
                            }
                        }
                    }
                }
            }
        }
        // ── 命令域归模块（echo-fabric-arch v0.8 的 `Contribution::Command`）──
        //
        // 在落内置 match **之前**问一次模块：有模块声明处理这条命令就交给它，
        // 内置分支不再执行。于是"某个命令域归某个模块"是**注册关系**——
        // 模块未装/被禁用时，命令自然回落到内置分支（或明确报错），不需要在
        // 这里为每个模块写特判。
        //
        // **内置保留名单**：模块不能抢这些——它们是宿主的自我管理面，被抢走
        // 会让面板再也改不回来（禁用模块后无法重新启用）。命中保留名单时**不**
        // 分发，并记一条 warn（配置写错要能看见，而不是静默失效）。
        if !crate::modules::command_is_host_reserved(cmd.kind_name()) {
            // 每个受本 agent 处理的命令都会经过这里——所以**先 clone 一份**给
            // 模块分发，命中模块就返回，未命中再落下面的内置 match（此时 cmd
            // 仍然完好）。clone 的代价是每条命令一次，而命中模块时省下的是一整
            // 段宿主分支；命中不了时多一次 clone 也远小于一次面板往返。
            let probe = cmd.clone();
            // **按作用域分发**（2026-11 S10）：人格有自己的模块作用域时，
            // 命令在那一层执行——模块解析到的是**这个人格**的宿主适配器，
            // 而不是进程级核心服务代理的。无作用域（核心服务代理 / 未接线 /
            // 该命令域是进程级的）自动回落到进程级分发。
            let host = self.module_host();
            if let Some(outcome) = host.dispatch_command_for(self, &probe).await {
                match outcome {
                    // 成功载荷**要转发**：联邦把事件放在这里返回（原因见
                    // `emit_module_command_result` 的文档）——此前丢弃它，
                    // 于是联邦全部命令在面板上静默无回执。
                    Ok(payload) => self.emit_module_command_result(payload),
                    Err(message) => self.emit(BackendEvent::Error {
                        session_id: None,
                        message,
                    }),
                }
                return;
            }
        }
        match cmd {
            // ── 供应商 / API 命令域已迁进 `agent-module-provider-llm`（全模块化 S5）──
            //
            // 池的规则（`admin`）、命令名、载荷解析、事件形状与文案都在模块里
            // （`agent_module_provider_llm::commands`）；宿主接缝在
            // `AgentProviderCommandHost`（只做状态迁移的原子动作）。
            // 这里只剩"模块未启用"的兜底——模块禁用后命令明确报错，不静默。
            //
            // `RenameApi` **不在**本域：它改的是全局供应商池（进程级），由
            // [`crate::process_commands`] 在命令泵里处理；落到这里说明接线异常。
            BackendCommand::SwitchModel { .. }
            | BackendCommand::SwitchProvider { .. }
            | BackendCommand::SetSystemPrompt { .. }
            | BackendCommand::RequestSystemPrompt
            | BackendCommand::UpdateApiConfig { .. }
            | BackendCommand::SwitchApi { .. }
            | BackendCommand::SetSessionApi { .. }
            | BackendCommand::ClearSessionApi { .. }
            | BackendCommand::RequestRemoteApiProfiles { .. }
            | BackendCommand::TestApi { .. }
            | BackendCommand::QueryApiBalance { .. }
            | BackendCommand::QueryApiMetrics { .. }
            | BackendCommand::QueryApiChannels
            | BackendCommand::DeleteApi { .. }
            | BackendCommand::StartChatGptLogin
            | BackendCommand::CancelChatGptLogin
            | BackendCommand::SubmitChatGptLoginCode { .. }
            | BackendCommand::RequestChatGptStatus => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "API 命令由 echo-agent.provider.llm 模块处理，但该模块未启用".into(),
                });
            }
            // 通用模块调用（2026-11）：宿主不认识 `method` / `payload`，只按
            // `module` 找到模块并把调用送进它的命令分发表。**必回一条
            // `ModuleInvokeResult`**——模块未挂载 / 未声明该方法 / 调用失败
            // 都要让调用方拿到显式原因，绝不能静默（清单面板曾经就栽在
            // "命令发出去了、没人应答、前端永远等"上）。
            BackendCommand::InvokeModuleOp {
                module,
                method,
                payload,
            } => {
                let host = self.module_host();
                // 上下文从 payload 里取：模块的 `InvokeContext` 需要 team/session
                // 身份，而通用通道的载荷本来就是一个自由 JSON 对象——约定
                // `team_id` / `session_id` 两个键，缺省即无身份（模块自行决定
                // 是回落到全局还是报错）。
                let outcome = host
                    .dispatch_to_module(&module, &method, payload.clone())
                    .await;
                match outcome {
                    Some(Ok(data)) => self.emit(BackendEvent::ModuleInvokeResult {
                        module: module.clone(),
                        method: method.clone(),
                        ok: true,
                        data,
                        error: None,
                    }),
                    Some(Err(error)) => self.emit(BackendEvent::ModuleInvokeResult {
                        module: module.clone(),
                        method: method.clone(),
                        ok: false,
                        data: serde_json::Value::Null,
                        error: Some(error),
                    }),
                    None => self.emit(BackendEvent::ModuleInvokeResult {
                        module: module.clone(),
                        method: method.clone(),
                        ok: false,
                        data: serde_json::Value::Null,
                        error: Some(format!(
                            "模块 {module} 未挂载，或未声明方法 {method}（检查 modules.toml 与模块的 contribution 列表）"
                        )),
                    }),
                }
            }
            // 面板服务调用（`InvokeService`，2026-11）：**正常路径不经过这里**
            // ——它在进程级命令泵里就被消化了（`process_commands::try_handle`：
            // 服务没有归属人格，落到 agent 只会多绕一圈）。落到这里只有两种
            // 情况：命令泵的 manager 还没就绪（启动早期），或本部署根本没装
            // 服务注册表（嵌入式用法）。两种都必须回显式原因——静默会让面板
            // 一路等到超时，排查时也看不出"是没发出去、还是发了没人接"。
            BackendCommand::InvokeService {
                service,
                method,
                request_id,
                ..
            } => {
                self.emit(BackendEvent::ServiceInvokeResult {
                    service: service.clone(),
                    method: method.clone(),
                    request_id: request_id.clone(),
                    ok: false,
                    data: serde_json::Value::Null,
                    error: Some(
                        "面板服务命令未在进程级被处理（服务注册表未就绪，或本部署未装）"
                            .to_string(),
                    ),
                });
            }
            BackendCommand::RestartModule { id } => {
                // 防自锁：重启管理面模块 = 先卸下 management WS，Panel 立即
                // 断连且无法经界面恢复（与禁用同一条约束）。
                if id == crate::modules::MANAGEMENT_PANEL_MODULE_ID {
                    self.emit(BackendEvent::ModuleOpResult {
                        id: id.clone(),
                        op: "restart".into(),
                        ok: false,
                        message: "管理面模块承载 management 通道，重启会断开 Panel；如需重载请重启 Core 服务".into(),
                    });
                    return;
                }
                // 外部条目使用 supervisor 的热替换：replacement 握手成功后
                // 原子切换流量并排空旧进程；握手失败时旧实例继续服务。
                let result = if self.module_host().is_external_entry(&id) {
                    self.module_host()
                        .upgrade_subprocess(&id, std::time::Duration::from_secs(30))
                        .await
                } else {
                    self.module_host().restart(&id)
                };
                match result {
                    Ok(()) => {
                        self.emit(BackendEvent::ModuleOpResult {
                            id: id.clone(),
                            op: "restart".into(),
                            ok: true,
                            message: format!("{id} 已重启"),
                        });
                    }
                    Err(error) => {
                        self.emit(BackendEvent::ModuleOpResult {
                            id: id.clone(),
                            op: "restart".into(),
                            ok: false,
                            message: format!("restart {id} failed: {error}"),
                        });
                    }
                }
                // 两种结果都刷新列表：失败时状态同样可能已变（停下来了但没起来）。
                self.emit_modules_list().await;
            }
            // 工具管理面命令域已迁进 `agent-module-tools`（全模块化 S3：
            // 清单与启停本来就是这个模块拥有的东西）。这里只剩兜底。
            BackendCommand::RequestToolsList | BackendCommand::ToggleTool { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "工具命令由 echo-agent.tools.builtin 模块处理，但该模块未启用".into(),
                });
            }
            BackendCommand::RequestModulesList => {
                self.emit_modules_list().await;
            }
            BackendCommand::RenameApi { .. } => {
                // RenameApi 是**进程级**命令（改的是全局供应商池，不是某个人格），
                // 由 [`crate::process_commands`] 在命令泵里处理。这里 fail-closed。
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "API 改名应由进程级处理器处理（命令泵接线异常）".into(),
                });
            }
            // Shell 命令域已迁进 `agent-module-tools`（全模块化 S3：与 `shell_*`
            // 工具同属一个模块，会话的模型侧与面板侧不再横跨模块边界）。
            // 这里只剩"模块未启用"的兜底——模块禁用后命令明确报错，不静默。
            BackendCommand::RequestShellSessions { .. }
            | BackendCommand::ShellStart { .. }
            | BackendCommand::ShellExec { .. }
            | BackendCommand::ShellStop { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "shell 命令由 echo-agent.tools.builtin 模块处理，但该模块未启用"
                        .into(),
                });
            }
            // 技能命令域已迁进 `agent-module-skills`（全模块化 S3）：技能表、
            // frontmatter、目录校验、`.sources.json`、git 安装与列表投影都在
            // 那里。这里只剩"模块未启用"的兜底。
            BackendCommand::RequestSkillsList
            | BackendCommand::ReloadSkills
            | BackendCommand::ToggleSkill { .. }
            | BackendCommand::SaveSkill { .. }
            | BackendCommand::DeleteSkill { .. }
            | BackendCommand::InstallSkillFromGit { .. }
            | BackendCommand::UpdateSkillFromGit { .. }
            | BackendCommand::RemoveSkillSource { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "技能命令由 echo-agent.skills.dir 模块处理，但该模块未启用".into(),
                });
            }
            // ── 会话视图命令域已迁进 `agent-module-management`（全模块化 S5）──
            //
            // 面板要看到什么（快照顺序 / 增量与全量的 full 标志 / 分页 /
            // 历史派生 / 推理瘦身）是**线契约投影**，与显示时间线的投影策略
            // 同源——那套规则已经在 `agent-module-management`（`timeline` /
            // `history` / `session_view`）。宿主只剩数据：`TrunkStore` 的窗口
            // 与事件日志。这里只是"模块未启用"的兜底。
            //
            // **写操作不在本域**：ClearHistory / ArchiveHistory /
            // CompactHistory / CancelRequestedWork / SendMessage 动的是会话
            // 真源与 turn 驱动（宿主骨架），仍由下面的分支处理。
            BackendCommand::RequestState
            | BackendCommand::RequestContext { .. }
            | BackendCommand::RequestTrunkTimeline { .. }
            | BackendCommand::RequestTimelineEarlier { .. }
            | BackendCommand::RequestSessionHistory { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "会话视图命令由 echo-agent.management.panel 模块处理，但该模块未启用"
                        .into(),
                });
            }
            // ── 会话写命令（清理 / 归档 / 压缩）已迁进 `agent-module-session` ──
            //
            // 校验（session_id 缺失 = 拒绝）、fail-closed 文案、归档进度事件、
            // 清理后重发真实剩余时间线、回执——全在模块的 `commands` 域。宿主
            // 只留"只有它做得了"的四件事（人格解析 / 压缩 / 快照 / 覆盖表），
            // 见 `AgentSessionCommandHost`。这里只剩"模块未启用"的兜底。
            BackendCommand::ClearHistory { .. }
            | BackendCommand::ArchiveHistory { .. }
            | BackendCommand::CompactHistory { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message:
                        "会话写命令（清理/归档/压缩）由 echo-agent.session 模块处理，但该模块未启用"
                            .into(),
                });
            }
            BackendCommand::CancelRequestedWork {
                session_id,
                all,
                team_id: _,
            } => {
                let cancelled = self.cancel_requested_work(&session_id, all).await;
                self.emit(BackendEvent::Error {
                    session_id: Some(session_id.clone()),
                    message: format!("已取消 {cancelled} 个进行中的任务"),
                });
            }
            BackendCommand::RequestTeamsList => {
                self.emit_teams_list().await;
            }
            // 团队 CRUD（SaveTeam / DeleteTeam / ToggleTeam）：**进程级命令**，
            // 由 [`crate::process_commands`] 在命令泵里先处理，不该到达任何
            // 人格。这里保留一个 fail-closed 兜底——真到了这里说明命令泵的
            // 接线坏了，要能看见（改造前它们是 `require_admin()` + 静默降级）。
            BackendCommand::SaveTeam { .. }
            | BackendCommand::DeleteTeam { .. }
            | BackendCommand::ToggleTeam { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "团队管理命令应由进程级处理器处理（命令泵接线异常）".into(),
                });
            }

            BackendCommand::SendMessage {
                session_id,
                content,
                images,
                files,
                team_id: _,
            } => {
                // 懒加载（2026-11）：**第一次真正要用这份历史**时才读盘。
                // 启动期不读，闲置人格就不占那份 20 MB 事件日志的内存。
                //
                // 跨组闭环（2026-11）：坏档 / 读失败必须**拒绝这条消息**，
                // 错误对用户可见。失败态下 append 只 warn、落盘被拒——turn
                // 会产出一条"重启后不存在"的假回复（历史/时间线双丢）。
                if let Err(error) = self.trunk.ensure_loaded_or_err().await {
                    self.emit(BackendEvent::Error {
                        session_id: Some(session_id.clone()),
                        message: format!("会话历史加载失败，已拒绝发送：{error}"),
                    });
                    return;
                }
                // Parse or fall back to local TUI session key.
                let key = SessionKey::parse(&session_id).unwrap_or_else(SessionKey::local_tui);
                // 工作区通道（激活 = 进入项目对话）：昵称解析为工作区名，重建
                // 不退化（正常路径由激活 ensure 注册，这里是兜底）。
                let nickname = if key.scope == "workspace" {
                    // 昵称来自模块推送的镜像（不再有宿主 store）。
                    self.workspace_mirror()
                        .and_then(|mirror| {
                            mirror
                                .snapshot()
                                .sessions
                                .into_iter()
                                .find(|ws| ws.id == key.scope_id)
                        })
                        .map(|ws| ws.name)
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| key.scope_id.clone())
                } else {
                    "local user".into()
                };
                let session = self.trunk.get_or_create(&key, nickname, None);
                let sid = session.id.clone();
                let received_at_ms = chrono::Utc::now().timestamp_millis();
                let message_sequence = self.next_message_sequence();
                // 面板上传的图片是 data URI（base64 内嵌）：在这里落盘并改
                // 写为 `/media/<id>` 引用，后续链路（事件/日志/时间线）只带
                // 引用；发往 LLM 前由投影出口还原为 data URI（2026-09-24）。
                let images: Vec<String> = images
                    .iter()
                    .map(|image| echo_defs::media_store::spill_or_keep(image))
                    .collect();
                // 面板拖入的文件（2026-11）：字节在这里落盘，agent 只拿到
                // 绝对路径——与平台上传的文件走同一个结构（`IncomingFile`），
                // 所以 agent 侧无需区分来源，`read_file` 直接读。
                //
                // 单个文件失败**不拖垮整条消息**：失败原因写进 `error` 随消息
                // 一起交给 agent（"你发了个 30 MB 的文件，太大没存下"是有效
                // 信息），而不是让用户的消息整个发不出去。
                let files: Vec<echo_defs::chat::IncomingFile> = files
                    .iter()
                    .map(|file| save_pending_file(&sid, file))
                    .collect();
                // Notify TUI that a session exists so it can set active_session_id.
                self.emit(BackendEvent::SessionUpdated {
                    session: session.info(String::new(), &self.node_identity()),
                });
                self.emit(BackendEvent::MessageReceived {
                    session_id: sid.clone(),
                    instance_name: "local".into(),
                    platform: key.platform.clone(),
                    user_id: key.user_id.clone(),
                    user_name: "local user".into(),
                    channel: match &*key.scope {
                        "group" => format!("group:{}", key.scope_id),
                        _ => "direct".into(),
                    },
                    group_name: None,
                    content: content.clone(),
                    images: images.clone(),
                    files: files.clone(),
                    timestamp: received_at_ms / 1000,
                    received_at_ms,
                    message_sequence,
                    team_id: None,
                });
                let backend_input = serde_json::json!({
                    "event": "backend_message",
                    "message_sequence": message_sequence,
                    "received_at_ms": received_at_ms,
                    "session": {
                        "id": sid,
                        "platform": key.platform,
                        "scope": key.scope,
                        "scope_id": key.scope_id,
                        "user_id": key.user_id
                    },
                    "content": content,
                    "images": images,
                    "files": files.iter().map(|file| serde_json::json!({
                        "name": file.name,
                        "path": file.path,
                        "size": file.size,
                        "error": file.error,
                    })).collect::<Vec<_>>()
                });
                let backend_input = crate::input_marker::wrap_hook_value("backend", &backend_input);
                tracing::info!(
                    message_sequence,
                    session = %session.id,
                    received_at_ms,
                    "backend message received"
                );
                match self.process_message(&session, &backend_input).await {
                    Ok(reply) => {
                        self.emit(BackendEvent::AgentOutput {
                            session_id: sid,
                            content: reply,
                            branch_id: None,
                            team_id: None,
                        });
                    }
                    Err(e) => {
                        self.emit(BackendEvent::Error {
                            session_id: Some(sid),
                            message: e.to_string(),
                        });
                    }
                }
            }
            // ---- ModuleInstance management ----
            // 实例（adapter）命令域已迁进 `agent-module-tools`（全模块化 S3：
            // 与 `instance_*` 工具同一个模块；清单投影也搬过去了——"这个平台
            // 有哪些展示字段"是适配器能力的知识）。这里只剩"模块未启用"的
            // 兜底：面板点了按钮必须有回应，不能静默。
            BackendCommand::StartInstance { .. }
            | BackendCommand::StopInstance { .. }
            | BackendCommand::RestartInstance { .. }
            | BackendCommand::RequestInstanceStatus
            | BackendCommand::StartAllInstances
            | BackendCommand::StopAllInstances => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "实例命令由 echo-agent.tools.builtin 模块处理，但该模块未启用".into(),
                });
            }
            BackendCommand::InvokeInstanceOp { .. } => {
                // 通用实例管理方法转发也归 `agent-module-tools`（见
                // `instance_ops`）；未启用时明确报错，不让面板等超时。
                self.emit(BackendEvent::InstanceOpResult {
                    instance: String::new(),
                    method: String::new(),
                    result: serde_json::Value::Null,
                    error: Some(
                        "实例命令由 echo-agent.tools.builtin 模块处理，但该模块未启用".into(),
                    ),
                });
            }
            // 工作区命令域：**已迁入 `echo-agent.workspace` 模块**
            // （`Contribution::Command`）。走上面的模块分发路径；这里只剩
            // "模块没装/被禁用"的兜底——那种情况下用户点了按钮得有回应，
            // 不能静默。
            BackendCommand::RequestWorkspaceSessions { .. }
            | BackendCommand::SaveWorkspaceSession { .. }
            | BackendCommand::DeleteWorkspaceSession { .. }
            | BackendCommand::ActivateWorkspaceSession { .. }
            | BackendCommand::RequestWorkspaceGitStatus { .. }
            | BackendCommand::FetchWorkspaceGit { .. }
            | BackendCommand::RequestWorkspaceFiles { .. }
            | BackendCommand::RequestBrowseDirectories { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "workspace 模块未启用（该命令由 echo-agent.workspace 处理）".into(),
                });
            }
            // ProDoc 文档域：由 `echo-agent.prodoc` 模块处理（上面的模块分发）。
            // 落到这里说明模块没装 / 被禁用——给明确文案，别让面板画布空转。
            BackendCommand::RequestProDocBundle { .. }
            | BackendCommand::BrowseProDocDirs { .. }
            | BackendCommand::ProDocRoots
            | BackendCommand::ReadProDocFile { .. }
            | BackendCommand::SaveProDocFile { .. }
            | BackendCommand::DeleteProDocFile { .. }
            | BackendCommand::ProDocCheck { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "prodoc 模块未启用（该命令由 echo-agent.prodoc 处理）".into(),
                });
            }
            // 联邦 / 自更新命令域已迁进 `agent-module-federation`（全模块化
            // S3）：实现仍在组合根（`Federation` 句柄与 `ConfigStore` 是它的
            // 所有物，经 `ports.command_handler` 下发），但**归属关系**归模块
            // ——宿主不再需要这段 match，也不再有"谁来处理"的判断。
            BackendCommand::SaveFederationPeer { .. }
            | BackendCommand::DeleteFederationPeer { .. }
            | BackendCommand::RequestFederationStatus
            | BackendCommand::RequestFederationDirectory
            | BackendCommand::RequestFederationInvite
            | BackendCommand::MigrateSession { .. } => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "联邦命令由 echo-agent.federation 模块处理，但该模块未启用".into(),
                });
            }
            // 自更新命令域已迁进 `agent-module-self-update`（全模块化 S5）：
            // updater 单元名、状态文件布局、重入判定都在那里。此前它们既是
            // `HOST_RESERVED`（模块不得接管）又只经模块分发可达——两条命令
            // 必失败，且文案误报"联邦模块未启用"。现在归属明确、兜底准确。
            BackendCommand::RequestSelfUpdate | BackendCommand::RequestSelfUpdateStatus => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: "自更新命令由 echo-agent.selfupdate 模块处理，但该模块未启用".into(),
                });
            }
        }
    }

    /// Emit the full skill list (`BackendEvent::SkillsList`).
    /// 广播技能清单（**投影在模块里**：`agent_module_skills::commands::skills_list`）。
    ///
    /// 保留这个入口是因为"保存人格后刷新列表"发生在宿主的管理面流程里
    /// （`process_commands`），那处不必为此构造模块 handler——但它读的仍是
    /// 模块导出的同一份投影，不是第二套实现。
    pub async fn emit_skills_list(&self) {
        if let Some(controller) = self.prompt.capability_controller() {
            controller.emit_list().await;
        }
    }

    /// Emit the team list (`BackendEvent::TeamsList`).
    pub async fn emit_teams_list(&self) {
        let teams = self.registry().map(|m| m.infos()).unwrap_or_default();
        self.emit(BackendEvent::TeamsList { teams });
    }

    /// 模块**提供**的服务键（依赖树的"我贡献什么"半边）。
    ///
    /// 这些键就是各模块 crate 里声明的服务常量（`agent-module-session` 的
    /// `SESSION_FACTORY_SERVICE`、`agent-module-loop` 的 `SERVICE_KEY` 等），
    /// Core 与模块之间的契约。大多数模块不提供任何服务（只消费宿主接缝），
    /// 返回空。
    /// Emit the full module list (`BackendEvent::ModulesList`).
    pub async fn emit_modules_list(&self) {
        let modules: Vec<crate::event::ModuleInfo> = self
            .module_host()
            .descriptors()
            .into_iter()
            // 清单的语义是「当前挂载的模块」，不是「曾经发现的模块」：
            // 禁用即卸载，已卸载的模块不再出现在管理面清单里。
            .filter(|d| d.enabled)
            .map(|d| {
                // id 在 move 进 ModuleInfo 之前取一份，用于查 provides 映射。
                let _id = d.id.clone();
                // 作用域由 kind 派生（Core 是唯一计算方，Panel 只显示）。
                // 在 move 掉 `d.kind` 之前算好。
                let gating = crate::modules::scope_of_kind(&d.kind).as_str().to_string();
                crate::event::ModuleInfo {
                    id: d.id.clone(),
                    name: d.name,
                    version: d.version,
                    kind: d.kind,
                    description: d.description,
                    tag: d.tag,
                    author: d.author,
                    builtin: d.builtin,
                    runtime: d.runtime,
                    package: d.package,
                    gating,
                    error: d.error,
                    config_origin: d.config_origin,
                    state: d.state,
                    restarts: d.restarts,
                    generation: d.generation,
                    source_path: d.source_path,
                    command: d.command,
                    args: d.args,
                    env_keys: d.env_keys,
                    required_services: d.required_services,
                    // 真实来源：模块清单的 `provides`（模块自己声明）。
                    // 此前这里读一张硬编码表（4 个模块），与真实 `provide`
                    // 调用是两处独立源——新增模块没人会记得补。
                    provides_services: d.provided_services,
                    optional_services: d.optional_services,
                    pending_services: d.pending_services,
                    subscribed_events: d.subscribed_events,
                }
            })
            .collect();
        self.emit(BackendEvent::ModulesList { modules });
    }
}

/// 从 `ReloadSkills` 的处理臂抽出时的批量重载助手——**现在只有测试用它**
/// （生产路径的重载已随命令域迁进 `agent-module-skills`，由
/// `SkillsCommandHost::reload` 表达）。保留它是为了让"跨人格生效"这条不变量
/// 继续有断言守着：等 `AgentSkillsCommandHost::reload` 的多人格版本落地后，
/// 这段和它的测试一起删。
#[cfg(test)]
pub(crate) async fn reload_skills_into<'a>(
    dir: &str,
    targets: impl IntoIterator<Item = (&'a str, &'a Agent)>,
) -> (usize, usize, Vec<String>) {
    let mut updated = 0usize;
    let mut checked = 0usize;
    let mut failures = Vec::new();
    for (id, agent) in targets {
        checked += 1;
        match agent.reload_skills(dir).await {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(error) => failures.push(format!("{id}: {error}")),
        }
    }
    (updated, checked, failures)
}

#[cfg(test)]
mod reload_skills_tests {
    use super::reload_skills_into;
    use crate::agent::Agent;
    use crate::config::AgentConfig;
    use crate::skill::SkillRegistry;
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("echo-reload-skills-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(dir: &std::path::Path, name: &str, description: &str) {
        let skill_dir = dir.join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\nbody"),
        )
        .unwrap();
    }

    fn agent_with_skills(dir: &std::path::Path) -> Agent {
        Agent::new(
            Arc::new(crate::agent::tests::MockProvider {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                reply: String::new(),
            }),
            AgentConfig {
                skills_dir: dir.to_string_lossy().into_owned(),
                ..Default::default()
            },
            SkillRegistry::discover(&dir.to_string_lossy()).unwrap(),
            crate::tool::ToolRegistry::new(),
            Arc::new(echo_defs::module_instance::InstanceRegistry::new()),
        )
    }

    /// 广播语义（面板「重载技能」的正确性依据）：磁盘上的新技能必须到达
    /// **每个**目标代理的注册表，而不只是收到命令的那一个。
    #[tokio::test]
    async fn reload_skills_into_updates_every_target() {
        let dir = temp_dir("broadcast");
        write_skill(&dir, "alpha", "第一个技能");
        let a = agent_with_skills(&dir);
        let b = agent_with_skills(&dir);
        let dir_str = dir.to_string_lossy().into_owned();

        // 初始：两个代理都没有 beta。
        let (updated, checked, failures) =
            reload_skills_into(&dir_str, [("a", &a), ("b", &b)]).await;
        assert_eq!((updated, checked, failures.len()), (0, 2, 0), "无变化");

        // 磁盘新增技能 → 再次重载：两个都要拿到。
        write_skill(&dir, "beta", "第二个技能");
        let (updated, checked, failures) =
            reload_skills_into(&dir_str, [("a", &a), ("b", &b)]).await;
        assert_eq!(
            (updated, checked, failures.len()),
            (2, 2, 0),
            "两个代理都更新"
        );
        for agent in [&a, &b] {
            let mut names = agent.prompt.skills.lock().await.names();
            names.sort();
            assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);
        }

        // 修改既有技能内容 → 重载换新（名字不变也算更新）。
        write_skill(&dir, "alpha", "描述已更新");
        let (updated, ..) = reload_skills_into(&dir_str, [("a", &a)]).await;
        assert_eq!(updated, 1);

        // 缺目录：不 panic，报错进入 failures。
        let (updated, checked, failures) =
            reload_skills_into("/nonexistent-skills-dir", [("a", &a)]).await;
        assert_eq!(updated, 0);
        assert_eq!(checked, 1);
        // 目录不存在时 reload_skills 返回 Ok(false)（静默），仅真实解析
        // 错误才进 failures——这里断言不 panic 且计数正确即可。
        assert!(failures.len() <= 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 把一个面板上传的文件落盘，返回给 agent 看的结构。
///
/// 失败**不返回 Err**：原因写进 `error` 字段随消息交给 agent。让整条消息
/// 因为一个附件存不下而失败，用户会看到"消息发不出去"却拿不到任何解释。
pub(crate) fn save_pending_file(
    session_id: &str,
    file: &agent_module_management::protocol::PendingFile,
) -> echo_defs::chat::IncomingFile {
    let name = echo_defs::attachment_store::sanitize_file_name(&file.name);
    let saved = echo_defs::attachment_store::decode_base64(&file.data).and_then(|bytes| {
        let size = bytes.len() as u64;
        echo_defs::attachment_store::save_attachment(session_id, &name, &bytes)
            .map(|path| (path, size))
    });
    match saved {
        Ok((path, size)) => echo_defs::chat::IncomingFile {
            name,
            path: Some(path.display().to_string()),
            size,
            error: None,
        },
        Err(error) => {
            tracing::warn!(%error, file = %name, "attachment save failed");
            echo_defs::chat::IncomingFile {
                name,
                path: None,
                size: 0,
                error: Some(error),
            }
        }
    }
}

/// 串行化所有会改进程级 `ECHO_ATTACHMENT_DIR` 的测试。
///
/// cargo test 默认多线程：两个用例同时设置/清除这个变量，会互相把对方的
/// 落盘目录换掉——失败形态是"文件找不到了"，而且只在特定调度下复现。
///
/// 用 `tokio::sync::Mutex`（异步感知）而非 `std::sync::Mutex`：端到端用例的
/// 临界区要跨 `apply_command` 的 `.await`，守卫必须活得比 await 长，而
/// `std` 守卫跨 await 既不安全也不是 `Send`。同步用例用 `blocking_lock()`
/// 拿同一把锁，互斥语义不变。
#[cfg(test)]
pub(crate) static ATTACHMENT_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod save_pending_file_tests {
    use crate::agent::commands::save_pending_file;
    use agent_module_management::protocol::PendingFile;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "echo-attach-save-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 落盘成功：返回的是**可读的绝对路径**——这是 agent 唯一依赖的东西。
    #[test]
    fn saves_and_reports_absolute_path() {
        let _guard = super::ATTACHMENT_ENV_LOCK.blocking_lock();
        let root = temp_dir("ok");
        // ECHO_ATTACHMENT_DIR 是进程级环境变量：这里直接调 `_in` 版本会绕过
        // `save_pending_file`（它读默认目录），所以改环境变量并串到同一测试内
        // 完成读写——用互斥锁避免与其它测试交叉。

        // SAFETY: 测试内单线程读写该变量；其它测试不设它。
        unsafe { std::env::set_var("ECHO_ATTACHMENT_DIR", &root) };
        let file = PendingFile {
            name: "报告.pdf".into(),
            data: "aGVsbG8=".into(), // "hello"
        };
        let saved = save_pending_file("local:tui::u1", &file);

        assert!(saved.error.is_none(), "{:?}", saved.error);
        let path = saved.path.expect("saved path");
        assert!(path.starts_with('/'), "must be absolute: {path}");
        assert!(path.ends_with("报告.pdf"), "{path}");
        assert_eq!(saved.size, 5);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");

        let _ = std::fs::remove_dir_all(&root);
        unsafe { std::env::remove_var("ECHO_ATTACHMENT_DIR") };
    }

    /// 失败不 panic、不返回 Err：原因进 `error` 随消息交给 agent。
    /// 让整条消息因为一个附件存不下而失败，用户拿不到任何解释。
    #[test]
    fn reports_failure_instead_of_dropping_message() {
        let _guard = super::ATTACHMENT_ENV_LOCK.blocking_lock();
        let file = PendingFile {
            name: "../../etc/passwd".into(),
            data: "!!!not base64!!!".into(),
        };
        let saved = save_pending_file("s", &file);
        assert!(saved.path.is_none());
        assert!(
            saved
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("base64"),
            "unexpected error: {:?}",
            saved.error
        );
        // 名字已消毒：即使用户看到错误也要看到安全的形状。
        assert_eq!(saved.name, "passwd");
        // 未落盘时 size 为 0（没有可信的字节数）。
        assert_eq!(saved.size, 0);
    }
}

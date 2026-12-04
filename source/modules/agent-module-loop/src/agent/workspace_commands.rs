//! 工作区模块的**宿主侧残留**（store 与命令域都已在模块仓里）。
//!
//! 模块（独立仓 `agent-module-workspace`）拥有会话文档、git 采集、文件浏览、
//! 命令域与提示词文案；宿主只保留与**会话子系统**绑定的三件事：
//!
//! 1. [`Agent::ensure_workspace_channel_for_active`]：把"激活的工作区"变成一条
//!    会话通道（`TrunkStore` 的操作）。通道是宿主的会话模型，模块不该认识它；
//! 2. [`Agent::workspace_after_change`]：收到模块快照后的落点——确保通道、
//!    恢复会话级 API 覆盖、广播 `SessionUpdated` / `WorkspaceSessions`；
//! 3. `emit_workspace_*`：两个广播辅助（被上面两处使用）。
//!
//! **数据从哪来**：模块每次成功变更 `emit workspace.changed`，组合根的事件桥
//! 把快照写进 [`crate::agent::workspace_mirror::WorkspaceMirror`] 再调
//! [`Agent::apply_workspace_snapshot`]。宿主只读镜像，永不写 store——单向数据流，
//! 不给"两份状态分叉"留缝。
//!
//! **冷启动怎么恢复（C3c）**：`workspace.changed` 只在变更时发，重启后镜像必然
//! 是空的（磁盘上有激活会话，却没有任何事件）。恢复复用具成的读命令
//! `RequestWorkspaceSessions`——模块从**权威 store** 读快照，以
//! `workspace.backend_event` 回执。回执经 [`Agent::adopt_workspace_sessions`]
//! 补种镜像（只补一次，见 `WorkspaceMirror::seed_if_unseeded`），随后走的就是
//! 下面这条既有的一半（通道注册 + 广播）。触发点两个：组合根启动时逐人格拉
//! 一次、面板任何时候重发 `RequestWorkspaceSessions`。
//!
//! 历史：早先这里还有 565 行命令 match（Phase 3 ⑤ 迁进内置模块），2026-11 随
//! 模块独立成仓，命令域与 store 一起离开 Core；此处只剩会话通道这一半。

use std::sync::Arc;

use crate::agent::workspace_mirror::WorkspaceSnapshot;
use crate::agent::Agent;
use crate::event::BackendEvent;

impl Agent {
    /// 确保当前激活工作区的本地通道会话已注册（激活 = 进入项目对话）。
    ///
    /// 返回刷新后的通道会话（昵称 = 最新工作区名），None = 未激活 / 未挂载
    /// 镜像。幂等：重复调用只刷昵称与活跃时间。
    pub(crate) fn ensure_workspace_channel_for_active(&self) -> Option<crate::session::Session> {
        let (active, conv) = self.workspace_mirror()?.snapshot().active_pair()?;
        // 多对话：通道 scope_id 由 (工作区, 对话) 派生——存量主对话 = 裸 ws id，
        // 其余对话 = `<ws>/<conv>`。派生规则与模块侧同源（模块仓 `store` 模块）。
        let scope = agent_module_workspace::store::channel_scope_id(&active.id, &conv);
        // 通道昵称：工作区名 + 对话名（多对话时在会话列表可区分）。
        let name = if conv.legacy {
            active.name.clone()
        } else {
            format!("{} · {}", active.name, conv.name)
        };
        Some(self.trunk.ensure_workspace_channel(&scope, &name))
    }

    /// 工作区状态变更后的统一广播（模块快照的落点）：
    ///
    /// 1. active 存在 → 确保通道会话注册并推送 `SessionUpdated`（面板据此
    ///    把通道加进会话列表/刷新昵称）；
    /// 2. 广播 `WorkspaceSessions`（列表 + 激活标记）——面板的「本地当前
    ///    对话」按 active 投影切换（见文档 §工作区会话与项目通道）。
    ///
    /// 面板命令与模型侧 `workspace` 工具（use/create/delete）最终都走到这里
    /// ——它们改的是模块里的 store，事件把变化送回宿主。
    pub(crate) async fn workspace_after_change(&self) {
        if let Some(session) = self.ensure_workspace_channel_for_active() {
            // 会话级 API：**采纳**对话文档里的覆盖，但绝不因为"文档没值"
            // 就清除已有覆盖（2026-12 用户报障的根因）。
            //
            // 旧实现是无覆盖就 `set_session_provider("")`，于是任何一次工作区
            // 变更（改目录、保存表单、JSON 导入、甚至刷新触发的回写）都会把
            // 用户刚设的会话级 API 清掉——表现为"选完刷新又变回默认"。
            //
            // 现在的规则是单向的：store 有决定就以 store 为准；store 没有决定
            // 且文档有值才迁入。三者各自的判定见 `adopt_workspace_api_profile`。
            let session_id = session.id.clone();
            if let Some((_, conv)) = self
                .workspace_mirror()
                .and_then(|mirror| mirror.snapshot().active_pair())
            {
                self.adopt_workspace_api_profile(&session_id, conv.api_profile.as_deref())
                    .await;
            }
            self.emit(BackendEvent::SessionUpdated {
                session: session.info(String::new(), &self.node_identity()),
            });
        }
        self.emit_workspace_sessions();
    }

    /// **冷启动恢复**：把模块的 `WorkspaceSessions` 回执补种进镜像，再跑
    /// [`Self::workspace_after_change`] 那半段（通道注册 + `SessionUpdated` +
    /// 广播）。返回是否真的补种了（`false` = 忽略，不是失败）。
    ///
    /// 为什么是"回执"而不是自己读 store：store 归模块所有（见模块仓文档），
    /// 宿主唯一合法的读法就是这条既有命令——`RequestWorkspaceSessions` 由模块
    /// 从权威 store 读快照并以 `workspace.backend_event` 回执，面板本来就在用
    /// 它。恢复因此**不加命令、不加权限、不改线格式**。
    ///
    /// 三道闸（任一不满足就保持镜像原样，绝不覆盖合法状态）：
    ///
    /// 1. **人格归属**：回执必须指名本人格。组合根已按 `team_id` 路由过一遍，
    ///    这里是第二道——镜像一旦被别人的数据种子化，这次运行就再也没有第二
    ///    次补种机会；
    /// 2. **载荷合法**：走严格解析（[`WorkspaceSnapshot::try_from_event_payload`]），
    ///    坏载荷只记日志。宽松解析会把"线格式漂移"变成空快照，在恢复路径上
    ///    等于抹掉合法状态；
    /// 3. **只补一次**：镜像已有来源（变更事件或首次补种）就不接受回执——
    ///    `WorkspaceSessions` 与 `workspace.changed` 都**没有版本/序号**，宿主
    ///    无法区分"迟到的回执"与"更新的变更事件"，所以只承诺这条可验证的
    ///    子集（详见 [`WorkspaceMirror::seed_if_unseeded`]）。
    pub fn adopt_workspace_sessions(self: &Arc<Self>, reply: &serde_json::Value) -> bool {
        // 1) 人格归属：回执里的 team_id 必须与本人格一致。
        let claimed = reply
            .get("team_id")
            .and_then(|value| value.as_str())
            .filter(|id| !id.is_empty());
        let own = self.team_id();
        if claimed.is_none() || claimed != own.as_deref() {
            tracing::debug!(
                claimed = ?claimed,
                own = ?own,
                "workspace 会话回执不属于本人格，忽略（镜像保持原样）"
            );
            return false;
        }
        let Some(mirror) = self.workspace_mirror() else {
            return false;
        };
        // 2) 载荷合法：严格解析，坏载荷不写镜像。
        let snapshot = match WorkspaceSnapshot::try_from_event_payload(reply) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "workspace 会话回执载荷不合法，忽略（镜像保持原样；模块与宿主线格式漂移？）"
                );
                return false;
            }
        };
        // 3) 只补一次：已有来源就不覆盖。
        if !mirror.seed_if_unseeded(snapshot) {
            tracing::debug!("workspace 镜像已有来源，忽略重复/迟到的会话回执");
            return false;
        }
        tracing::info!(
            team_id = own.as_deref().unwrap_or_default(),
            active = ?mirror.snapshot().active,
            sessions = mirror.snapshot().sessions.len(),
            "workspace 镜像已由会话回执补种（冷启动恢复）"
        );
        // 宿主那半段：与 `workspace.changed` 走同一条路径（通道注册 + 会话级
        // API 覆盖 + 两个广播）。事件桥是同步闭包，而续接 provider 需要 await。
        let agent = Arc::clone(self);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                agent.workspace_after_change().await;
            });
        } else {
            tracing::debug!("no tokio runtime; workspace recovery broadcast skipped");
        }
        true
    }

    /// Emit the current workspace session list snapshot（读镜像，不读 store）。
    fn emit_workspace_sessions(&self) {
        let Some(mirror) = self.workspace_mirror() else {
            self.emit_workspace_unavailable();
            return;
        };
        let snapshot = mirror.snapshot();
        let active_conversation = snapshot.active_pair().map(|(_, conv)| conv.id);
        self.emit(BackendEvent::WorkspaceSessions {
            team_id: self.team_id(),
            sessions: snapshot.sessions.iter().map(to_protocol_session).collect(),
            active: snapshot.active.clone(),
            active_conversation,
        });
    }

    /// 清空被删对话的通道历史（模块 `workspace.conversation_deleted` 的落点）。
    ///
    /// 删除对话 = 该对话的上下文不再可达，历史没有任何入口能读——留着只占
    /// 事件日志。与面板 `ClearHistory` 同一路径（`TrunkStore::clear_session`）。
    ///
    /// **在途 turn（PR3，保守接入）**：删除同样先取消该通道已登记的 turn，
    /// 再限时拿 `turn_queue`；超时则**放弃清理**（历史留着，不让旧 turn 与
    /// clear 交错写同一会话）。没有 Session 身份时保持原行为（直接清）。
    /// 这里只保护走 `turn_queue` 的入站 turn——与 `quiesce_session` 的旁路
    /// 清单一致，不声称排空所有写者。
    pub fn clear_workspace_conversation_channel(
        &self,
        workspace_id: &str,
        conversation: &agent_module_workspace::wire::WorkspaceConversationInfo,
    ) {
        let scope = agent_module_workspace::store::channel_scope_id(workspace_id, conversation);
        let session_id = crate::session::SessionKey::local_workspace(&scope).to_session_id();
        let trunk = self.trunk.clone();
        let session = self.trunk.get(&session_id);
        // 已登记的排队 turn 会走 `acquire_turn_slot` 的取消分支，不会在
        // clear 之后再 append（与 clear/archive 的 quiesce 同一条纪律）。
        self.cancel_inbound_turns(&session_id, true);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _turn_guard = match session {
                    Some(session) => Some(
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(30),
                            std::sync::Arc::clone(&session.turn_queue).lock_owned(),
                        )
                        .await
                        {
                            Ok(guard) => guard,
                            Err(_) => {
                                tracing::warn!(
                                    %session_id,
                                    "workspace conversation channel has an in-flight turn; skip clearing on delete"
                                );
                                return;
                            }
                        },
                    ),
                    None => None,
                };
                match trunk.clear_session(&session_id).await {
                    Ok(()) => {
                        tracing::info!(%session_id, "workspace conversation channel cleared on delete")
                    }
                    Err(error) => tracing::warn!(%session_id, %error,
                        "workspace conversation cleared in memory but not saved; dirty state retained"),
                }
            });
        }
    }

    fn emit_workspace_error(&self, message: String) {
        self.emit(BackendEvent::Error {
            session_id: None,
            message,
        });
    }

    fn emit_workspace_unavailable(&self) {
        self.emit_workspace_error("workspace 模块未启用（该智能体未挂载工作区会话管理）".into());
    }
}

/// 模块线类型 → 宿主线类型（字段逐字一致；这里是**唯一的**转换点）。
///
/// 为什么要有转换而不是共用一套类型：模块仓被 Core 以 git 依赖引入，反向依赖
/// Core 的 `agent-module-management` 就是包级循环依赖（Cargo 拒绝）。两侧各自声明镜像，
/// 由这一处把边界收紧——将来任一侧加字段，编译器会在这里报错，而不是让面板
/// 静默丢字段。
fn to_protocol_session(
    session: &agent_module_workspace::wire::WorkspaceSessionInfo,
) -> agent_module_management::protocol::WorkspaceSessionInfo {
    agent_module_management::protocol::WorkspaceSessionInfo {
        id: session.id.clone(),
        name: session.name.clone(),
        description: session.description.clone(),
        directories: session
            .directories
            .iter()
            .map(|dir| match dir.node() {
                Some(node) => agent_module_management::protocol::WorkspaceDirectory::Qualified {
                    path: dir.path().to_string(),
                    node: Some(node.to_string()),
                },
                None => agent_module_management::protocol::WorkspaceDirectory::Local(
                    dir.path().to_string(),
                ),
            })
            .collect(),
        conversations: session
            .conversations
            .iter()
            .map(
                |conv| agent_module_management::protocol::WorkspaceConversationInfo {
                    id: conv.id.clone(),
                    name: conv.name.clone(),
                    legacy: conv.legacy,
                    api_profile: conv.api_profile.clone(),
                },
            )
            .collect(),
        last_conversation: session.last_conversation.clone(),
    }
}

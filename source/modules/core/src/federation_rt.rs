//! 联邦运行时（组合根侧）：路由泵、联邦命令 / 查询处理、自更新、对端地址
//! 学习与邀请占位提升、远程代理工具注册。
//!
//! 2026-10 架构评审：自 `main.rs`（3800 行）拆出，纯搬移、行为不变。

#[allow(unused_imports)]
use crate::*;

/// 进程级核心服务代理的固定 id（组合根 `make_agent("__core", ..)` 同一口径）。
///
/// 它不是人格：不在 `[agent.teams]`、不在 TeamsList、不接聊天消息，但工具表
/// 与人格同源。零人格节点的执行宿主与事件出口都落到它身上。
pub(crate) const CORE_AGENT_ID: &str = "__core";

/// 未配对邀请占位的存活上限（2026-11：1 小时 → **10 分钟**）。
///
/// 语义是「一次配对动作的有效期」：面板生成邀请串 → 对端粘贴回连，正常几秒
/// 到几十秒。超过这个窗口还没配上，那条占位就只是幽灵 peer——它占着 Peer
/// 表、在面板上占一行、还会让 token 唯一性校验多比一条。
///
/// 10 分钟而不是更短：允许"先复制邀请串、再去另一台机器上操作"的正常节奏，
/// 且跨机操作常常要切窗口、等 DNS/防火墙生效。
pub(crate) const INVITE_PLACEHOLDER_TTL: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// 过期清扫的检查周期（与泵里已有的会话导入残片清扫同一个 tick）。
///
/// 60 秒粒度意味着实际存活落在 `TTL ~ TTL+60s`；对"清理幽灵 peer"这个目标
/// 完全够用，且不必为它单独起第二条定时器。
pub(crate) const INVITE_PLACEHOLDER_SWEEP_EVERY: std::time::Duration =
    std::time::Duration::from_secs(60);

/// 联邦路由上下文（Phase 2）：路由泵与代理工具注册共用的句柄束。
pub(crate) struct FederationRuntime {
    pub(crate) federation: Arc<agent_module_federation::Federation>,
    pub(crate) router: Arc<agent_module_loop::federation::InvokeRouter>,
    /// peer 配置名 → node_id（Link Up 时登记；代理工具命名用配置名）。
    pub(crate) peer_names:
        std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, String>>>,
    /// 反向映射：node_id → peer 配置名（remove_peer 断链用）。
    pub(crate) node_to_peer:
        std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, String>>>,
    /// 联邦管理命令所需的配置写回与本机信息。
    pub(crate) config_store: echo_config::ConfigStore,
    pub(crate) listen: String,
    /// 邀请串对外宣告地址（`[federation] advertise`；空 = 从 listen 推导）。
    pub(crate) advertise: String,
    pub(crate) node_name: Option<String>,
    /// 联邦 TLS 是否生效（2026-11 C1）。保存 peer 时据此判地址 scheme：
    /// 启用后明文 peer 一律拒存（不降级）。
    pub(crate) tls_active: bool,
    /// per-peer 执行策略（allow_tools/queries 等）——SaveFederationPeer
    /// 运行时更新即生效（此前启动期冻结会让白名单静默失效到重启）。
    pub(crate) peer_policies: std::sync::Arc<
        tokio::sync::RwLock<
            std::collections::HashMap<String, agent_module_loop::federation::ExecutorPolicy>,
        >,
    >,
    /// 远程代理工具的注册保活句柄：node_id → 该 peer 的全部 Disposer
    /// （drop 即按名注销——必须持有到进程结束；Down 整包禁用不注销）。
    ///
    /// **按 peer 分桶**（2026-10 修复）：此前为单一全局 Vec、每次注册
    /// 整体 clear——多 peer 场景下任一对端注册/重连都会把其他对端的工具
    /// 一并注销；且「先插后删」时旧句柄按名移除会把同名的**新**注册条目
    /// 顶掉（连续重连后所有对端的远程工具全部消失，spawn_subagent node=
    /// 报「无可用代理工具」——活证据见当日日志）。
    /// **两层**（2026-11 S13）：`node_id → persona id → 该人格的 Disposer`。
    ///
    /// 为什么按人格分层：注册是**按人格**发生的（每人格有自己的工具注册表），
    /// 而"新人格在链路已 Up 之后才建"要求能够**单独**给一个 agent 注册而不
    /// 重复给别人注册（此前只有 node_id 一层，只能整 node 重注册）。
    pub(crate) remote_tool_keepers: std::sync::Mutex<
        std::collections::HashMap<
            String,
            std::collections::HashMap<String, Vec<echo_context::Disposer>>,
        >,
    >,
    /// 端口合并（2026-10）：Some(management_access_token) = 合并模式——
    /// `SaveFederationPeer` 拒绝与之一致的 peer token（升级回调无法区分
    /// 管理/联邦连接）；None = 独立模式（无此校验）。
    pub(crate) merged_management_token: Option<String>,
    /// 邀请占位登记表（占位名 → 创建时刻，运行时-only；2026-10 审计）：
    /// 显式记账替代「名字前缀 invite-」猜测——用户配置名含该前缀时不再被
    /// 误提升/误覆盖权限。
    ///
    /// 过期清理由 [`INVITE_PLACEHOLDER_TTL`] 决定，**两条路都会做**：生成新
    /// 邀请时顺带清（`register_invite`），以及联邦事件泵的 60 秒定时清扫
    /// （[`sweep_expired_invite_placeholders`]）。只有前者时，「发一次邀请就
    /// 不管了」的部署里占位永久驻留——docker-bin 上曾堆出一长串 `invite-*`
    /// 幽灵 peer，正是因为旧版本只有 1 小时阈值且仅在新邀请时触发。
    pub(crate) invite_placeholders:
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    /// 进行中的会话迁移 ack 通道：`transfer_id → 已确认块数的 watch sender`。
    /// 源侧 `handle_migrate_session` 注册，泵收到 `SessionImportAck` 时推进。
    ///
    /// 2026-10 技术债清理：此前存在 `echo_bootstrap` 惰性槽（`Box::leak` 出
    /// `&'static Mutex`）。它确实是**宿主运行期状态**，但塞进进程级表只是
    /// "借用现成设施"——挪到本运行时后，两套联邦运行时也互不干扰。
    pub(crate) session_import_acks:
        std::sync::Mutex<std::collections::HashMap<String, tokio::sync::watch::Sender<u32>>>,
    /// 本节点当前活跃的人格：`id → Weak<Agent>`（2026-11 S14）。
    ///
    /// ## 为什么不用 `AgentSupervisor`
    ///
    /// 此前联邦侧要"全部人格"时一律调 `personas.personas()`——那是
    /// `AgentSupervisor` 的句柄，于是 `federation_rt` 与 `agent_supervisor`
    /// 绑死（泵因此搬不进模块），每次调用还要 clone 一整份 `Vec<Persona>`
    /// （链路抖动时每条事件两次）。
    ///
    /// 现在改为**人格自己登记**：构造时调 [`Self::register_persona`]，
    /// 存的是 `Weak`——人格被删除/禁用后自动从列表里消失（`upgrade()` 失败），
    /// 不需要任何"清扫已删人格"的代码路径。
    ///
    /// 语义与 `supervisor.personas()` 等价：都是"当前活着的、启用的人格"。
    pub(crate) personas:
        tokio::sync::RwLock<Vec<(String, std::sync::Weak<agent_module_loop::Agent>)>>,
    /// 进程级事件兜底出口（`core_agent`）：**没有**任何人格时联邦状态事件
    /// 仍要送到 Panel（否则链路变化静默丢失）。弱引用，理由同上。
    pub(crate) event_fallback: std::sync::RwLock<Option<std::sync::Weak<agent_module_loop::Agent>>>,
}

impl FederationRuntime {
    /// 按名字解析 node_id（2026-10 审计 P2-③）：模型/标注回传的 peer 名
    /// 可能是**工具名清洗形**（空格/点/中文 → `_`，如 `my_node`），而
    /// `peer_names` 键是原始配置名（`my node`）——直接 get 会失配、通知
    /// 静默丢弃。先精确匹配，再按清洗规则反查原始配置名。
    /// 将配置名、工具名清洗形、节点显示名解析为稳定 node_id。
    /// 显示名仅是别名；调用与身份始终落到 node_id，不写回人工配置。
    pub(crate) async fn resolve_peer_node(&self, peer: &str) -> Option<String> {
        let requested = peer.trim();
        if requested.is_empty() {
            return None;
        }
        let map = self.peer_names.read().await.clone();
        if let Some(id) = map.get(requested) {
            return Some(id.clone());
        }
        if let Some(id) = map
            .iter()
            .find(|(name, _)| {
                agent_module_loop::federation::sanitize_peer_component(name) == requested
            })
            .map(|(_, id)| id.clone())
        {
            return Some(id);
        }
        let mut candidates = Vec::new();
        for (config_name, node_id) in &map {
            if node_id == requested {
                candidates.push(node_id.clone());
                continue;
            }
            if let Some(info) = self.federation.peer_info(config_name).await {
                if info.node_name.as_deref().is_some_and(|name| {
                    name.trim() == requested
                        || agent_module_loop::federation::sanitize_peer_component(name) == requested
                }) {
                    candidates.push(node_id.clone());
                }
            }
        }
        candidates.sort();
        candidates.dedup();
        // 多个 peer 配置指向同一节点是合法的（内外网地址），因此按 id 去重；
        // 真正同名不同节点时不猜测，避免把命令路由到错误机器。
        (candidates.len() == 1).then(|| candidates.remove(0))
    }

    /// 实时拉取对端负载（Query(NodeStatus) 3s 短超时；失败 None 退快照）。
    pub(crate) async fn fetch_live_load(&self, peer_name: &str) -> Option<u32> {
        let node_id = self.peer_names.read().await.get(peer_name).cloned()?;
        let (request, pending) = self.router.query(
            &node_id,
            agent_module_federation::QueryKind::NodeStatus,
            String::new(),
            String::new(),
            0,
            0,
        );
        self.federation
            .send_to(&node_id, agent_module_federation::FedFrame::Query(request))
            .await
            .ok()?;
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), pending.wait())
            .await
            .ok()?
            .ok()?;
        serde_json::from_str::<serde_json::Value>(&result.output)
            .ok()?
            .get("active_turns")?
            .as_u64()
            .map(|n| n as u32)
    }

    /// 读某 peer 配置名的执行策略（`peer_policies` 按配置名存；
    /// 启动装配与 `SaveFederationPeer` 运行时同步同键）。异步上下文里
    /// 这只是对 RwLock 的一次 read——独立成方法是为让调用点（如
    /// SubagentSpawn 门控）意图清晰、便于单测挂载点。
    pub(crate) async fn peer_policy_for(
        &self,
        peer_name: &str,
    ) -> Option<agent_module_loop::federation::ExecutorPolicy> {
        self.peer_policies.read().await.get(peer_name).cloned()
    }

    /// 组装 `FederationStatus` 事件（token 脱敏为 token_set 标记）。
    /// 登记一个人格（构造期调；同 id 覆盖）。
    ///
    /// 幂等：人格重建（禁用再启用 / 保存后重跑 factory）会用新实例覆盖旧条目，
    /// 于是 `live_personas()` 永远只看到**当前**那一个。
    pub(crate) async fn register_persona(
        &self,
        id: &str,
        agent: &std::sync::Arc<agent_module_loop::Agent>,
    ) {
        let mut list = self.personas.write().await;
        let weak = std::sync::Arc::downgrade(agent);
        if let Some(entry) = list.iter_mut().find(|(existing, _)| existing == id) {
            entry.1 = weak;
        } else {
            list.push((id.to_string(), weak));
            list.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }

    /// 当前**活着**的人格（`Weak` 升级失败 = 已被删除/替换）。
    ///
    /// 顺带把死条目摘掉（这就是"清扫"的全部，不需要定时器）。
    pub(crate) async fn live_personas(
        &self,
    ) -> Vec<(String, std::sync::Arc<agent_module_loop::Agent>)> {
        let mut list = self.personas.write().await;
        let mut live = Vec::with_capacity(list.len());
        list.retain(|(id, weak)| match weak.upgrade() {
            Some(agent) => {
                live.push((id.clone(), agent));
                true
            }
            None => false,
        });
        live
    }

    /// 按 id 取一个人格（`None` = 不存在 / 已死）。
    pub(crate) async fn persona_by_id(
        &self,
        id: &str,
    ) -> Option<std::sync::Arc<agent_module_loop::Agent>> {
        let list = self.personas.read().await;
        list.iter()
            .find(|(existing, _)| existing == id)
            .and_then(|(_, weak)| weak.upgrade())
    }

    /// 设进程级核心服务代理（`core_agent`；组合根在它构造后调一次）。
    ///
    /// 同一个对象承担两件事，因为两者问的是同一个问题——「本进程里那个
    /// **不属于任何人格**的 agent 是谁」：
    ///
    /// - **事件兜底出口**：零人格时联邦事件仍要送到 Panel；
    /// - **零人格执行宿主**：见 [`Self::executor_hosts`]。
    ///
    /// 必须在**组合根**调用，不能靠 `AgentManager` 的 factory：`core_agent`
    /// 由 `make_agent` 直接构造（id 固定 `__core`），不在 `[agent.teams]`
    /// 里，factory 永远轮不到它。漏了这一行，纯执行节点（`[agent.teams]`
    /// 为空）的两个能力一起静默消失：链路事件无处可发、远程调用一律
    /// Forbidden（2026-10 实测：云端中转节点链路正常、工具表看着有 6 个，
    /// 调用全失败）。
    pub(crate) fn set_core_agent(&self, agent: &std::sync::Arc<agent_module_loop::Agent>) {
        if let Ok(mut slot) = self.event_fallback.write() {
            *slot = Some(std::sync::Arc::downgrade(agent));
        }
    }

    /// 核心服务代理（`None` = 组合根未接线 / 已被 drop）。
    pub(crate) fn core_agent(&self) -> Option<std::sync::Arc<agent_module_loop::Agent>> {
        self.event_fallback
            .read()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(std::sync::Weak::upgrade))
    }

    /// 远程调用的**执行宿主**：人格优先，零人格回退核心服务代理。
    ///
    /// 「零人格」是合法形态而不是故障（2026-10 设计：`[agent.teams]` 为空 =
    /// 没有智能体），但**不等于没有执行能力**——`__core` 的工具表（bash /
    /// 读写 / search）与人格走同一条 `build_registry` 构造路径，同一个
    /// `ToolRegistry` 门控语义（空白名单 = 全允许）。纯执行节点（GPU 工作站、
    /// 云端中转）正是这个形态：它不需要聊天人格，只需要能被派活。
    ///
    /// 唯一的真失败是"既没人格也没接线 `__core`"——那时返回空集，调用方
    /// 按 Forbidden 明确回执（而不是让调用方空等超时）。
    pub(crate) async fn executor_hosts(
        &self,
    ) -> Vec<(String, std::sync::Arc<agent_module_loop::Agent>)> {
        let live = self.live_personas().await;
        if !live.is_empty() {
            return live;
        }
        self.core_agent()
            .map(|agent| vec![(CORE_AGENT_ID.to_string(), agent)])
            .unwrap_or_default()
    }

    /// 同步版"第一执行宿主"（能力上报用）：与 [`Self::executor_hosts`] 的
    /// 第一个元素**同一份列表、同一条规则**——按 id 排序后第一个活着的人格，
    /// 零人格回退 `__core`。
    ///
    /// 为什么需要同步版：握手能力是同步回调（`ToolReporter`），不能 `await`。
    /// 锁竞争 / 没有可升级条目 → `None`（本轮不宣告，fail-closed）——宁可
    /// 少宣告，也不能宣告执行端不认的工具（复审 F：曾汇总全部 persona，
    /// 执行端却只取 `hosts.first()`）。
    pub(crate) fn primary_executor_host(&self) -> Option<std::sync::Arc<agent_module_loop::Agent>> {
        let Ok(list) = self.personas.try_read() else {
            return None;
        };
        if let Some(agent) = list.iter().find_map(|(_, weak)| weak.upgrade()) {
            return Some(agent);
        }
        drop(list);
        self.core_agent()
    }

    /// 能力上报（握手 / 状态查询）的工具定义：**只取实际执行宿主**的
    /// 注册表，保证「宣告的」与「调得动的」同一份（见
    /// [`Self::primary_executor_host`]）。
    pub(crate) fn advertised_tool_definitions(&self) -> Vec<echo_defs::tool::ToolDefinition> {
        self.primary_executor_host()
            .map(|agent| agent.tools.remote_capable_definitions())
            .unwrap_or_default()
    }

    /// 发一条联邦事件：**任一人格**都通到 Panel（进程级汇聚点），所以取第一个
    /// 活着的；无人格（全部被禁用）时回退到 `core_agent`——否则链路变化静默丢失。
    ///
    /// 取第一个而不是"找特定人格"：事件是进程级的，谁发都一样。
    pub(crate) async fn emit_federation_event(
        &self,
        event: agent_module_management::protocol::BackendEvent,
    ) {
        if let Some((_, agent)) = self.live_personas().await.into_iter().next() {
            agent.emit(event);
            return;
        }
        match self.core_agent() {
            Some(agent) => agent.emit(event),
            None => tracing::warn!(
                target: "federation",
                event = event.kind_name(),
                "no persona and no fallback emitter; federation event dropped"
            ),
        }
    }

    pub(crate) async fn status_event(&self) -> agent_module_management::protocol::BackendEvent {
        let active: std::collections::HashSet<String> =
            self.federation.active_peers().await.into_iter().collect();
        let configs = self.federation.peer_configs().await;
        let mut peers = Vec::with_capacity(configs.len());
        for p in configs {
            {
                // 在线判定：dial 侧按配置名反查 node_id；连入侧（占位
                // peer / 仅接受连入条目）链路 peer_name = 对端 node_id，
                // 其 token 与该占位一致——按 token 匹配活跃链路的
                // node_id（链路表 token 不可查，退而求其次：该 peer 的
                // token 与任一活跃链路 token 匹配即在线）。
                //
                // 2026-10 联邦组建向导：同一遍历顺带取出对端 node_id
                // （在线时映射必然存在——node_to_peer 在链路 Up 登记、
                // Down 移除）——回传 Panel 做「两节点是否已互联」的
                // 精确判定与拓扑渲染。
                let matched_node: Option<String> = self
                    .node_to_peer
                    .try_read()
                    .ok()
                    .and_then(|m| online_node_for_peer(&m, &active, &p.name));
                let online =
                    matched_node.is_some() || self.federation.is_link_token_online(&p.token).await;
                // 策略字段回传运行时值（此前恒空/false——前端基于状态
                // 回写保存会抹掉已配置的白名单）。
                let policy = self.peer_policies.read().await.get(&p.name).cloned();
                // 负载回传（P2 调度器输入）：在线 peer 经联邦
                // Query(NodeStatus) 实时拉取（3s 短超时，失败/离线退
                // 握手快照）——链路存活期负载不再失真到重连。
                let snapshot = self
                    .federation
                    .peer_caps(&p.name)
                    .await
                    .map(|c| c.active_turns)
                    .unwrap_or(0);
                let active_turns = if online {
                    match self.fetch_live_load(&p.name).await {
                        Some(live) => live,
                        None => snapshot,
                    }
                } else {
                    snapshot
                };
                // 连出健康诊断（2026-10 地址漂移事故）：失败计数/最后错误/
                // 最后在线时刻 + 最近学到的对端宣告地址——Panel 把"持续
                // 连不上"显性化并给出"改用对端宣告地址"的修复路径。
                let diag = self.federation.peer_diagnostics(&p.name).await;
                peers.push(agent_module_management::protocol::FederationPeerInfo {
                    name: p.name.clone(),
                    url: p.url,
                    token: String::new(),
                    token_set: !p.token.is_empty(),
                    allow_tools: policy
                        .as_ref()
                        .map(|x| x.allow_tools.clone())
                        .unwrap_or_default(),
                    allow_subagent: policy
                        .as_ref()
                        .map(|x| x.allow_subagent)
                        .unwrap_or_default(),
                    require_confirm: policy
                        .as_ref()
                        .map(|x| x.require_confirm.clone())
                        .unwrap_or_default(),
                    allow_queries: policy
                        .as_ref()
                        .map(|x| x.allow_queries.clone())
                        .unwrap_or_default(),
                    link: if online {
                        agent_module_management::protocol::FederationLinkState::Online
                    } else {
                        agent_module_management::protocol::FederationLinkState::Offline
                    },
                    active_turns,
                    node_name: self
                        .federation
                        .peer_info(&p.name)
                        .await
                        .and_then(|info| info.node_name),
                    node_id: matched_node,
                    consecutive_failures: diag.consecutive_failures,
                    last_error: diag.last_error,
                    last_online_at: diag.last_online_at,
                    last_advertise: diag.last_advertise,
                });
            }
        }
        agent_module_management::protocol::BackendEvent::FederationStatus {
            enabled: true,
            node_id: self.federation.local_node_id().to_string(),
            node_name: self.node_name.clone(),
            listen: self.listen.clone(),
            peers,
            // Panel 身份（P1）：面板据此显示「本节点已/未开放 Panel 接入」。
            // 权限级别随事件下发但不含密钥——密钥永不过线。
            panel_ready: self.federation.panel_ready_sync(),
            panel_access: self.federation.panel_access_sync().as_str().to_string(),
        }
    }

    /// 组装 `FederationDirectory` 事件（P2「自动发现」）。
    ///
    /// 只报**直接邻居**（`[federation.peers.*]` + 邀请占位提升后的配置名）：
    /// 联邦没有中心成员表，拓扑由 Panel 汇总多个节点的目录得到（见联邦
    /// 设计原则「节点对等、无 gossip」）。
    ///
    /// 每个邻居给出的两个地址各有用途：
    /// - `url` = 本机拨号地址（配置值，可能是内网/VPN——Panel 未必可达）；
    /// - `advertise` = 对端**自己宣告**的可拨地址（握手学到，跨断链保留）——
    ///   Panel 应优先用它，这正是地址漂移场景下唯一正确的那个。
    pub(crate) async fn directory_event(&self) -> agent_module_management::protocol::BackendEvent {
        let active: std::collections::HashSet<String> =
            self.federation.active_peers().await.into_iter().collect();
        let peer_names = self.peer_names.read().await.clone();
        let mut nodes = Vec::new();
        for config in self.federation.peer_configs().await {
            // 在线判定同 `status_event`：按 token 匹配活跃链路（配置名与
            // 链路的 node_id 之间没有一对一映射——连入侧占位也算）。
            let node_id = peer_names.get(&config.name).cloned().unwrap_or_default();
            let online = !node_id.is_empty() && active.contains(&node_id)
                || self.federation.is_link_token_online(&config.token).await;
            let info = self.federation.peer_info(&config.name).await;
            nodes.push(agent_module_management::protocol::FederatedNodeInfo {
                name: config.name.clone(),
                node_id: if node_id.is_empty() {
                    info.as_ref().map(|i| i.node_id.clone()).unwrap_or_default()
                } else {
                    node_id
                },
                node_name: info.as_ref().and_then(|i| i.node_name.clone()),
                url: config.url.clone(),
                advertise: self
                    .federation
                    .peer_diagnostics(&config.name)
                    .await
                    .last_advertise
                    .or_else(|| info.as_ref().and_then(|i| i.advertise.clone())),
                online,
                // 对端是否开放 Panel 身份：来自握手 Hello 的能力声明。
                // 旧版对端不宣告 = false（Panel 仍可试连，401 即按未开放处理）。
                panel_ready: info.as_ref().map(|i| i.caps.panel_ready).unwrap_or(false),
            });
        }
        agent_module_management::protocol::BackendEvent::FederationDirectory {
            node_id: self.federation.local_node_id().to_string(),
            node_name: self.node_name.clone(),
            listen: self.listen.clone(),
            panel_ready: self.federation.panel_ready_sync(),
            panel_access: self.federation.panel_access_sync().as_str().to_string(),
            nodes,
        }
    }
}

/// 联邦路由泵（Phase 2）：链路事件 → InvokeRouter 派发 + 代理工具注册/摘除
/// + 执行端裁决。
///
/// - `Up`：登记 per-peer 白名单策略；按对端 caps ∩ 首批支持集（6 个无状态
///   工具）给**所有 persona** 注册 `<peer名>:<工具>` 代理（per-peer package
///   标签，模块门控可整包启停）
/// - `Down`：整包禁用该 peer 代理工具 + 使在飞调用失败
/// - `Frame`：`Invoke` 走执行端（白名单裁决 → 本机注册表执行 → 结果经
///   outbound 通道回传）；其余帧派发给出站等待表
#[allow(clippy::too_many_arguments)]
pub(crate) async fn federation_router_pump(
    mut rx: tokio::sync::mpsc::Receiver<agent_module_federation::LinkEvent>,
    rt: Arc<FederationRuntime>,
    peer_policies: std::sync::Arc<
        tokio::sync::RwLock<
            std::collections::HashMap<String, agent_module_loop::federation::ExecutorPolicy>,
        >,
    >,
    // 联邦出口集合：泵侧销账要用与 Agent 侧**同一个**聚合器（P3 终态：
    // 参数下发，不再摸 kernel cell）。
    ports: Arc<agent_module_loop::federation::FederationPorts>,
) {
    // 执行端结果回传通道：handle_invoke spawn 的执行任务 → 本泵统一发送。
    let (outbound_tx, mut outbound_rx) =
        tokio::sync::mpsc::channel::<(String, agent_module_federation::FedFrame)>(64);
    // Down 入队后连接层就可能清掉 PeerInfo，保留 Up 时的显示名供归属校验。
    let mut displays = std::collections::HashMap::<String, String>::new();
    // 目标侧会话导入缓冲（P3-2b）：transfer_id → 有序分块。
    let mut imports: std::collections::HashMap<String, federation_import::ImportBuffer> =
        std::collections::HashMap::new();
    // 周期清扫（同一个 tick 干两件互不相干的事，避免为"清理"再起一条定时器）：
    //   ① 会话导入残片（2026-10 巡检 P1）：对端断链/中途放弃的残片定期回收
    //      ——此前仅在凑齐时移除，残片永久驻留；
    //   ② 未配对邀请占位（2026-11）：超 10 分钟即移除。此前只在生成新邀请时
    //      顺带清 1 小时以上的，"发一次就不管"的部署里占位永久驻留。
    let mut import_sweep = tokio::time::interval(INVITE_PLACEHOLDER_SWEEP_EVERY);
    import_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = import_sweep.tick() => {
                let dropped = federation_import::sweep_stale_imports(&mut imports);
                if dropped > 0 {
                    tracing::warn!(
                        target: "federation",
                        dropped,
                        "stale session imports swept (peer disconnected or abandoned)"
                    );
                }
                let expired = sweep_expired_invite_placeholders(&rt).await;
                if !expired.is_empty() {
                    tracing::info!(
                        target: "federation",
                        count = expired.len(),
                        peers = ?expired,
                        "expired invite placeholders swept (unpaired past TTL)"
                    );
                    // 广播一份新状态：占位已从 Peer 表消失，面板要同步收起
                    // 那几行——否则用户得手动点「刷新」才看得见清理结果。
                    broadcast_federation_status(&rt).await;
                }
            }
            event = rx.recv() => {
                let Some(event) = event else { break };
                match event {
                    agent_module_federation::LinkEvent::Up(info) => {
                        tracing::info!(
                            target: "federation",
                            peer = %info.node_id, name = %info.peer_name,
                            node_name = ?info.node_name,
                            version = %info.version, tools = ?info.caps.tools,
                            "link up"
                        );
                        if let Some(display) = &info.node_name {
                            displays.insert(info.node_id.clone(), display.clone());
                        } else {
                            displays.remove(&info.node_id);
                        }
                        let previous = rt.node_to_peer.write().await
                            .insert(info.node_id.clone(), info.peer_name.clone());
                        {
                            let mut names = rt.peer_names.write().await;
                            if let Some(old) = previous {
                                if names.get(&old) == Some(&info.node_id) {
                                    names.remove(&old);
                                }
                            }
                            names.insert(info.peer_name.clone(), info.node_id.clone());
                        }
                        // 邀请占位提升（2026-10）：本链路若来自占位 token，
                        // 把占位**提升为配置条目**（满权限默认 + 落配置 +
                        // 可在 Panel 编辑）——此前配对即删除占位，导致
                        // 连入方向既无配置也无策略（全部静默按默认全拒）、
                        // 对端重启后还因 token 消失无法重连。
                        promote_paired_invite_placeholders(
                            &rt,
                            &mut *peer_policies.write().await,
                        )
                        .await;
                        // 策略按**解析后的配置名**取（提升后为新配置名；
                        // 普通配对为对端在本机配置里的名字——接受侧
                        // peer_name 已由 link.rs 按 token 解析为配置名）。
                        let resolved_name = rt
                            .node_to_peer
                            .read()
                            .await
                            .get(&info.node_id)
                            .cloned()
                            .unwrap_or_else(|| info.peer_name.clone());
                        let policy = peer_policies
                            .read()
                            .await
                            .get(&resolved_name)
                            .cloned()
                            .unwrap_or_default();
                        rt.router.set_policy(&info.node_id, policy);
                        // 传**解析后的配置名**（非 info.peer_name）：占位提升后
                        // 两者不同——此前按旧占位名注册工具/包，而 Down 按新名
                        // 禁用（set_package_enabled 命中 0），对端离线后 LLM 仍见
                        // invite-xxxx__* 且包未禁（2026-10 审计 P0-1）。
                        register_remote_tools(&rt, &info, &resolved_name).await;
                        // 学习对端宣告的拨号地址（配对无方向性，2026-10）：
                        // 对端 Hello 携带其对外地址 → 本机若无该 peer 地址
                        // 则补上（运行时 + 落配置）→ 双方都会主动重连。
                        learn_peer_dial_address(&rt, &info).await;
                        broadcast_federation_status(&rt).await;
                    }
                    agent_module_federation::LinkEvent::Down { peer_node_id, reason } => {
                        tracing::info!(target: "federation", peer = %peer_node_id, %reason, "link down");
                        // connection/link.rs 先装新句柄再发替换 Down → Up；普通 Down
                        // 排队期间也可能已重连。旧事件不能清掉新连接的调用或工具。
                        if !is_peer_loss(&reason, &peer_node_id, &rt.federation.active_peers().await) {
                            continue;
                        }
                        let previous = rt.node_to_peer.write().await.remove(&peer_node_id);
                        let (summaries, package) = {
                            let mut names = rt.peer_names.write().await;
                            let aliases = delegation_aliases(&peer_node_id, &names, &displays);
                            let package = previous.filter(|name| names.get(name) == Some(&peer_node_id))
                                .map(|name| {
                                    names.remove(&name);
                                    peer_tool_package(&name)
                                });
                            (ports.aggregator.fail_peer_aliases(&aliases), package)
                        };
                        displays.remove(&peer_node_id);
                        rt.router.drop_peer(&peer_node_id);
                        if let Some(package) = package {
                            for (_id, agent) in rt.executor_hosts().await {
                                agent.tools.set_package_enabled(&package, false);
                            }
                        }
                        for summary in summaries {
                            federation_import::deliver_aggregate_summary(&rt, summary).await;
                        }
                        // 链路状态变化 → 面板联邦页实时刷新。
                        broadcast_federation_status(&rt).await;
                    }
                    agent_module_federation::LinkEvent::Frame { from, frame } => {
                        if let agent_module_federation::FedFrame::Invoke(request) = frame {
                            // 执行宿主：人格优先、零人格回退 `__core`。用
                            // `executor_hosts()` 而**不是** `live_personas()`：
                            // 纯执行节点按设计可以零人格，但它的 bash / 文件
                            // 工具一直在（挂在核心服务代理上）。此前这里只看
                            // 人格，零人格节点一律 Forbidden——链路通、工具表
                            // 有 6 个、调用全失败（2026-10 ai_station 现场）。
                            let hosts = rt.executor_hosts().await;
                            let registry = hosts
                                .first()
                                .map(|(_id, agent)| agent.tools.clone());
                            let Some(registry) = registry else {
                                // 既没人格也没接线核心服务代理 = 真正的无执行
                                // 能力。此前的 `continue` 让调用方一直等到自身
                                // 超时（实测 460s 空等，且本端只看到「远程工具
                                // 超时」，排查成本极高）。改为显式 Error 回执：
                                // 调用方立即失败并看到原因。
                                tracing::warn!(
                                    target: "federation", from = %from, call_id = %request.call_id,
                                    "invoke rejected: no executor host on this node"
                                );
                                let reply = agent_module_federation::FedFrame::Error {
                                    call_id: Some(request.call_id.clone()),
                                    code: agent_module_federation::FedError::Forbidden,
                                    message: "执行端没有任何执行宿主（零人格且未接线核心服务代理），联邦工具通道不可用".into(),
                                };
                                if rt.federation.send_to(&from, reply).await.is_err() {
                                    tracing::warn!(target: "federation", peer = %from, "invoke reject reply send failed");
                                }
                                continue;
                            };
                            let roots = executor_roots(&hosts);
                            let reply = rt.router.handle_invoke(
                                &from, request, registry, outbound_tx.clone(), &roots,
                            );
                            if rt.federation.send_to(&from, reply).await.is_err() {
                                tracing::warn!(target: "federation", peer = %from, "invoke reply send failed");
                            }
                        } else if let agent_module_federation::FedFrame::Query(req) = frame {
                            // 只读查询执行端（Phase 5）：白名单裁决 → 本机采集 →
                            // QueryResult 回传。
                            let reply = handle_federation_query(&rt, &from, req).await;
                            if rt.federation.send_to(&from, reply).await.is_err() {
                                tracing::warn!(target: "federation", peer = %from, "query reply send failed");
                            }
                        } else if let agent_module_federation::FedFrame::SubagentSpawn(req) = &frame {
                            // 执行端门控（Phase 3 消费）：peer 未授
                            // allow_subagent 时拒绝受理——此前只记审计就放行，
                            // 配置的 allow_subagent = false 形同虚设。拒绝以
                            // SubagentEvent(Failed) 回执，调用方聚合器按失败
                            // 终态销账（不会悬挂等待）。
                            let peer_name = rt
                                .node_to_peer
                                .read()
                                .await
                                .get(&from)
                                .cloned();
                            let allowed = match peer_name.as_ref() {
                                Some(n) => rt
                                    .peer_policy_for(n)
                                    .await
                                    .map(|p| p.allow_subagent)
                                    .unwrap_or(false),
                                None => false, // 未知 peer：fail-closed
                            };
                            if !allowed {
                                tracing::warn!(
                                    target: "federation",
                                    from = %from, call_id = %req.call_id,
                                    "remote subagent rejected (allow_subagent not granted)"
                                );
                                let reply = agent_module_federation::FedFrame::SubagentEvent(
                                    agent_module_federation::SubagentEventFrame {
                                        call_id: req.call_id.clone(),
                                        status: agent_module_federation::SubagentStatus::Failed,
                                        result: Some(format!(
                                            "peer {} 未授予远程委派（allow_subagent = false）",
                                            peer_name.as_deref().unwrap_or(&from)
                                        )),
                                    },
                                );
                                if rt.federation.send_to(&from, reply).await.is_err() {
                                    tracing::warn!(target: "federation", peer = %from, "subagent reject reply send failed");
                                }
                                continue;
                            }
                            // 执行端观测：对端大脑委派的远程子任务在本机
                            // 开始——记审计（Panel 后台任务列表的远程条目
                            // 展示留待后续迭代）。
                            tracing::info!(
                                target: "federation",
                                from = %from, call_id = %req.call_id,
                                task = %req.task.chars().take(120).collect::<String>(),
                                "remote subagent spawned on this node"
                            );
                        } else if let agent_module_federation::FedFrame::SubagentEvent(ev) = &frame {
                            tracing::info!(
                                target: "federation",
                                from = %from, call_id = %ev.call_id, status = ?ev.status,
                                "remote subagent event"
                            );
                            // 先原子核验来源并销账，再取消本地循环。未知、迟到或
                            // 重复帧不能触发取消；取消回调也不能抢先覆盖对端结果。
                            let aliases = delegation_aliases(&from, &*rt.peer_names.read().await, &displays);
                            let agent_module_federation::aggregator::Settlement::Accepted(summary) =
                                ports.aggregator.settle_from_peer(
                                    &ev.call_id, &aliases, ev.status, ev.result.clone(),
                                ) else { continue };
                            for (_, agent) in rt.live_personas().await {
                                agent.cancel_subagent(&ev.call_id);
                            }
                            if let Some(summary) = summary {
                                federation_import::deliver_aggregate_summary(&rt, summary).await;
                            }
                        } else if let agent_module_federation::FedFrame::SessionImport(import) = &frame {
                            // 目标侧（P3-2b）：聚合分块 + 每块 ack（流控/重发）；
                            // 凑齐后 spawn_blocking 导入，终态经 Result 回源。
                            let (acked, outcome) =
                                federation_import::handle_session_import(&rt, import, &mut imports);
                            let ack = agent_module_federation::FedFrame::SessionImportAck(
                                agent_module_federation::SessionImportAckFrame {
                                    transfer_id: import.transfer_id.clone(),
                                    acked_upto: acked,
                                },
                            );
                            if rt.federation.send_to(&from, ack).await.is_err() {
                                tracing::warn!(
                                    target: "federation", peer = %from,
                                    "session import ack send failed"
                                );
                            }
                            match outcome {
                                federation_import::ImportOutcome::Pending => {}
                                federation_import::ImportOutcome::Failed(reason) => {
                                    let reply = federation_import::session_import_result(
                                        &import.transfer_id,
                                        &import.session_id,
                                        &import.target_peer,
                                        false,
                                        0,
                                        reason,
                                    );
                                    if rt.federation.send_to(&from, reply).await.is_err() {
                                        tracing::warn!(
                                            target: "federation", peer = %from,
                                            "session import failure reply send failed"
                                        );
                                    }
                                }
                                federation_import::ImportOutcome::Ready(ready) => {
                                    let rt2 = rt.clone();
                                    let from2 = from.clone();
                                    tokio::spawn(async move {
                                        federation_import::run_session_import(rt2, from2, *ready).await;
                                    });
                                }
                            }
                        } else if let agent_module_federation::FedFrame::SessionImportAck(ack) = &frame {
                            // 源侧（P3-2b）：目标 ack → 推进本任务窗口。
                            federation_import::note_session_import_ack(
                                &rt,
                                &ack.transfer_id,
                                ack.acked_upto,
                            );
                        } else if let agent_module_federation::FedFrame::SessionImportResult(result) = &frame
                        {
                            // 源侧（P3-2b）：目标终态回执 → 面板结果事件。
                            let message = if result.success {
                                format!(
                                    "迁移完成：导入 {} 条事件（{}）",
                                    result.imported_events, result.message
                                )
                            } else {
                                format!("迁移失败：{}", result.message)
                            };
                            let event = agent_module_management::protocol::BackendEvent::SessionMigrated {
                                session_id: result.session_id.clone(),
                                target_peer: result.target_peer.clone(),
                                new_session_id: result
                                    .success
                                    .then(|| result.session_id.clone()),
                                message,
                                success: result.success,
                            };
                            rt.emit_federation_event(event).await;
                        } else {
                            rt.router.dispatch_frame(&from, &frame);
                        }
                    }
                }
            }
            // 执行端完成帧回传。
            Some((peer, frame)) = outbound_rx.recv() => {
                if rt.federation.send_to(&peer, frame).await.is_err() {
                    tracing::warn!(target: "federation", peer = %peer, "invoke result send failed");
                }
            }
        }
    }
}

fn is_peer_loss(reason: &str, node: &str, active: &[String]) -> bool {
    reason != "replaced by new link" && !active.iter().any(|id| id == node)
}

/// 配置名优先；清洗名、node_id 与显示名仅在归属唯一时可用于销账。
fn delegation_aliases(
    node: &str,
    names: &std::collections::HashMap<String, String>,
    displays: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    use agent_module_loop::federation::sanitize_peer_component as clean;
    let mut aliases = vec![node.to_owned()];
    for (name, id) in names {
        if id == node {
            aliases.extend([name.clone(), clean(name)]);
        }
    }
    if let Some(display) = displays.get(node) {
        aliases.extend([display.trim().to_owned(), clean(display)]);
    }
    aliases.retain(|alias| {
        if alias.is_empty() {
            return false;
        }
        if let Some(owner) = names.get(alias) {
            return owner == node;
        }
        !names
            .iter()
            .any(|(name, id)| id != node && (id == alias || clean(name) == *alias))
            && !displays.iter().any(|(id, display)| {
                id != node && (display.trim() == alias || clean(display) == *alias)
            })
    });
    aliases
}

#[cfg(test)]
mod delegation_link_tests {
    use super::*;

    #[test]
    fn replacement_and_queued_down_are_not_peer_loss() {
        assert!(!is_peer_loss("replaced by new link", "a", &[]));
        assert!(!is_peer_loss("EOF", "a", &["a".into()]));
        assert!(is_peer_loss("EOF", "a", &["b".into()]));
    }

    #[test]
    fn rebound_name_and_ambiguous_aliases_do_not_cross_nodes() {
        let names = std::collections::HashMap::from([
            ("old".into(), "new".into()),
            ("gpu.box".into(), "a".into()),
            ("gpu box".into(), "b".into()),
        ]);
        let displays = std::collections::HashMap::from([("a".into(), "old".into())]);
        assert!(delegation_aliases("old", &names, &displays).is_empty());
        let aliases = delegation_aliases("a", &names, &displays);
        assert!(aliases.contains(&"gpu.box".into()));
        assert!(!aliases.contains(&"gpu_box".into()));
        assert!(!aliases.contains(&"old".into()));
    }
}

/// 经进程级汇聚点广播联邦状态（任一人格的 emit 都到 Panel；用第一个
/// persona 出口，无 persona 时跳过——核心服务代理装配早于泵启动）。
pub(crate) async fn broadcast_federation_status(rt: &FederationRuntime) {
    // 进程级事件汇聚点：任一人格都到 Panel。无人格（全部被禁用）时回退到
    // 进程级核心服务代理 `__core`——否则联邦状态变化静默丢失。
    let event = rt.status_event().await;
    rt.emit_federation_event(event).await;
}

/// 从登记表里摘出已过期的占位名（**纯函数**：`now` 显式传入，边界可测）。
///
/// 判据是 `>= TTL`：恰好到点即算过期——"存活不超过 TTL"比"必须超过 TTL"
/// 更贴合这个常量的语义，也避免定时器 tick 与 TTL 同值时卡在边界。
pub(crate) fn split_expired_placeholders(
    registry: &mut std::collections::HashMap<String, std::time::Instant>,
    ttl: std::time::Duration,
    now: std::time::Instant,
) -> Vec<String> {
    let expired: Vec<String> = registry
        .iter()
        .filter(|(_, created)| now.saturating_duration_since(**created) >= ttl)
        .map(|(name, _)| name.clone())
        .collect();
    for name in &expired {
        registry.remove(name);
    }
    expired
}

/// 清扫过期邀请占位：Peer 表移除 + 名字↔node 映射清理。
///
/// ## 为什么需要周期清扫（2026-11）
///
/// 此前只有一条清理路径：**生成新邀请时**顺带清掉超龄的（1 小时）。于是
/// 「发一次邀请就不管了」的部署里占位永久驻留——docker-bin 上堆出一长串
/// `invite-*` 幽灵 peer 就是这么来的（配合旧版"命令回执被丢弃 → 面板超时 →
/// 向导自动换向重试"，一次配对动作能连开三四条）。
///
/// 现在由联邦事件泵每 [`INVITE_PLACEHOLDER_SWEEP_EVERY`] 调一次，与"有没有
/// 人再生成邀请"完全解耦。
///
/// 占位一定没有活跃链路：`LinkEvent::Up` 的路径会先把它提升成正式配置条目
/// （[`promote_paired_invite_placeholders`]）并从登记表里摘掉。所以这里只做
/// 移除，不需要走"删除一条已配对的 peer"那套告警。
pub(crate) async fn sweep_expired_invite_placeholders(rt: &FederationRuntime) -> Vec<String> {
    let expired = {
        let mut registry = rt
            .invite_placeholders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // 锁在 await 前释放（MutexGuard 非 Send）。
        split_expired_placeholders(
            &mut registry,
            INVITE_PLACEHOLDER_TTL,
            std::time::Instant::now(),
        )
    };
    for name in &expired {
        // 停重连循环 + 从 Peer 表摘除 + 清诊断表（url 为空的占位没有拨号循环，
        // 但这是 remove_peer 的统一收尾，不必为占位写特例）。
        rt.federation.remove_peer(name).await;
        // 名字↔node 映射兜底清理：占位正常不会有 Up 链路，留下就是脏数据。
        let node = rt.peer_names.write().await.remove(name);
        if let Some(node) = node {
            rt.node_to_peer.write().await.remove(&node);
        }
    }
    expired
}

/// 执行宿主的沙箱根 = 各宿主工作区**本地**目录的并集。
///
/// 零人格的纯执行节点通常一个工作区会话都没有，此时退回 Core 的启动目录：
/// 工具注册表的基准目录本就取自它（组合根 `make_agent` 里的
/// `current_dir`），让"能执行"和"能碰哪些路径"来自同一个地方。没有这条兜底，
/// 非 `full_access` 对端的每个绝对路径都会被判越界——fail-closed 到不可用，
/// 而 `allow_queries = ["*"]` 的互信对端根本看不出差别（沙箱被豁免），
/// 于是问题只在收紧配置的节点上才暴露。
fn executor_roots(
    hosts: &[(String, std::sync::Arc<agent_module_loop::Agent>)],
) -> Vec<std::path::PathBuf> {
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    for (_id, agent) in hosts {
        // 工作区列表来自模块推送的镜像（store 已随模块迁出 Core）。
        if let Some(mirror) = agent.workspace_mirror() {
            let snapshot = mirror.snapshot();
            for s in snapshot.sessions {
                for d in s.directories {
                    // 远程目录是占位标注，不参与本机沙箱。
                    if !d.is_remote() {
                        roots.push(std::path::PathBuf::from(d.path()));
                    }
                }
            }
        }
    }
    if roots.is_empty() {
        if let Ok(cwd) = std::env::current_dir() {
            roots.push(cwd);
        }
    }
    roots
}

/// 全部运行中 persona 的工作区目录并集（沙箱根 / 只读查询的判定基础）。
///
/// 数据来自模块推送的镜像：store 已随工作区模块迁出 Core（独立仓库），宿主
/// 只读镜像，不再有 `agent.workspace_store()`。
async fn all_workspace_directories(
    rt: &FederationRuntime,
) -> Vec<agent_module_workspace::wire::WorkspaceDirectory> {
    let mut all: Vec<agent_module_workspace::wire::WorkspaceDirectory> = Vec::new();
    for (_id, agent) in rt.executor_hosts().await {
        if let Some(mirror) = agent.workspace_mirror() {
            for session in mirror.snapshot().sessions {
                all.extend(session.directories);
            }
        }
    }
    all
}

/// 只读查询执行端（Phase 5）。
///
/// - `NodeStatus`：恒允许（无害遥测）
/// - `WorkspaceFiles`：`subject` = 绝对路径；复用 workspace 模块的
///   canonical 前缀校验（**限本机各 persona 工作区目录的并集**）后
///   `collect_dir_files` 采集
/// - `SessionSnapshot`：`subject` = 会话 id（可带 `node://` 前缀——剥离
///   按本机处理）；复用 trunk 时间线快照 + since_seq/limit 分页
pub(crate) async fn handle_federation_query(
    rt: &FederationRuntime,
    from: &str,
    req: agent_module_federation::QueryRequest,
) -> agent_module_federation::FedFrame {
    use agent_module_federation::{FedFrame, QueryKind, QueryResultFrame};
    let call_id = req.call_id.clone();
    let ok = |payload: serde_json::Value| {
        FedFrame::QueryResult(QueryResultFrame {
            call_id: call_id.clone(),
            success: true,
            payload,
        })
    };
    let err = |message: &str| {
        FedFrame::QueryResult(QueryResultFrame {
            call_id: call_id.clone(),
            success: false,
            payload: serde_json::json!({"error": message}),
        })
    };
    // 授权（无配置 peer = 仅 NodeStatus）
    let allowed = rt
        .router
        .policy_of(from)
        .map(|p| p.query_allowed(req.kind))
        .unwrap_or(matches!(req.kind, QueryKind::NodeStatus));
    if !allowed {
        tracing::info!(target: "federation", from = %from, kind = ?req.kind, "query rejected by policy");
        return err("该查询种类未被对端白名单允许");
    }
    match req.kind {
        QueryKind::NodeStatus => {
            let agents = rt.live_personas().await;
            let active_turns: usize = agents
                .iter()
                .map(|(_id, agent)| agent.active_turn_session_ids().len())
                .sum();
            ok(serde_json::json!({
                "node_id": rt.federation.local_node_id(),
                "version": env!("CARGO_PKG_VERSION"),
                "peers_online": rt.federation.active_peers().await.len(),
                "personas": agents.len(),
                "active_turns": active_turns,
            }))
        }
        QueryKind::WorkspaceFiles => {
            // 本机全部 persona 工作区目录并集内的 canonical 校验；
            // **完全开放（allow_queries = ["*"]）豁免沙箱**（2026-10
            // 设计演进）：互信对端可浏览本机任意可读目录（「SSH 免密」
            // 同语义），只需路径存在。
            let dir = req.subject.trim().to_string();
            let full_access = rt
                .router
                .policy_of(from)
                .map(|p| p.is_full_access())
                .unwrap_or(false);
            let all_dirs = all_workspace_directories(rt).await;
            let collected = tokio::task::spawn_blocking(move || {
                let resolved = if full_access {
                    let p = std::path::Path::new(&dir)
                        .canonicalize()
                        .map_err(|e| format!("路径不存在或不可访问: {e}"))?;
                    if !p.is_dir() {
                        return Err("路径不是目录".to_string());
                    }
                    Ok(p)
                } else {
                    agent_module_loop::workspace::resolve_within_directories(&all_dirs, &dir)
                }?;
                agent_module_loop::workspace::collect_dir_files(&resolved)
            })
            .await;
            match collected {
                Ok(Ok(entries)) => ok(serde_json::json!({"entries": entries})),
                Ok(Err(message)) => err(&message),
                Err(e) => err(&format!("采集失败: {e}")),
            }
        }
        QueryKind::WorkspaceGitStatus => {
            // 远程 git 状态（跨机工作区）：subject = 目录绝对路径；与
            // WorkspaceFiles 同一沙箱（限本机各 persona 工作区目录并集），
            // 同样在 allow_queries = ["*"] 完全开放时豁免（2026-10）。
            let dir = req.subject.trim().to_string();
            let full_access = rt
                .router
                .policy_of(from)
                .map(|p| p.is_full_access())
                .unwrap_or(false);
            let all_dirs = all_workspace_directories(rt).await;
            let collected = tokio::task::spawn_blocking(move || {
                let resolved = if full_access {
                    let p = std::path::Path::new(&dir)
                        .canonicalize()
                        .map_err(|e| format!("路径不存在或不可访问: {e}"))?;
                    if !p.is_dir() {
                        return Err("路径不是目录".to_string());
                    }
                    p
                } else {
                    agent_module_loop::workspace::resolve_within_directories(&all_dirs, &dir)?
                };
                Ok::<_, String>(agent_module_loop::workspace::collect_dir_git(
                    &resolved.to_string_lossy(),
                ))
            })
            .await;
            match collected {
                Ok(Ok(info)) => ok(serde_json::json!({"git": info})),
                Ok(Err(message)) => err(&message),
                Err(e) => err(&format!("采集失败: {e}")),
            }
        }
        QueryKind::ApiProfiles => {
            // 供应商池**脱敏**返回（api_key 明文永不过线）：分布式
            // 供应商发现/导入（2026-10）。含全局默认配置（active_api
            // 视角）与各 profile；key_set 布尔指示该条目是否已配 key
            // ——「哪个节点有什么供应商、哪个没配 key」开箱可见。
            // 全局配置在 `__core` 上（它承接管理面命令）；无人格时回退兜底出口。
            let core_agent = match rt.persona_by_id("__core").await {
                Some(agent) => Some(agent),
                None => rt.live_personas().await.into_iter().next().map(|(_, a)| a),
            };
            let Some(core_agent) = core_agent else {
                return err("无可用 agent 读取供应商配置");
            };
            let cfg = core_agent.api_config().await;
            let mut resolved = cfg.clone();
            resolved.apply_active_profile();
            let active = serde_json::json!({
                // `active_api` 可能带 `:模型`（全局激活到模型级）；原样送出，
                // 由前端按同一套 `parse_ref` 口径解释。
                "name": cfg.active_api,
                "provider": resolved.provider,
                "model": resolved.model,
                "base_url": resolved.base_url,
                "key_set": !resolved.effective_api_key().is_empty(),
                "thinking": resolved.thinking,
                "reasoning_effort": resolved.reasoning_effort,
            });
            let profiles: Vec<serde_json::Value> = cfg
                .api_profiles
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "name": p.name,
                        "provider": p.provider,
                        "model": p.model,
                        // 模型清单是**候选名**，不含任何凭据，可以过线。
                        "models": p.models,
                        "base_url": p.base_url,
                        "key_set": !p.api_key.is_empty(),
                        "thinking": p.thinking,
                        "reasoning_effort": p.reasoning_effort,
                    })
                })
                .collect();
            ok(serde_json::json!({
                "active": active,
                "profiles": profiles,
            }))
        }
        QueryKind::BrowseDirectories => {
            // 目录选择器浏览（2026-10）：与 ApiProfiles 同级的只读结构查询。
            // `subject` 空 = 根列表请求；否则列出该目录子目录（限浏览根）。
            //
            // `"/"` 也按"根列表"处理（2026-11）：大脑侧的自然写法是
            // `node://<peer>/`，剥掉前缀后剩 `"/"`——此前它被当成"要浏览
            // 对端根目录"，于是**每次点开对端都回「路径不在浏览根内」**。
            // 语义上"对端的 /" 就等于"列出对端能做根的目录"，所以归一化到空。
            let requested = match req.subject.trim() {
                "/" => String::new(),
                other => other.to_string(),
            };
            // 浏览根 = 全部 persona 工作区目录并集 ∪ HOME（与大脑侧本机
            // 浏览同一逻辑——browse_roots helper）。
            let mut all_dirs: Vec<agent_module_workspace::wire::WorkspaceDirectory> = Vec::new();
            let mut labels: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            // 数据来自模块镜像（store 已随模块迁出 Core）。
            for (_id, agent) in rt.executor_hosts().await {
                if let Some(mirror) = agent.workspace_mirror() {
                    for session in mirror.snapshot().sessions {
                        for dir in &session.directories {
                            labels
                                .entry(dir.path().to_string())
                                .or_insert_with(|| session.name.clone());
                            all_dirs.push(dir.clone());
                        }
                    }
                }
            }
            let roots = agent_module_loop::workspace::browse_roots(&all_dirs, &labels);
            if requested.is_empty() {
                return ok(serde_json::json!({
                    "roots": roots,
                    "entries": [],
                }));
            }
            let collected = tokio::task::spawn_blocking(move || {
                let resolved =
                    agent_module_loop::workspace::resolve_within_browse_roots(&roots, &requested)?;
                agent_module_loop::workspace::collect_child_dirs(&resolved)
            })
            .await;
            match collected {
                Ok(Ok(entries)) => ok(serde_json::json!({"roots": [], "entries": entries})),
                Ok(Err(message)) => err(&message),
                Err(e) => err(&format!("采集失败: {e}")),
            }
        }
        QueryKind::SessionSnapshot => {
            // 会话归属解析：`node://` 前缀剥离按本机处理。
            // team_id 必填：同名会话如 `local:tui::local_user` 每个 persona
            // 都有，不限定人格的查询有歧义。
            let (_, key) = echo_defs::NodeId::split_ref(&req.subject);
            let session_id = key;
            if req.team_id.is_empty() {
                return err("team_id 必填（会话快照按人格限定）");
            }
            let candidates: Vec<_> = rt
                .live_personas()
                .await
                .into_iter()
                .filter(|(id, _)| id == &req.team_id)
                .collect();
            if candidates.is_empty() {
                return err(&format!("人格 {} 不存在", req.team_id));
            }
            for (persona_id, agent) in candidates {
                if let Some(session) = agent.trunk.get(session_id) {
                    let (messages, seq) = if req.since_seq > 0 {
                        match agent.trunk.timeline_snapshot_since(req.since_seq) {
                            Some(snap) => snap,
                            None => (agent.trunk.timeline_snapshot(), agent.trunk.timeline_seq()),
                        }
                    } else {
                        (agent.trunk.timeline_snapshot(), agent.trunk.timeline_seq())
                    };
                    let limit = if req.limit == 0 {
                        50
                    } else {
                        req.limit as usize
                    };
                    let mut messages = messages;
                    if messages.len() > limit {
                        messages = messages.split_off(messages.len() - limit);
                    }
                    return ok(serde_json::json!({
                        "session_id": session.id,
                        "team_id": persona_id,
                        "seq": seq,
                        "messages": messages,
                    }));
                }
            }
            err(&format!("会话 {session_id} 不存在"))
        }
    }
}

/// 配对成功的邀请占位**提升为配置条目**（2026-10）：
///
/// 此前占位（`invite-*`，运行时-only）配对即被删除——但删除后本机对已
/// 配对链路既无配置（Panel 不可见/不可编辑、无策略 → 连入方向静默全拒），
/// 对端重启后还因 token 消失（认证要求 token 匹配）**无法重连**。
///
/// 现在改为三步（幂等；仅对"token 已有活跃链路的占位"生效）：
/// 1. 写配置 `[federation.peers.<name>]`：url 空（仅接受连入）、保留
///    token、**受限档**（`ExecutorPolicy::paired()`，2026-11 安全审计 C2）。
///
///    此前默认是 `full()`（`allow_tools`/`allow_queries` 双 `*`），而
///    `allow_queries = ["*"]` 会连带豁免执行端的**文件系统沙箱**——等于"点一下
///    邀请串就交出本机任意可读路径"。邀请串会进聊天记录、截图、shell 历史，
///    不该是这种权限的载体。现在默认：工具全开（执行端仍按工作区根夹路径）、
///    查询仅 `node_status`/`api_profiles`、接受委派。要完全互信由人显式改配置。
/// 2. 运行时登记：`add_peer`（接受重连）+ 策略表写入受限档 +
///    刷新该 node 的路由策略（本函数返回后由调用方复核）。
/// 3. 映射更新（peer_names / node_to_peer）为新配置名 + 移除占位。
///
/// 名字选取：对端 Hello 的 `node_name` 优先（人类可读，如 `gpu-box`），
/// 冲突或缺失时退 `node-<node_id 前 8 位>`，仍冲突追加序号。
/// 学习对端 Hello 宣告的**可拨地址**（2026-10，配对无方向性）：
///
/// 邀请配对之初只有一根方向（接入方 → 邀请方）被系统配置；链路建立后，
/// 对端 Hello 携带其 `[federation] listen/advertise` 推导的对外地址。本机
/// 据此把自己这边的 peer 条目补全（运行时 + 落配置）——此后**双方都会
/// 主动重连**（谁先恢复链路都行），配对不再有方向语义。仅填空，不覆盖
/// 已配置/已学习的地址；对端呼叫本机地址（同机双节点等）时跳过。
pub(crate) async fn learn_peer_dial_address(
    rt: &FederationRuntime,
    info: &agent_module_federation::PeerInfo,
) {
    // 解析后的配置名（邀请占位已提升为最终名）。
    let name = rt
        .node_to_peer
        .read()
        .await
        .get(&info.node_id)
        .cloned()
        .unwrap_or_else(|| info.peer_name.clone());
    let configs = rt.federation.peer_configs().await;
    let Some(cfg) = configs.into_iter().find(|p| p.name == name) else {
        return;
    };
    let Some(url) = learnable_peer_url(&cfg.url, info.advertise.as_deref()) else {
        return;
    };
    // 自指防护：对端宣告的竟是本机地址 → 学习只会导致自拨回环。
    let observed = rt.federation.observed_host_sync();
    // scheme 必须与本机 TLS 策略一致（2026-11 C1）：写成 `ws://` 时，启用 TLS
    // 的节点算出的"自己的地址"与对端宣告的 `wss://` 永不相等，自指防护失效
    // ——而对端宣告本机地址恰恰是最容易发生的一种"配对方向搞反"。
    let own_scheme = if rt.tls_active { "wss" } else { "ws" };
    let own =
        agent_module_federation::admin::invite_host(&rt.listen, &rt.advertise, observed.as_deref())
            .map(|host_port| format!("{own_scheme}://{host_port}"));
    if own.as_deref() == Some(url.as_str()) {
        return;
    }
    let write_name = name.clone();
    let write_url = url.clone();
    if let Err(e) = rt.config_store.patch(move |root| {
        let federation = echo_config::ensure_table(root, "federation");
        let peers = echo_config::ensure_table(federation, "peers");
        let entry = echo_config::ensure_table(peers, &write_name);
        entry.insert("url".into(), toml::Value::String(write_url));
        Ok(())
    }) {
        tracing::warn!(target: "federation", %name, error = %e, "learn peer url: config write failed");
    }
    rt.federation
        .add_peer(agent_module_federation::PeerConfig {
            name: name.clone(),
            url: url.clone(),
            token: cfg.token.clone(),
        })
        .await;
    tracing::info!(
        target: "federation",
        peer = %name, url = %url,
        "learned peer dial address (bidirectional reconnect)"
    );
}

/// 学习决策（纯函数）：仅当本机尚无该 peer 地址、且对端宣告了非空地址。
pub(crate) fn learnable_peer_url(existing_url: &str, advertised: Option<&str>) -> Option<String> {
    if !existing_url.trim().is_empty() {
        return None;
    }
    advertised
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_string)
}

pub(crate) async fn promote_paired_invite_placeholders(
    rt: &FederationRuntime,
    policies: &mut std::collections::HashMap<String, agent_module_loop::federation::ExecutorPolicy>,
) {
    let configs = rt.federation.peer_configs().await;
    // 占位判定走**登记表**（2026-10 审计 P1-1）：此前按「名字前缀 invite-」
    // 猜测——用户配置名含该前缀的 peer 一旦 Up 即被当占位提升（改名、
    // 写配置、权限强制覆盖为 full 且原配置段残留）。登记表为显式记账。
    let placeholders: std::collections::HashSet<String> = {
        let reg = rt
            .invite_placeholders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reg.keys().cloned().collect()
    };
    if placeholders.is_empty() {
        return;
    }
    let mut paired: Vec<(String, String)> = Vec::new(); // (placeholder 名, token)
    for p in &configs {
        if !placeholders.contains(&p.name) {
            continue;
        }
        if rt.federation.is_link_token_online(&p.token).await {
            paired.push((p.name.clone(), p.token.clone()));
        }
    }
    if paired.is_empty() {
        return;
    }
    let existing: Vec<String> = configs.iter().map(|p| p.name.clone()).collect();
    for (placeholder, token) in paired {
        // 每个占位从**自己的链路信息**取对端 node_id/node_name（接受侧
        // peer_name 已由 link.rs 按 token 解析为占位名，peer_info 可查）——
        // 多占位并发配对时不能都用"当前链路"的身份。
        let Some(info) = rt.federation.peer_info(&placeholder).await else {
            continue;
        };
        let node_id = info.node_id.as_str();
        let node_name = info.node_name.as_deref();
        let promoted = pick_promoted_peer_name(&existing, node_name, node_id);
        // 1. 落配置（满权限默认）。
        let write_name = promoted.clone();
        let write_token = token.clone();
        if let Err(e) = rt.config_store.patch(move |root| {
            let federation = echo_config::ensure_table(root, "federation");
            let peers = echo_config::ensure_table(federation, "peers");
            let entry = echo_config::ensure_table(peers, &write_name);
            entry.insert("url".into(), toml::Value::String(String::new()));
            entry.insert("token".into(), toml::Value::String(write_token));
            entry.insert(
                "allow_tools".into(),
                toml::Value::Array(vec![toml::Value::String("*".into())]),
            );
            // 2026-11 安全审计 C2：配对**不再**默认授予 `allow_queries = ["*"]`。
            //
            // `["*"]` 不只是"允许全部查询"——它还豁免执行端的**文件系统沙箱**
            // （`ExecutorPolicy::is_full_access` 的消费点），等于让对端读本机
            // 任意可读路径。而这张邀请串会进聊天记录、截图、shell 历史：不该
            // 是一次点击就能换到的权限。`node_status` / `api_profiles` 恒允许
            // （分布式 provider 发现仍开箱可用），其余按需显式开启。
            entry.insert("allow_queries".into(), toml::Value::Array(Vec::new()));
            entry.insert("allow_subagent".into(), toml::Value::Boolean(true));
            entry.insert("require_confirm".into(), toml::Value::Array(Vec::new()));
            Ok(())
        }) {
            tracing::warn!(target: "federation", %placeholder, error = %e, "promote placeholder: config write failed");
        }
        // 2. 运行时：登记 peer（url 空 = 仅接受连入）+ 受限档策略（2026-11 C2）。
        rt.federation
            .add_peer(agent_module_federation::PeerConfig {
                name: promoted.clone(),
                url: String::new(),
                token: token.clone(),
            })
            .await;
        policies.insert(
            promoted.clone(),
            agent_module_loop::federation::ExecutorPolicy::paired(),
        );
        rt.router.set_policy(
            node_id,
            agent_module_loop::federation::ExecutorPolicy::paired(),
        );
        // 3. 映射替换 + 移除占位。
        rt.peer_names.write().await.remove(&placeholder);
        rt.peer_names
            .write()
            .await
            .insert(promoted.clone(), node_id.to_string());
        rt.node_to_peer
            .write()
            .await
            .insert(node_id.to_string(), promoted.clone());
        // 最近链路信息同步重键（invite-* → 配置名）：dial 停车判定与
        // 远程反查继续按新名命中（否则学习地址后的连出循环会无视当前
        // 活跃链路、立刻对拆）。
        rt.federation
            .rename_peer_info(&placeholder, &promoted)
            .await;
        rt.federation.remove_peer(&placeholder).await;
        // 登记表移除（已提升为正式配置条目）。
        {
            let mut reg = rt
                .invite_placeholders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            reg.remove(&placeholder);
        }
        // 审计（2026-11 C2）：这行是「谁在什么时候被授予了哪些权限」的现场
        // 记录。配对不再是满权限——记 warn 而不是 info，让运维在日志里就能
        // 看见"刚配了一台机器、它现在还读不了任意路径"，而不是等工具调用失败。
        tracing::warn!(
            target: "federation",
            %placeholder, promoted = %promoted, node = %node_id,
            allow_tools = "*",
            allow_queries = "",
            allow_subagent = true,
            "邀请配对成功：已按**受限档**落配置（工具全开、查询仅 node_status/api_profiles、\
             文件系统沙箱生效）。需要对端访问任意路径时显式放开：在 [federation.peers.{}] 里\
             设 allow_queries = [\"*\"]",
            promoted
        );
    }
}

/// 反查某 peer 配置名对应的**在线**对端 node_id（联邦状态快照的
/// `node_id` 字段来源，2026-10 组建向导）。
///
/// 数据源：`node_to_peer`（链路 Up 时登记 node_id → 配置名、Down 移除）
/// + 活跃链路 node_id 集合——双条件防陈旧映射（表在、链路已死不选）。
pub(crate) fn online_node_for_peer(
    node_to_peer: &std::collections::HashMap<String, String>,
    active: &std::collections::HashSet<String>,
    peer_name: &str,
) -> Option<String> {
    node_to_peer
        .iter()
        .find(|(node, name)| name.as_str() == peer_name && active.contains(node.as_str()))
        .map(|(node, _)| node.clone())
}

/// 提升后的配置名选取（纯函数，便于单测）：
/// node_name 优先（非空且未占用）；否则 `node-<id 前 8>`；仍冲突追加 `-2`…
pub(crate) fn pick_promoted_peer_name(
    existing: &[String],
    node_name: Option<&str>,
    node_id: &str,
) -> String {
    let base = match node_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) => name.to_string(),
        None => {
            // node_id 形如 `node-<ulid>`：**剥前缀**再取前 8 位——直接截取
            // 会产出 `node-node-…` 双前缀（2026-10 修复；原测试用无前缀
            // 输入掩盖了这一点）。
            let short: String = node_id
                .strip_prefix("node-")
                .unwrap_or(node_id)
                .chars()
                .take(8)
                .collect();
            format!("node-{short}")
        }
    };
    if !existing.iter().any(|n| n == &base) {
        return base;
    }
    for i in 2..100 {
        let candidate = format!("{base}-{i}");
        if !existing.iter().any(|n| n == &candidate) {
            return candidate;
        }
    }
    base
}

/// 代理工具的包标签（Down 时按它整包禁用）。
///
/// `peer_name` 是**解析后的配置名**（占位提升后 = 新名）；工具注册名与包
/// 标签都以它为准，保证与 Down 的包名一致。
fn peer_tool_package(peer_name: &str) -> String {
    format!("echo-agent.federation.{peer_name}")
}

/// 对端**完整通告**（有定义 + 有参数 schema）的工具名——日志与容量口径。
fn advertised_tool_names(caps: &agent_module_federation::NodeCaps) -> Vec<String> {
    agent_module_loop::federation::remote_tool_candidates(caps)
        .into_iter()
        .filter(|name| agent_module_loop::federation::advertised_schema(caps, name).is_some())
        .collect()
}

/// 给**一个** agent 注册某对端的全部代理工具（schema 来自对端通告）。
///
/// 返回该 agent 的保活句柄（drop 即按名注销）。
///
/// ## 为什么是"一个 agent"而不是"全部 persona"（2026-11 S13）
///
/// 原来的形状只能整进程一次性做：`register_remote_tools(rt, personas, …)`
/// 遍历 supervisor。于是有一个**静默缺口**——链路 Up 之后才建的人格拿不到
/// 任何远程工具（`grep register_remote_tools` 只有一个调用点：Link Up），
/// 面板上看得见这个人格、模型却看不见 `peer__read_file`，且**没有任何报错**；
/// 要等到下次断线重连才补上。
///
/// 拆成"单人格"之后，两条路径复用同一段逻辑：
/// - 链路 Up → 遍历全部人格各调一次；
/// - 人格新建 → 只给自己调一次（`adopt_active_links`）。
pub(crate) async fn register_remote_tools_for_agent(
    rt: &FederationRuntime,
    agent: &std::sync::Arc<agent_module_loop::Agent>,
    info: &agent_module_federation::PeerInfo,
    peer_name: &str,
) -> Vec<echo_context::Disposer> {
    let candidates = agent_module_loop::federation::remote_tool_candidates(&info.caps);
    if candidates.is_empty() {
        return Vec::new();
    }
    // **绝不猜 schema**（2026-11 复审 A）：`tool_definitions` 是代理工具
    // 唯一的合法来源。旧节点整张表为空时**不自动注册代理**——本机同名
    // schema 只代表「我们这边长什么样」，拿它冒充对端参数形状会把模型
    // 引向必然失败的调用；伪造空 schema 同样只是把失败推迟到调用时。
    //
    // 链路兼容不受影响：旧节点仍可经 `node://<peer>/…` 显式调用（那条
    // 路径不依赖代理工具，见 `RemoteAwareTool`）。
    if info.caps.tool_definitions.is_empty() {
        tracing::warn!(
            target: "federation",
            peer = %info.node_id,
            peer_name = %peer_name,
            advertised_tools = ?info.caps.tools,
            "peer does not advertise tool_definitions (old node) — auto proxy tools disabled; \
             use node://<peer>/… for explicit invocation"
        );
        return Vec::new();
    }
    let configured: Vec<String> = rt
        .federation
        .peer_configs()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    let aliases = peer_tool_aliases(peer_name, info.node_name.as_deref(), &configured);
    let package = peer_tool_package(peer_name);
    let mut keepers = Vec::with_capacity(candidates.len() * aliases.len());
    for alias in &aliases {
        for remote_name in &candidates {
            // 非空定义表里缺某个工具（或定义缺参数 schema）→ 跳过该工具，
            // 不注册一个"看起来能调"的代理。
            let Some((description, parameters)) =
                agent_module_loop::federation::advertised_schema(&info.caps, remote_name)
            else {
                tracing::warn!(
                    target: "federation",
                    peer = %info.node_id,
                    peer_name = %peer_name,
                    tool = %remote_name,
                    "peer did not advertise a complete definition for this tool — skipping proxy registration"
                );
                continue;
            };
            let tool = std::sync::Arc::new(agent_module_loop::federation::RemoteTool::new(
                alias,
                &info.node_id,
                remote_name,
                format!("【远程·{alias}】{description}"),
                parameters,
                rt.federation.clone(),
                rt.router.clone(),
            ));
            keepers.push(agent.tools.register_reversible(tool));
            agent.tools.set_package(
                &agent_module_loop::federation::remote_tool_name(alias, remote_name),
                &package,
            );
        }
    }
    // 旧工具名和友好名共享 canonical peer 包，断链时不会留下可用别名。
    if !keepers.is_empty() {
        agent.tools.set_package_enabled(&package, true);
    }
    keepers
}

/// 自动生成 peer 的显示名修正：宣告名优先，旧工具名作为可执行别名保留。
/// 人工配置名一律不动，不能因为对端改名就重写用户的策略键。
fn peer_tool_aliases(
    configured: &str,
    advertised: Option<&str>,
    existing: &[String],
) -> Vec<String> {
    let generated = configured
        .strip_prefix("node-")
        .is_some_and(|s| s.len() == 8);
    let friendly = advertised
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .filter(|name| *name != configured)
        .filter(|name| {
            !existing
                .iter()
                .any(|other| other != configured && other == *name)
        });
    match (generated, friendly) {
        (true, Some(name)) => vec![name.to_string(), configured.to_string()],
        _ => vec![configured.to_string()],
    }
}

/// 按对端 caps 给**全部** persona 注册代理工具（链路 Up 时调）。
pub(crate) async fn register_remote_tools(
    rt: &FederationRuntime,
    info: &agent_module_federation::PeerInfo,
    peer_name: &str,
) {
    let candidates = agent_module_loop::federation::remote_tool_candidates(&info.caps);
    if candidates.is_empty() {
        return;
    }
    let package = peer_tool_package(peer_name);
    prune_deleted_personas(rt);
    // 先清本 peer 旧桶（重注册/重连场景）：**先删后插**——Disposer 按名移除，
    // 若先插后删，旧句柄会把同名的**新**注册条目一并删掉（2026-10 修复；
    // 旧实现为全局 clear 后 extend，多 peer 下互杀）。
    {
        let mut slot = rt
            .remote_tool_keepers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.remove(&info.node_id);
    }
    let mut per_persona: std::collections::HashMap<String, Vec<echo_context::Disposer>> =
        std::collections::HashMap::new();
    for (id, agent) in rt.live_personas().await {
        let keepers = register_remote_tools_for_agent(rt, &agent, info, peer_name).await;
        if !keepers.is_empty() {
            per_persona.insert(id, keepers);
        }
    }
    let registered = advertised_tool_names(&info.caps).len();
    // 保活句柄入库（本 peer 分桶；旧桶已在上方清空）。
    {
        let mut slot = rt
            .remote_tool_keepers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.insert(info.node_id.clone(), per_persona);
    }
    tracing::info!(
        target: "federation",
        peer = %info.node_id, name = %peer_name, package = %package, tools = registered,
        "remote proxy tools registered"
    );
}

/// 清掉**已经被删掉的人格**留下的保活句柄（2026-11 S13/S14）。
///
/// 为什么需要：每个 `Disposer` 内部持有 `Arc<ToolRegistry>`（RAII 注销要靠它）。
/// 人格被删除后，它的注册表本该随之消失——但 keepers 里的句柄仍在，于是
/// **整个注册表被一条不会再被读的记录**吊着。反复"新建 → 删除"会线性累积。
///
/// 判据来自 [`FederationRuntime::live_personas`]（`Weak` 升级失败的条目已被
/// 它摘掉）——S14 之前这里读 `agent_manager` 的强引用列表，那是一个多余的
/// 依赖：既然人格登记本身就是弱引用，"谁还活着"不需要再问第二个人。
fn prune_deleted_personas(rt: &FederationRuntime) {
    let live: std::collections::HashSet<String> = rt
        .personas
        .try_read()
        .map(|list| {
            list.iter()
                .filter(|(_, weak)| weak.strong_count() > 0)
                .map(|(id, _)| id.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut slot = rt
        .remote_tool_keepers
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut dropped = 0usize;
    for bucket in slot.values_mut() {
        let before = bucket.len();
        bucket.retain(|persona, _| live.contains(persona));
        dropped += before - bucket.len();
    }
    slot.retain(|_, bucket| !bucket.is_empty());
    if dropped > 0 {
        tracing::debug!(
            target: "federation",
            dropped,
            "清掉已删除人格的代理工具保活句柄"
        );
    }
}

/// **新建人格**：把当前已 Up 的全部对端的代理工具装进它（2026-11 S13）。
///
/// 补的是原来的静默缺口：`register_remote_tools` 只在 Link Up 时跑一次，
/// 之后新建的人格**拿不到任何远程工具**（面板看得见这个人格、模型看不见
/// `peer__read_file`，且不报错），要等下次断线重连才补上。
///
/// 幂等：已注册过的人格再调一次只会覆盖自己的桶（先删后插），不会重复注册。
pub(crate) async fn adopt_active_links(
    rt: &FederationRuntime,
    agent: &std::sync::Arc<agent_module_loop::Agent>,
    persona_id: &str,
) {
    // 先清扫：这个入口在每次人格新建时都会跑，是顺手的回收点。
    prune_deleted_personas(rt);
    // 当前 Up 的 peer：`peer_names` 是 (配置名 → node_id) 的登记表。
    let peers: Vec<(String, String)> = rt
        .peer_names
        .read()
        .await
        .iter()
        .map(|(name, node)| (name.clone(), node.clone()))
        .collect();
    if peers.is_empty() {
        return;
    }
    for (peer_name, node_id) in peers {
        let Some(info) = rt.federation.peer_info(&peer_name).await else {
            continue;
        };
        // 防御：登记表与 PeerInfo 可能短暂不一致（刚断链）——以 node_id 为准。
        if info.node_id != node_id {
            continue;
        }
        let keepers = register_remote_tools_for_agent(rt, agent, &info, &peer_name).await;
        if keepers.is_empty() {
            continue;
        }
        let package = peer_tool_package(&peer_name);
        let count = keepers.len();
        // 记下**工具名**而不只是数量：这条日志是排查"新人格为什么看不见
        // 远程工具"的唯一线索（此前连数量都没有）。
        let configured: Vec<String> = rt
            .federation
            .peer_configs()
            .await
            .into_iter()
            .map(|p| p.name)
            .collect();
        let remote_candidates = advertised_tool_names(&info.caps);
        let installed: Vec<String> =
            peer_tool_aliases(&peer_name, info.node_name.as_deref(), &configured)
                .iter()
                .flat_map(|alias| {
                    remote_candidates.iter().map(move |tool| {
                        agent_module_loop::federation::remote_tool_name(alias, tool)
                    })
                })
                .collect();
        {
            let mut slot = rt
                .remote_tool_keepers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.entry(node_id.clone())
                .or_default()
                .insert(persona_id.to_string(), keepers);
        }
        tracing::info!(
            target: "federation",
            persona = %persona_id, peer = %node_id, name = %peer_name,
            package = %package, tools = count, installed = ?installed,
            "persona 新建：补装已在线的远程代理工具"
        );
    }
}

#[cfg(test)]
mod remote_tool_install_tests {
    //! 代理工具**按人格安装**（2026-11 S13）。
    //!
    //! 这一组测试守的是一个静默缺口：`register_remote_tools` 曾在**只有**
    //! 链路 Up 一个调用点，于是"链路已通之后新建的人格"拿不到任何 `peer__*`
    //! 工具——面板看得见它、模型看不见，且不报错。
    //!
    //! 拆分之后两条路径复用 [`super::register_remote_tools_for_agent`]，所以
    //! 这里直接测那一段（它才知道"给谁装、装成什么样"）。

    use std::sync::Arc;

    /// 最小 agent（不跑模型，只要能装工具）。
    struct NullProvider;

    #[async_trait::async_trait]
    impl agent_module_loop::llm::LlmProvider for NullProvider {
        fn name(&self) -> &str {
            "null"
        }
        fn default_model(&self) -> &str {
            "null"
        }
        async fn chat(
            &self,
            _request: &agent_module_loop::llm::ChatRequest,
        ) -> Result<agent_module_loop::llm::ChatResponse, agent_module_loop::llm::LlmError>
        {
            Err(agent_module_loop::llm::LlmError::Config("not used".into()))
        }
        async fn chat_stream(
            &self,
            request: &agent_module_loop::llm::ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<agent_module_loop::llm::ChatChunk>,
        ) -> Result<agent_module_loop::llm::ChatResponse, agent_module_loop::llm::LlmError>
        {
            self.chat(request).await
        }
    }

    fn new_agent(team: &str) -> Arc<agent_module_loop::Agent> {
        let agent = Arc::new(agent_module_loop::Agent::new(
            Arc::new(NullProvider),
            agent_module_loop::AgentConfig::default(),
            agent_module_loop::skill::SkillRegistry::new(),
            agent_module_loop::tool::ToolRegistry::new(),
            Arc::new(echo_defs::module_instance::InstanceRegistry::new()),
        ));
        agent.set_team_id(Some(team.to_string()));
        agent
    }

    /// 造一个"够用"的联邦运行时（不监听、不连出：只要句柄）。
    pub(super) fn runtime(dir: &std::path::Path) -> Arc<super::FederationRuntime> {
        let (event_tx, _event_rx) = tokio::sync::mpsc::channel(1);
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let federation = agent_module_federation::Federation::new(
            "node-local".into(),
            None,
            agent_module_federation::NodeCaps::default(),
            Vec::new(),
            None,
            event_tx,
            shutdown_tx,
        );
        Arc::new(super::FederationRuntime {
            federation,
            router: agent_module_loop::federation::InvokeRouter::new("node-local".into()),
            peer_names: Arc::new(tokio::sync::RwLock::new(Default::default())),
            node_to_peer: Arc::new(tokio::sync::RwLock::new(Default::default())),
            config_store: echo_config::ConfigStore::new(dir.join("core.toml")),
            listen: String::new(),
            advertise: String::new(),
            node_name: None,
            tls_active: false,
            peer_policies: Arc::new(tokio::sync::RwLock::new(Default::default())),
            remote_tool_keepers: std::sync::Mutex::new(Default::default()),
            merged_management_token: None,
            invite_placeholders: std::sync::Mutex::new(Default::default()),
            session_import_acks: std::sync::Mutex::new(Default::default()),
            personas: tokio::sync::RwLock::new(Vec::new()),
            event_fallback: std::sync::RwLock::new(None),
        })
    }

    fn definition(name: &str) -> agent_module_federation::ToolDefinition {
        agent_module_federation::ToolDefinition {
            name: name.into(),
            description: format!("remote {name}"),
            parameters: Some(serde_json::json!({
                "type": "object",
                "properties": {}
            })),
        }
    }

    fn peer_info(caps: agent_module_federation::NodeCaps) -> agent_module_federation::PeerInfo {
        agent_module_federation::PeerInfo {
            node_id: "node-remote".into(),
            node_name: Some("gpu-box".into()),
            version: "0.0.0".into(),
            caps,
            advertise: None,
            peer_name: "gpu-box".into(),
        }
    }

    #[test]
    fn generated_peer_gets_friendly_tool_and_legacy_alias() {
        let existing = vec!["node-01m436f8".into(), "A100-40g".into()];
        assert_eq!(
            super::peer_tool_aliases("node-01m436f8", Some("ai_station"), &existing),
            vec!["ai_station", "node-01m436f8"]
        );
        // 同名被其他 peer 占用时不得劫持它的工具；人工名永不自动改。
        assert_eq!(
            super::peer_tool_aliases("node-01m436f8", Some("A100-40g"), &existing),
            vec!["node-01m436f8"]
        );
        assert_eq!(
            super::peer_tool_aliases("A100-40g", Some("new-name"), &existing),
            vec!["A100-40g"]
        );
    }

    /// 核心行为：给**一个**人格装远程工具 = 它自己的注册表里出现 `peer__*`，
    /// 且打到正确的包标签（Down 时按包整包禁用，标错就禁不掉）。
    #[tokio::test]
    async fn installing_for_one_persona_fills_only_that_persona() {
        let dir = std::env::temp_dir().join(format!("echo-adopt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let alice = new_agent("alice");
        let bob = new_agent("bob");

        let caps = agent_module_federation::NodeCaps {
            tools: vec!["read_file".into(), "bash".into()],
            tool_definitions: vec![definition("read_file"), definition("bash")],
            ..Default::default()
        };
        // 代理工具只从对端通告的定义来（绝不猜本机 schema）。
        let keepers =
            super::register_remote_tools_for_agent(&rt, &alice, &peer_info(caps), "gpu-box").await;
        assert_eq!(keepers.len(), 2, "两个候选工具都该注册");
        let names = alice.tools.names();
        assert!(
            names.iter().any(|n| n == "gpu-box__read_file"),
            "alice 必须有 gpu-box__read_file：{names:?}"
        );
        assert!(names.iter().any(|n| n == "gpu-box__bash"), "{names:?}");

        // 包标签：Down 时按它整包禁用（`set_package_enabled`）。标错就禁不掉，
        // 对端离线后模型仍会看到并调用 `gpu-box__*`（2026-10 审计 P0-1 的形状）。
        assert_eq!(
            alice.tools.package_of("gpu-box__read_file").as_deref(),
            Some("echo-agent.federation.gpu-box"),
            "包标签必须是 echo-agent.federation.<配置名>，且 Down 侧按同一套算"
        );
        assert_eq!(
            alice.tools.package_of("gpu-box__bash").as_deref(),
            Some("echo-agent.federation.gpu-box")
        );

        // bob 完全不受影响——这正是"按人格装"的意义。
        assert!(
            bob.tools.names().is_empty(),
            "给 alice 装工具不得污染 bob：{:?}",
            bob.tools.names()
        );

        // 保活句柄 drop 即注销（RAII 纪律：临时值会让工具当场消失）。
        drop(keepers);
        assert!(
            !alice
                .tools
                .names()
                .iter()
                .any(|n| n == "gpu-box__read_file"),
            "Disposer drop 后工具必须注销：{:?}",
            alice.tools.names()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本机同名工具（schema 故意与对端不同）——用来证明代理工具**不**复制它。
    struct LocalSchemaTool;

    #[async_trait::async_trait]
    impl agent_module_loop::tool::Tool for LocalSchemaTool {
        fn name(&self) -> &str {
            "read_file"
        }
        fn description(&self) -> &str {
            "local read_file"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {"local_only": {"type": "string"}},
                "required": ["local_only"],
            })
        }
        async fn execute(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<String, agent_module_loop::tool::ToolError> {
            Ok("local".into())
        }
        fn remote_capable(&self) -> bool {
            true
        }
    }

    /// 第二个远程工具（人格 B 独有），用于验证能力上报不跨人格汇总。
    struct AnotherRemoteTool;

    #[async_trait::async_trait]
    impl agent_module_loop::tool::Tool for AnotherRemoteTool {
        fn name(&self) -> &str {
            "bash"
        }
        fn description(&self) -> &str {
            "another remote tool"
        }
        async fn execute(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<String, agent_module_loop::tool::ToolError> {
            Ok("bash".into())
        }
        fn remote_capable(&self) -> bool {
            true
        }
    }

    /// 2026-11：代理工具的 schema 来自**对端通告**（`tool_definitions`），
    /// 不是本机同名工具的 schema；旧节点没通告时才回退本机副本。
    #[tokio::test]
    async fn remote_tool_schema_comes_from_peer_advertisement() {
        let dir = std::env::temp_dir().join(format!("echo-advertised-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let agent = new_agent("alice");
        // 本机注册一个同名工具：schema 与对端完全不同。
        agent
            .tools
            .register_shared(std::sync::Arc::new(LocalSchemaTool));

        let advertised = serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string", "description": "remote path"}},
            "required": ["path"],
        });
        let caps = agent_module_federation::NodeCaps {
            tools: vec!["read_file".into()],
            tool_definitions: vec![agent_module_federation::ToolDefinition {
                name: "read_file".into(),
                description: "remote read_file".into(),
                parameters: Some(advertised.clone()),
            }],
            ..Default::default()
        };
        let keepers =
            super::register_remote_tools_for_agent(&rt, &agent, &peer_info(caps), "gpu-box").await;
        assert_eq!(keepers.len(), 1);
        let parameters = agent.tools.parameters("gpu-box__read_file").await;
        assert_eq!(
            parameters,
            Some(advertised.clone()),
            "必须是远端通告的 schema（本机副本会要求 local_only）"
        );
        let description = agent
            .tools
            .get("gpu-box__read_file")
            .map(|tool| tool.description().to_string())
            .expect("proxy tool");
        assert!(description.contains("remote read_file"), "{description}");
        drop(keepers);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A（2026-11 复审）：旧节点（不发 `tool_definitions`）→ **不**自动注册
    /// 代理工具（绝不拿本机同名 schema 猜对端参数）；node:// 显式调用不受影响。
    #[tokio::test]
    async fn old_peer_without_definitions_registers_no_proxy_tools() {
        let dir = std::env::temp_dir().join(format!("echo-old-peer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let agent = new_agent("alice");
        // 本机恰好有同名工具：旧实现会复制它的 schema 造一个代理。
        agent
            .tools
            .register_shared(std::sync::Arc::new(LocalSchemaTool));
        let caps = agent_module_federation::NodeCaps {
            tools: vec!["read_file".into()],
            ..Default::default()
        };
        let keepers =
            super::register_remote_tools_for_agent(&rt, &agent, &peer_info(caps), "gpu-box").await;
        assert!(
            keepers.is_empty(),
            "旧节点不宣告定义 → 不得自动注册可调用代理"
        );
        assert!(
            !agent
                .tools
                .names()
                .iter()
                .any(|name| name == "gpu-box__read_file"),
            "不得伪造本机 schema 的代理工具：{:?}",
            agent.tools.names()
        );
        drop(keepers);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A：非空定义表里缺某个工具 → 该工具跳过，其余照常注册（不猜）。
    #[tokio::test]
    async fn partial_definitions_skip_only_the_missing_tool() {
        let dir = std::env::temp_dir().join(format!("echo-partial-defs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let agent = new_agent("alice");
        let caps = agent_module_federation::NodeCaps {
            tools: vec!["bash".into(), "read_file".into()],
            tool_definitions: vec![definition("bash")],
            ..Default::default()
        };
        let keepers =
            super::register_remote_tools_for_agent(&rt, &agent, &peer_info(caps), "gpu-box").await;
        assert_eq!(keepers.len(), 1, "只有 bash 有完整定义");
        let names = agent.tools.names();
        assert!(
            names.iter().any(|name| name == "gpu-box__bash"),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|name| name == "gpu-box__read_file"),
            "缺定义的 read_file 不得注册：{names:?}"
        );
        drop(keepers);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 对端没宣告任何可远程工具 → 不装、返回空句柄（不是错误）。
    #[tokio::test]
    async fn generated_peer_registers_friendly_and_legacy_tools_in_one_package() {
        let dir = std::env::temp_dir().join(format!("echo-peer-alias-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let agent = new_agent("alice");
        let mut info = peer_info(agent_module_federation::NodeCaps {
            tools: vec!["bash".into()],
            tool_definitions: vec![definition("bash")],
            ..Default::default()
        });
        info.node_name = Some("ai_station".into());
        let keepers =
            super::register_remote_tools_for_agent(&rt, &agent, &info, "node-01m436f8").await;
        assert_eq!(keepers.len(), 2);
        for name in ["ai_station__bash", "node-01m436f8__bash"] {
            assert!(agent.tools.names().contains(&name.to_string()));
            assert_eq!(
                agent.tools.package_of(name).as_deref(),
                Some("echo-agent.federation.node-01m436f8")
            );
        }
        drop(keepers);
        assert!(agent.tools.names().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn peer_without_remote_tools_installs_nothing() {
        let dir = std::env::temp_dir().join(format!("echo-adopt-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let alice = new_agent("alice");
        let keepers = super::register_remote_tools_for_agent(
            &rt,
            &alice,
            &peer_info(agent_module_federation::NodeCaps::default()),
            "gpu-box",
        )
        .await;
        assert!(keepers.is_empty());
        assert!(alice.tools.names().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 人格登记表（2026-11 S14）：登记 / 去重 / 弱引用自动淘汰。
    ///
    /// 这一组替掉的是 `AgentSupervisor` 依赖：「谁还活着」由人格自己报，
    /// 死后自动消失（`Weak` 升级失败），不需要任何"清扫已删人格"的路径。
    #[tokio::test]
    async fn persona_registry_tracks_liveness_without_a_supervisor() {
        let dir = std::env::temp_dir().join(format!("echo-pregistry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);

        let alice = new_agent("alice");
        rt.register_persona("alice", &alice).await;
        assert_eq!(rt.live_personas().await.len(), 1);
        assert!(rt.persona_by_id("alice").await.is_some());

        // 同 id 覆盖（人格重建）：不会留下两条记录。
        let alice2 = new_agent("alice");
        rt.register_persona("alice", &alice2).await;
        let live = rt.live_personas().await;
        assert_eq!(live.len(), 1, "同 id 必须覆盖而不是追加：{}", live.len());
        assert!(Arc::ptr_eq(&live[0].1, &alice2), "覆盖后必须是新实例");

        // 旧实例被 drop（模拟人格被删除）→ 自动从表里消失。
        //
        // 注意 `drop(live)`：`live_personas()` 返回的是**强引用**，调用方拿着
        // 它期间人格就是活的——这是对的行为（发事件时不能让人格跑到一半消失），
        // 但测试里必须先放手才能断言"死了就消失"。
        drop(live);
        drop(alice);
        drop(alice2);
        assert!(
            rt.live_personas().await.is_empty(),
            "drop 掉的人格不该还活着"
        );
        assert!(rt.persona_by_id("alice").await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无人格时的事件出口回退到 `__core`，且没有兜底时**只 warn 不 panic**。
    ///
    /// 这条守的是"全部人格被禁用"的场景：联邦状态事件不能静默丢失，也不能
    /// 让泵直接崩掉。
    #[tokio::test]
    async fn federation_events_fall_back_when_no_persona_is_alive() {
        let dir = std::env::temp_dir().join(format!("echo-pevent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);

        // ① 什么都没有：不 panic（只记 warn）。
        rt.emit_federation_event(agent_module_management::protocol::BackendEvent::Error {
            session_id: None,
            message: "x".into(),
        })
        .await;

        // ② 接线了核心服务代理 → 事件经它发出（用 sink 断言）。
        let core = new_agent("__core");
        rt.set_core_agent(&core);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        core.attach_event_sink(Arc::new(move |event| {
            sink.lock().unwrap().push(event.kind_name().to_string());
        }));
        rt.emit_federation_event(agent_module_management::protocol::BackendEvent::Error {
            session_id: None,
            message: "y".into(),
        })
        .await;
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["Error"],
            "无人格时必须走兜底出口"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 零人格节点的**执行宿主**回退：`__core` 必须能被联邦调用选上。
    ///
    /// 这是 2026-10 那批现场的直接回归测试：云端节点 `[agent.teams]` 为空
    /// （按设计合法），链路通、Hello 宣告了 6 个工具，但每次 `Invoke` 都回
    /// `Forbidden`——执行端只查人格表。纯执行节点（GPU 工作站 / 云端中转）
    /// 正是这个形态：它不需要聊天人格，只需要能被派活；bash 与文件工具一直
    /// 挂在核心服务代理上。
    #[tokio::test]
    async fn executor_hosts_fall_back_to_the_core_agent() {
        let dir = std::env::temp_dir().join(format!("echo-executor-hosts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);

        // ① 什么都没接线：零宿主。fail-closed 是刻意的——凭空造一个执行
        //    宿主会让「这台机器到底谁在接活」不可解释。
        assert!(
            rt.executor_hosts().await.is_empty(),
            "既无人格也未接线时不能凭空造出执行宿主"
        );

        // ② 接线核心服务代理 → 它是唯一的执行宿主。
        let core = new_agent(super::CORE_AGENT_ID);
        rt.set_core_agent(&core);
        let hosts = rt.executor_hosts().await;
        assert_eq!(hosts.len(), 1, "零人格时执行宿主应恰为 __core");
        assert_eq!(hosts[0].0, super::CORE_AGENT_ID);
        assert!(Arc::ptr_eq(&hosts[0].1, &core), "必须是接线的那个实例");
        drop(hosts);

        // ③ 有人格 → **人格优先**。核心服务代理仍可发事件，但不再充当第二条
        //    执行路径：两套注册表同时接活会让「谁执行了这次调用」不可解释。
        let alice = new_agent("alice");
        rt.register_persona("alice", &alice).await;
        let hosts = rt.executor_hosts().await;
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].0, "alice");
        assert!(Arc::ptr_eq(&hosts[0].1, &alice));

        // ④ 人格被 drop（删除 / 禁用）→ 自动退回核心服务代理。
        drop(hosts);
        drop(alice);
        let hosts = rt.executor_hosts().await;
        assert_eq!(hosts.len(), 1, "人格消失后必须退回 __core");
        assert_eq!(hosts[0].0, super::CORE_AGENT_ID);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F（2026-11 复审）：能力上报与执行宿主必须是**同一注册表**。
    ///
    /// 此前上报汇总全部 persona、执行端只取 `executor_hosts().first()`：
    /// 第二个人格独有的工具会被宣告，对端注册出代理后一调就 UnknownCall。
    #[tokio::test]
    async fn capability_report_matches_the_actual_executor_host() {
        let dir = std::env::temp_dir().join(format!("echo-caps-host-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);

        // 零人格：报核心服务代理的那一份。
        let core = new_agent(super::CORE_AGENT_ID);
        core.tools
            .register_shared(std::sync::Arc::new(LocalSchemaTool));
        rt.set_core_agent(&core);
        let names: Vec<String> = rt
            .advertised_tool_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        assert_eq!(names, vec!["read_file".to_string()]);
        assert!(Arc::ptr_eq(
            &rt.primary_executor_host().expect("core host"),
            &core
        ));
        assert!(Arc::ptr_eq(&rt.executor_hosts().await.remove(0).1, &core));

        // 两个人格：只报排序第一的 alice；bob 独有的 bash 不得出现在宣告里。
        let alice = new_agent("alice");
        alice
            .tools
            .register_shared(std::sync::Arc::new(LocalSchemaTool));
        let bob = new_agent("bob");
        bob.tools
            .register_shared(std::sync::Arc::new(AnotherRemoteTool));
        rt.register_persona("bob", &bob).await;
        rt.register_persona("alice", &alice).await;

        let names: Vec<String> = rt
            .advertised_tool_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        assert_eq!(
            names,
            vec!["read_file".to_string()],
            "只报实际执行宿主（alice）的注册表，不能汇总 bob"
        );
        let host = rt.executor_hosts().await.remove(0).1;
        assert!(Arc::ptr_eq(&host, &alice), "执行端同样选 alice");
        assert!(Arc::ptr_eq(
            &rt.primary_executor_host().expect("persona host"),
            &alice
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 沙箱根兜底：零人格 + 无工作区会话时退到 Core 的启动目录。
    ///
    /// 没有这条，非 `full_access` 对端的**每个**绝对路径都被判越界
    /// （`roots` 为空 → `path_within_roots` 恒 false），零人格节点等于只能用
    /// 不带路径参数的工具；而 `allow_queries = ["*"]` 的互信对端根本看不出
    /// 差别（沙箱被豁免）——问题只在收紧配置的节点上暴露，最难排查那种。
    #[tokio::test]
    async fn executor_roots_fall_back_to_core_working_directory() {
        let dir = std::env::temp_dir().join(format!("echo-executor-roots-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let core = new_agent(super::CORE_AGENT_ID);
        rt.set_core_agent(&core);

        let hosts = rt.executor_hosts().await;
        let roots = super::executor_roots(&hosts);
        assert_eq!(
            roots.len(),
            1,
            "无工作区会话时必须有且仅有一个兜底根: {roots:?}"
        );
        assert_eq!(
            roots[0],
            std::env::current_dir().unwrap(),
            "兜底根必须与工具注册表的基准目录同源（组合根的 current_dir）"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// **新建人格**的入口：没有在线 peer 时是**静默 no-op**（不 panic、不阻塞）。
    ///
    /// 这条守的是组合根 factory 的那次 `tokio::spawn`：它在每个人格构造时都会
    /// 跑（包括启动期的全部人格，那时链路还没起），所以必须便宜且安全。
    #[tokio::test]
    async fn adopt_active_links_is_a_cheap_noop_without_peers() {
        let dir = std::env::temp_dir().join(format!("echo-adopt-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = runtime(&dir);
        let bob = new_agent("bob");
        super::adopt_active_links(&rt, &bob, "bob").await;
        assert!(bob.tools.names().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod core_util_tests {
    use super::online_node_for_peer;
    use crate::federation_import::{chunk_utf8, handle_session_import, ImportOutcome};
    use crate::learnable_peer_url;
    use crate::pick_promoted_peer_name;

    /// 对端地址学习决策（配对无方向性）：仅填空，不覆盖；空宣告不学习。
    #[test]
    pub(crate) fn learnable_peer_url_fills_only_empty_slots() {
        // 空 url + 对端宣告 → 学习。
        assert_eq!(
            learnable_peer_url("", Some("ws://10.0.0.9:3133")),
            Some("ws://10.0.0.9:3133".to_string())
        );
        // 已配置 url → 不覆盖（操作员配置 / 历史学习优先）。
        assert_eq!(
            learnable_peer_url("ws://old:3133", Some("ws://new:3133")),
            None
        );
        // 对端未宣告 / 空白宣告 → 不学习。
        assert_eq!(learnable_peer_url("", None), None);
        assert_eq!(learnable_peer_url("", Some("  ")), None);
        // 首尾空白清理。
        assert_eq!(
            learnable_peer_url("", Some(" ws://a:1 ")),
            Some("ws://a:1".to_string())
        );
    }

    /// 在线对端 node_id 反查（联邦状态快照 `node_id` 字段来源）：
    /// 双条件（名字匹配 + node 在活跃集合），防陈旧映射；空表/不匹配 None。
    #[test]
    pub(crate) fn online_node_for_peer_matches_name_and_active() {
        use std::collections::{HashMap, HashSet};
        let map: HashMap<String, String> = [
            ("node-abc".to_string(), "gpu-box".to_string()),
            ("node-def".to_string(), "invite-deadbeef".to_string()),
        ]
        .into_iter()
        .collect();
        let active: HashSet<String> = ["node-abc".to_string(), "node-def".to_string()]
            .into_iter()
            .collect();

        // 名字匹配 + 活跃 → Some(node_id)。
        assert_eq!(
            online_node_for_peer(&map, &active, "gpu-box").as_deref(),
            Some("node-abc")
        );
        // 名字不存在 → None。
        assert_eq!(online_node_for_peer(&map, &active, "other"), None);
        // 映射在但链路已死（不在活跃集合）→ None（防陈旧）。
        let empty: HashSet<String> = HashSet::new();
        assert_eq!(online_node_for_peer(&map, &empty, "gpu-box"), None);
        // 空表 → None。
        let none: HashMap<String, String> = HashMap::new();
        assert_eq!(online_node_for_peer(&none, &active, "gpu-box"), None);
    }
    /// 邀请占位提升的命名规则（2026-10）：node_name 优先、缺失退
    /// node-<id 前 8>、冲突追加序号；node_id 带 `node-` 前缀时剥前缀
    /// 再截（防 `node-node-…` 双前缀，2026-10 修复）。
    #[test]
    pub(crate) fn pick_promoted_peer_name_prefers_node_name_and_dedupes() {
        assert_eq!(
            pick_promoted_peer_name(&[], Some("gpu-box"), "abcdef012345"),
            "gpu-box"
        );
        assert_eq!(
            pick_promoted_peer_name(&[], Some("  "), "abcdef012345"),
            "node-abcdef01"
        );
        assert_eq!(
            pick_promoted_peer_name(&[], None, "abcdef012345"),
            "node-abcdef01"
        );
        // 真实格式 `node-<ulid>`：剥前缀后截取，不得出现双前缀。
        assert_eq!(
            pick_promoted_peer_name(&[], None, "node-01m3yevthc03jf599zj7avx4m8"),
            "node-01m3yevt"
        );
        assert_eq!(
            pick_promoted_peer_name(&[], Some(" "), "node-abcdef012345"),
            "node-abcdef01"
        );
        let existing = vec!["gpu-box".to_string()];
        assert_eq!(
            pick_promoted_peer_name(&existing, Some("gpu-box"), "abcdef012345"),
            "gpu-box-2"
        );
        let existing2 = vec!["gpu-box".to_string(), "gpu-box-2".to_string()];
        assert_eq!(
            pick_promoted_peer_name(&existing2, Some("gpu-box"), "abcdef012345"),
            "gpu-box-3"
        );
    }

    /// P3-2b：分块必须落在 UTF-8 字符边界，拼接后与原文一致。
    #[test]
    pub(crate) fn chunk_utf8_respects_char_boundaries() {
        let text = "你好世界abcdef";
        let chunks = chunk_utf8(text, 4);
        assert_eq!(chunks.concat(), text);
        for chunk in &chunks {
            assert!(chunk.len() <= 4, "chunk over budget: {chunk:?}");
            assert!(text.contains(chunk.as_str()));
        }
    }

    #[test]
    pub(crate) fn chunk_utf8_empty_and_small_inputs() {
        assert_eq!(chunk_utf8("", 8), vec![String::new()]);
        assert_eq!(chunk_utf8("abc", 8), vec!["abc".to_string()]);
    }

    pub(crate) fn import_frame(
        index: u32,
        total: u32,
        data: &str,
    ) -> agent_module_federation::SessionImportFrame {
        agent_module_federation::SessionImportFrame {
            transfer_id: "mig-1".into(),
            session_id: "local:tui::local_user".into(),
            team_id: "alix".into(),
            target_peer: "gpu-box".into(),
            chunk_index: index,
            chunk_total: total,
            data: data.into(),
        }
    }

    /// P3-2b：非终块 ack 推进但不产出终态；终块 ack=total 且目标无该人格 → 失败。
    #[test]
    pub(crate) fn session_import_buffers_chunks_then_reports_missing_persona() {
        let rt = super::remote_tool_install_tests::runtime(std::path::Path::new("/tmp"));
        let mut imports = std::collections::HashMap::new();
        let (acked, outcome) = handle_session_import(&rt, &import_frame(0, 2, "[]"), &mut imports);
        assert_eq!(acked, 1);
        assert!(matches!(outcome, ImportOutcome::Pending));
        let (acked, outcome) = handle_session_import(&rt, &import_frame(1, 2, ""), &mut imports);
        assert_eq!(acked, 2);
        match outcome {
            ImportOutcome::Failed(message) => assert!(message.contains("不存在")),
            _ => panic!("expected terminal failure"),
        }
    }

    /// 重复块（重发）幂等：已确认前缀不因重复而倒退。
    #[test]
    pub(crate) fn session_import_duplicate_chunks_are_idempotent() {
        let rt = super::remote_tool_install_tests::runtime(std::path::Path::new("/tmp"));
        let mut imports = std::collections::HashMap::new();
        let (acked, _) = handle_session_import(&rt, &import_frame(0, 3, "[]"), &mut imports);
        assert_eq!(acked, 1);
        // 重发第 0 块：ack 仍为 1，不倒退。
        let (acked, _) = handle_session_import(&rt, &import_frame(0, 3, "[]"), &mut imports);
        assert_eq!(acked, 1);
        // 乱序：先到第 2 块不推进前缀（ack 仍 1）。
        let (acked, _) = handle_session_import(&rt, &import_frame(2, 3, ""), &mut imports);
        assert_eq!(acked, 1);
    }

    /// 防御：超限单块（>192KB）拒收，不进入缓冲（接收侧尺寸校验）。
    #[test]
    pub(crate) fn session_import_rejects_oversized_chunk() {
        let rt = super::remote_tool_install_tests::runtime(std::path::Path::new("/tmp"));
        let mut imports = std::collections::HashMap::new();
        let oversized = "x".repeat(192 * 1024 + 1);
        let (acked, outcome) =
            handle_session_import(&rt, &import_frame(0, 1, &oversized), &mut imports);
        assert_eq!(acked, 0);
        match outcome {
            ImportOutcome::Failed(message) => assert!(message.contains("超限"), "消息: {message}"),
            _ => panic!("expected oversized chunk rejection"),
        }
        assert!(imports.is_empty(), "超限块不应进入缓冲");
    }

    /// 防御：非法分块头（total=0）立即回失败，不污染缓冲。
    #[test]
    pub(crate) fn session_import_rejects_bad_header() {
        let rt = super::remote_tool_install_tests::runtime(std::path::Path::new("/tmp"));
        let mut imports = std::collections::HashMap::new();
        let (acked, outcome) = handle_session_import(&rt, &import_frame(0, 0, "[]"), &mut imports);
        assert_eq!(acked, 0);
        assert!(matches!(outcome, ImportOutcome::Failed(_)));
        assert!(imports.is_empty());
    }
}

#[cfg(test)]
mod directory_tests {
    //! `FederationDirectory` / `FederationStatus.panel_ready` 的**数据面**
    //! （P1/P2，2026-11）。
    //!
    //! 这两条事件是 Panel 自动发现与"权限一致"的全部信息来源，错一个字段
    //! 就会表现成"面板看不到某台机器"或"以为开放了其实没开"——所以钉在这里，
    //! 而不是只靠端到端冒烟。

    use std::sync::Arc;

    /// 造一个只在内存里的运行时（不监听、不连出）。
    fn runtime(dir: &std::path::Path) -> Arc<super::FederationRuntime> {
        super::remote_tool_install_tests::runtime(dir)
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("echo-fed-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 目录事件：本机身份 + 每个 peer 的 **两套地址**（url / advertise）与在线
    /// 状态。离线 peer 也在清单里（Panel 仍可用历史宣告地址试连）。
    #[tokio::test]
    async fn directory_reports_identity_and_neighbours() {
        let dir = tmpdir("directory");
        let rt = runtime(&dir);
        rt.federation
            .add_peer(agent_module_federation::PeerConfig {
                name: "gpu-box".into(),
                url: "ws://10.0.0.9:3132".into(),
                token: "peer-tok".into(),
            })
            .await;

        match rt.directory_event().await {
            agent_module_management::protocol::BackendEvent::FederationDirectory {
                node_id,
                listen,
                panel_ready,
                panel_access,
                nodes,
                ..
            } => {
                assert_eq!(node_id, "node-local", "必须是**应答节点自己**的 node_id");
                assert_eq!(listen, "", "运行时的 listen 是空串（测试不监听）");
                assert!(!panel_ready, "未配置 panel 身份时不许自称开放");
                assert_eq!(panel_access, "off");
                assert_eq!(nodes.len(), 1, "一个 peer 一条目录项：{nodes:?}");
                let node = &nodes[0];
                assert_eq!(node.name, "gpu-box");
                assert_eq!(node.url, "ws://10.0.0.9:3132", "本机拨号地址原样报出");
                assert!(!node.online, "没建链路就必须报离线");
                assert!(
                    node.advertise.is_none(),
                    "从未握手过就没有对端宣告地址：{:?}",
                    node.advertise
                );
                assert!(!node.panel_ready, "对端未声明 = 未开放（Panel 仍可试连）");
            }
            other => panic!("expected FederationDirectory, got {other:?}"),
        }
    }

    /// 状态事件必须带 Panel 身份字段：**开放后立刻反映**（同一份运行时，
    /// 配置热更新语义）。密钥永不过线，只有级别与布尔。
    #[tokio::test]
    async fn status_reports_panel_identity_without_leaking_keys() {
        let dir = tmpdir("status-panel");
        let rt = runtime(&dir);

        // 未配置：off。
        match rt.status_event().await {
            agent_module_management::protocol::BackendEvent::FederationStatus {
                panel_ready,
                panel_access,
                ..
            } => {
                assert!(!panel_ready);
                assert_eq!(panel_access, "off");
            }
            other => panic!("expected FederationStatus, got {other:?}"),
        }

        // 开放为 operate。
        rt.federation
            .set_panel_identity(agent_module_federation::PanelIdentity::new(
                vec!["super-secret-panel-key".into()],
                agent_module_federation::PanelAccess::Operate,
            ));
        let event = rt.status_event().await;
        match &event {
            agent_module_management::protocol::BackendEvent::FederationStatus {
                panel_ready,
                panel_access,
                ..
            } => {
                assert!(panel_ready, "配了密钥 + 非 off 级别即开放");
                assert_eq!(panel_access, "operate");
            }
            other => panic!("expected FederationStatus, got {other:?}"),
        }
        // 序列化后**不得**出现密钥明文（事件会经管理 WS 下发到每个 Panel）。
        let wire = serde_json::to_string(&event).unwrap();
        assert!(
            !wire.contains("super-secret-panel-key"),
            "panel 密钥绝不能进事件流：{wire}"
        );
    }
}

#[cfg(test)]
mod invite_placeholder_expiry_tests {
    //! 未配对邀请占位的**过期清扫**（2026-11：1 小时 → 10 分钟 + 周期自动清）。
    //!
    //! 背景是一次实测：docker-bin 上堆出一长串 `invite-*` 幽灵 peer。两个原因
    //! 叠在一起——旧版把命令回执丢了（面板超时 → 向导换向重试 → 每次都真开了
    //! 一条占位），而清理只在"生成新邀请时"顺带做、阈值还是 1 小时。
    //!
    //! 这组用例钉住新的契约：**TTL 到点即摘**（不论有没有人再生成邀请），且
    //! 摘的是 Peer 表里的实体（Panel 显示的就是它）。

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{
        split_expired_placeholders, sweep_expired_invite_placeholders, INVITE_PLACEHOLDER_TTL,
    };

    fn runtime(dir: &std::path::Path) -> Arc<super::FederationRuntime> {
        super::remote_tool_install_tests::runtime(dir)
    }

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("echo-fed-invite-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `now` 之前 `age` 的时刻（`Instant` 不支持 future 相减，统一往过去推）。
    fn ago(now: Instant, age: Duration) -> Instant {
        now.checked_sub(age).expect("测试环境的 Instant 太短")
    }

    /// TTL 边界：差 1 秒保留、恰好到点清理、远超清理。
    ///
    /// 恰好到点算过期是**刻意的**（`>=`）：定时器 tick 与 TTL 撞值时不该还
    /// 留着那条占位，否则"10 分钟"会变成"10 分钟 ~ 11 分钟"里的一段模糊。
    #[test]
    fn placeholder_expires_at_the_ttl_boundary() {
        let now = Instant::now();
        let mut registry = std::collections::HashMap::from([
            (
                "invite-fresh".to_string(),
                ago(now, INVITE_PLACEHOLDER_TTL - Duration::from_secs(1)),
            ),
            ("invite-exact".to_string(), ago(now, INVITE_PLACEHOLDER_TTL)),
            (
                "invite-stale".to_string(),
                ago(now, INVITE_PLACEHOLDER_TTL * 3),
            ),
        ]);

        let expired = split_expired_placeholders(&mut registry, INVITE_PLACEHOLDER_TTL, now);

        let mut expired = expired;
        expired.sort();
        assert_eq!(
            expired,
            vec!["invite-exact".to_string(), "invite-stale".to_string()],
            "到点即摘；未到点的必须留下"
        );
        assert!(registry.contains_key("invite-fresh"), "新鲜占位不该被摘");
        assert_eq!(registry.len(), 1);
    }

    /// 端到端：清扫把占位从 **Peer 表**移除（Panel 的列表读的就是这张表），
    /// 同时保住仍在有效期内的占位与正式 peer 配置。
    #[tokio::test]
    async fn sweep_removes_expired_placeholders_from_the_peer_table() {
        use agent_module_federation::PeerConfig;

        let dir = tmpdir("sweep");
        let rt = runtime(&dir);
        for name in ["invite-expired", "invite-fresh"] {
            rt.federation
                .add_peer(PeerConfig {
                    name: name.into(),
                    url: String::new(), // 占位：仅接受连入
                    token: format!("{name}-token"),
                })
                .await;
        }
        // 一条**正式**配置（不是占位、不在登记表里）：清扫绝不能碰它。
        rt.federation
            .add_peer(PeerConfig {
                name: "gpu-box".into(),
                url: "ws://10.0.0.9:3132".into(),
                token: "real-token".into(),
            })
            .await;

        let now = Instant::now();
        {
            let mut registry = rt
                .invite_placeholders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.insert(
                "invite-expired".into(),
                ago(now, INVITE_PLACEHOLDER_TTL + Duration::from_secs(60)),
            );
            registry.insert("invite-fresh".into(), now);
        }

        let swept = sweep_expired_invite_placeholders(&rt).await;
        assert_eq!(swept, vec!["invite-expired".to_string()]);

        let names: Vec<String> = rt
            .federation
            .peer_configs()
            .await
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert!(
            !names.contains(&"invite-expired".to_string()),
            "过期占位必须从 Peer 表消失: {names:?}"
        );
        assert!(
            names.contains(&"invite-fresh".to_string()),
            "未过期占位要留着（对端可能正在回连）: {names:?}"
        );
        assert!(
            names.contains(&"gpu-box".to_string()),
            "正式配置不该被清扫碰到: {names:?}"
        );

        // 登记表同步：摘掉的不会下次再被扫一遍。
        let registry = rt
            .invite_placeholders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!registry.contains_key("invite-expired"));
        assert!(registry.contains_key("invite-fresh"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

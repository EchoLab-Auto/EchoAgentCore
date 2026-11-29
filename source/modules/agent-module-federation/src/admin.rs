//! 联邦命令域：**规则在这里，状态迁移在宿主**（2026-11 S11）。
//!
//! ## 为什么这条线要划在这里
//!
//! `SaveFederationPeer` / 邀请串 / `MigrateSession` 此前在组合根
//! （`core/federation_rt.rs::handle_federation_command`，约 300 行）。搬进
//! 模块时最重要的一步不是"移动代码"，而是**找出哪些是规则、哪些是状态**：
//!
//! | 内容 | 归谁 | 判据 |
//! |---|---|---|
//! | "token 不能为空" / "token 不能与 `management_access_token` 相同" / "同一 token 只能属于一个 peer" / "URL 必须是 `ws://host:port`" | **模块**（本模块，纯函数） | 它们是**规则**——把 peer 表换成数据库也照样成立 |
//! | "邀请串 = listen 地址 + 新 token" / "未配对占位 1 小时后清扫" | **模块** | 同上：邀请语义属于联邦，不属于 Core |
//! | `Federation::add_peer` / 配置写回 / `drop_link` / 反查表清理 / `router.drop_peer` | **宿主**（trait 方法） | 它们是**本进程的状态迁移**，需要 `Federation` 句柄与 `ConfigStore` |
//!
//! 规则是纯函数，所以可以直接单测（`mod tests` 里有 9 条），不需要起任何
//! 进程或链接。状态迁移经 [`FederationAdminHost`] 由组合根实现。
//!
//! ## 和 `admin.rs`（供应商池）同一个形状
//!
//! `agent-module-provider-llm::admin` 也是"规则进模块、原子动作留宿主"
//! （`PoolState` 进 → `PoolEffect` 出）。这不是巧合：**凡是"用户点了面板
//! 一个按钮"的命令，都长这个样子**——判定要不要做、按什么顺序做、失败文案
//! 是什么，属于领域；真的改内存与磁盘，属于拥有那些内存与磁盘的一方。

use std::sync::Arc;

use crate::protocol::*;
use crate::service::*;

/// 事件出口（命令的副作用一律经它发出）。
///
/// 与既有命令域同一个签名：进程级汇聚点由组合根在装配期给出（去主智能体
/// 之后"发给哪个 agent"不再是个问题）。
pub type Emit = Arc<dyn Fn(FederationEvent) + Send + Sync>;

/// 一条**已校验**的 peer 保存意图（宿主据此做状态迁移，不再判规则）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSave {
    pub name: String,
    pub url: String,
    pub token: String,
    pub allow_tools: Vec<String>,
    pub require_confirm: Vec<String>,
    pub allow_queries: Vec<String>,
    pub allow_subagent: bool,
}

/// peer 摘要（规则判定用：token 继承与冲突检测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSummary {
    pub name: String,
    pub token: String,
}

/// 联邦管理面的**状态迁移**出口（由组合根实现，模块只声明需要什么）。
///
/// 每个方法都是**原子动作**——没有"校验 + 动作"的混合，校验已经在本模块的
/// 纯函数里做完了。这条纪律让宿主实现可以短到一眼看完。
#[async_trait::async_trait]
pub trait FederationAdminHost: Send + Sync {
    /// 现有 peer 表（配置名 + token）。
    async fn peers(&self) -> Vec<PeerSummary>;

    /// 端口合并模式下的管理面令牌（`None` = 独立模式，无此校验）。
    fn merged_management_token(&self) -> Option<String>;

    /// 本机是否启用了联邦 TLS（`[federation.tls]` 生效）。
    ///
    /// 保存 peer 时据此判地址 scheme：**不降级**——启用 TLS 后明文 peer 直接
    /// 拒存，没启用 TLS 时 `wss://` 也拒存（没有身份可出示）。
    fn tls_active(&self) -> bool;

    /// 本机联邦监听地址（`""` = 不监听 → 邀请不可用）。
    fn listen(&self) -> String;

    /// `[federation] advertise`（`""` = 从 listen 推导）。
    fn advertise(&self) -> String;

    /// 入站连接观测到的「对端/面板实际访问本机用的主机名」（`Host` 头；
    /// 公网优先、同级取最近；`None` = 还没观测到）。
    ///
    /// 为什么需要它（2026-10 云机配对事故）：邀请串此前只从 `advertise` /
    /// `listen` 推导，而手工 `advertise` 极易写成只有本机视角成立的地址
    /// （腾讯云 VM 的 `10.1.0.8`、本机内网 `10.10.10.100`），对端照着拨
    /// 必然超时。真正的答案就在对端自己的请求头里，所以邀请优先用它。
    fn observed_host(&self) -> Option<String>;

    /// 人类可读节点名（邀请串里带它，便于对端识别）。
    fn node_name(&self) -> Option<String>;

    /// 当前联邦状态事件（`FederationStatus`）。
    async fn status_event(&self) -> FederationEvent;

    /// **联邦节点目录**事件（`FederationDirectory`，P2 自动发现）：本机身份 +
    /// 直接邻居清单（含离线条目——Panel 仍可用历史宣告地址试连）。
    ///
    /// 规则（"报谁、报什么"）属于联邦领域，但数据只能由宿主取（链路表、
    /// 诊断表、`peer_names` 映射都在 `FederationRuntime` 里），所以这里是
    /// 一个原子动作而不是纯函数。
    async fn directory_event(&self) -> FederationEvent;

    /// 落一条 peer：运行时表 + 配置原子写回 + 策略同步 + 刷新路由。
    async fn apply_peer(&self, peer: PeerSave);

    /// 删一条 peer：断链 + 在飞调用终结 + 反查表清理 + 配置移除。
    async fn remove_peer(&self, name: &str);

    /// 注册邀请占位（一次性邀请：只进运行时表，**不写配置**）。
    ///
    /// 顺带清扫超过 1 小时未配对的旧占位——这是规则，但清扫需要访问登记表，
    /// 所以由宿主执行；返回被清掉的占位名（用于日志）。
    async fn register_invite(&self, placeholder: &str, token: &str) -> Vec<String>;

    /// 跨机会话迁移（实现细节在 `federation_import`，属宿主编排）。
    async fn migrate_session(
        &self,
        session_id: String,
        team_id: Option<String>,
        target_peer: String,
    ) -> serde_json::Value;
}

// ── 规则（纯函数，可单测）──────────────────────────────────────────────

/// peer 名不能为空（空名会让配置写出一个无名表项）。
pub fn validate_peer_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("peer 名称不能为空".into());
    }
    Ok(name.to_string())
}

/// 决定这条 peer 用哪个 token。
///
/// 三种情形：① 显式给了新 token → 用它；② 没给但 peer 已存在 → **继承旧值**
/// （面板改白名单不该顺手清掉密钥）；③ 都没有 → 报错。
///
/// 空 token 必须拒绝：accept 侧 `!known.is_empty()` 会永远拒绝、dial 侧不发
/// 认证头——表现是"保存成功但连不上，且日志里什么也没有"。
pub fn resolve_token(provided: &str, existing: Option<&PeerSummary>) -> Result<String, String> {
    let provided = provided.trim();
    if !provided.is_empty() {
        return Ok(provided.to_string());
    }
    match existing {
        Some(peer) if !peer.token.is_empty() => Ok(peer.token.clone()),
        _ => Err("联邦 peer token 不能为空（新建时必须提供共享密钥）".into()),
    }
}

/// token 不得与管理面令牌相同（端口合并模式下无法区分两类连接）。
pub fn validate_token_not_management(
    token: &str,
    merged_management_token: Option<&str>,
) -> Result<(), String> {
    if let Some(mgmt) = merged_management_token {
        if !mgmt.is_empty() && token == mgmt {
            return Err(
                "该 token 与 management_access_token 相同——端口合并下无法区分管理/联邦连接，\
                 请使用不同令牌（改 peer token 或 `echo-agent-core token --rotate`）"
                    .into(),
            );
        }
    }
    Ok(())
}

/// 同一 token 只能属于一个 peer。
///
/// 在线判定（`is_link_token_online`）与连入侧名字解析都按 **token 匹配**：
/// 两个 peer 共用 token 会让二者歧义——在线状态互相串、连入解析到错误的
/// 配置名（2026-10 审计 P2-④）。
pub fn validate_token_unique<'a>(
    name: &str,
    token: &str,
    peers: impl IntoIterator<Item = &'a PeerSummary>,
) -> Result<(), String> {
    for peer in peers {
        if peer.name != name && !peer.token.is_empty() && peer.token == token {
            return Err(format!(
                "该 token 已被 peer「{}」使用——同一 token 只能属于一个 peer\
                 （在线判定与连入名解析按 token 匹配）",
                peer.name
            ));
        }
    }
    Ok(())
}

/// peer URL 形状校验。空 = 仅接受连入（合法）；否则必须 `ws://host:port`。
///
/// 坏地址保存成功但 dial 反复失败（此前只有 debug 日志），面板看不出配置
/// 错误——所以保存时就拒绝（2026-10 审计 P1-4）。
///
/// ## scheme 与本地 TLS 配置必须一致（2026-11 安全审计 C1）
///
/// 两条对称的错误：
///
/// - **启用 TLS 后仍写 `ws://`** → 拒绝。加密不能由 peer 地址决定，否则攻击者
///   只要让对端写明文即可；这叫降级通道，等于没加密。
/// - **未配置 TLS 却写 `wss://`** → 拒绝。此前这种地址能存进去、但运行期必然
///   握手失败（当时没编 TLS 后端），运维看到的是"配了 peer 却一直离线"——
///   校验放行、运行必败是最差的一种失败方式。
///
/// 现在的 TLS 是真支持的（`connection::tls`），所以这里只做**一致性**判定，
/// 不再"一律拒绝 wss"。
pub fn validate_peer_url(url: &str, tls_active: bool) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(());
    }
    let secure = url.starts_with("wss://");
    if secure && !tls_active {
        return Err(format!(
            "peer 是 wss://，但本机没有配置 [federation.tls]（没有身份证书可出示）：{url}\n\
             要么补上 [federation.tls] 的 cert/key/ca，要么把地址改成 ws://\
             （明文，只应在隧道或内网里用）。"
        ));
    }
    if !secure && tls_active {
        // 不降级（2026-11 C1）：本机一旦启用 TLS，明文 peer 就是"给攻击者留的
        // 那条路"——加密与否不能由对端地址决定。
        return Err(format!(
            "本机已启用 [federation.tls]，peer 必须使用 wss://（不接受明文 ws://）：{url}"
        ));
    }
    let rest = url
        .strip_prefix("wss://")
        .or_else(|| url.strip_prefix("ws://"))
        .ok_or_else(|| format!("联邦 peer 地址必须以 ws:// 或 wss:// 开头（空 = 仅接受连入）：{url}"))?;
    let hostport = rest.split('/').next().unwrap_or("");
    let (host, port) = hostport
        .rsplit_once(':')
        .ok_or_else(|| format!("联邦 peer 地址缺少端口（应为 ws://host:port）：{url}"))?;
    if host.is_empty() || port.parse::<u16>().is_err() {
        return Err(format!("联邦 peer 地址的主机或端口无效：{url}"));
    }
    Ok(())
}

/// 邀请串对外地址：观测到的访问主机优先，其次显式 `advertise`，最后从
/// `listen` 推导。
///
/// `None` = 不监听或推导不出（此时邀请无意义，必须让人去配
/// `[federation] listen` / `advertise`）。
pub fn invite_host(listen: &str, advertise: &str, observed: Option<&str>) -> Option<String> {
    let listen = listen.trim();
    if listen.is_empty() {
        return None;
    }
    // ① 观测地址（2026-11）：端口**一律取联邦监听端口**——观测值里的端口
    // 属于管理面，独立监听时两者不同（合并时相同，故行为不变）。
    if let Some(observed) = observed.map(str::trim).filter(|o| !o.is_empty()) {
        if let Some(host) = crate::connection::invite::host_of(observed) {
            if crate::connection::invite::host_rank(host) > 0 {
                if let Some(host_port) = crate::connection::invite::replace_host(listen, host) {
                    return Some(host_port);
                }
            }
        }
    }
    // ② 显式 advertise（端口缺省时沿用 listen 端口）。
    let adv = advertise.trim();
    if !adv.is_empty() {
        let has_port = adv
            .rsplit_once(':')
            .map(|(_, p)| p.parse::<u16>().is_ok())
            .unwrap_or(false);
        if has_port {
            return Some(adv.to_string());
        }
        let port = listen
            .rsplit_once(':')
            .map(|(_, p)| p)
            .filter(|p| !p.is_empty())
            .unwrap_or("3133");
        return Some(format!("{adv}:{port}"));
    }
    // ③ 从 listen 推导。
    advertise_host(listen)
}

/// 邀请用的对外地址：`listen` 为具体 IP/主机名时直接用；`0.0.0.0` / `[::]`
/// 时退化为"首个非回环 IPv4"（无则 None，提示手工配置 advertise）。
fn advertise_host(listen: &str) -> Option<String> {
    let listen = listen.trim();
    let (host, port) = listen.rsplit_once(':')?;
    let port = if port.is_empty() { "3133" } else { port };
    let host = host.trim_matches(|c| c == '[' || c == ']');
    if host.is_empty() || host == "0.0.0.0" || host == "::" {
        // 退化为首个非回环 IPv4（与 `local_ipv4` 的既有选择一致）。
        let ip = first_non_loopback_ipv4()?;
        return Some(format!("{ip}:{port}"));
    }
    if host.contains(':') {
        // IPv6 字面量：重新加回方括号。
        return Some(format!("[{host}]:{port}"));
    }
    Some(format!("{host}:{port}"))
}

/// 首个非回环 IPv4（无则 None）。
fn first_non_loopback_ipv4() -> Option<std::net::Ipv4Addr> {
    // 不引第三方 crate：连一个 UDP socket 到外部地址取本地 addr 是标准做法
    // （不实际发包），失败再枚举网卡由 `std` 之外的能力提供——此处只做第一
    // 步，取不到就让调用方看到 `None` 并提示手工配 advertise。
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// 一次性邀请的占位名（对端回连时会按 token 认领）。
pub fn invite_placeholder(token: &str) -> String {
    let prefix: String = token.chars().take(8).collect();
    format!("invite-{prefix}")
}

// ── 命令域实现 ─────────────────────────────────────────────────────────

/// 本模块处理的命令名。
pub const COMMANDS: [&str; 6] = [
    "SaveFederationPeer",
    "DeleteFederationPeer",
    "RequestFederationStatus",
    "RequestFederationDirectory",
    "RequestFederationInvite",
    "MigrateSession",
];

/// 联邦服务命令入口：返回带服务命名空间的 JSON 载荷，由调用方按需转发。
pub async fn dispatch_service(
    host: &dyn FederationAdminHost,
    name: &str,
    payload: serde_json::Value,
) -> Option<Result<serde_json::Value, String>> {
    if !COMMANDS.contains(&name) {
        return None;
    }
    let tagged = serde_json::json!({ name: payload });
    let Ok(cmd) = serde_json::from_value::<FederationCommand>(tagged) else {
        return Some(Err(format!("federation 命令载荷解析失败（{name}）")));
    };
    Some(Ok(handle_service(host, cmd).await))
}

async fn handle_service(
    host: &dyn FederationAdminHost,
    cmd: FederationCommand,
) -> serde_json::Value {
    let event = match cmd {
        FederationCommand::RequestFederationStatus => host.status_event().await,
        FederationCommand::RequestFederationDirectory => host.directory_event().await,
        FederationCommand::MigrateSession {
            session_id,
            team_id,
            target_peer,
        } => {
            return host.migrate_session(session_id, team_id, target_peer).await;
        }
        FederationCommand::SaveFederationPeer { peer } => match save_peer(host, &peer).await {
            Ok(()) => host.status_event().await,
            Err(message) => FederationEvent::Error {
                session_id: None,
                message,
            },
        },
        FederationCommand::DeleteFederationPeer { name } => {
            host.remove_peer(&name).await;
            host.status_event().await
        }
        FederationCommand::RequestFederationInvite => match create_invite(host).await {
            Ok(invite) => FederationEvent::FederationInvite { invite },
            Err(message) => FederationEvent::Error {
                session_id: None,
                message,
            },
        },
    };
    serde_json::to_value(event).unwrap_or(serde_json::Value::Null)
}

/// 保存 peer：规则判定 → 交宿主落状态。
///
/// 判定的**顺序**有意义（每一条都对应一次真实故障）：名字 → token 继承 →
/// 管理面冲突 → URL 形状 → token 唯一。前两条决定"要写什么"，后三条决定
/// "能不能写"。
async fn save_peer(
    host: &dyn FederationAdminHost,
    peer: &FederationPeerInfo,
) -> Result<(), String> {
    let name = validate_peer_name(&peer.name)?;
    let peers = host.peers().await;
    let existing = peers.iter().find(|p| p.name == name);
    let token = resolve_token(&peer.token, existing)?;
    validate_token_not_management(&token, host.merged_management_token().as_deref())?;
    validate_peer_url(&peer.url, host.tls_active())?;
    validate_token_unique(&name, &token, peers.iter())?;

    host.apply_peer(PeerSave {
        name,
        url: peer.url.trim().to_string(),
        token,
        allow_tools: peer.allow_tools.clone(),
        require_confirm: peer.require_confirm.clone(),
        allow_queries: peer.allow_queries.clone(),
        allow_subagent: peer.allow_subagent,
    })
    .await;
    Ok(())
}

/// 生成一次性邀请串：新 token + 占位 peer（只进运行时，不写配置）。
async fn create_invite(host: &dyn FederationAdminHost) -> Result<String, String> {
    let observed = host.observed_host();
    let Some(host_port) = invite_host(&host.listen(), &host.advertise(), observed.as_deref())
    else {
        return Err(
            "联邦未监听（listen 为空）或无法推导对外地址；请在配置 [federation] 写 \
             listen / advertise（对端可达地址）"
                .into(),
        );
    };
    let token = crate::generate_token();
    // scheme 随本端 TLS 策略（2026-11 C1）：启用 TLS 时生成 `echofeds://`，
    // 对端解码得到 `wss://`——否则对端会配一个必然被我们拒绝的明文 peer。
    let invite = crate::encode_invite(
        &host_port,
        &token,
        host.node_name().as_deref(),
        host.tls_active(),
    );
    let placeholder = invite_placeholder(&token);
    let stale = host.register_invite(&placeholder, &token).await;
    if !stale.is_empty() {
        tracing::info!(
            target: "federation",
            cleaned = ?stale,
            "清理超过 1 小时未配对的邀请占位"
        );
    }
    Ok(invite)
}

#[cfg(test)]
mod url_shape_tests {
    use super::validate_peer_url;

    #[test]
    fn accepts_plain_ws_and_empty() {
        assert!(validate_peer_url("", false).is_ok(), "空 = 仅接受连入");
        assert!(validate_peer_url("ws://10.0.0.5:3133", false).is_ok());
        assert!(validate_peer_url(" ws://example.com:3133 ", false).is_ok());
    }

    /// 启用 TLS 后 `wss://` 才是合法地址（2026-11 C1：TLS 已真支持）。
    #[test]
    fn accepts_wss_only_when_tls_active() {
        assert!(validate_peer_url("wss://gpu.example.com:3133", true).is_ok());

        let error = validate_peer_url("wss://gpu.example.com:3133", false)
            .expect_err("未配置 TLS 时 wss:// 必须被拒（没有身份可出示）");
        assert!(error.contains("[federation.tls]"), "{error}");
    }

    /// 不降级：启用 TLS 后明文 peer 拒存。
    ///
    /// 这一条是整个 TLS 设计的正确性前提——留一条明文通道，攻击者只要让对端
    /// 走那条即可，加密就白做了。
    #[test]
    fn rejects_plaintext_when_tls_active() {
        let error = validate_peer_url("ws://10.0.0.5:3133", true)
            .expect_err("启用 TLS 后不得接受明文 peer（不降级）");
        assert!(error.contains("wss://"), "{error}");
        assert!(error.contains("不接受明文"), "{error}");
    }

    #[test]
    fn rejects_malformed_addresses() {
        assert!(validate_peer_url("http://example.com:3133", false).is_err());
        assert!(validate_peer_url("ws://example.com", false).is_err(), "缺端口");
        assert!(validate_peer_url("ws://:3133", false).is_err(), "缺主机");
        assert!(validate_peer_url("ws://example.com:notaport", false).is_err());
    }
}

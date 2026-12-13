//! 一个 MCP server 的连接与生命周期。
//!
//! # 为什么要有"监督循环"而不是连一次
//!
//! 第三方 server 是独立进程，退出方式是 **不确定的**：`npx` 装包失败、脚本
//! 自己 `process.exit`、被 `kill -9`、内存超限……如果只在启动时连一次，之后
//! 任何一次意外退出都会让整组工具永久失效，而用户看到的只是"调用失败"，原因
//! 藏在已经死掉的子进程里。
//!
//! 所以每个 server 有一个常驻的监督任务：
//!
//! ```text
//! 连接 → 拉工具表 → 挂进共享槽 → 盯着它（is_closed 轮询）→ 断了就退避重连
//! ```
//!
//! 重连期间 `invoke` 拿不到 peer，会返回一条**明确说"正在重连"的错误**，
//! 而不是超时或"工具不存在"——三种失败的含义完全不同，混在一起就没法排查。
//!
//! # 连接断了，工具表要不要撤
//!
//! **不撤**。工具表来自 `tools/list`，是"这个 server 能做什么"的事实；连接是
//! "现在能不能用"的状态。断线时撤掉工具会让模型完全看不见这项能力（它连尝试
//! 都做不到），而保留工具能让它尝试一次、拿到"正在重连"并据此决定等待还是换
//! 方案。前者是静默的能力消失，后者是可诊断的失败。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::Tool;
use rmcp::service::{Peer, RunningService};
use rmcp::{RoleClient, ServiceExt};
use tokio::sync::RwLock;

use crate::config::ServerSpec;

/// 首次重连等待；每次失败翻倍，封顶 [`MAX_BACKOFF`]。
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// 连接健康检查间隔：太密是白唤醒，太疏会让"已断开"在几十秒内看不出来。
const LIVENESS_POLL: Duration = Duration::from_millis(500);

/// 一个 server 当前的状态（用于错误消息与日志）。
#[derive(Debug, Clone, Default)]
pub enum ServerStatus {
    #[default]
    Idle,
    Connecting,
    /// 连上了。`tools = 0` 且 `note` 有值 = 连上但 `tools/list` 失败。
    Ready { tools: usize, note: Option<String> },
    Failed { error: String },
}

impl ServerStatus {
    /// 给用户看的一句话（拼进工具调用失败的消息里）。
    pub fn describe(&self) -> String {
        match self {
            Self::Idle => "尚未连接".into(),
            Self::Connecting => "正在连接".into(),
            Self::Ready { tools, note: Some(note) } => {
                format!("已连接（{tools} 个工具），但 {note}")
            }
            Self::Ready { tools, .. } => format!("已连接（{tools} 个工具）"),
            Self::Failed { error } => format!("连接失败：{error}"),
        }
    }
}

/// 一次可用的连接。
///
/// `service` 必须持有：`RunningService` 的 DropGuard 负责杀掉子进程，只留
/// `Peer` 的话子进程会在下一次 drop 时被杀掉，表现成"连上就断"。
struct Conn {
    peer: Peer<RoleClient>,
    /// **只为保活而持有**：`RunningService` 的 DropGuard 负责终止子进程，
    /// 只留 `Peer` 的话子进程会在下一次 drop 时被杀掉，表现成"连上就断"。
    /// 下划线前缀是给编译器的说明："这个字段不是没用，是不能被优化掉"。
    _service: Arc<RunningService<RoleClient, ()>>,
}

/// 一个 server 的句柄：配置 + 当前连接 + 状态。
pub struct ServerHandle {
    pub name: String,
    pub spec: ServerSpec,
    conn: RwLock<Option<Arc<Conn>>>,
    status: RwLock<ServerStatus>,
    /// 首次尝试完成计数（`configure` 用它判断"要不要再等"）。
    settled: Arc<AtomicUsize>,
}

impl ServerHandle {
    pub fn new(spec: ServerSpec, settled: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            name: spec.name.clone(),
            spec,
            conn: RwLock::new(None),
            status: RwLock::new(ServerStatus::Idle),
            settled,
        })
    }

    pub async fn status(&self) -> ServerStatus {
        self.status.read().await.clone()
    }

    /// 当前 peer（`None` = 没连上，错误消息里带上状态）。
    pub async fn peer(&self) -> Result<Peer<RoleClient>, String> {
        let conn = self.conn.read().await.clone();
        match conn {
            // 判据用 `is_transport_closed()`（写侧通道断了）而不是
            // `RunningService::is_closed()`（服务循环结束了它也可能是 false）。
            // 实测：子进程 `exit(1)` 之后前者立刻为真、后者可以一直为假——
            // 用错判据的后果是"死连接被当成活的"，每次调用都等到超时。
            Some(conn) if !conn.peer.is_transport_closed() => Ok(conn.peer.clone()),
            _ => Err(format!(
                "MCP server「{}」当前不可用（{}）。它会自动重连；重连失败的原因见 Core 日志里该模块的 stderr。",
                self.name,
                self.status().await.describe()
            )),
        }
    }

    /// 监督循环：连接 → 拉工具表 → 守到断开 → 退避重连。永不正常返回。
    pub async fn supervise(self: Arc<Self>, on_tools: Arc<ToolsSink>) {
        let mut backoff = INITIAL_BACKOFF;
        let mut first_attempt = true;
        loop {
            *self.status.write().await = ServerStatus::Connecting;
            match self.connect_and_install(&on_tools).await {
                Ok(service) => {
                    backoff = INITIAL_BACKOFF;
                    // 守到断开：`is_closed()` 覆盖"子进程退出"和"transport 关闭"。
                    while !service.is_closed() {
                        tokio::time::sleep(LIVENESS_POLL).await;
                    }
                    tracing::warn!(server = %self.name, "MCP server 连接断开，准备重连");
                    *self.conn.write().await = None;
                }
                Err(error) => {
                    tracing::warn!(server = %self.name, %error, "MCP server 连接失败");
                    *self.status.write().await = ServerStatus::Failed { error };
                    *self.conn.write().await = None;
                }
            }
            if first_attempt {
                first_attempt = false;
                self.settled.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// 建立一条连接、拉工具表、装进共享槽。返回 `RunningService` 供调用方守着。
    async fn connect_and_install(
        &self,
        on_tools: &Arc<ToolsSink>,
    ) -> Result<Arc<RunningService<RoleClient, ()>>, String> {
        let transport = spawn_transport(&self.spec)?;
        let service = ().serve(transport).await.map_err(|error| {
            format!("握手失败（命令是 `{}`？）：{error}", describe_command(&self.spec))
        })?;
        let service = Arc::new(service);
        let peer = service.peer().clone();

        // `tools/list` 失败**不**当作连接失败：有些 server 只提供 resources /
        // prompts（规范允许），对它来说"没有工具"是正常答案。保留连接、记下
        // 原因，工具表为空。
        let (tools, note) = match peer.list_all_tools().await {
            Ok(tools) => (tools, None),
            Err(error) => {
                let note = format!("tools/list 失败：{error}");
                tracing::warn!(server = %self.name, %error, "列表工具失败");
                (Vec::new(), Some(note))
            }
        };
        let count = tools.len();
        *self.status.write().await = ServerStatus::Ready {
            tools: count,
            note: note.clone(),
        };
        *self.conn.write().await = Some(Arc::new(Conn {
            peer,
            _service: Arc::clone(&service),
        }));
        on_tools.install(&self.spec, tools).await;
        tracing::info!(server = %self.name, tools = count, "MCP server 已就绪");
        Ok(service)
    }
}

/// 组装子进程传输。默认 stderr **继承**（rmcp 的缺省）——server 的日志会走
/// 模块的 stderr，宿主逐行转发并打上模块前缀。这比捕获进内存好：不需要排空
/// 管道（写满就死锁），也不丢日志。
fn spawn_transport(
    spec: &ServerSpec,
) -> Result<rmcp::transport::TokioChildProcess, String> {
    let mut command = tokio::process::Command::new(&spec.command);
    command.args(&spec.args);
    for (key, value) in &spec.env {
        command.env(key, value);
    }
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    rmcp::transport::TokioChildProcess::new(command)
        .map_err(|error| format!("拉起子进程失败（{}）：{error}", describe_command(spec)))
}

/// 命令行的人话形式（错误消息里要能直接复制去 shell 里跑）。
pub fn describe_command(spec: &ServerSpec) -> String {
    let mut parts = vec![spec.command.clone()];
    parts.extend(spec.args.iter().cloned());
    parts.join(" ")
}

/// 工具表汇聚点：各 server 监督任务把最新工具表写进来，`contributions()` 读。
///
/// 用 `std::sync::RwLock` 而不是 tokio 的：`contributions()` 是**同步**签名
/// （框架的 `ModuleHandler`），在 async 上下文里拿不到 `.await`。
pub struct ToolsSink {
    lock: std::sync::RwLock<()>,
    inner: std::sync::Mutex<crate::tools::ToolTable>,
    /// 工具表变化后写缓存。
    cache: crate::tools::CacheBinding,
}

impl ToolsSink {
    pub fn new(table: crate::tools::ToolTable, cache: crate::tools::CacheBinding) -> Arc<Self> {
        Arc::new(Self {
            lock: std::sync::RwLock::new(()),
            inner: std::sync::Mutex::new(table),
            cache,
        })
    }

    /// 用某个 server 的最新工具表替换它的那一份。
    pub async fn install(&self, spec: &ServerSpec, tools: Vec<Tool>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.install(spec, tools);
        self.cache.persist(&guard);
    }

    /// 同步读（`contributions()` 用）。
    pub fn snapshot(&self) -> crate::tools::ToolTable {
        let _guard = self.lock.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(command: &str, args: &[&str]) -> ServerSpec {
        ServerSpec {
            name: "t".into(),
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: Default::default(),
            cwd: None,
            call_timeout_secs: 5,
            enabled: true,
        }
    }

    /// 错误消息必须带得动"去 shell 里能直接跑"的命令行——这是排查第三方
    /// server 起不来时唯一有用的信息。
    #[test]
    fn describe_command_is_runnable() {
        let text = describe_command(&spec("npx", &["-y", "server-filesystem", "/tmp"]));
        assert_eq!(text, "npx -y server-filesystem /tmp");
    }

    /// 不存��的可执行文件 → 明确的启动错误（不是"握手超时"）。
    #[tokio::test]
    async fn missing_binary_reports_spawn_error() {
        // 不用 `unwrap_err()`：`Ok` 侧是 `TokioChildProcess`，它没实现 Debug。
        let Err(error) = spawn_transport(&spec("/nonexistent/mcp-server-xyz", &[])) else {
            panic!("不存在的可执行文件不该成功拉起");
        };
        assert!(error.contains("拉起子进程失败"), "{error}");
    }

    #[test]
    fn status_messages_are_distinguishable() {
        assert!(ServerStatus::Connecting.describe().contains("正在连接"));
        assert!(ServerStatus::Failed { error: "boom".into() }
            .describe()
            .contains("boom"));
        assert_eq!(
            ServerStatus::Ready {
                tools: 3,
                note: None
            }
            .describe(),
            "已连接（3 个工具）"
        );
    }

    #[test]
    fn unused_running_service_type_is_reachable() {
        // 编译期守一点：`RunningService` 必须能从 `rmcp::service` 取到（升级
        // SDK 时路径搬家的第一现场）。
        fn _assert_type(_: Option<Arc<RunningService<RoleClient, ()>>>) {}
    }
}

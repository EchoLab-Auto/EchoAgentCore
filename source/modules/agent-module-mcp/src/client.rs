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
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::{RoleClient, ServiceExt};
use tokio::sync::RwLock;

use crate::config::{ServerSpec, TransportKind};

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
                    //
                    // **两种传输在这里的语义不同，别把它当成同一个"连接"**：
                    //
                    // - stdio：`RunningService` 背后是一个子进程。它退出 =
                    //   能力消失，必须重连（`spawn` 一个新的）。
                    // - http：无状态——每次 `tools/call` 都是一次独立的 POST。
                    //   `is_closed()` 反映的是"握手那一轮请求完了"，不是
                    //   "端点还活着"（实测：杀掉 server 后它仍为 false）。
                    //   所以下面这个循环对 http 实际上**不会跳出**，也就不会
                    //   重连。这不是遗漏：重连换不来一条更耐久的连接，端点
                    //   恢复后下一次调用自然就成功了（不用重新握手）。
                    //   端点挂掉的表现落在**调用侧**：失败消息里带 URL，说清
                    //   是哪个端点连不上。工具表也**不撤**——理由同文件头
                    //   「连接断了，工具表要不要撤」。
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
    ///
    /// **只有"建传输 + 握手"这一步按 transport 分流**：两种传输的 `serve()`
    /// 会实例化出不同的泛型类型（`TokioChildProcess` vs
    /// `StreamableHttpClientTransport<reqwest::Client>`，错误类型也不同），没法
    /// 塞进同一个变量。之后的 `tools/list`、共享槽、状态机对两者**逐字相同**，
    /// 所以只写一份——复制粘贴那一段的下场是"以后改一处忘了另一处"。
    async fn connect_and_install(
        &self,
        on_tools: &Arc<ToolsSink>,
    ) -> Result<Arc<RunningService<RoleClient, ()>>, String> {
        let service = match self.spec.transport {
            TransportKind::Stdio => {
                let transport = spawn_stdio_transport(&self.spec)?;
                ().serve(transport)
                    .await
                    .map_err(|error| handshake_failed(&self.spec, error))?
            }
            TransportKind::Http => {
                let config = http_transport_config(&self.spec)?;
                let transport = StreamableHttpClientTransport::from_config(config);
                ().serve(transport)
                    .await
                    .map_err(|error| handshake_failed(&self.spec, error))?
            }
        };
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
        if self.spec.transport.is_http() {
            // 与 stdio 分开说：http 的"就绪"只意味着**握手那一刻**端点认了
            // 我们、工具表拉到了。之后端点挂掉不会有任何日志（见 `supervise`
            // 里那段说明），失败只从调用侧暴露。
            tracing::info!(
                server = %self.name,
                tools = count,
                url = self.spec.url.as_deref().unwrap_or("<未配置>"),
                "MCP server 已就绪（streamable HTTP，每次调用独立请求）"
            );
        } else {
            tracing::info!(server = %self.name, tools = count, "MCP server 已就绪");
        }
        Ok(service)
    }
}

/// 握手失败的一句话：说清"是哪个端点、连不上/不认它"。
///
/// 两种传输的 error 类型不同（`std::io::Error` / `StreamableHttpError<_>`），
/// 但这里只需要 `Display`。
fn handshake_failed(spec: &ServerSpec, error: impl std::fmt::Display) -> String {
    let label = if spec.transport.is_http() {
        "地址是"
    } else {
        "命令是"
    };
    format!(
        "握手失败（{label} `{}`？）：{error}",
        describe_command(spec)
    )
}

/// 组装 stdio 子进程传输。默认 stderr **继承**（rmcp 的缺省）——server 的日志会走
/// 模块的 stderr，宿主逐行转发并打上模块前缀。这比捕获进内存好：不需要排空
/// 管道（写满就死锁），也不丢日志。
fn spawn_stdio_transport(spec: &ServerSpec) -> Result<rmcp::transport::TokioChildProcess, String> {
    // 校验已经保证 stdio 有 command；这里仍给一条能照做的中文错误，而不是
    // 让 `Command::new("")` 去撞一个 "No such file or directory"。
    let Some(program) = spec
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    else {
        return Err(format!(
            "server「{}」没有 command（transport = \"stdio\" 要拉起本地子进程）",
            spec.name
        ));
    };
    let mut command = tokio::process::Command::new(program);
    // rmcp 的进程组清理依赖异步任务；runtime 退出时任务可能来不及运行。
    // 保留 rmcp 正常清理路径，直接子进程另由 Tokio 在句柄析构时兜底。
    command.kill_on_drop(true);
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

/// 组装 streamable HTTP 传输的配置（地址 + 自定义头）。
///
/// 单独抽出来是为了能被单测直接检查：`from_config` 之后拿到的是
/// `WorkerTransport`，外面的壳看不见"地址有没有真的带进去"——而这正是最容易
/// 写错、又最难在集成测试里定位的一环。
fn http_transport_config(spec: &ServerSpec) -> Result<StreamableHttpClientTransportConfig, String> {
    let url = spec
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            format!(
                "server「{}」没有 url（transport = \"http\" 要一个 streamable HTTP 端点）",
                spec.name
            )
        })?;
    let mut custom_headers = std::collections::HashMap::new();
    for (name, value) in &spec.headers {
        let header_name = name.trim().parse().map_err(|_| {
            format!(
                "server「{}」的 headers 里有不合法的头名：「{name}」",
                spec.name
            )
        })?;
        let header_value = value.trim().parse().map_err(|_| {
            format!(
                "server「{}」的 headers 里「{name}」的值不合法（不能带换行或控制字符）：{value}",
                spec.name
            )
        })?;
        custom_headers.insert(header_name, header_value);
    }
    // `StreamableHttpClientTransportConfig` 是 `#[non_exhaustive]`，只能用
    // builder（升级 SDK 加字段时这里不会炸）。
    Ok(StreamableHttpClientTransportConfig::with_uri(url).custom_headers(custom_headers))
}

/// 端点的人话形式（错误消息里直接可照做）。
///
/// - stdio：**命令行**，能原样复制去 shell 里跑一遍看报错；
/// - http：**URL**，能 `curl -i` 看它到底返回什么。
///
/// 两种传输都能让人"自己动手复现一次"——这才是错误消息里带这个值的意义。
pub fn describe_command(spec: &ServerSpec) -> String {
    match spec.transport {
        TransportKind::Http => spec.url.clone().unwrap_or_default(),
        TransportKind::Stdio => {
            let mut parts = vec![spec.command.clone().unwrap_or_default()];
            parts.extend(spec.args.iter().cloned());
            parts.join(" ")
        }
    }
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
            module: None,
            transport: TransportKind::Stdio,
            command: Some(command.into()),
            url: None,
            headers: Default::default(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: Default::default(),
            cwd: None,
            call_timeout_secs: 5,
            enabled: true,
        }
    }

    fn http_spec(url: &str) -> ServerSpec {
        ServerSpec {
            name: "t".into(),
            module: None,
            transport: TransportKind::Http,
            command: None,
            url: Some(url.into()),
            headers: Default::default(),
            args: vec![],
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

    /// http server 没有命令行，但错误消息里必须给出**地址**（能 `curl` 复现），
    /// 不能是空串或"（无命令行）"。
    #[test]
    fn describe_command_is_url_for_http() {
        let text = describe_command(&http_spec("https://mcp.example.com/mcp"));
        assert_eq!(text, "https://mcp.example.com/mcp");
    }

    /// 不存在的可执行文件 → 明确的启动错误（不是"握手超时"）。
    #[tokio::test]
    async fn missing_binary_reports_spawn_error() {
        // 不用 `unwrap_err()`：`Ok` 侧是 `TokioChildProcess`，它没实现 Debug。
        let Err(error) = spawn_stdio_transport(&spec("/nonexistent/mcp-server-xyz", &[])) else {
            panic!("不存在的可执行文件不该成功拉起");
        };
        assert!(error.contains("拉起子进程失败"), "{error}");
    }

    /// 配置层的传输构造：地址和自定义头必须真的进了 transport 的 config
    /// （`from_config` 之后的壳看不见这些字段，只能在这一层验）。
    #[test]
    fn http_transport_config_carries_url_and_headers() {
        let mut spec = http_spec("https://mcp.example.com/mcp");
        spec.headers
            .insert("Authorization".into(), "Bearer sk-1".into());
        let config = http_transport_config(&spec).expect("合法 url");
        assert_eq!(config.uri.as_ref(), "https://mcp.example.com/mcp");
        // 头名按 http crate 的规矩归一化成小写；`HashMap<HeaderName, _>` 不能用
        // `&str` 去 get（Hash 实现不一致，取不到但也不报错），所以只能遍历比。
        let authorization = config
            .custom_headers
            .iter()
            .find(|(name, _)| name.as_str() == "authorization")
            .map(|(_, value)| value)
            .expect("Authorization 头必须进 config");
        assert_eq!(authorization.to_str().unwrap(), "Bearer sk-1");
    }

    /// 头名/头值非法要当场报（否则会拖到第一次请求才炸，错误里看不出是配置问题）。
    #[test]
    fn http_transport_config_rejects_bad_headers() {
        let mut spec = http_spec("https://mcp.example.com/mcp");
        spec.headers.insert("bad header".into(), "x".into());
        let error = http_transport_config(&spec).unwrap_err();
        assert!(error.contains("不合法的头名"), "{error}");

        let mut spec = http_spec("https://mcp.example.com/mcp");
        // 换行是 HeaderValue 明确拒绝的（CRLF 注入）。
        spec.headers
            .insert("Authorization".into(), "Bearer\nx".into());
        let error = http_transport_config(&spec).unwrap_err();
        assert!(error.contains("值不合法"), "{error}");
    }

    /// **真的走到 HTTP 客户端**：连一个必然拒绝连接的端口，错误里必须带 URL。
    /// stdio 分支撞同样的输入只会报"没有 command"，所以这条也顺带证明了分流。
    #[tokio::test]
    async fn http_handshake_failure_mentions_url() {
        let spec = http_spec("http://127.0.0.1:1/mcp");
        let sink = ToolsSink::new(
            crate::tools::ToolTable::new("mcp__"),
            crate::tools::CacheBinding::new(None),
        );
        let handle = ServerHandle::new(spec, Arc::new(AtomicUsize::new(0)));
        let task = tokio::spawn(Arc::clone(&handle).supervise(Arc::clone(&sink)));

        let mut failure = None;
        for _ in 0..100 {
            if let ServerStatus::Failed { error } = handle.status().await {
                failure = Some(error);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        task.abort();
        let error = failure.expect("连不上的 http server 必须落到 Failed");
        assert!(
            error.contains("http://127.0.0.1:1/mcp"),
            "错误消息里必须带地址：{error}"
        );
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

    // 当前线程 runtime 退出前不再 poll，rmcp Drop 投递的异步 kill 没有执行机会。
    #[cfg(target_os = "linux")]
    #[test]
    fn stdio_child_stops_even_when_cleanup_task_never_runs() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pid = {
            let _entered = runtime.enter();
            // 不读 stdin；即使回归也会自行退出。
            let child = spawn_stdio_transport(&spec("/bin/sleep", &["3"])).unwrap();
            child.id().unwrap()
        };
        drop(runtime);
        let status = format!("/proc/{pid}/status");
        for _ in 0..100 {
            match std::fs::read_to_string(&status) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Ok(s) if s.contains("State:\tZ") => return,
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        panic!("stdio child {pid} still running after runtime shutdown");
    }
}

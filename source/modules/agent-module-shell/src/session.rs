//! # agent-module-shell — Shell 会话子系统
//!
//! 设计要点：
//! - 每个会话 = 一个 `bash --noprofile --norc` 子进程（stdin/stdout/stderr 管道），
//!   spawn 时为独立进程组（`process_group(0)`），销毁时整组终止（killpg）
//! - 命令执行：写命令 + 随机哨兵标记（stdout/stderr 双写；两路哨兵收齐
//!   才算命令结束，保证尾部 stderr 不因两管道竞争被漏收）；
//!   stdout/stderr 由两路专职读取任务并发消费（2026-10-01 重写——旧实现
//!   交替顺序读两流，任一流空闲都会永久阻塞读循环，致每条命令假超时）
//! - 会话串行执行（一次一条命令）；不同会话并行；上限 [`MAX_SHELL_SESSIONS`]
//! - 事件通过注入的 emit 回调广播（组合根接到默认 agent 的 handle），
//!   Panel 据此做终端可视化（流式输出）
//! - 用户可 `ShellStop` 销毁（终止 bash 及全部子孙）；进程意外退出时
//!   自动清理残余进程组并广播关闭事件

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

use agent_module_management::protocol::ShellSessionInfo;

pub const MAX_SHELL_SESSIONS: usize = 8;
/// 单条命令默认超时（秒）。
pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 120;
/// 每会话输出行缓冲上限：两次 exec 之间后台进程输出堆积的背压水位
/// （缓冲满后读取任务暂停消费、经管道反压子进程，防止无界内存增长）。
const OUTPUT_BUFFER_LINES: usize = 4096;
/// 哨兵双写 stdout/stderr；收到其一后，为等待另一路允许的静默时长
/// （毫秒）。另一路迟迟不来（如 stderr 被重定向出会话管道）时按此兜底。
const SENTINEL_QUIET_MS: u64 = 100;
/// 等待另一路哨兵的宽限上限（毫秒）；期间持续有新输出会延长，封顶此值。
const SENTINEL_GRACE_CAP_MS: u64 = 500;
/// stderr 静默快路径：stdout 哨兵先到、且 stderr **从头无任何输出**时，
/// 为该路额外等待的静默窗口（毫秒）。这类命令占绝大多数（成功时 stderr
/// 通常为空），无需走完整宽限逻辑——100ms 内 stderr 仍无任何字节即收尾。
const STDERR_SILENT_FAST_PATH_MS: u64 = 100;

/// 广播给面板的事件载荷（由 [`shell_event_to_backend`] 翻译成 BackendEvent）。
pub enum ShellEvent {
    Started(ShellSessionInfo),
    ExecStarted {
        session_id: String,
        seq: u64,
        command: String,
    },
    Output {
        session_id: String,
        seq: u64,
        chunk: String,
    },
    Done {
        session_id: String,
        seq: u64,
        success: bool,
        elapsed_ms: u64,
    },
    Closed {
        session_id: String,
        reason: String,
    },
}

pub type ShellEmit = Arc<dyn Fn(ShellEvent) + Send + Sync>;

/// 一次会话操作的**调用主体**（唯一合法来源：传输层 / 宿主执行链注入）。
///
/// - `team`：本地 persona（来自 `ToolContext.team_id` 或面板命令的显式 team）；
/// - `peer`：跨节点来源（联邦 router 从链路注入的 `node_id`）——**绝不从
///   工具参数读取**，`__team_id` 一类魔术键已废弃；
/// - `manage`：宿主显式管理路径（面板 / 进程级清理），只由
///   [`crate::commands::ShellCommandHost`] 的宿主实现构造，模型与远端
///   工具无法伪造。
///
/// `Default` = 无主体（进程级旧路径）：只能操作无归属的本地会话。
#[derive(Debug, Clone, Copy, Default)]
pub struct Caller<'a> {
    pub team: Option<&'a str>,
    pub peer: Option<&'a str>,
    pub manage: bool,
}

/// 输出行来源流。
#[derive(Clone, Copy, Debug)]
enum StreamKind {
    Stdout,
    Stderr,
}

/// 读取任务汇入通道的一条输出行（行尾 `\n` 已由读取侧剥除）。
struct OutputLine {
    stream: StreamKind,
    text: String,
}

/// 为单个输出流启动专职读取任务：逐行读取并汇入通道。
/// stdout/stderr 各一个任务并发消费是「单流空闲不阻塞另一流」的关键；
/// 通道满时任务在此 await（对子进程形成反压）；接收端销毁（会话关闭）
/// 或流 EOF / 读错误时任务退出。
fn spawn_output_reader<R>(reader: R, stream: StreamKind, tx: mpsc::Sender<OutputLine>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(text)) = lines.next_line().await {
            if tx.send(OutputLine { stream, text }).await.is_err() {
                break;
            }
        }
    });
}

/// 执行 shell 命令前的**命令护栏**（可选；`Err` = 拒绝执行，文本原样回给模型）。
///
/// ## 唯一实现在 tools 模块
///
/// 两个消费方（`agent-module-tools` 的 `bash`、`agent-module-shell` 的
/// `bash-exec`）都要在真正执行前问同一句"这条命令能不能跑"。此前两边各抄
/// 一份正则（`shell/session.rs` 与 `tools/module.rs`）——**两份只要有一份
/// 漏改，护栏就绕过了**（安全护栏不允许有两份真相）。
///
/// 现在 `agent-module-shell` 本来就依赖 `agent-module-tools`（`bash-exec`
/// 用它的 `ToolRegistry`/`Tool`），所以这里直接复用对方的那一份：
/// 类型是同一个 `agent_module_tools::CommandGuard`，默认实现是同一个
/// `agent_module_tools::module::core_self_stop_guard`。
///
/// ## 为什么是"注入"而不是工具内置
///
/// 护栏守的是**宿主自己的服务名**（例如禁止工具停掉运行中的 Core），那是
/// 宿主身份的一部分。实现方（组合根 / 模块装配）决定用哪个守卫；未注入 =
/// 不做该检查（工具本身仍在沙箱内）。
pub use agent_module_tools::CommandGuard;

/// 拒绝会从 Core 自己的进程树里停掉 / 杀掉 Core 服务的命令。
///
/// 见 `agent_module_tools::module::core_self_stop_guard`（唯一实现）。
pub fn self_stop_guard() -> CommandGuard {
    agent_module_tools::module::core_self_stop_guard()
}

/// 向会话进程组发送 SIGKILL（pgid 由 spawn 时 `process_group(0)` 确定）。
/// 组内是 bash 及其全部子孙；自行 `setsid` 脱离进程组的后代不在其列。
#[cfg(unix)]
fn kill_process_group(pgid: Option<i32>) {
    if let Some(pgid) = pgid {
        // SAFETY: 负 pid 表示向进程组发信号；该组由我们通过
        // process_group(0) 创建，组内都是本会话托管的进程。
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pgid: Option<i32>) {}

struct ShellSession {
    session_id: String,
    /// 归属 team（persona）：面板按当前 agent 过滤；None = 进程级（旧路径）。
    team_id: Option<String>,
    /// 归属**远端节点**（联邦 peer 的 node_id）：远端 `bash-start` 起的会话
    /// 记在这里。与 `team_id` 互斥（远端调用没有本地 persona 坐标）。
    ///
    /// 授权只看这个字段 + 传输层注入的 `ToolContext.peer`，**不看会话 id**：
    /// id 只是句柄（`sh-1` 可枚举），随机化也只是降低撞见概率，不能当授权。
    owner_peer: Option<String>,
    workdir: String,
    created_at_ms: i64,
    last_active_ms: std::sync::atomic::AtomicI64,
    exec_count: std::sync::atomic::AtomicU64,
    /// 子进程句柄（kill/try_wait 需要 &mut self，用 tokio Mutex）。
    child: tokio::sync::Mutex<Child>,
    /// 会话进程组 id（= bash pid，经 `process_group(0)` 建组）；
    /// 销毁时 `killpg` 终止 bash 及其全部子孙。
    pgid: Option<i32>,
    stdin: tokio::sync::Mutex<ChildStdin>,
    /// stdout/stderr 两路读取任务汇入的输出通道；exec 从通道取行至哨兵。
    rx: tokio::sync::Mutex<mpsc::Receiver<OutputLine>>,
    /// 串行执行锁同时保护两路的超时边界。
    exec_lock: tokio::sync::Mutex<LateOutput>,
}

/// 同一管道 FIFO，但两路 reader 可以任意交错。连续超时时每路只需
/// 等最新一次未消费的结束标记：越过它就必然也越过了更早的命令。
#[derive(Default)]
struct LateOutput {
    stdout: Option<String>,
    stderr: Option<String>,
}

impl LateOutput {
    fn record_timeout(&mut self, marker: &str, seen_out: bool, seen_err: bool) {
        self.stdout = (!seen_out).then(|| marker.to_owned());
        self.stderr = (!seen_err).then(|| marker.to_owned());
    }

    fn discard(&mut self, line: &OutputLine, current: &str) -> bool {
        let pending = match line.stream {
            StreamKind::Stdout => &mut self.stdout,
            StreamKind::Stderr => &mut self.stderr,
        };
        let Some(old) = pending.as_deref() else {
            return false;
        };
        if line.text.ends_with(old) {
            // 未换行的旧尾巴和哨兵同属旧命令，整行丢弃。
            *pending = None;
        } else if line.text.ends_with(current) {
            // 旧哨兵因重定向缺失时，本路新哨兵也能证明已越界。
            *pending = None;
            return false;
        }
        true
    }
}

impl ShellSession {
    fn info(&self) -> ShellSessionInfo {
        ShellSessionInfo {
            session_id: self.session_id.clone(),
            // 远端来源会话没有本地 persona：用 `peer:<node_id>` 作为显示归属
            // （面板全量视图可见、按 persona 过滤时不会串到某个智能体名下）。
            team_id: self
                .team_id
                .clone()
                .or_else(|| self.owner_peer.as_ref().map(|peer| format!("peer:{peer}"))),
            workdir: self.workdir.clone(),
            created_at_ms: self.created_at_ms,
            last_active_ms: self
                .last_active_ms
                .load(std::sync::atomic::Ordering::Relaxed),
            exec_count: self.exec_count.load(std::sync::atomic::Ordering::Relaxed),
            running: true,
            last_output: None,
        }
    }
}

#[derive(Default)]
pub struct ShellManager {
    sessions: parking_lot::Mutex<HashMap<String, Arc<ShellSession>>>,
    next_id: std::sync::atomic::AtomicU64,
}

impl ShellManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 列出会话；`team_id` 为 Some 时只返回该 persona 的会话
    /// （None = 全部，兼容进程级旧路径）。
    pub fn list(&self, team_id: Option<&str>) -> Vec<ShellSessionInfo> {
        let sessions = self.sessions.lock();
        let mut list: Vec<ShellSessionInfo> = sessions
            .values()
            .filter(|s| team_id.is_none() || s.team_id.as_deref() == team_id)
            .map(|s| ShellSessionInfo {
                session_id: s.session_id.clone(),
                team_id: s.team_id.clone(),
                workdir: s.workdir.clone(),
                created_at_ms: s.created_at_ms,
                last_active_ms: s.last_active_ms.load(std::sync::atomic::Ordering::Relaxed),
                exec_count: s.exec_count.load(std::sync::atomic::Ordering::Relaxed),
                running: true,
                last_output: None,
            })
            .collect();
        list.sort_by_key(|a| a.created_at_ms);
        list
    }

    /// 启动一个新会话；超过上限时报错。
    /// 起一条**本机**会话（`owner_peer` = None）。保留旧签名供宿主/面板用。
    pub async fn start(
        &self,
        workdir: Option<String>,
        team_id: Option<String>,
        emit: &ShellEmit,
    ) -> Result<ShellSessionInfo, String> {
        self.start_owned(workdir, team_id, None, emit).await
    }

    /// 起一条会话并绑定归属主体（本地 persona 或远端 peer），二者互斥。
    ///
    /// 归属在**创建时**确定，之后不可转移：`bash-exec` / `bash-stop` 的授权
    /// 只比对调用主体与会话归属（见 [`Self::ensure_access`]）。
    pub async fn start_owned(
        &self,
        workdir: Option<String>,
        team_id: Option<String>,
        owner_peer: Option<String>,
        emit: &ShellEmit,
    ) -> Result<ShellSessionInfo, String> {
        let dir = workdir.filter(|d| !d.trim().is_empty()).unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| ".".into())
                .display()
                .to_string()
        });
        {
            let sessions = self.sessions.lock();
            if sessions.len() >= MAX_SHELL_SESSIONS {
                return Err(format!(
                    "shell session limit reached ({MAX_SHELL_SESSIONS}); stop one first"
                ));
            }
        }
        let mut command = Command::new("bash");
        command
            .arg("--noprofile")
            .arg("--norc")
            .current_dir(&dir)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // 独立进程组：会话内进程与 bash 同组，ShellStop / 意外退出时
        // killpg 一次清整棵进程树（此前只杀 bash 本身，后台进程变孤儿续存）。
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| format!("spawn bash failed: {e}"))?;
        let stdin = child.stdin.take().ok_or("bash stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("bash stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("bash stderr unavailable")?;
        // pid == pgid（进程组由上面的 process_group(0) 建立）。
        let pgid = child.id().map(|pid| pid as i32);
        let seq = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        // id 是**句柄**不是授权：加随机后缀只为降低"猜中/撞见"的概率，
        // 授权仍由 [`ShellManager::ensure_access`] 按归属主体判定。
        let session_id = format!(
            "sh-{seq}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        );
        let now = chrono::Utc::now().timestamp_millis();
        // 两路读取任务随会话建立、与生共死；通道容量即背压水位。
        let (tx, rx) = mpsc::channel::<OutputLine>(OUTPUT_BUFFER_LINES);
        spawn_output_reader(stdout, StreamKind::Stdout, tx.clone());
        spawn_output_reader(stderr, StreamKind::Stderr, tx);
        let session = Arc::new(ShellSession {
            session_id: session_id.clone(),
            team_id,
            owner_peer,
            workdir: dir,
            created_at_ms: now,
            last_active_ms: std::sync::atomic::AtomicI64::new(now),
            exec_count: std::sync::atomic::AtomicU64::new(0),
            child: tokio::sync::Mutex::new(child),
            pgid,
            stdin: tokio::sync::Mutex::new(stdin),
            rx: tokio::sync::Mutex::new(rx),
            exec_lock: tokio::sync::Mutex::new(LateOutput::default()),
        });
        self.sessions
            .lock()
            .insert(session_id.clone(), Arc::clone(&session));
        emit(ShellEvent::Started(session.info()));
        Ok(session.info())
    }

    /// 停止并销毁会话（整组终止：bash 及其全部子孙，含后台任务）。
    pub async fn stop(&self, session_id: &str, emit: &ShellEmit) -> Result<(), String> {
        let session = self
            .sessions
            .lock()
            .remove(session_id)
            .ok_or_else(|| format!("shell session not found: {session_id}"))?;
        kill_process_group(session.pgid);
        let _ = session.stdin.lock().await.shutdown().await;
        {
            let mut child = session.child.lock().await;
            // 组已杀时为兜底清理（如 pgid 不可用）；wait 回收直接子进程防僵尸。
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        emit(ShellEvent::Closed {
            session_id: session_id.to_string(),
            reason: "stopped".into(),
        });
        Ok(())
    }

    /// 销毁会话（进程意外退出等内部原因）。
    fn close_internal(&self, session_id: &str, reason: &str, emit: &ShellEmit) {
        if let Some(s) = self.sessions.lock().remove(session_id) {
            // 整组清理：bash 可能已退出，残余后台子孙同样要收掉。
            // 不阻塞（close_internal 可能来自同步上下文）。
            kill_process_group(s.pgid);
            let child = s.child.try_lock();
            if let Ok(mut child) = child {
                let _ = child.start_kill();
            }
            emit(ShellEvent::Closed {
                session_id: session_id.to_string(),
                reason: reason.into(),
            });
        }
    }

    /// 会话信息（归属校验/面板展示用；不存在 → None）。
    pub fn session_info(&self, session_id: &str) -> Option<ShellSessionInfo> {
        self.sessions.lock().get(session_id).map(|s| s.info())
    }

    /// 会话归属校验：**主体只来自可信注入**，不来自参数、不来自会话 id。
    ///
    /// 规则（2026-11 收紧）：
    ///
    /// | 会话归属 | 调用主体 | 结果 |
    /// |---|---|---|
    /// | `owner_peer = Some(p)` | `peer = Some(p)` | 放行 |
    /// | `owner_peer = Some(p)` | 本地 persona / 其他 peer（非管理路径） | **拒绝** |
    /// | `owner_peer = Some(p)` | `manage = true`（面板/宿主显式管理） | 放行 |
    /// | 本地 persona `team = t` | `peer = Some(_)`（跨 peer） | **拒绝** |
    /// | 本地 persona `team = t` | `team = t` 或 `team = None` | 放行 |
    /// | 本地 persona `team = t` | `team = 其他` | **拒绝** |
    ///
    /// `manage` 是**宿主显式管理路径**（面板按用户操作、进程级清理）的必要
    /// 兼容口：只由宿主侧的 `ShellCommandHost` 构造，模型/远端工具无法伪造。
    pub fn ensure_access(&self, session_id: &str, caller: &Caller<'_>) -> Result<(), String> {
        let sessions = self.sessions.lock();
        let Some(session) = sessions.get(session_id) else {
            return Ok(()); // 不存在：交给后续操作报"找不到"（错误信息更准确）
        };
        if let Some(owner) = session.owner_peer.as_deref() {
            // 远端会话：只有同一来源 peer（或显式管理路径）能操作。
            if caller.manage || caller.peer == Some(owner) {
                return Ok(());
            }
            return Err(match caller.peer {
                Some(peer) => format!(
                    "shell 会话 {session_id} 属于远端节点「{owner}」，节点「{peer}」无权操作"
                ),
                None => format!(
                    "shell 会话 {session_id} 属于远端节点「{owner}」，本机智能体无权操作（仅管理面可清理）"
                ),
            });
        }
        // 本地会话：远端 peer 一律拒绝（跨 peer 默认拒绝）。
        if let Some(peer) = caller.peer {
            return Err(format!(
                "shell 会话 {session_id} 属于本机智能体，远端节点「{peer}」无权操作"
            ));
        }
        if let (Some(owner), Some(requester)) = (session.team_id.as_deref(), caller.team) {
            if owner != requester {
                return Err(format!(
                    "shell 会话 {session_id} 属于智能体「{owner}」，当前智能体无权操作"
                ));
            }
        }
        Ok(())
    }

    /// 在会话中执行一条命令：写命令 + 哨兵，从输出通道读行直到哨兵或超时。
    /// 超时只中止读取、保留会话（命令可能仍在运行）。
    /// 返回 (输出文本, 是否成功, 是否超时)。
    pub async fn exec(
        &self,
        session_id: &str,
        command: &str,
        timeout_secs: Option<u64>,
        emit: &ShellEmit,
    ) -> Result<(String, bool, bool), String> {
        let session = self
            .sessions
            .lock()
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("shell session not found: {session_id}"))?;
        let mut late = session.exec_lock.lock().await;
        // 检查进程是否还活着
        {
            let mut child = session.child.lock().await;
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("child check failed: {e}"))?
            {
                drop(child);
                self.close_internal(session_id, &format!("exited ({status})"), emit);
                return Err(format!("shell session {session_id} has exited ({status})"));
            }
        }

        let seq = session
            .exec_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        session.last_active_ms.store(
            chrono::Utc::now().timestamp_millis(),
            std::sync::atomic::Ordering::Relaxed,
        );
        emit(ShellEvent::ExecStarted {
            session_id: session_id.to_string(),
            seq,
            command: command.to_string(),
        });

        let marker = format!("__E_SHELL_DONE_{}_{}__", session_id, uuid::Uuid::new_v4());
        let mut write_err: Option<String> = None;
        {
            let mut stdin = session.stdin.lock().await;
            // 哨兵双写：stdout 一份、stderr 一份（两路收齐才判命令结束）。
            // 不带前导换行——正常输出以换行结尾时哨兵独占一行、零噪音；
            // 命令末尾未换行时哨兵会拼在残余文本之后，消费侧按前缀切分。
            let payload = format!("{command}\nprintf '{marker}\\n'\nprintf '{marker}\\n' 1>&2\n");
            if let Err(e) = stdin.write_all(payload.as_bytes()).await {
                write_err = Some(format!("write to shell failed: {e}"));
            }
            let _ = stdin.flush().await;
        }

        let timeout = Duration::from_secs(timeout_secs.unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS).max(1));
        let started = std::time::Instant::now();
        let mut output = String::new();

        // 从通道消费输出行直到双哨兵收齐；整体受 timeout 约束。
        // 迟到哨兵（前一条超时命令遗留）按前缀识别并跳过，不外泄。
        // 宽限：只收到一路哨兵时，为另一路留一段静默窗口（另一路可能因
        // 读取任务调度稍慢而滞后；stderr 被移出会话管道则窗口静默到期收尾），
        // 期间仍有新行到达则顺延，总宽限封顶 SENTINEL_GRACE_CAP_MS。
        let sentinel_prefix = format!("__E_SHELL_DONE_{session_id}_");
        let deadline = tokio::time::Instant::now() + timeout;
        let mut timed_out = false;
        let mut seen_out = false;
        let mut seen_err = false;
        // stderr 是否曾收到**非哨兵**输出（快路径判定：从头静默的
        // stderr 不等完整宽限）。
        let mut err_had_output = false;
        let mut grace_start: Option<tokio::time::Instant> = None;
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        {
            let mut rx = session.rx.lock().await;
            loop {
                let wait_until = match grace_deadline {
                    Some(g) => deadline.min(g),
                    None => deadline,
                };
                match tokio::time::timeout_at(wait_until, rx.recv()).await {
                    Err(_) => {
                        let now = tokio::time::Instant::now();
                        if let Some(g) = grace_deadline {
                            if now < g {
                                // 只可能是整体超时先到（wait_until 取了两者最小）。
                                timed_out = true;
                                output.push_str(&format!(
                                    "\n[timeout after {}s — command may still be running]",
                                    timeout.as_secs()
                                ));
                            }
                        } else {
                            timed_out = true;
                            output.push_str(&format!(
                                "\n[timeout after {}s — command may still be running]",
                                timeout.as_secs()
                            ));
                        }
                        break;
                    }
                    // 通道关闭：两路读取任务都已结束（进程侧管道全关）。
                    Ok(None) => break,
                    Ok(Some(line)) => {
                        if late.discard(&line, &marker) {
                            continue;
                        }
                        // 本命令 / 过期哨兵行：其前的残余文本（命令末尾未换行时
                        // 会与哨兵拼在同一行）照常收集，哨兵文本本身不进输出。
                        let mut own_sentinel = false;
                        let mut text: Option<&str> = None;
                        if let Some(pos) = line.text.find(marker.as_str()) {
                            own_sentinel = true;
                            if pos > 0 {
                                text = Some(&line.text[..pos]);
                            }
                        } else if let Some(pos) = line.text.find(sentinel_prefix.as_str()) {
                            if pos > 0 {
                                text = Some(&line.text[..pos]);
                            }
                        } else {
                            text = Some(&line.text);
                        }
                        if let Some(text) = text {
                            if matches!(line.stream, StreamKind::Stderr) && !text.is_empty() {
                                err_had_output = true;
                            }
                            let chunk = match line.stream {
                                StreamKind::Stdout => format!("{text}\n"),
                                StreamKind::Stderr => format!("[stderr] {text}\n"),
                            };
                            output.push_str(&chunk);
                            emit(ShellEvent::Output {
                                session_id: session_id.to_string(),
                                seq,
                                chunk,
                            });
                        }
                        if own_sentinel {
                            match line.stream {
                                StreamKind::Stdout => seen_out = true,
                                StreamKind::Stderr => seen_err = true,
                            }
                        }
                        if seen_out && seen_err {
                            break;
                        }
                        if seen_out || seen_err {
                            let now = tokio::time::Instant::now();
                            let start = *grace_start.get_or_insert(now);
                            // stderr 静默快路径：stdout 哨兵先到且 stderr
                            // 从头无输出——只留快路径窗口（不等完整宽限）。
                            let fast_path = seen_out && !seen_err && !err_had_output;
                            let quiet_ms = if fast_path {
                                STDERR_SILENT_FAST_PATH_MS
                            } else {
                                SENTINEL_QUIET_MS
                            };
                            let cap_ms = if fast_path {
                                STDERR_SILENT_FAST_PATH_MS
                            } else {
                                SENTINEL_GRACE_CAP_MS
                            };
                            grace_deadline = Some(
                                (now + Duration::from_millis(quiet_ms))
                                    .min(start + Duration::from_millis(cap_ms)),
                            );
                        }
                    }
                }
            }
        }

        if let Some(we) = write_err {
            return Err(we);
        }
        if timed_out {
            late.record_timeout(&marker, seen_out, seen_err);
        }
        // 去掉尾部哨兵行（如被读入）
        if let Some(pos) = output.rfind(&marker) {
            output.truncate(pos);
        }
        let elapsed_ms = started.elapsed().as_millis() as u64;
        emit(ShellEvent::Done {
            session_id: session_id.to_string(),
            seq,
            success: !timed_out,
            elapsed_ms,
        });
        Ok((output, !timed_out, timed_out))
    }
}

/// Shell 子系统的**可延迟绑定句柄**（组合根创建、工具与命令侧共享）。
///
/// 为什么是"槽"而不是直接值：`ShellManager` 的构造晚于工具注册与 agent
/// 构造（emit 回调还要接 agent 的 handle），所以先发一个空槽，全部就绪后
/// 再填入。槽本身由组合根持有并 clone 分发——**不是进程级全局**。
///
/// 2026-10 技术债清理：此前这里是两个 `echo_bootstrap` 进程级槽
/// （`set_shell_manager_global` / `shell_emit`）。
#[derive(Clone, Default)]
pub struct ShellHandle {
    manager: Arc<std::sync::RwLock<Option<Arc<ShellManager>>>>,
    emit: Arc<std::sync::RwLock<Option<ShellEmit>>>,
}

impl ShellHandle {
    /// 空槽：manager / emit 都未绑定（此时工具返回「shell manager unavailable」）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定 manager 与广播回调（组合根在两者就绪后调用一次）。
    pub fn bind(&self, manager: Arc<ShellManager>, emit: ShellEmit) {
        if let Ok(mut slot) = self.manager.write() {
            *slot = Some(manager);
        }
        if let Ok(mut slot) = self.emit.write() {
            *slot = Some(emit);
        }
    }

    /// 取 manager（未绑定 = None）。
    pub fn manager(&self) -> Option<Arc<ShellManager>> {
        self.manager.read().ok().and_then(|slot| slot.clone())
    }

    /// 取广播回调（未绑定 = no-op）。
    pub fn emit(&self) -> ShellEmit {
        self.emit
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| Arc::new(|_| {}))
    }
}

/// 由调用方提供翻译回调的工厂。
pub fn shell_emit_for(translate: impl Fn(ShellEvent) + Send + Sync + 'static) -> ShellEmit {
    Arc::new(translate)
}

/// 把 ShellEvent 翻译为 BackendEvent。
pub fn shell_event_to_backend(
    event: ShellEvent,
) -> agent_module_management::protocol::BackendEvent {
    use agent_module_management::protocol::BackendEvent;
    match event {
        ShellEvent::Started(session) => BackendEvent::ShellSessionStarted { session },
        ShellEvent::ExecStarted {
            session_id,
            seq,
            command,
        } => BackendEvent::ShellExecStarted {
            session_id,
            seq,
            command,
        },
        ShellEvent::Output {
            session_id,
            seq,
            chunk,
        } => BackendEvent::ShellExecOutput {
            session_id,
            seq,
            chunk,
        },
        ShellEvent::Done {
            session_id,
            seq,
            success,
            elapsed_ms,
        } => BackendEvent::ShellExecDone {
            session_id,
            seq,
            success,
            elapsed_ms,
        },
        ShellEvent::Closed { session_id, reason } => {
            BackendEvent::ShellSessionClosed { session_id, reason }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn quiet_emit() -> ShellEmit {
        Arc::new(|_| {})
    }

    async fn start_session(mgr: &ShellManager) -> String {
        mgr.start(Some("/tmp".into()), None, &quiet_emit())
            .await
            .expect("start session")
            .session_id
    }

    /// 归属校验：他 persona 不得操作本 persona 的 shell 会话。
    #[tokio::test]
    async fn ensure_access_rejects_cross_team_access() {
        let mgr = ShellManager::new();
        let info = mgr
            .start(Some("/tmp".into()), Some("EchoCode".into()), &quiet_emit())
            .await
            .expect("start");
        // 同 team：放行
        mgr.ensure_access(
            &info.session_id,
            &Caller {
                team: Some("EchoCode"),
                ..Default::default()
            },
        )
        .expect("same team");
        // 无主体（进程级旧路径）：保留兼容
        mgr.ensure_access(&info.session_id, &Caller::default())
            .expect("no requester");
        // 他 team：拒绝
        let err = mgr
            .ensure_access(
                &info.session_id,
                &Caller {
                    team: Some("alix"),
                    ..Default::default()
                },
            )
            .expect_err("cross team");
        assert!(err.contains("无权操作"), "{err}");
        // 不存在的会话：放行（交给后续操作报"找不到"）
        mgr.ensure_access(
            "sh-999",
            &Caller {
                team: Some("alix"),
                ..Default::default()
            },
        )
        .expect("missing session");
        mgr.stop(&info.session_id, &quiet_emit())
            .await
            .expect("stop");
    }

    /// 远端归属（2026-11）：远端 `bash-start` 起的会话只归来源 peer。
    ///
    /// 这条锁的是此前的真洞：远端调用 `requester = None` 时归属校验
    /// "双方都有 team 才比较"直接放行——任何能调 `bash` 的 peer 知道 id
    /// （`sh-1` 可枚举）就能在别人的会话里执行命令。
    #[tokio::test]
    async fn remote_owned_sessions_reject_local_and_other_peers() {
        let mgr = ShellManager::new();
        let info = mgr
            .start_owned(
                Some("/tmp".into()),
                None,
                Some("node-gpu".into()),
                &quiet_emit(),
            )
            .await
            .expect("start");
        // 同一来源 peer：放行
        mgr.ensure_access(
            &info.session_id,
            &Caller {
                peer: Some("node-gpu"),
                ..Default::default()
            },
        )
        .expect("owner peer");
        // 其他 peer：拒绝
        let err = mgr
            .ensure_access(
                &info.session_id,
                &Caller {
                    peer: Some("node-evil"),
                    ..Default::default()
                },
            )
            .expect_err("cross peer");
        assert!(err.contains("无权操作"), "{err}");
        // 本地 persona：拒绝（跨 peer 与本地 persona 默认隔离）
        let err = mgr
            .ensure_access(
                &info.session_id,
                &Caller {
                    team: Some("EchoCode"),
                    ..Default::default()
                },
            )
            .expect_err("local persona");
        assert!(err.contains("无权操作"), "{err}");
        // 显式管理路径：放行（面板清理泄漏会话的必要兼容口）
        mgr.ensure_access(
            &info.session_id,
            &Caller {
                manage: true,
                ..Default::default()
            },
        )
        .expect("management path");
        // 面板展示：远端会话带 `peer:<node>` 归属，不串进任何 persona 列表。
        assert_eq!(
            mgr.session_info(&info.session_id)
                .expect("info")
                .team_id
                .as_deref(),
            Some("peer:node-gpu")
        );
        assert!(mgr.list(Some("EchoCode")).is_empty());
        mgr.stop(&info.session_id, &quiet_emit())
            .await
            .expect("stop");
    }

    /// 本地会话：远端 peer 一律拒绝（跨 peer 默认拒绝）。
    #[tokio::test]
    async fn local_sessions_reject_remote_peers() {
        let mgr = ShellManager::new();
        let info = mgr
            .start(Some("/tmp".into()), Some("EchoCode".into()), &quiet_emit())
            .await
            .expect("start");
        let err = mgr
            .ensure_access(
                &info.session_id,
                &Caller {
                    peer: Some("node-gpu"),
                    ..Default::default()
                },
            )
            .expect_err("remote peer on local session");
        assert!(err.contains("无权操作"), "{err}");
        mgr.stop(&info.session_id, &quiet_emit())
            .await
            .expect("stop");
    }

    /// 会话 id 只是句柄：序号之外必须有随机后缀（降低可枚举性），
    /// 但授权不依赖它——真正的门是 `ensure_access`。
    #[tokio::test]
    async fn session_ids_are_not_guessable_sequence_only() {
        let mgr = ShellManager::new();
        let a = mgr
            .start(Some("/tmp".into()), None, &quiet_emit())
            .await
            .expect("start a");
        let b = mgr
            .start(Some("/tmp".into()), None, &quiet_emit())
            .await
            .expect("start b");
        assert!(a.session_id.starts_with("sh-"));
        assert_ne!(a.session_id, b.session_id);
        // `sh-<seq>` 后必须还有一段随机后缀。
        let suffix = a
            .session_id
            .strip_prefix("sh-1-")
            .expect("id 形状应为 sh-<seq>-<random>");
        assert_eq!(suffix.len(), 8, "随机后缀长度固定 8: {}", a.session_id);
        mgr.stop(&a.session_id, &quiet_emit()).await.expect("stop");
        mgr.stop(&b.session_id, &quiet_emit()).await.expect("stop");
    }

    /// 进程存在性检查（信号 0，不实际发送信号）。
    #[cfg(unix)]
    fn process_alive(pid: i32) -> bool {
        // SAFETY: 信号 0 只做存在性检查。
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// 回归：stderr 空闲时不得阻塞读循环（旧实现交替顺序读两流，
    /// 任一流空闲即死锁——表现为每条命令都假超时）。
    #[tokio::test]
    async fn exec_returns_promptly_when_stderr_silent() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let t0 = Instant::now();
        let (out, success, timed_out) = mgr
            .exec(&sid, "echo hello", Some(20), &quiet_emit())
            .await
            .expect("exec");
        assert!(!timed_out, "stderr 静默不得导致超时（输出: {out:?}）");
        assert!(success);
        assert!(out.contains("hello"));
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "echo 应立即返回，实际 {:?}",
            t0.elapsed()
        );
        // stderr 静默快路径（2026-10 工具延迟优化）：收尾延迟 ≈ 快路径
        // 窗口 100ms + 调度余量——此前宽限 500ms 起、顺延封顶 3s。
        assert!(
            t0.elapsed() < Duration::from_millis(1500),
            "stderr 静默命令应在 ~1s 内收尾（快路径 ~100ms），实际 {:?}",
            t0.elapsed()
        );
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
    }

    /// stdout/stderr 交替输出均被捕获：stderr 行带 [stderr] 前缀，哨兵不外泄。
    #[tokio::test]
    async fn exec_captures_both_streams_tagged() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let (out, _, timed_out) = mgr
            .exec(
                &sid,
                "echo O1; echo E1 1>&2; echo O2; echo E2 1>&2",
                Some(20),
                &quiet_emit(),
            )
            .await
            .expect("exec");
        assert!(!timed_out);
        assert!(out.contains("O1") && out.contains("O2"));
        assert!(out.contains("[stderr] E1") && out.contains("[stderr] E2"));
        assert!(!out.contains("__E_SHELL_DONE_"), "哨兵不得外泄: {out:?}");
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
    }

    /// 会话内状态保持（cd / 环境变量跨命令生效）。
    #[tokio::test]
    async fn session_keeps_state_across_execs() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        mgr.exec(&sid, "cd /tmp && export ECHO_T=42", Some(20), &quiet_emit())
            .await
            .expect("exec1");
        let (out, _, timed_out) = mgr
            .exec(&sid, "pwd; echo $ECHO_T", Some(20), &quiet_emit())
            .await
            .expect("exec2");
        assert!(!timed_out);
        assert!(out.contains("/tmp"));
        assert!(out.contains("42"));
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
    }

    /// 超时只中止读取、保留会话；迟到的上一命令哨兵行不外泄。
    #[tokio::test]
    async fn timeout_keeps_session_and_stale_sentinel_is_hidden() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let (_, _, timed_out) = mgr
            .exec(&sid, "sleep 2", Some(1), &quiet_emit())
            .await
            .expect("exec1");
        assert!(timed_out, "sleep 2 在 1s 超时下应超时");
        // 会话仍可用：sleep 2 结束后命令照常执行、输出照常捕获。
        let (out, _, timed_out) = mgr
            .exec(&sid, "echo alive", Some(20), &quiet_emit())
            .await
            .expect("exec2");
        assert!(!timed_out);
        assert!(out.contains("alive"));
        assert!(
            !out.contains("__E_SHELL_DONE_"),
            "迟到哨兵不得外泄: {out:?}"
        );
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
    }

    /// 超时命令的**迟到普通输出**不得混进下一条命令的结果。
    ///
    /// 此前只按前缀丢掉迟到哨兵那一行——它前面的迟到输出照单全收，
    /// 于是 `bash-exec` 的下一次调用会看到上一条命令的文字。
    #[tokio::test]
    async fn timeout_stale_output_does_not_leak_into_next_command() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let (out1, _, timed_out) = mgr
            .exec(
                &sid,
                "sleep 1.5; echo STALE-LEFTOVER",
                Some(1),
                &quiet_emit(),
            )
            .await
            .expect("exec1");
        assert!(timed_out, "sleep 1.5 在 1s 超时下应超时");
        assert!(!out1.contains("STALE-LEFTOVER"));
        // 超时命令在 exec2 期间才打印：必须被当作残留丢掉。
        let (out2, _, timed_out2) = mgr
            .exec(&sid, "echo fresh", Some(20), &quiet_emit())
            .await
            .expect("exec2");
        assert!(!timed_out2);
        assert!(out2.contains("fresh"));
        assert!(
            !out2.contains("STALE-LEFTOVER"),
            "超时命令的迟到输出不得混入下一条命令: {out2:?}"
        );
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
    }

    #[test]
    fn timeout_boundaries_are_independent_in_both_orders() {
        use StreamKind::*;
        for (fast, slow) in [(Stdout, Stderr), (Stderr, Stdout)] {
            let mut late = LateOutput::default();
            late.record_timeout("old1", false, false);
            late.record_timeout("old2", false, false);
            let mut drop_line = |stream, text: &str| {
                late.discard(
                    &OutputLine {
                        stream,
                        text: text.into(),
                    },
                    "new",
                )
            };
            assert!(drop_line(fast, "old1"));
            assert!(drop_line(fast, "late"));
            assert!(drop_line(fast, "tail-old2"));
            assert!(!drop_line(fast, "fresh"));
            assert!(drop_line(slow, "late"));
            assert!(!drop_line(fast, "tail-new"));
            assert!(drop_line(slow, "tail-old2"));
            assert!(!drop_line(slow, "fresh"));
        }
    }

    #[test]
    fn timeout_after_one_marker_keeps_that_stream_open() {
        use StreamKind::*;
        for (seen, pending) in [(Stdout, Stderr), (Stderr, Stdout)] {
            let mut late = LateOutput::default();
            late.record_timeout("old", matches!(seen, Stdout), matches!(seen, Stderr));
            let line = |stream, text: &str| OutputLine {
                stream,
                text: text.into(),
            };
            assert!(!late.discard(&line(seen, "fresh"), "new"));
            assert!(late.discard(&line(pending, "late"), "new"));
            assert!(late.discard(&line(pending, "tail-old"), "new"));
            assert!(!late.discard(&line(pending, "fresh"), "new"));
        }
    }

    #[tokio::test]
    async fn queued_timeouts_keep_fresh_tails_and_events_on_both_streams() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let a = mgr
            .exec(
                &sid,
                "sleep 2.5; printf oldA; printf oldE >&2",
                Some(1),
                &quiet_emit(),
            )
            .await;
        let b = mgr
            .exec(
                &sid,
                "echo oldB; echo oldD >&2; printf oldC; printf oldF >&2",
                Some(1),
                &quiet_emit(),
            )
            .await;
        let events = Arc::new(std::sync::Mutex::new(String::new()));
        let sink = events.clone();
        let emit = shell_emit_for(move |event| {
            if let ShellEvent::Output { chunk, .. } = event {
                sink.lock().unwrap().push_str(&chunk);
            }
        });
        let c = mgr
            .exec(
                &sid,
                "echo first; echo second >&2; printf fresh; printf error >&2",
                Some(10),
                &emit,
            )
            .await;
        mgr.stop(&sid, &quiet_emit()).await.unwrap();
        assert!(a.unwrap().2 && b.unwrap().2);
        let (output, ok, _) = c.unwrap();
        assert!(ok);
        assert_eq!(&output, &*events.lock().unwrap());
        let mut lines: Vec<_> = output.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            ["[stderr] error", "[stderr] second", "first", "fresh"]
        );
    }

    #[tokio::test]
    async fn poll_collects_background_output_after_completed_command() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let launch = mgr
            .exec(
                &sid,
                "(sleep 0.2; echo bg; echo diagnostic >&2) &",
                Some(5),
                &quiet_emit(),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        let poll = mgr.exec(&sid, "wait", Some(5), &quiet_emit()).await;
        mgr.stop(&sid, &quiet_emit()).await.unwrap();
        assert!(launch.unwrap().1);
        let output = poll.unwrap().0;
        assert!(output.contains("bg\n") && output.contains("[stderr] diagnostic\n"));
    }

    /// stderr 大突发（500 行）不丢尾：双哨兵收齐语义保证尾部 stderr
    /// 不因两管道读取调度竞争被漏收（曾出现的偶发截断回归）。
    #[tokio::test]
    async fn large_stderr_burst_is_fully_captured() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let (out, _, timed_out) = mgr
            .exec(
                &sid,
                "for i in $(seq 1 500); do echo \"E$i\" 1>&2; done; echo OUT-LAST",
                Some(20),
                &quiet_emit(),
            )
            .await
            .expect("exec");
        assert!(!timed_out);
        assert!(out.contains("OUT-LAST"));
        assert!(out.contains("[stderr] E1\n"), "首行 E1 不应丢失");
        assert!(out.contains("[stderr] E500"), "尾行 E500 不应丢失");
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
    }

    /// ShellStop 终止整个进程组：bash 的后台任务一并死亡。
    #[cfg(unix)]
    #[tokio::test]
    async fn stop_kills_entire_process_group() {
        let mgr = ShellManager::new();
        let sid = start_session(&mgr).await;
        let (out, _, _) = mgr
            .exec(&sid, "sleep 300 & echo $!", Some(10), &quiet_emit())
            .await
            .expect("exec");
        let pid: i32 = out
            .trim()
            .lines()
            .last()
            .expect("pid line")
            .trim()
            .parse()
            .expect("parse pid");
        assert!(process_alive(pid), "sleep 应先存活");
        mgr.stop(&sid, &quiet_emit()).await.expect("stop");
        let mut dead = false;
        for _ in 0..60 {
            if !process_alive(pid) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            dead,
            "ShellStop 后进程组内后台任务应被终止（pid {pid} 仍存活）"
        );
    }

    /// 会话上限：第 9 个会话被拒绝。
    #[tokio::test]
    async fn session_limit_enforced() {
        let mgr = ShellManager::new();
        let mut sids = Vec::new();
        for _ in 0..MAX_SHELL_SESSIONS {
            sids.push(start_session(&mgr).await);
        }
        let err = mgr
            .start(None, None, &quiet_emit())
            .await
            .expect_err("应超限");
        assert!(err.contains("limit reached"), "err = {err}");
        for sid in sids {
            mgr.stop(&sid, &quiet_emit()).await.expect("stop");
        }
    }

    /// 流式事件顺序：ExecStarted → Output（先于 Done）→ Done → Closed。
    #[tokio::test]
    async fn streams_output_events_before_done() {
        #[derive(PartialEq, Debug)]
        enum Ev {
            SessionCreated,
            ExecStarted,
            Output,
            Done,
            Closed,
        }
        let log: Arc<std::sync::Mutex<Vec<Ev>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log2 = Arc::clone(&log);
        let emit: ShellEmit = Arc::new(move |e| {
            let tag = match e {
                ShellEvent::Started(_) => Ev::SessionCreated,
                ShellEvent::ExecStarted { .. } => Ev::ExecStarted,
                ShellEvent::Output { .. } => Ev::Output,
                ShellEvent::Done { .. } => Ev::Done,
                ShellEvent::Closed { .. } => Ev::Closed,
            };
            log2.lock().unwrap().push(tag);
        });
        let mgr = ShellManager::new();
        let sid = mgr
            .start(Some("/tmp".into()), None, &emit)
            .await
            .expect("start")
            .session_id;
        mgr.exec(&sid, "echo streamed", Some(20), &emit)
            .await
            .expect("exec");
        mgr.stop(&sid, &emit).await.expect("stop");
        let log = log.lock().unwrap();
        let first_output = log
            .iter()
            .position(|e| *e == Ev::Output)
            .expect("有 Output");
        let done = log.iter().position(|e| *e == Ev::Done).expect("有 Done");
        assert!(first_output < done, "Output 先于 Done: {log:?}");
        assert_eq!(log.last(), Some(&Ev::Closed));
    }
}

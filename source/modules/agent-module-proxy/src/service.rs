//! 面板服务 `echo-agent.proxy`：模块对外的**人环控制面**。
//!
//! # 为什么走 `InvokeService` 而不是新增 `BackendCommand`
//!
//! 命令枚举是全仓共享的线契约：加一批 `Proxy*` 变体会让协议多出十几条只被
//! 一个模块用的命令，且每条都要在 `command_clearance`、面板只读清单、
//! 序列化测试里各占一行。`InvokeService` 按**服务名 + 方法**寻址，作用面
//! 天然窄（服务名归领域概念，方法名归模块），加方法不动线协议。
//!
//! # 方法集
//!
//! | 方法 | 作用 | 阻塞性 |
//! |---|---|---|
//! | `proxy.status` | 只读快照：单元状态 / 二进制 / 当前节点 / 设置 | 否 |
//! | `proxy.settings.get` | 读设置 | 否 |
//! | `proxy.settings.set` | 写设置（校验后落盘） | 否 |
//! | `proxy.install` | 下载并校验 mihomo 二进制 | **是**（分钟级） |
//! | `proxy.refresh` | 拉订阅 → 生成配置 →（可选）重启 →（可选）挑节点 | **是** |
//! | `proxy.pick` | 挑一个能落地的节点并钉住 | **是**（十几秒起） |
//! | `proxy.start` / `proxy.stop` / `proxy.restart` | 进程生命周期 | **是**（等就绪） |
//! | `proxy.probe` | 经代理打一次 trace，回 loc/ip | **是**（≤10s） |
//!
//! 阻塞方法一律 `spawn_blocking`：命令泵是单线程事件循环，一个 60 秒的下载
//! 卡在那里会让整个面板的其它请求一起挂住。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use echo_defs::panel_service::PanelService;
use serde_json::{json, Value};

use super::{binary, config, picker, settings as settings_mod, supervisor, MODULE_ID};

/// 服务名（面板按它寻址）。
pub const SERVICE_NAME: &str = "echo-agent.proxy";

/// 一次二进制安装的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallState {
    /// 从未在本进程里装过（面板据此判断"没有进度可显示"）。
    Idle,
    /// 正在装。
    Running,
    /// 装完且校验通过。
    Done,
    /// 失败（`error` 有原因）。
    Failed,
}

impl InstallState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

/// 安装进度快照（面板每 ~800ms 读一次，渲染进度条）。
///
/// 为什么状态放在模块里、而不是让 `proxy.install` 一路阻塞着把结果返回：
/// 下载在慢链路上是分钟级的，而面板的服务超时是 **15 秒**——阻塞式返回必然
/// 先超时，用户看到"失败"而后台还在下。把进度做成**可查询快照**，调用与观察
/// 就解耦了：`proxy.install` 只负责"开始"，`proxy.status` 回答"到哪了"。
#[derive(Debug, Clone)]
pub struct InstallSnapshot {
    state: InstallState,
    /// 阶段标识（`download` / `verify-archive` / `extract` / `verify-binary`
    /// / `install` / `self-check`），给面板做稳定判断用。
    step: String,
    /// 阶段的人话名称（面板直接显示）。
    label: String,
    downloaded: u64,
    total: Option<u64>,
    percent: Option<f64>,
    bytes_per_sec: Option<f64>,
    started_ms: u64,
    finished_ms: Option<u64>,
    error: Option<String>,
    path: Option<String>,
}

impl InstallSnapshot {
    fn idle() -> Self {
        Self {
            state: InstallState::Idle,
            step: String::new(),
            label: String::new(),
            downloaded: 0,
            total: None,
            percent: None,
            bytes_per_sec: None,
            started_ms: 0,
            finished_ms: None,
            error: None,
            path: None,
        }
    }

    fn running(started_ms: u64) -> Self {
        Self {
            state: InstallState::Running,
            step: "starting".into(),
            label: "准备中".into(),
            downloaded: 0,
            total: None,
            percent: None,
            bytes_per_sec: None,
            started_ms,
            finished_ms: None,
            error: None,
            path: None,
        }
    }

    /// 面板消费的形状。字段名与 Panel 侧的 `ProxyInstall` 接口一一对应。
    fn to_json(&self) -> Value {
        json!({
            "state": self.state.as_str(),
            "running": self.state == InstallState::Running,
            "step": self.step,
            "label": self.label,
            "downloaded": self.downloaded,
            "total": self.total,
            "percent": self.percent,
            "bytes_per_sec": self.bytes_per_sec,
            "started_ms": self.started_ms,
            "finished_ms": self.finished_ms,
            "elapsed_ms": if self.started_ms == 0 {
                0
            } else {
                self.finished_ms.unwrap_or_else(now_ms).saturating_sub(self.started_ms)
            },
            "error": self.error,
            "path": self.path,
        })
    }
}

/// 下载阶段的高频采样状态（速率用 EMA 平滑）。
struct InstallTrack {
    last_emit: Instant,
    last_bytes: u64,
    rate: f64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 模块运行期状态（挂在模块实例上，随模块存活）。
pub struct ProxyState {
    data_dir: std::path::PathBuf,
    settings: RwLock<settings_mod::Settings>,
    /// 代理是否处于运行态。`ProxyUrlSource::url()` 要廉价，不能每次跑
    /// `systemctl`，所以用这个原子量缓存——由 start/stop/status 维护。
    running: AtomicBool,
    /// 最近一次挑节点的结果（面板展示用）。
    last_pick: RwLock<Option<picker::PickOutcome>>,
    /// 最近一次失败原因（面板展示用；成功后清空）。
    last_error: RwLock<Option<String>>,
    /// 二进制安装的进度快照（见 [`InstallSnapshot`] 的文档说明）。
    install: RwLock<InstallSnapshot>,
    /// 下载阶段的采样器（速率 / 限频），只在安装期间有意义。
    install_track: Mutex<InstallTrack>,
}

impl ProxyState {
    pub fn new(data_dir: std::path::PathBuf, settings: settings_mod::Settings) -> Arc<Self> {
        Arc::new(Self {
            data_dir,
            settings: RwLock::new(settings),
            running: AtomicBool::new(false),
            last_pick: RwLock::new(None),
            last_error: RwLock::new(None),
            install: RwLock::new(InstallSnapshot::idle()),
            install_track: Mutex::new(InstallTrack {
                last_emit: Instant::now(),
                last_bytes: 0,
                rate: 0.0,
            }),
        })
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn settings(&self) -> settings_mod::Settings {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn replace_settings(&self, settings: settings_mod::Settings) {
        *self
            .settings
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings;
    }

    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub(crate) fn set_error(&self, error: Option<String>) {
        *self
            .last_error
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = error;
    }

    pub(crate) fn record_pick(&self, outcome: picker::PickOutcome) {
        *self
            .last_pick
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
    }

    /// 当前代理 URL（未运行 → None，让下游回落环境变量）。
    pub fn proxy_url(&self) -> Option<String> {
        if self.is_running() {
            Some(self.settings().proxy_url())
        } else {
            None
        }
    }
}

impl ProxyState {
    /// 开始一次安装：返回 `false` 表示已有安装在跑（**不重入**）。
    ///
    /// 重入的后果不是"多下一次"，而是两个线程同时往同一个 `.gz.download`
    /// 写、同时校验、同时换名——最终可能装上一个半截文件，而校验通过与否
    /// 取决于谁先 finish。所以入口处就要挡住，而不是靠后面出错。
    pub(crate) fn begin_install(&self) -> bool {
        let mut snapshot = self
            .install
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if snapshot.state == InstallState::Running {
            return false;
        }
        *snapshot = InstallSnapshot::running(now_ms());
        drop(snapshot);
        if let Ok(mut track) = self.install_track.lock() {
            track.last_emit = Instant::now();
            track.last_bytes = 0;
            track.rate = 0.0;
        }
        true
    }

    /// 记录一个安装阶段。下载阶段的调用是高频的（每 64 KB 一次），这里限频。
    pub(crate) fn update_install(&self, step: binary::InstallStep) {
        if let binary::InstallStep::Downloading { downloaded, total } = step {
            self.record_download(downloaded, total);
            return;
        }
        let (step_id, label) = match step {
            binary::InstallStep::VerifyingArchive => ("verify-archive", "校验下载包"),
            binary::InstallStep::Extracting => ("extract", "解压"),
            binary::InstallStep::VerifyingBinary => ("verify-binary", "校验二进制"),
            binary::InstallStep::Installing => ("install", "写入并设置权限"),
            binary::InstallStep::SelfCheck => ("self-check", "版本自检"),
            // 上面已经处理并 return 了，这个分支只为模式匹配完整性。
            binary::InstallStep::Downloading { .. } => return,
        };
        let mut snapshot = self
            .install
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot.step = step_id.to_string();
        snapshot.label = label.to_string();
        // **不清零字节计数**：校验的是已经下完的那个包，把百分比打回 0 会让
        // 进度条从 100% 瞬移回起点，看起来像"又重下了一遍"。
        snapshot.bytes_per_sec = None;
    }

    /// 下载阶段：限频 + EMA 速率。
    fn record_download(&self, downloaded: u64, total: Option<u64>) {
        let now = Instant::now();
        let reached_end = total.map(|total| downloaded >= total).unwrap_or(false);
        let rate = {
            let mut track = match self.install_track.lock() {
                Ok(track) => track,
                Err(poisoned) => poisoned.into_inner(),
            };
            let elapsed = now.duration_since(track.last_emit).as_secs_f64();
            // 150ms 或收尾时必须写：太密会让面板看到抖动的速率，太疏则慢链路
            // 上进度条像卡住。收尾无条件写——否则最后一个字节永远显示不出来；
            // 速率样本还没建立（rate == 0）时也写——那正是 total 刚拿到、面板
            // 第一次该看到"有总量了"的时刻。
            if !reached_end && track.rate > 0.0 && elapsed < 0.15 {
                return;
            }
            let delta = downloaded.saturating_sub(track.last_bytes) as f64;
            if elapsed > 0.001 {
                let instant = delta / elapsed;
                // EMA：TCP 慢启动与重传会让瞬时速率剧烈抖动，面板上的数字跟着
                // 跳只会让人以为网速在抽筋。
                track.rate = if track.rate <= 0.0 {
                    instant
                } else {
                    track.rate * 0.7 + instant * 0.3
                };
            }
            track.last_emit = now;
            track.last_bytes = downloaded;
            track.rate
        };

        let mut snapshot = self
            .install
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot.step = "download".to_string();
        snapshot.label = "下载二进制".to_string();
        snapshot.downloaded = downloaded;
        snapshot.total = total;
        snapshot.percent = total
            .filter(|total| *total > 0)
            .map(|total| (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0));
        snapshot.bytes_per_sec = Some(rate);
    }

    /// 安装成功：记下路径，状态转 `Done`。
    pub(crate) fn finish_install_ok(&self, path: String) {
        let mut snapshot = self
            .install
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot.state = InstallState::Done;
        snapshot.step = "done".to_string();
        snapshot.label = "已安装".to_string();
        snapshot.finished_ms = Some(now_ms());
        snapshot.bytes_per_sec = None;
        snapshot.percent = Some(100.0);
        snapshot.path = Some(path);
        snapshot.error = None;
    }

    /// 安装失败：原因同时写进 `last_error`（「上次错误」那一行也看得到）。
    pub(crate) fn finish_install_err(&self, error: String) {
        {
            let mut snapshot = self
                .install
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            snapshot.state = InstallState::Failed;
            snapshot.step = "failed".to_string();
            snapshot.label = "失败".to_string();
            snapshot.finished_ms = Some(now_ms());
            snapshot.bytes_per_sec = None;
            snapshot.error = Some(error.clone());
        }
        self.set_error(Some(error));
    }

    /// 当前安装快照（面板查询）。
    pub(crate) fn install_snapshot(&self) -> Value {
        self.install
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .to_json()
    }
}

impl echo_defs::proxy::ProxyUrlSource for ProxyState {
    fn url(&self) -> Option<String> {
        self.proxy_url()
    }
}

/// 面板服务本体。
pub struct ProxyService {
    state: Arc<ProxyState>,
}

impl ProxyService {
    pub fn new(state: Arc<ProxyState>) -> Self {
        Self { state }
    }

    fn status(&self) -> Result<Value, String> {
        let settings = self.state.settings();
        let unit = supervisor::state(&settings.unit_name);
        let binary_path = settings.effective_binary_path(&self.state.data_dir);
        let binary_present = binary_path.exists();
        let proxy_url = settings.proxy_url();

        // 控制口可用时顺手读一下当前节点与成员数；读不到不是错误
        // （代理没起时这两个字段就是"未知"）。
        let (current_node, member_count) = if unit.is_running() {
            let client = reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(3))
                .build()
                .ok();
            match client {
                Some(client) => {
                    let base = format!("http://127.0.0.1:{}", settings.controller_port);
                    let url = format!("{base}/proxies/{}", urlencode(super::config::GROUP));
                    match client.get(&url).send().and_then(|r| r.text()) {
                        Ok(text) => {
                            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                            let now = value
                                .get("now")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let count = value
                                .get("all")
                                .and_then(|v| v.as_array())
                                .map(|items| items.len())
                                .unwrap_or(0);
                            (now, count)
                        }
                        Err(_) => (String::new(), 0),
                    }
                }
                None => (String::new(), 0),
            }
        } else {
            (String::new(), 0)
        };

        self.state.set_running(unit.is_running());
        let last_pick = self
            .state
            .last_pick
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let last_error = self
            .state
            .last_error
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();

        Ok(json!({
            "module": MODULE_ID,
            "unit": {
                "name": settings.unit_name,
                "active_state": unit.active_state,
                "sub_state": unit.sub_state,
                "main_pid": unit.main_pid,
                "exec_main_status": unit.exec_main_status,
                "running": unit.is_running(),
            },
            "binary": {
                "path": binary_path.to_string_lossy(),
                "present": binary_present,
                "pinned_version": binary::PINNED_VERSION,
            },
            // 安装进度（`proxy.install` 启动后台任务后由这里查询）。
            "install": self.state.install_snapshot(),
            "proxy_url": proxy_url,
            "group": super::config::GROUP,
            "member_count": member_count,
            "current_node": current_node,
            "subscription_configured": settings.has_subscription(),
            "last_pick": last_pick.map(|outcome| json!({
                "node": outcome.node,
                "location": outcome.location,
                "exit_ip": outcome.exit_ip,
                "probed": outcome.probed,
                "elapsed_ms": outcome.elapsed_ms,
                "summary": outcome.summary(),
            })),
            "last_error": last_error,
            "settings": settings,
        }))
    }

    /// 生成配置（订阅 → config.yaml）。返回生成的字节数。
    fn refresh_config(&self) -> Result<usize, String> {
        super::write_config(&self.state)
    }

    fn start(&self) -> Result<(), String> {
        super::start_proxy(&self.state)
    }

    fn stop(&self) -> Result<(), String> {
        super::stop_proxy(&self.state)
    }
}

#[async_trait]
impl PanelService for ProxyService {
    fn name(&self) -> &'static str {
        SERVICE_NAME
    }

    fn methods(&self) -> &'static [&'static str] {
        METHODS
    }

    async fn invoke(&self, method: &str, payload: Value) -> Result<Value, String> {
        match method {
            "proxy.status" => blocking(self.state.clone(), |state| {
                ProxyService::new(state).status()
            })
            .await,
            "proxy.settings.get" => {
                let settings = self.state.settings();
                Ok(json!({ "settings": settings }))
            }
            "proxy.settings.set" => {
                // 只接受**完整**设置对象：局部字段覆盖会让"用户以为改了 A，
                // 实际 B 也被重置成默认"。面板本来就持整份设置。
                let candidate: settings_mod::Settings = serde_json::from_value(payload)
                    .map_err(|error| format!("设置格式不对：{error}"))?;
                candidate.validate()?;
                settings_mod::save(&self.state.data_dir, &candidate)?;
                self.state.replace_settings(candidate.clone());
                Ok(json!({
                    "saved": true,
                    "settings": candidate,
                    "note": "设置已保存；端口类改动需要重启代理才生效",
                }))
            }
            "proxy.install" => {
                // **不再阻塞到装完**（2026-12）：下载在慢链路上是分钟级的，而
                // 面板的服务超时是 15 秒——阻塞式返回必然先超时，用户看到
                // "失败"而 Core 还在下，装完了却没人知道。现在这里只负责
                // "开始"，进度经 `proxy.status.install` 查询。
                //
                // 语义变化只影响这一个调用点（面板的「下载二进制」按钮）；
                // 需要"等装完"的人应当轮询 status 而不是等这条回执。
                if !self.state.begin_install() {
                    return Ok(json!({
                        "started": false,
                        "already_running": true,
                        "note": "已在下载中，进度见代理状态里的 install 字段",
                    }));
                }
                let state = self.state.clone();
                // detach 的阻塞任务：不 await，回执立刻返回；任务自己在结束时
                // 把结果写进快照（面板轮询能看到 done/failed 与原因）。
                tokio::task::spawn_blocking(move || {
                    let settings = state.settings();
                    let outcome = binary::install_with_progress(
                        &settings,
                        state.data_dir(),
                        &mut |step| state.update_install(step),
                    );
                    match outcome {
                        Ok(path) => {
                            tracing::info!(path = %path.display(), "mihomo 二进制已安装");
                            state.finish_install_ok(path.to_string_lossy().to_string());
                        }
                        Err(error) => {
                            tracing::warn!(%error, "mihomo 二进制安装失败");
                            state.finish_install_err(error);
                        }
                    }
                });
                Ok(json!({
                    "started": true,
                    "poll": "proxy.status",
                    "note": "已开始下载；进度见代理状态里的 install 字段",
                }))
            }
            "proxy.refresh" => {
                blocking(self.state.clone(), |state| {
                    let service = ProxyService::new(state.clone());
                    let bytes = service.refresh_config()?;
                    let settings = state.settings();
                    let running = state.is_running();
                    let mut restarted = false;
                    if running {
                        // 配置换了必须重启：mihomo 只在启动时读配置。
                        supervisor::stop(&settings.unit_name)?;
                        service.start()?;
                        restarted = true;
                    }
                    let mut pick_summary = None;
                    if settings.pick_after_refresh && restarted {
                        match picker::pick(&settings, config::GROUP, picker::default_budget()) {
                            Ok(outcome) => {
                                pick_summary = Some(outcome.summary());
                                state.record_pick(outcome);
                            }
                            Err(error) => {
                                state.set_error(Some(error.clone()));
                                pick_summary = Some(format!("挑节点失败：{error}"));
                            }
                        }
                    }
                    Ok(json!({
                        "config_bytes": bytes,
                        "restarted": restarted,
                        "pick": pick_summary,
                    }))
                })
                .await
            }
            "proxy.pick" => {
                blocking(self.state.clone(), |state| {
                    let settings = state.settings();
                    if !state.is_running() {
                        return Err("代理没在运行，先启动它".into());
                    }
                    match picker::pick(&settings, config::GROUP, picker::default_budget()) {
                        Ok(outcome) => {
                            let summary = outcome.summary();
                            state.record_pick(outcome);
                            state.set_error(None);
                            Ok(json!({ "summary": summary }))
                        }
                        Err(error) => {
                            state.set_error(Some(error.clone()));
                            Err(error)
                        }
                    }
                })
                .await
            }
            "proxy.start" => {
                blocking(self.state.clone(), |state| {
                    ProxyService::new(state.clone()).start()?;
                    state.set_error(None);
                    Ok(json!({ "started": true }))
                })
                .await
            }
            "proxy.stop" => {
                blocking(self.state.clone(), |state| {
                    ProxyService::new(state.clone()).stop()?;
                    Ok(json!({ "stopped": true }))
                })
                .await
            }
            "proxy.restart" => {
                blocking(self.state.clone(), |state| {
                    let service = ProxyService::new(state.clone());
                    service.stop()?;
                    service.start()?;
                    Ok(json!({ "restarted": true }))
                })
                .await
            }
            "proxy.probe" => {
                blocking(self.state.clone(), |state| {
                    let settings = state.settings();
                    if !state.is_running() {
                        return Err("代理没在运行".into());
                    }
                    let (loc, ip) = picker::probe_once(&settings)?;
                    Ok(json!({ "loc": loc, "ip": ip }))
                })
                .await
            }
            other => Err(format!("{SERVICE_NAME} 没有方法 {other}")),
        }
    }
}

const METHODS: &[&str] = &[
    "proxy.status",
    "proxy.settings.get",
    "proxy.settings.set",
    "proxy.install",
    "proxy.refresh",
    "proxy.pick",
    "proxy.start",
    "proxy.stop",
    "proxy.restart",
    "proxy.probe",
];

/// 把阻塞工作丢到阻塞线程池。
///
/// `spawn_blocking` 而不是直接在 `invoke` 里同步做完：`invoke` 跑在命令泵的
/// 事件循环上，一次 60 秒的下载会把整个面板的其它请求一起挂住。
async fn blocking<F>(state: Arc<ProxyState>, work: F) -> Result<Value, String>
where
    F: FnOnce(Arc<ProxyState>) -> Result<Value, String> + Send + 'static,
{
    tokio::task::spawn_blocking(move || work(state))
        .await
        .map_err(|error| format!("代理操作线程崩溃：{error}"))?
}

fn urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Arc<ProxyState> {
        ProxyState::new(
            std::env::temp_dir().join("echo-proxy-service-test"),
            settings_mod::Settings::default(),
        )
    }

    // ── 二进制安装的进度快照（2026-12）──────────────────────────────
    //
    // 这些用例盯的是"面板能问到什么"，而不是下载本身（真下载要网络，进了
    // 单测就是不稳定用例）。契约有三条：开始时是 running、进度写进去、
    // 结果留在快照里直到下一次开始。

    #[test]
    fn install_snapshot_starts_idle() {
        let snapshot = state().install_snapshot();
        assert_eq!(snapshot["state"], "idle");
        assert_eq!(snapshot["running"], false);
        assert_eq!(snapshot["percent"], serde_json::Value::Null);
        assert_eq!(snapshot["started_ms"], 0, "没开始过就不该有起点时间");
    }

    #[test]
    fn begin_install_is_not_reentrant() {
        let state = state();
        assert!(state.begin_install());
        assert_eq!(state.install_snapshot()["state"], "running");
        // 第二次必须被挡住：两个线程同写一个 .gz.download 会装上半截文件。
        assert!(!state.begin_install(), "并发安装必须被拒绝");
        state.finish_install_ok("/tmp/mihomo".into());
        assert_eq!(state.install_snapshot()["state"], "done");
        // 结束后可以再装一次（升级路径）。
        assert!(state.begin_install(), "上一次已结束，应允许重新开始");
    }

    #[test]
    fn download_progress_reports_percent_and_rate() {
        let state = state();
        state.begin_install();
        // 第一帧：total 刚拿到，percent 为 0，必须立刻可见（不能被限频吃掉）。
        state.update_install(binary::InstallStep::Downloading {
            downloaded: 0,
            total: Some(1000),
        });
        let snapshot = state.install_snapshot();
        assert_eq!(snapshot["step"], "download");
        assert_eq!(snapshot["total"], 1000);
        assert_eq!(snapshot["percent"], 0.0);
        assert_eq!(snapshot["running"], true);

        // 收尾：即使距上一帧不到 150ms 也要写——否则 100% 永远显示不出来。
        state.update_install(binary::InstallStep::Downloading {
            downloaded: 1000,
            total: Some(1000),
        });
        let snapshot = state.install_snapshot();
        assert_eq!(snapshot["downloaded"], 1000);
        assert_eq!(snapshot["percent"], 100.0);
    }

    #[test]
    fn phase_switch_keeps_downloaded_bytes() {
        let state = state();
        state.begin_install();
        state.update_install(binary::InstallStep::Downloading {
            downloaded: 1000,
            total: Some(1000),
        });
        state.update_install(binary::InstallStep::VerifyingArchive);
        let snapshot = state.install_snapshot();
        assert_eq!(snapshot["step"], "verify-archive");
        assert_eq!(snapshot["label"], "校验下载包");
        // 校验的是已经下完的包：百分比不能被清零（否则看起来像重下）。
        assert_eq!(snapshot["percent"], 100.0);
        // 但"当前速率"在非下载阶段没有意义。
        assert_eq!(snapshot["bytes_per_sec"], serde_json::Value::Null);
    }

    #[test]
    fn install_failure_lands_in_snapshot_and_last_error() {
        let state = state();
        state.begin_install();
        state.finish_install_err("网络不通".into());
        let snapshot = state.install_snapshot();
        assert_eq!(snapshot["state"], "failed");
        assert_eq!(snapshot["label"], "失败");
        assert_eq!(snapshot["error"], "网络不通");
        // 「上次错误」那一行也要看得到同一条原因（否则用户点开状态页只看到
        // 一个红叉，不知道该修什么）。
        let last_error = state
            .last_error
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(last_error.as_deref(), Some("网络不通"));
    }

    #[test]
    fn install_done_reports_path_and_elapsed() {
        let state = state();
        state.begin_install();
        state.finish_install_ok("/tmp/mihomo".into());
        let snapshot = state.install_snapshot();
        assert_eq!(snapshot["state"], "done");
        assert_eq!(snapshot["path"], "/tmp/mihomo");
        assert_eq!(snapshot["percent"], 100.0);
        assert!(snapshot["finished_ms"].as_u64().unwrap_or(0) > 0, "要有结束时间");
    }

    #[test]
    fn methods_are_declared_and_prefixed() {
        for method in METHODS {
            assert!(
                method.starts_with("proxy."),
                "方法名必须以 proxy. 开头：{method}"
            );
        }
        assert!(METHODS.contains(&"proxy.status"));
    }

    /// 未运行时 `url()` 必须是 None：下游据此回落环境变量，而不是连一个
    /// 没人监听的端口然后超时。
    #[test]
    fn url_source_is_none_when_not_running() {
        let state = state();
        assert_eq!(echo_defs::proxy::ProxyUrlSource::url(&*state), None);
        state.set_running(true);
        assert_eq!(
            echo_defs::proxy::ProxyUrlSource::url(&*state).as_deref(),
            Some("http://127.0.0.1:17897")
        );
    }

    #[tokio::test]
    async fn unknown_method_is_rejected() {
        let service = ProxyService::new(state());
        let error = service.invoke("proxy.nope", Value::Null).await.unwrap_err();
        assert!(error.contains("没有方法"), "{error}");
    }

    #[tokio::test]
    async fn settings_set_rejects_invalid_ports() {
        let state = state();
        let service = ProxyService::new(state);
        let mut settings = settings_mod::Settings::default();
        settings.controller_port = settings.mixed_port;
        let error = service
            .invoke("proxy.settings.set", serde_json::to_value(&settings).unwrap())
            .await
            .unwrap_err();
        assert!(error.contains("重复"), "{error}");
    }

    /// 未配置订阅时启动必须**明确说要先填订阅**，而不是让 mihomo 起不来
    /// 再报一个看不懂的配置错。
    #[tokio::test]
    async fn start_without_subscription_explains_the_next_step() {
        let state = state();
        let service = ProxyService::new(state);
        let error = service.invoke("proxy.start", Value::Null).await.unwrap_err();
        assert!(error.contains("订阅"), "{error}");
    }
}

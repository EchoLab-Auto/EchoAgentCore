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
//! | `proxy.nodes` | 列代理组成员（名字 / 类型 / 延迟 / 当前） | 否 |
//! | `proxy.select` | 切到**指定**节点并验证能出去 | **是**（≤15s） |
//! | `proxy.pick` | 挑一个能落地的节点并钉住 | **是**（十几秒起） |
//! | `proxy.start` / `proxy.stop` / `proxy.restart` | 进程生命周期 | **是**（等就绪） |
//! | `proxy.probe` | 经代理打一次 trace，回 loc/ip | **是**（≤10s） |
//!
//! 阻塞方法一律 `spawn_blocking`：命令泵是单线程事件循环，一个 60 秒的下载
//! 卡在那里会让整个面板的其它请求一起挂住。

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

/// 后台任务快照（面板每 ~800ms 读一次，渲染进度与引导）。
///
/// ## 为什么所有长操作都走这一套
///
/// 面板的服务超时是 **15 秒**（`panel-services.ts` 的 `SERVICE_TIMEOUT_MS`），
/// 而这个模块的写操作几乎都超过它：
///
/// | 方法 | 最坏耗时 | 超时吗 |
/// |---|---|---|
/// | `proxy.install` | 分钟级（下载 16 MB） | 是 |
/// | `proxy.start` / `restart` | 65s（20s 等控制口 + 45s 等订阅） | 是 |
/// | `proxy.refresh` | 65s + 挑节点最坏 150s | 是 |
/// | `proxy.pick` | 预算 150s | 是 |
///
/// 阻塞式返回的后果是**固定的**：界面报"超时/失败"，而后台其实成功了。用户
/// 于是重复点击，每次又拖长一轮。解法只有一个——调用与观察解耦：写方法只负责
/// "开始"（1 秒内返回），进度与结果经 `proxy.status.task` 查询。
///
/// ## 为什么是单一任务槽而不是队列
///
/// 这些操作天然互斥：启动时不能挑节点（控制口还没通），同步订阅时会重启进程
/// （正在挑的节点会失效）。排队只会让"用户点了三下，代理重启三次"变成常态。
/// 所以第二请求在入口就被拒，并明确告知"已有任务在跑"。
#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    /// 任务种类：`install` / `start` / `restart` / `refresh` / `pick` / `probe`。
    /// 空 = 从未跑过。
    kind: String,
    state: InstallState,
    /// 阶段标识（`download` / `waiting-controller` / `picking` …），给面板做
    /// 稳定判断用。
    step: String,
    /// 阶段的人话名称（面板直接显示）。
    label: String,
    /// 细粒度进度文字（如「已试 3/7 节点」「5.0 MB / 10.0 MB」）。面板直接显示，
    /// 不做二次解释——这样后端能随时补充线索而不必等前端发版。
    detail: Option<String>,
    downloaded: u64,
    total: Option<u64>,
    /// 只有可测的操作才有百分比（安装的下载、挑节点的「已试 N/M」）。
    percent: Option<f64>,
    bytes_per_sec: Option<f64>,
    started_ms: u64,
    finished_ms: Option<u64>,
    error: Option<String>,
    /// 任务自己的结果（安装路径 / 挑中的节点 / 退出码…），成功后才有。
    result: Option<Value>,
}

impl TaskSnapshot {
    fn idle() -> Self {
        Self {
            kind: String::new(),
            state: InstallState::Idle,
            step: String::new(),
            label: String::new(),
            detail: None,
            downloaded: 0,
            total: None,
            percent: None,
            bytes_per_sec: None,
            started_ms: 0,
            finished_ms: None,
            error: None,
            result: None,
        }
    }

    fn running(kind: &str, started_ms: u64) -> Self {
        Self {
            kind: kind.to_string(),
            state: InstallState::Running,
            step: "starting".into(),
            label: "准备中".into(),
            detail: None,
            downloaded: 0,
            total: None,
            percent: None,
            bytes_per_sec: None,
            started_ms,
            finished_ms: None,
            error: None,
            result: None,
        }
    }

    /// 面板消费的形状。字段名与 Panel 侧的 `ProxyTask` 接口一一对应。
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "state": self.state.as_str(),
            "running": self.state == InstallState::Running,
            "step": self.step,
            "label": self.label,
            "detail": self.detail,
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
            "result": self.result,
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
    /// 同一快照发布两个已确认端口；读模型 URL 不需要等待 systemd 或网络。
    live: RwLock<Option<supervisor::Ports>>,
    pub(crate) lifecycle: Mutex<()>,
    /// 最近一次挑节点的结果（面板展示用）。
    last_pick: RwLock<Option<picker::PickOutcome>>,
    /// 最近一次失败原因（面板展示用；成功后清空）。
    last_error: RwLock<Option<String>>,
    /// 后台任务的进度快照（见 [`TaskSnapshot`] 的文档说明）。
    task: RwLock<TaskSnapshot>,
    /// 下载阶段的采样器（速率 / 限频），只在安装期间有意义。
    install_track: Mutex<InstallTrack>,
}

impl ProxyState {
    pub fn new(data_dir: std::path::PathBuf, settings: settings_mod::Settings) -> Arc<Self> {
        Arc::new(Self {
            data_dir,
            settings: RwLock::new(settings),
            live: RwLock::new(None),
            lifecycle: Mutex::new(()),
            last_pick: RwLock::new(None),
            last_error: RwLock::new(None),
            task: RwLock::new(TaskSnapshot::idle()),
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

    pub(crate) fn publish(&self, ports: Option<supervisor::Ports>) {
        *self.live.write().unwrap_or_else(|e| e.into_inner()) = ports;
    }

    fn ports(&self) -> Option<supervisor::Ports> {
        *self.live.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_running(&self) -> bool {
        self.ports().is_some()
    }

    pub fn active_port(&self) -> Option<u16> {
        self.ports().map(|ports| ports.mixed)
    }

    pub(crate) fn live_settings(&self) -> Result<settings_mod::Settings, String> {
        let ports = self.ports().ok_or("尚未确认代理监听端口")?;
        let mut settings = self.settings();
        settings.mixed_port = ports.mixed;
        settings.controller_port = ports.controller;
        Ok(settings)
    }

    /// 与启停互斥，避免较早的 show 结果覆盖重启后的端口。启动期间仍允许查询进度。
    pub(crate) fn poll(&self) -> supervisor::UnitState {
        let Ok(_guard) = self.lifecycle.try_lock() else {
            return supervisor::state(&self.settings());
        };
        self.observe_locked(&self.settings())
    }

    pub(crate) fn observe_locked(
        &self,
        settings: &settings_mod::Settings,
    ) -> supervisor::UnitState {
        let unit = supervisor::state(settings);
        let controller = std::fs::read_to_string(super::config_path(self.data_dir()))
            .ok()
            .and_then(|text| {
                text.lines().find_map(|line| {
                    line.strip_prefix("external-controller: 127.0.0.1:")?
                        .trim()
                        .parse()
                        .ok()
                })
            });
        let mut seen = Vec::new();
        let ports = [
            self.ports().map(|p| p.controller),
            controller,
            Some(settings.controller_port),
        ]
        .into_iter()
        .flatten()
        .find_map(|port| {
            if seen.contains(&port) {
                return None;
            }
            seen.push(port);
            supervisor::probe(&unit, port)
        });
        self.publish(ports);
        unit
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
    ///
    /// 只用实际监听的端口（[`Self::active_port`]），
    /// 未确认时不回退到保存值。
    pub fn proxy_url(&self) -> Option<String> {
        self.active_port().map(|port| format!("http://127.0.0.1:{port}"))
    }
}

impl ProxyState {
    /// 开始一个后台任务：返回 `false` 表示已有任务在跑（**不重入**）。
    ///
    /// 重入的后果不是"多下一次"，而是两个线程同时改同一份配置/同一个单元：
    /// 两个 install 同写一个 `.gz.download`（可能装上半截文件）、start 与
    /// refresh 同时 `systemctl start`（transient 单元名相同，后一个会顶掉
    /// 前一个进程），而"谁先 finish"决定最终状态。所以入口处就要挡住。
    pub(crate) fn begin_task(&self, kind: &str) -> bool {
        let mut snapshot = self
            .task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if snapshot.state == InstallState::Running {
            return false;
        }
        *snapshot = TaskSnapshot::running(kind, now_ms());
        drop(snapshot);
        if let Ok(mut track) = self.install_track.lock() {
            track.last_emit = Instant::now();
            track.last_bytes = 0;
            track.rate = 0.0;
        }
        true
    }

    /// 报一个阶段（通用入口）。
    ///
    /// `detail` 是**给用户看的细粒度线索**，由调用方组织（如「已试 3/7 节点」）；
    /// `percent` 只在真能算出来时给，`None` 表示"进度不可测"而不是"0%"。
    pub(crate) fn update_task(
        &self,
        step: &str,
        label: &str,
        detail: Option<String>,
        percent: Option<f64>,
    ) {
        let mut snapshot = self
            .task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 任务已结束（被 err 收尾）后到达的阶段一律丢弃：picker 的回调可能在
        // 外层已经判定失败之后才跑完，写进去会让面板看到"失败的任务还在动"。
        if snapshot.state != InstallState::Running {
            return;
        }
        snapshot.step = step.to_string();
        snapshot.label = label.to_string();
        snapshot.detail = detail;
        snapshot.percent = percent;
        // 非下载阶段没有瞬时速率可言。
        snapshot.bytes_per_sec = None;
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
            .task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if snapshot.state != InstallState::Running {
            return;
        }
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
            .task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if snapshot.state != InstallState::Running {
            return;
        }
        snapshot.step = "download".to_string();
        snapshot.label = "下载二进制".to_string();
        snapshot.downloaded = downloaded;
        snapshot.total = total;
        snapshot.percent = total
            .filter(|total| *total > 0)
            .map(|total| (downloaded as f64 / total as f64 * 100.0).clamp(0.0, 100.0));
        snapshot.bytes_per_sec = Some(rate);
    }

    /// 任务成功：记下结果，状态转 `Done`。
    pub(crate) fn finish_task_ok(&self, label: &str, result: Option<Value>) {
        let mut snapshot = self
            .task
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot.state = InstallState::Done;
        snapshot.step = "done".to_string();
        snapshot.label = label.to_string();
        snapshot.finished_ms = Some(now_ms());
        snapshot.bytes_per_sec = None;
        snapshot.percent = Some(100.0);
        snapshot.result = result;
        snapshot.error = None;
        snapshot.detail = None;
    }

    /// 任务失败：原因同时写进 `last_error`（「上次错误」那一行也看得到）。
    pub(crate) fn finish_task_err(&self, error: String) {
        {
            let mut snapshot = self
                .task
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            snapshot.state = InstallState::Failed;
            snapshot.step = "failed".to_string();
            snapshot.label = "失败".to_string();
            snapshot.finished_ms = Some(now_ms());
            snapshot.bytes_per_sec = None;
            snapshot.error = Some(error.clone());
            snapshot.detail = None;
        }
        self.set_error(Some(error));
    }

    /// 当前任务快照（面板查询）。
    pub(crate) fn task_snapshot(&self) -> Value {
        self.task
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
        let unit = self.state.poll();
        let binary_path = settings.effective_binary_path(&self.state.data_dir);
        let binary_present = binary_path.exists();

        // 控制口可用时顺手读一下当前节点与成员数；读不到不是错误
        // （代理没起时这两个字段就是"未知"）。
        let (current_node, member_count) = if let Ok(live) = self.state.live_settings() {
            let client = reqwest::blocking::Client::builder().no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .ok();
            match client {
                Some(client) => {
                    let base = format!("http://127.0.0.1:{}", live.controller_port);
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
            // 后台任务进度（所有长操作都经这里查询，见 [`TaskSnapshot`]）。
            "task": self.state.task_snapshot(),
            "proxy_url": self.state.proxy_url(),
            "configured_proxy_url": settings.proxy_url(),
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

    /// 停代理（保持**同步**：`systemctl stop` 是秒级，不需要进任务槽——
    /// 进槽反而会让"用户想立刻中断一个跑偏的启动"被自己的互斥挡住）。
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
                if !self.state.begin_task("install") {
                    return Ok(busy_payload());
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
                            state.finish_task_ok(
                                "已安装",
                                Some(json!({ "path": path.to_string_lossy() })),
                            );
                        }
                        Err(error) => {
                            tracing::warn!(%error, "mihomo 二进制安装失败");
                            state.finish_task_err(error);
                        }
                    }
                });
                Ok(started_payload("proxy.status"))
            }
            // 同步订阅：生成配置（+ 重启已运行的代理 + 可选挑节点）。
            // 最坏 65s + 150s，必须后台化——见 [`TaskSnapshot`] 的耗时表。
            //
            // 用分支体内的 `begin_task` 而不是 match guard：guard 不成立时
            // match 会继续往下走到 `other => Err("没有方法")`，而用户真正需要
            // 知道的是"已有任务在跑"，不是"这个方法不存在"。
            "proxy.refresh" => {
                if !self.state.begin_task("refresh") {
                    return Ok(busy_payload());
                }
                let state = self.state.clone();
                tokio::task::spawn_blocking(move || {
                    let outcome = run_refresh(&state);
                    match outcome {
                        Ok(result) => state.finish_task_ok("订阅已同步", Some(result)),
                        Err(error) => state.finish_task_err(error),
                    }
                });
                Ok(started_payload("proxy.status"))
            }
            // 列节点：一次读 `/proxies`（组条目的 `all`/`now` + 每个节点的
            // 类型与延迟都在里面）。几百毫秒级，保持同步。
            "proxy.nodes" => {
                if !self.state.is_running() {
                    return Err("代理没在运行，先启动它".into());
                }
                let settings = self.state.live_settings()?;
                let group = payload
                    .get("group")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(config::GROUP);
                let nodes = picker::nodes(&settings, group)?;
                Ok(json!({
                    "group": group,
                    "nodes": nodes
                        .iter()
                        .map(|node| json!({
                            "name": node.name,
                            "type": node.kind,
                            "delay_ms": node.delay_ms,
                            // `"current"` 与 `"delay_ms": null` 是两件事：
                            // 后者是"没测过"，不是"不通"。
                            "current": node.current,
                        }))
                        .collect::<Vec<_>>(),
                    "current": nodes
                        .iter()
                        .find(|node| node.current)
                        .map(|node| node.name.clone())
                        .unwrap_or_default(),
                }))
            }
            // 手工选节点：用户点名要哪一个，所以**不挑、不重试**——只切换 +
            // 打一次 trace 确认能出去。切换是毫秒级，trace 最多 10s，同步等
            // 得起（比"发起任务再轮询"更符合点一下就好的直觉）。
            "proxy.select" => {
                if !self.state.is_running() {
                    return Err("代理没在运行，先启动它".into());
                }
                let name = payload
                    .get("name")
                    .and_then(|value| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| "缺少节点名（payload.name）".to_string())?
                    .to_string();
                let group = payload
                    .get("group")
                    .and_then(|value| value.as_str())
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(config::GROUP)
                    .to_string();
                let state = self.state.clone();
                let chosen = name.clone();
                let outcome = blocking(state.clone(), move |_| {
                    let settings = state.live_settings()?;
                    let (loc, ip) = picker::select_node(&settings, &group, &chosen)?;
                    state.set_error(None);
                    Ok(json!({
                        // 手工选择也要记进 `last_pick`：状态页那一行显示的是
                        // "上次挑节点"，而用户刚做的正是这件事——不记的话它会
                        // 一直指着上一次自动挑的那个，看起来像没生效。
                        "node": chosen,
                        "location": loc,
                        "exit_ip": ip,
                        "summary": format!("{chosen} · 落地 {loc} · 出口 {ip}"),
                    }))
                })
                .await?;
                // 记录到 last_pick（放在 blocking 外面：`record_pick` 要
                // `PickOutcome`，而它的字段是给"自动挑选"的报告用的）。
                let node = outcome["node"].as_str().unwrap_or_default().to_string();
                self.state.record_pick(picker::PickOutcome {
                    node,
                    location: outcome["location"].as_str().unwrap_or_default().to_string(),
                    exit_ip: outcome["exit_ip"].as_str().unwrap_or_default().to_string(),
                    probed: 1,
                    elapsed_ms: 0,
                    skipped: Vec::new(),
                });
                Ok(outcome)
            }
            // 挑节点：预算 150s（逐节点切换 + 等连接池重建 + trace），必后台化。
            // 运行态是**前置条件**，在入口同步检查——不能等后台跑起来才发现
            // 代理没起（那样用户会看到一个必然失败的任务在转圈）。
            "proxy.pick" => {
                if !self.state.is_running() {
                    return Err("代理没在运行，先启动它".into());
                }
                if !self.state.begin_task("pick") {
                    return Ok(busy_payload());
                }
                let state = self.state.clone();
                tokio::task::spawn_blocking(move || {
                    let outcome = run_pick(&state);
                    match outcome {
                        Ok(result) => state.finish_task_ok("已挑到节点", Some(result)),
                        Err(error) => state.finish_task_err(error),
                    }
                });
                Ok(started_payload("proxy.status"))
            }
            // 启动：最坏 65s（20s 等控制口 + 45s 等订阅）——必后台化。
            "proxy.start" | "proxy.restart" => {
                let restart = method == "proxy.restart";
                let kind = if restart { "restart" } else { "start" };
                // 前置条件同步检查：没订阅地址时后台跑一遍只会转个圈再报错。
                let settings = self.state.settings();
                if settings.validate().is_err() || !settings.has_subscription() {
                    return Err("还没有填订阅地址（在下方「设置」里填机场给的 Clash 订阅链接并保存）".into());
                }
                if !self.state.begin_task(kind) {
                    return Ok(busy_payload());
                }
                let state = self.state.clone();
                tokio::task::spawn_blocking(move || {
                    let outcome = run_start(&state);
                    match outcome {
                        Ok(()) => state.finish_task_ok(
                            if restart { "已重启" } else { "已启动" },
                            None,
                        ),
                        Err(error) => state.finish_task_err(error),
                    }
                });
                Ok(started_payload("proxy.status"))
            }
            "proxy.stop" => {
                blocking(self.state.clone(), |state| {
                    ProxyService::new(state.clone()).stop()?;
                    Ok(json!({ "stopped": true }))
                })
                .await
            }
            "proxy.probe" => {
                blocking(self.state.clone(), |state| {
                    let settings = state.live_settings()?;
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
    "proxy.nodes",
    "proxy.select",
    "proxy.pick",
    "proxy.start",
    "proxy.stop",
    "proxy.restart",
    "proxy.probe",
];

/// 后台"启动 / 重启"的实体（跑在阻塞线程里）。
fn run_start(state: &Arc<ProxyState>) -> Result<(), String> {
    super::start_proxy_with(state, &mut |step| {
        let (id, label) = match step {
            super::StartStep::WritingConfig => ("write-config", "生成配置"),
            super::StartStep::Spawning => ("spawning", "拉起进程"),
            super::StartStep::WaitingController => ("waiting-controller", "等待控制口就绪"),
            super::StartStep::WaitingSubscription => {
                ("waiting-subscription", "等待订阅节点加载")
            }
        };
        state.update_task(id, label, None, None);
    })?;
    state.set_error(None);
    Ok(())
}

/// 后台"同步订阅"的实体：生成配置 →（在跑则重启）→（可选）挑节点。
fn run_refresh(state: &Arc<ProxyState>) -> Result<Value, String> {
    // `refresh_proxy_with` 的返回值是"是否真的重启了"（配置改了但代理没在跑
    // 时它是 false —— 下次启动自然用新配置）。
    let restarted = super::refresh_proxy_with(state, &mut |step| {
        let (id, label) = match step {
            super::StartStep::WritingConfig => ("write-config", "生成配置"),
            super::StartStep::Spawning => ("spawning", "拉起进程"),
            super::StartStep::WaitingController => ("waiting-controller", "等待控制口就绪"),
            super::StartStep::WaitingSubscription => ("waiting-subscription", "等待订阅节点加载"),
        };
        state.update_task(id, label, None, None);
    })?;
    let bytes = super::config_size(state);

    let settings = state.settings();
    let mut pick_summary = None;
    if settings.pick_after_refresh && restarted {
        let settings = state.live_settings()?;
        match picker::pick_with_progress(
            &settings,
            config::GROUP,
            picker::default_budget(),
            &mut |progress| {
                state.update_task(
                    "picking",
                    "挑节点",
                    Some(format!(
                        "已试 {}/{} 个节点（当前 {}）",
                        progress.probed, progress.total, progress.node
                    )),
                    Some(if progress.total == 0 {
                        0.0
                    } else {
                        progress.probed as f64 / progress.total as f64 * 100.0
                    }),
                );
            },
        ) {
            Ok(outcome) => {
                pick_summary = Some(outcome.summary());
                state.record_pick(outcome);
            }
            Err(error) => {
                // 挑节点失败不该让整个"同步订阅"算失败：配置已经生成、进程
                // 也已经起来了，用户仍然可以手动点「重新挑节点」。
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
}

/// 后台"挑节点"的实体。
fn run_pick(state: &Arc<ProxyState>) -> Result<Value, String> {
    let settings = state.live_settings()?;
    match picker::pick_with_progress(
        &settings,
        config::GROUP,
        picker::default_budget(),
        &mut |progress| {
            state.update_task(
                "picking",
                "挑节点",
                Some(format!(
                    "已试 {}/{} 个节点（当前 {}）",
                    progress.probed, progress.total, progress.node
                )),
                Some(if progress.total == 0 {
                    0.0
                } else {
                    progress.probed as f64 / progress.total as f64 * 100.0
                }),
            );
        },
    ) {
        Ok(outcome) => {
            let summary = outcome.summary();
            let node = outcome.node.clone();
            let location = outcome.location.clone();
            let exit_ip = outcome.exit_ip.clone();
            let probed = outcome.probed;
            state.record_pick(outcome);
            state.set_error(None);
            Ok(json!({
                "summary": summary,
                "node": node,
                "location": location,
                "exit_ip": exit_ip,
                "probed": probed,
            }))
        }
        Err(error) => {
            state.set_error(Some(error.clone()));
            Err(error)
        }
    }
}

/// "已开始"回执：面板拿到后立刻转为轮询，不等结果。
fn started_payload(poll_method: &str) -> Value {
    json!({
        "started": true,
        "poll": poll_method,
        "note": "已在后台执行；进度见状态里的 task 字段",
    })
}

/// "已有任务在跑"回执：不是错误（用户重复点击很正常），但要当场说清楚。
fn busy_payload() -> Value {
    json!({
        "started": false,
        "already_running": true,
        "note": "已有任务在跑，等它结束或先停止代理",
    })
}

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

    /// 任务槽是**跨种类共享**的：启动中不能挑节点（控制口还没通），
    /// 同步订阅中不能装二进制（会重启进程、把正在写的配置顶掉）。
    #[test]
    fn task_slot_is_shared_across_kinds() {
        let state = state();
        assert!(state.begin_task("start"));
        assert_eq!(state.task_snapshot()["kind"], "start");
        assert!(!state.begin_task("pick"), "启动中不该允许挑节点");
        assert!(!state.begin_task("install"), "启动中不该允许装二进制");
        // 槽里仍是启动任务，没被后来的请求顶掉。
        assert_eq!(state.task_snapshot()["kind"], "start");
        state.finish_task_ok("已启动", None);
        assert!(state.begin_task("pick"), "上一个任务结束后应允许新任务");
        assert_eq!(state.task_snapshot()["kind"], "pick");
    }

    /// 任务收尾后到达的进度必须被丢弃。
    ///
    /// 真实场景：`pick` 的外层已经判定失败（例如控制口在读成员时就断了），
    /// 而 picker 里某个节点的回调稍后才跑完——写进去会让面板看到"失败的任务
    /// 还在动"，用户不知道该信哪个。
    #[test]
    fn update_task_is_ignored_after_finish() {
        let state = state();
        state.begin_task("pick");
        state.finish_task_err("控制口无响应".into());
        state.update_task("picking", "挑节点", Some("已试 9/9".into()), Some(100.0));
        let snapshot = state.task_snapshot();
        assert_eq!(snapshot["state"], "failed");
        assert_eq!(snapshot["step"], "failed", "失败后步骤不该被改写");
        assert_eq!(snapshot["detail"], serde_json::Value::Null);
    }

    /// 非下载阶段也要能报 detail —— 面板靠它显示「已试 3/7 节点」这类线索。
    #[test]
    fn update_task_reports_detail_and_percent() {
        let state = state();
        state.begin_task("pick");
        state.update_task("picking", "挑节点", Some("已试 3/7 个节点".into()), Some(42.8));
        let snapshot = state.task_snapshot();
        assert_eq!(snapshot["kind"], "pick");
        assert_eq!(snapshot["step"], "picking");
        assert_eq!(snapshot["label"], "挑节点");
        assert_eq!(snapshot["detail"], "已试 3/7 个节点");
        assert_eq!(snapshot["percent"], 42.8);
        assert_eq!(snapshot["bytes_per_sec"], serde_json::Value::Null, "非下载阶段没有速率");
    }

    #[test]
    fn install_snapshot_starts_idle() {
        let snapshot = state().task_snapshot();
        assert_eq!(snapshot["state"], "idle");
        assert_eq!(snapshot["running"], false);
        assert_eq!(snapshot["percent"], serde_json::Value::Null);
        assert_eq!(snapshot["started_ms"], 0, "没开始过就不该有起点时间");
    }

    #[test]
    fn begin_install_is_not_reentrant() {
        let state = state();
        assert!(state.begin_task("install"));
        assert_eq!(state.task_snapshot()["state"], "running");
        // 第二次必须被挡住：两个线程同写一个 .gz.download 会装上半截文件。
        assert!(!state.begin_task("install"), "并发安装必须被拒绝");
        state.finish_task_ok("已安装", Some(json!({ "path": "/tmp/mihomo" })));
        assert_eq!(state.task_snapshot()["state"], "done");
        // 结束后可以再装一次（升级路径）。
        assert!(state.begin_task("install"), "上一次已结束，应允许重新开始");
    }

    #[test]
    fn download_progress_reports_percent_and_rate() {
        let state = state();
        state.begin_task("install");
        // 第一帧：total 刚拿到，percent 为 0，必须立刻可见（不能被限频吃掉）。
        state.update_install(binary::InstallStep::Downloading {
            downloaded: 0,
            total: Some(1000),
        });
        let snapshot = state.task_snapshot();
        assert_eq!(snapshot["step"], "download");
        assert_eq!(snapshot["total"], 1000);
        assert_eq!(snapshot["percent"], 0.0);
        assert_eq!(snapshot["running"], true);

        // 收尾：即使距上一帧不到 150ms 也要写——否则 100% 永远显示不出来。
        state.update_install(binary::InstallStep::Downloading {
            downloaded: 1000,
            total: Some(1000),
        });
        let snapshot = state.task_snapshot();
        assert_eq!(snapshot["downloaded"], 1000);
        assert_eq!(snapshot["percent"], 100.0);
    }

    #[test]
    fn phase_switch_keeps_downloaded_bytes() {
        let state = state();
        state.begin_task("install");
        state.update_install(binary::InstallStep::Downloading {
            downloaded: 1000,
            total: Some(1000),
        });
        state.update_install(binary::InstallStep::VerifyingArchive);
        let snapshot = state.task_snapshot();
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
        state.begin_task("install");
        state.finish_task_err("网络不通".into());
        let snapshot = state.task_snapshot();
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
        state.begin_task("install");
        state.finish_task_ok("已安装", Some(json!({ "path": "/tmp/mihomo" })));
        let snapshot = state.task_snapshot();
        assert_eq!(snapshot["state"], "done");
        assert_eq!(snapshot["result"]["path"], "/tmp/mihomo");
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
        assert_eq!(state.active_port(), None);
    }

    /// 运行中改端口：`proxy_url()` 给的是**实际在听**的端口，不是刚存盘的新值。
    /// 改完端口立刻把新 URL 交给 provider，就是让全通道连一个没人监听的端口。
    #[test]
    fn proxy_url_uses_the_port_the_proxy_was_started_with() {
        let state = state();
        state.publish(Some(supervisor::Ports { mixed: 17897, controller: 19097 }));
        // 设置里改成新端口（只是存盘——进程不会换端口）。
        let mut settings = state.settings();
        settings.mixed_port = 27897;
        state.replace_settings(settings);
        assert_eq!(
            echo_defs::proxy::ProxyUrlSource::url(&*state).as_deref(),
            Some("http://127.0.0.1:17897"),
            "运行中必须给实际监听的旧端口"
        );
        // 停止后回落 None（下游走环境变量）。
        state.publish(None);
        assert_eq!(echo_defs::proxy::ProxyUrlSource::url(&*state), None);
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

#[cfg(all(test, target_os = "linux"))]
mod lifecycle_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU16, Ordering};

    fn listen() -> TcpListener {
        TcpListener::bind("127.0.0.1:0").unwrap()
    }

    fn port(socket: &TcpListener) -> u16 {
        socket.local_addr().unwrap().port()
    }

    // 只在测试进程内监听回环随机端口。模拟 /configs 与订阅组接口。
    fn controller(mixed: u16) -> (u16, Arc<AtomicU16>) {
        let socket = listen();
        let address = port(&socket);
        let reported = Arc::new(AtomicU16::new(mixed));
        let value = Arc::downgrade(&reported);
        socket.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            while value.strong_count() != 0 {
                let Ok((mut stream, _)) = socket.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut buf = [0; 1024];
                let _ = stream.read(&mut buf);
                let Some(current) = value.upgrade() else {
                    break;
                };
                let body = format!(
                    r#"{{"mixed-port":{},"all":["fake"]}}"#,
                    current.load(Ordering::Relaxed)
                );
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (address, reported)
    }

    #[test]
    fn adopt_poll_save_restart_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "proxy-lifecycle-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir(&dir).unwrap();
        let old = listen();
        let new = listen();
        let (old_controller, old_report) = controller(port(&old));
        let (new_controller, new_report) = controller(port(&new));
        let mut settings = settings_mod::Settings {
            mixed_port: port(&old),
            controller_port: old_controller,
            subscription_url: "https://example.invalid/sub".into(),
            binary_path: dir.join("fake").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let path = crate::config_path(&dir);
        std::fs::write(&path, crate::config::render(&settings)).unwrap();
        settings.mixed_port = port(&new);
        settings.controller_port = new_controller;
        settings_mod::save(&dir, &settings).unwrap();
        let state = ProxyState::new(dir.clone(), settings_mod::load(&dir).unwrap());
        let service = ProxyService::new(state.clone());
        supervisor::FAKE_PID.set(std::process::id());
        assert!(!crate::ensure_started(&state).unwrap());
        let status = service.status().unwrap();
        assert_eq!(
            status["proxy_url"],
            format!("http://127.0.0.1:{}", port(&old))
        );
        assert_eq!(status["configured_proxy_url"], settings.proxy_url());
        assert_eq!(
            state.live_settings().unwrap().controller_port,
            old_controller
        );
        assert_eq!(old_report.load(Ordering::Relaxed), port(&old));

        let fake = settings.effective_binary_path(&dir);
        std::fs::write(&fake, b"test placeholder").unwrap();
        crate::start_proxy_with(&state, &mut |step| {
            if step == crate::StartStep::WaitingController {
                state.poll();
                assert_eq!(state.proxy_url(), None, "轮询不得提前发布");
            }
        })
        .unwrap();
        let yaml = std::fs::read_to_string(&path).unwrap();
        assert!(yaml.contains(&format!("mixed-port: {}\n", port(&new))));
        assert!(yaml.contains(&format!(
            "external-controller: 127.0.0.1:{new_controller}\n"
        )));
        assert_eq!(state.proxy_url(), Some(settings.proxy_url()));
        drop(new);
        assert!(
            service.status().unwrap()["proxy_url"].is_null(),
            "控制口报出端口但未监听"
        );
        let new = TcpListener::bind(("127.0.0.1", settings.mixed_port)).unwrap();
        new_report.store(0, Ordering::Relaxed);
        assert!(service.status().unwrap()["proxy_url"].is_null());
        assert_eq!(state.proxy_url(), None);
        new_report.store(port(&new), Ordering::Relaxed);
        state.poll();
        assert_eq!(state.active_port(), Some(port(&new)));
        std::fs::remove_file(fake).unwrap();
        assert!(run_start(&state).is_err());
        assert_eq!(state.proxy_url(), None);
        supervisor::FAKE_PID.set(0);
        assert!(service.status().unwrap()["proxy_url"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

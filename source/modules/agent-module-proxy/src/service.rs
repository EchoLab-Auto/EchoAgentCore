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
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use echo_defs::panel_service::PanelService;
use serde_json::{json, Value};

use super::{binary, config, picker, settings as settings_mod, supervisor, MODULE_ID};

/// 服务名（面板按它寻址）。
pub const SERVICE_NAME: &str = "echo-agent.proxy";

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
}

impl ProxyState {
    pub fn new(data_dir: std::path::PathBuf, settings: settings_mod::Settings) -> Arc<Self> {
        Arc::new(Self {
            data_dir,
            settings: RwLock::new(settings),
            running: AtomicBool::new(false),
            last_pick: RwLock::new(None),
            last_error: RwLock::new(None),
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

    fn record_pick(&self, outcome: picker::PickOutcome) {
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
        let settings = self.state.settings();
        settings.validate()?;
        if !settings.has_subscription() {
            return Err("还没有填订阅地址（在「网络代理」里填机场给的 Clash 订阅链接）".into());
        }
        let text = config::render(&settings);
        let path = super::config_path(&self.state.data_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
        }
        // 先写临时文件再换名：写一半被中断不会留下半份配置（半份配置会让
        // 下一次启动报语法错，而真正原因是"上次写坏了"）。
        let temporary = path.with_extension(format!("yaml.part{}", std::process::id()));
        std::fs::write(&temporary, text.as_bytes())
            .map_err(|error| format!("写入 {} 失败：{error}", temporary.display()))?;
        std::fs::rename(&temporary, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            format!("提交 {} 失败：{error}", path.display())
        })?;
        Ok(text.len())
    }

    fn start(&self) -> Result<(), String> {
        let settings = self.state.settings();
        settings.validate()?;
        if !settings.has_subscription() {
            return Err("还没有填订阅地址".into());
        }
        // 配置不存在就先按当前设置生成一份，否则 mihomo 一启动就退出。
        let path = super::config_path(&self.state.data_dir);
        if !path.exists() {
            self.refresh_config()?;
        }
        supervisor::start(&settings, &self.state.data_dir)?;
        supervisor::wait_ready(&settings, Duration::from_secs(20))?;
        self.state.set_running(true);
        // provider 拉订阅是异步的：拿到成员数只是为了让面板立刻有内容可看，
        // 失败不阻断启动（订阅可能暂时拉不到，下次 refresh 会补）。
        let _ = supervisor::wait_provider(&settings, config::GROUP, Duration::from_secs(45));
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        let settings = self.state.settings();
        supervisor::stop(&settings.unit_name)?;
        self.state.set_running(false);
        Ok(())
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
                blocking(self.state.clone(), |state| {
                    let settings = state.settings();
                    let path = binary::install(&settings, state.data_dir())?;
                    Ok(json!({ "path": path.to_string_lossy() }))
                })
                .await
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

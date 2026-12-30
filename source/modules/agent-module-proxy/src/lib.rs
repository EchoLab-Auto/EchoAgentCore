//! 网络代理模块（`echo-agent.proxy`）。
//!
//! # 它解决什么
//!
//! ChatGPT 订阅通道必须出境，而 Core 本身**不该**有一个全局代理：
//! deepseek / kimi / opencode 等通道走国内或直连更快，绕出去只会更慢，有些
//! 国内中转还会因为出口 IP 变化拒绝请求。所以出口代理只服务 OpenAI 那一条。
//!
//! 在此之前这件事靠三样东西维持：一个手写的 systemd 单元、一个从 Clash Verge
//! 复制配置的 shell 脚本、一个用 curl + python 挑节点的脚本。三样都不在仓库里
//! （`git ls-files` 零命中），也没人知道它们什么时候失效——实测失效了两次，
//! 每次的表现都是"ChatGPT 连不上"。
//!
//! 现在它是模块：设置、订阅、配置生成、进程托管、节点挑选全在进程内，
//! 面板能看能改，代理地址经服务键供给 provider。
//!
//! # 它不做什么
//!
//! - **不做全局代理**：生成的配置只有五条 OpenAI 域名规则，其余 `DIRECT`。
//! - **不改系统设置**：不碰 `HTTPS_PROXY`、不碰 Clash Verge 的配置。
//! - **不打转机场协议**：mihomo 自己拉订阅、自己解析（`proxy-providers`），
//!   本模块只声明"要什么"。
//!
//! # 与 provider 的接缝
//!
//! 模块 provide [`echo_defs::proxy::PROXY_URL_SERVICE_KEY`]，值实现
//! [`echo_defs::proxy::ProxyUrlSource`]。组合根把它投影进 `ProviderConfig`，
//! provider 侧的 `chatgpt::auth::proxy_url()` 优先用它、其次环境变量。
//! 于是"代理是谁、在哪、开没开"由本模块回答，provider 不需要知道。
//!
//! # 为什么不用 `[module.config]`
//!
//! 那一段是启动期只读的。本模块的设置几乎每项都要被面板改，所以落在自己的
//! 数据目录（`settings.json`，0600）——订阅地址里带 token，等价于账号凭证。

pub mod binary;
pub mod config;
pub mod picker;
pub mod service;
pub mod settings;
pub mod supervisor;
pub mod watchdog;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use echo_module::{BuiltinModule, ModuleManifest};

/// 模块声明文件——身份、依赖、提供的服务键全在这里（单一真值）。
pub const MANIFEST_TOML: &str = include_str!("../module.toml");

/// 模块 id（`modules.toml` / Panel 模块清单同一口径）。
pub const MODULE_ID: &str = "echo-agent.proxy";

/// 生成的 mihomo 配置文件路径。
pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.yaml")
}

/// 构造模块。
///
/// `data_dir` 来自 `[module.config] data_dir`（缺省见
/// [`settings::default_data_dir`]）——部署形状归部署方，模块只认一个目录。
pub fn module(version: &str) -> Arc<dyn echo_module::Module> {
    use echo_context::ServiceKey;

    // 模块级取消信号：自愈循环要能被停掉（卸载 / 进程退出）。
    // `CancellationToken::clone` 共享同一份状态，所以外层不需要额外持有。
    let shutdown = tokio_util::sync::CancellationToken::new();

    let manifest = ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("agent-module-proxy 的 module.toml 解析失败");
    Arc::new(
        BuiltinModule::new(manifest, move |mctx| {
            let shutdown = shutdown.clone();
            // 数据目录：`[module.config] data_dir` 优先，否则按 XDG 惯例。
            let data_dir = mctx
                .config()
                .get("data_dir")
                .and_then(|value| value.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(settings::default_data_dir);

            let settings = match settings::load(&data_dir) {
                Ok(settings) => settings,
                Err(error) => {
                    // 坏文件不阻断挂载：面板仍能打开代理页并把文件改好。
                    // 但要在日志里说清楚，否则"设置像是丢了"。
                    tracing::warn!(
                        module = MODULE_ID,
                        %error,
                        "代理设置读取失败，按默认值继续（面板可重新保存）"
                    );
                    settings::Settings::default()
                }
            };
            let state = service::ProxyState::new(data_dir.clone(), settings.clone());

            let mut keeps = Vec::new();

            // 1) 把代理地址来源登记进服务表（provider 侧的接缝）。
            //
            // 用 `context().provide` 而不是 `require`：本模块是**提供方**，
            // 不消费别人的服务。没有 ctx（裸注册表单测）时跳过——此时也没人
            // 能查到它，不登记与登记等价。
            if let Some(ctx) = mctx.context() {
                let key = ServiceKey::<Arc<dyn echo_defs::proxy::ProxyUrlSource>>::new(
                    echo_defs::proxy::PROXY_URL_SERVICE_KEY,
                );
                match ctx.provide(&key, state.clone() as Arc<dyn echo_defs::proxy::ProxyUrlSource>) {
                    Ok(disposer) => keeps.push(disposer),
                    Err(error) => tracing::warn!(
                        module = MODULE_ID,
                        %error,
                        "代理地址来源登记失败（另一个模块已占用该键？）"
                    ),
                }
            }

            // 2) 面板服务（宿主没有注册表时不挂——嵌入式部署没有面板）。
            match mctx.service(&echo_defs::panel_service::PANEL_SERVICE_REGISTRAR) {
                Some(registrar) => {
                    match registrar.register(Arc::new(service::ProxyService::new(state.clone()))) {
                        Ok(disposer) => keeps.push(disposer),
                        Err(error) => tracing::warn!(
                            module = MODULE_ID,
                            %error,
                            "面板服务登记失败（方法声明不合法）"
                        ),
                    }
                }
                None => tracing::debug!(
                    module = MODULE_ID,
                    "宿主未提供面板服务注册表；代理控制面不可用（嵌入式部署常见）"
                ),
            }

            // 3) 真实运行态：**同步**探一次。
            //
            // 为什么不能等下面的异步任务：`ProxyState::live` 是个缓存，而
            // 组合根在建 agent 时会问一次 `url()` 把地址注入 `AgentConfig`。
            // 异步自动启动任务不保证在那之前跑完——于是 Core 重启后 运行快照
            // 仍为空，注入进去的是 `None`，登录与 provider 都退化成直连。
            // 实测症状：面板里代理明明 active/running、出口 loc=US，ChatGPT
            // 登录却报 403 地区拒绝。
            //
            // mount 可能在 Tokio 内；阻塞 HTTP 客户端必须在运行时外创建和销毁。
            if settings.has_subscription() {
                let initial = state.clone();
                if std::thread::spawn(move || initial.poll()).join().is_err() {
                    tracing::warn!(module = MODULE_ID, "代理初始探测失败");
                }
                if let Some(url) = state.proxy_url() {
                    tracing::info!(
                        module = MODULE_ID,
                        %url,
                        "代理已在运行（复用现有实例）"
                    );
                }
            }

            // 4) 自动启动。
            //
            // 只做"轻量判断 + 丢后台任务"：mount 是同步的，而启动要下载二进制、
            // 等端口就绪（几十秒）。在 mount 里同步等会让整个 Core 起得极慢。
            if settings.auto_start && settings.has_subscription() {
                // 先 clone 一份给后台任务：外层后面还要用 `state`（自愈循环），
                // 而 `async move` 会把捕获的 Arc 整个搬走。
                let boot = Arc::clone(&state);
                tokio::spawn(async move {
                    let worker = Arc::clone(&boot);
                    let result = tokio::task::spawn_blocking(move || {
                        ensure_started(&worker).map(|started| {
                            if started { "已自动启动" } else { "复用现有单元" }
                        })
                    })
                    .await;
                    match result {
                        Ok(Ok(note)) => tracing::info!(module = MODULE_ID, note, "代理就绪"),
                        Ok(Err(error)) => {
                            tracing::warn!(module = MODULE_ID, %error, "代理自动启动失败");
                            boot.set_error(Some(error));
                        }
                        Err(error) => {
                            tracing::warn!(module = MODULE_ID, %error, "代理启动任务崩溃")
                        }
                    }
                });
            }

            // 5) 后台自愈（2026-11）。
            //
            // 这套机制此前失效两次都是"没人知道它什么时候坏了"：节点停了、
            // 订阅换了命名风格。两者都可以被自动发现并自动修好。
            //
            // 首轮延后 60 秒由 watchdog 自己负责（启动期 auto_start 正在拉
            // 代理，立刻检查只会得到假失败）。
            if settings.auto_heal {
                watchdog::spawn(Arc::clone(&state), shutdown.child_token());
            }

            Ok(keeps)
        }),
    )
}

// ---------------------------------------------------------------------------
// 三个动作：生成配置 / 启动 / 停止
//
// 放在 `lib.rs` 而不是 `service.rs` 的私有方法里，是因为它们有**三个**调用方：
// 面板服务、启动期 auto_start、后台自愈。三处逻辑必须完全一致——不一致的
// 典型症状是"面板点启动能成功，但自动启动总是失败"（少了一步生成配置）。
// ---------------------------------------------------------------------------

/// 按当前设置生成 mihomo 配置。返回写入的字节数。
fn write_config(
    state: &Arc<service::ProxyState>,
    settings: &settings::Settings,
) -> Result<usize, String> {
    settings.validate()?;
    if !settings.has_subscription() {
        return Err("还没有填订阅地址（在「网络代理」里填机场给的 Clash 订阅链接）".into());
    }
    let text = config::render(settings);
    let path = config_path(state.data_dir());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
    }
    // 先写临时文件再换名：写一半被中断不会留下半份配置（半份配置会让下一次
    // 启动报语法错，而真正原因是"上次写坏了"）。
    let temporary = path.with_extension(format!("yaml.part{}", std::process::id()));
    std::fs::write(&temporary, text.as_bytes())
        .map_err(|error| format!("写入 {} 失败：{error}", temporary.display()))?;
    std::fs::rename(&temporary, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("提交 {} 失败：{error}", path.display())
    })?;
    Ok(text.len())
}

/// 启动过程中的阶段（给面板显示"卡在哪一步"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartStep {
    /// 按当前设置重新生成配置。
    WritingConfig,
    /// 拉起 systemd transient 单元。
    Spawning,
    /// 等控制口响应（最坏 20 秒）。
    WaitingController,
    /// 等 mihomo 拉到订阅成员（最坏 45 秒；失败不阻断）。
    WaitingSubscription,
}

/// 当前配置文件的字节数（面板显示"配置 N 字节"用；读不到时 0）。
pub(crate) fn config_size(state: &Arc<service::ProxyState>) -> usize {
    std::fs::metadata(config_path(state.data_dir()))
        .map(|meta| meta.len() as usize)
        .unwrap_or(0)
}

/// 自动启动和自愈在锁内复查，不能因旧轮询结果重启已就绪的进程。
pub(crate) fn ensure_started(state: &Arc<service::ProxyState>) -> Result<bool, String> {
    let _guard = state.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    let settings = state.settings();
    if state.observe_locked(&settings).is_running() {
        return Ok(false);
    }
    launch_locked(state, &settings, &mut |_| {})?;
    Ok(true)
}

/// 启动代理（幂等：内部先 stop）。**阻塞**，调用方放在阻塞线程里跑。
///
/// 最坏 65 秒（20s 等控制口 + 45s 等订阅），远超面板 15 秒的服务超时——
/// 所以面板侧的调用一律走"后台任务 + 轮询进度"，这里的回调就是进度来源。
pub(crate) fn start_proxy_with(
    state: &Arc<service::ProxyState>,
    on_step: &mut dyn FnMut(StartStep),
) -> Result<(), String> {
    let _guard = state.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    launch_locked(state, &state.settings(), on_step)
}

fn launch_locked(
    state: &Arc<service::ProxyState>,
    settings: &settings::Settings,
    on_step: &mut dyn FnMut(StartStep),
) -> Result<(), String> {
    // 同一快照贯穿渲染、拉起和确认；并发保存只影响下一次启动。
    state.publish(None);
    on_step(StartStep::WritingConfig);
    write_config(state, settings)?;
    on_step(StartStep::Spawning);
    supervisor::start(settings, state.data_dir())?;
    on_step(StartStep::WaitingController);
    supervisor::wait_ready(settings, Duration::from_secs(20))?;
    state.publish(Some(supervisor::Ports {
        mixed: settings.mixed_port,
        controller: settings.controller_port,
    }));
    on_step(StartStep::WaitingSubscription);
    let _ = supervisor::wait_provider(settings, config::GROUP, Duration::from_secs(45));
    // 等订阅期间单元可能退出或被 systemd 重拉；订阅为空不算失败，监听消失则算。
    let unit = supervisor::state(settings);
    if !supervisor::probe(&unit, settings.controller_port)
        .is_some_and(|ports| ports.mixed == settings.mixed_port)
    {
        state.publish(None);
        return Err("等待订阅后无法确认代理仍在监听目标端口".into());
    }
    Ok(())
}

/// 停代理（幂等）。
pub(crate) fn stop_proxy(state: &Arc<service::ProxyState>) -> Result<(), String> {
    let _guard = state.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    state.publish(None);
    supervisor::stop(&state.settings())
}

/// 重新生成配置；若代理正在跑，重启它让新配置生效。
///
/// 返回是否真的重启了（配置改了但代理没在跑时，下一次启动自然用新配置）。
pub(crate) fn refresh_proxy(state: &Arc<service::ProxyState>) -> Result<bool, String> {
    refresh_proxy_with(state, &mut |_| {})
}

/// 同 [`refresh_proxy`]，但把启动阶段透传给调用方（面板的进度块）。
pub(crate) fn refresh_proxy_with(
    state: &Arc<service::ProxyState>,
    on_step: &mut dyn FnMut(StartStep),
) -> Result<bool, String> {
    let _guard = state.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
    let settings = state.settings();
    if supervisor::state(&settings).is_running() {
        launch_locked(state, &settings, on_step)?;
        Ok(true)
    } else {
        state.publish(None);
        on_step(StartStep::WritingConfig);
        write_config(state, &settings)?;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `module.toml` 必须能被解析——它是身份的唯一真值，写坏了模块直接挂不上。
    #[test]
    fn manifest_parses() {
        let manifest = ModuleManifest::from_toml(MANIFEST_TOML, "0.0.0-test")
            .expect("module.toml 必须可解析");
        assert_eq!(manifest.id, MODULE_ID);
        assert_eq!(manifest.kind, "networking");
        assert!(manifest.builtin, "本模块编译在 Core 里");
    }

    /// 服务键名是跨 crate 契约：改它等于让消费方查不到。
    #[test]
    fn service_key_is_frozen() {
        assert_eq!(
            echo_defs::proxy::PROXY_URL_SERVICE_KEY,
            "echo-agent.host.proxy"
        );
        assert_eq!(service::SERVICE_NAME, "echo-agent.proxy");
    }

    #[test]
    fn config_path_lives_in_data_dir() {
        assert_eq!(
            config_path(Path::new("/data/proxy")),
            PathBuf::from("/data/proxy/config.yaml")
        );
    }
}

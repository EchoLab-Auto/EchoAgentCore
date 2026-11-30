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

    let manifest = ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("agent-module-proxy 的 module.toml 解析失败");
    Arc::new(
        BuiltinModule::new(manifest, move |mctx| {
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

            // 3) 自动启动。
            //
            // 只做"轻量判断 + 丢后台任务"：mount 是同步的，而启动要下载二进制、
            // 等端口就绪（几十秒）。在 mount 里同步等会让整个 Core 起得极慢。
            if settings.auto_start && settings.has_subscription() {
                tokio::spawn(async move {
                    // 两份 Arc：一份被阻塞闭包拿走，一份留给错误记录。
                    let worker = Arc::clone(&state);
                    let result = tokio::task::spawn_blocking(move || {
                        // 已经在跑（上一轮 Core 退出时代理没死）就不要重启：
                        // 重启会让正在飞的请求失败，而代理本来就在正常工作。
                        let settings = worker.settings();
                        let existing = supervisor::state(&settings.unit_name);
                        if existing.is_running() {
                            worker.set_running(true);
                            return Ok::<&'static str, String>("已被 systemd 拉起，复用现有实例");
                        }
                        start_in_background(&worker)?;
                        let _ = supervisor::wait_provider(
                            &settings,
                            config::GROUP,
                            Duration::from_secs(45),
                        );
                        Ok("已自动启动")
                    })
                    .await;
                    match result {
                        Ok(Ok(note)) => tracing::info!(module = MODULE_ID, note, "代理就绪"),
                        Ok(Err(error)) => {
                            tracing::warn!(module = MODULE_ID, %error, "代理自动启动失败");
                            state.set_error(Some(error));
                        }
                        Err(error) => {
                            tracing::warn!(module = MODULE_ID, %error, "代理启动任务崩溃")
                        }
                    }
                });
            }

            Ok(keeps)
        }),
    )
}

/// 后台自动启动的最小实现（不碰面板服务的错误记录路径）。
fn start_in_background(state: &Arc<service::ProxyState>) -> Result<(), String> {
    let settings = state.settings();
    settings.validate()?;
    let path = config_path(state.data_dir());
    if !path.exists() {
        let text = config::render(&settings);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
        }
        std::fs::write(&path, text.as_bytes())
            .map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
    }
    supervisor::start(&settings, state.data_dir())?;
    supervisor::wait_ready(&settings, Duration::from_secs(20))?;
    state.set_running(true);
    Ok(())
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

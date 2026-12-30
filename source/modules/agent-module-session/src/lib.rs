//! # agent-module-session — 会话子系统模块（解耦计划 S6）
//!
//! 事件溯源 trunk 的**实现归属**：append-only 事件日志、按会话投影、持久化、
//! 归档轮转、压缩编排与显示历史回填。
//!
//! ## 为什么它现在是模块而不是宿主的 `session/` 模块
//!
//! 此前这 2268 行住在 `echo-agent/src/session/`：`TrunkStore` 与 `Agent` 同
//! 一个 crate，于是"会话怎么存"和"agent 怎么跑 turn"共用一次编译、一次发布，
//! 也无法在面板的模块清单里表达"这一份部署有没有会话子系统"。
//!
//! 现在按其它模块（`-loop` / `-management` / `-workspace`）的同一形态外置：
//!
//! ```text
//!   echo-agent（宿主） ──依赖──► agent-module-session（本 crate）
//!                                     │
//!                                     ├─ TrunkStore（事件日志 + 投影 + 持久化）
//!                                     ├─ catalog 里的一行 manifest
//!                                     └─ ServiceKey "echo-agent.session.factory"
//! ```
//!
//! **词汇不上移**：`SessionEvent` / `EventLog` / `derive_messages` 仍在
//! `echo-session`（机制层，谁都能 `use`，没有行为归属）；本 crate 只拥有
//! **实例与其生命周期**。这与 `agent-module-loop` 用 `echo-session` 的词汇、
//! 但自己 provide `loop` 服务是同一分工。
//!
//! ## 宿主拿什么
//!
//! 宿主不再自己 `TrunkStore::new`，而是解析 [`SESSION_FACTORY`] 服务：
//!
//! ```ignore
//! let factory = ctx.resolve(SESSION_FACTORY.name()).ok_or("会话模块未挂载")?;
//! let trunk = factory.create(config.effective_memory_limit_tokens());
//! ```
//!
//! 好处是**卸载即失效**：没有会话模块，就造不出 trunk，而不是静默退化成
//! "没有记忆也能跑"的半残状态（fail-closed，与 `MissingService` 同口径）。
//!
//! ## 依赖纪律
//!
//! 只依赖词汇层（`echo-defs` / `agent-module-management` / `echo-session`）与模块机制
//! （`echo-module` / `echo-context`）——**不依赖 `echo-agent`，也不依赖任何
//! 其它模块**（`scripts/deps-policy.txt` 第 4 条的门禁会拦）。
//!
//! 显示历史派生（`store::history`）与实时投影（`agent-module-management` 的
//! `timeline`）共用的一批文本工具，已下沉到 `agent-module-management::timeline_text`
//! ——共用逻辑的下沉方向永远是"往共同的下游"，不是模块互相 `use`。

use std::path::PathBuf;
use std::sync::Arc;

use echo_context::ServiceKey;
use echo_module::{BuiltinModule, Module, ModuleManifest};

pub mod commands;
pub mod store;

pub mod panel_service;

pub use commands::{SessionCommandHandler, SessionCommandHost};
pub use store::archives::ArchiveCacheBudget;
pub use store::{PersistLoadError, TrunkStore};

/// 模块声明文件——身份、依赖、提供的服务键全在这里（单一真值）。
pub const MANIFEST_TOML: &str = include_str!("../module.toml");

/// 模块 id（`core.toml` 的 `enabled_modules` / 面板清单同一口径）。
pub const MODULE_ID: &str = "echo-agent.session";

/// 会话工厂的服务键（宿主按此解析；其它模块一般不直接用它）。
pub const SESSION_FACTORY_SERVICE: &str = "echo-agent.session.factory";

/// 按部署规格造一个 trunk。
///
/// 为什么是工厂而不是单例：**每个 persona 一份独立上下文**（多人格并存时
/// 各有自己的事件日志与 token 预算）。单例服务会让所有人格共享一份 trunk，
/// 那是 2026-09 多会话改造之前的行为。
pub trait SessionFactory: Send + Sync {
    /// 造一个 trunk。
    ///
    /// `memory_limit_tokens` 是该 persona 的模型上下文预算（`core.toml` 的
    /// `[agent]` / `[agent.teams.<id>]`）；`persist_path` 为 `None` 时是纯内存
    /// 实例（测试 / 嵌入式用法）。
    fn create(&self, memory_limit_tokens: usize, persist_path: Option<PathBuf>) -> TrunkStore;
}

/// 默认实现：直接构造 [`TrunkStore`]。
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultSessionFactory;

impl SessionFactory for DefaultSessionFactory {
    fn create(&self, memory_limit_tokens: usize, persist_path: Option<PathBuf>) -> TrunkStore {
        ArchiveCacheBudget::default().create(memory_limit_tokens, persist_path)
    }
}

impl SessionFactory for ArchiveCacheBudget {
    fn create(&self, memory_limit_tokens: usize, persist_path: Option<PathBuf>) -> TrunkStore {
        let trunk = TrunkStore::with_archive_budget(memory_limit_tokens, self.clone());
        if let Some(path) = persist_path {
            trunk.set_persist_path(path);
        }
        trunk
    }
}

/// 会话写命令域的宿主接缝服务键（`echo-agent.host.session_commands`）。
pub const SESSION_COMMAND_HOST_SERVICE: &str = "echo-agent.host.session_commands";

/// 会话写命令域的宿主接缝键（`mount` 时绑定，`handle` 时取用）。
pub static SESSION_COMMAND_HOST_KEY: echo_context::ServiceKey<Arc<dyn SessionCommandHost>> =
    echo_context::ServiceKey::new(SESSION_COMMAND_HOST_SERVICE);

/// 会话工厂的强类型键。
pub fn factory_key() -> ServiceKey<Arc<dyn SessionFactory>> {
    ServiceKey::new(SESSION_FACTORY_SERVICE)
}

/// 构造本模块（catalog 用）。
///
/// mount 只做一件事：把工厂 provide 进 `Ctx`，返回撤销句柄。**不加载任何
/// 会话**——trunk 由宿主在构造 persona 时按需 create（部署里可能一个 persona
/// 都不启用，提前加载只会制造空文件）。
pub fn module(version: &str) -> Arc<dyn Module> {
    use echo_module::ServiceSlot;

    let manifest = ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("agent-module-session 的 module.toml 解析失败");
    // 命令域要的宿主接缝：mount 时绑定（宿主在装配期填），处理命令时取用。
    let command_host = ServiceSlot::<Arc<dyn SessionCommandHost>>::new();
    let (bind_host, serve_host) = (command_host.clone(), command_host.clone());
    // 命令域与面板服务要**同一份**接缝：两个使用者各持一个 clone，来源相同
    // 才不会出现"命令能跑、服务说未挂载"的错位。
    let serve_host_for_service = command_host.clone();
    Arc::new(
        BuiltinModule::new(manifest, move |mctx| {
            let Some(ctx) = &mctx.ctx else {
                return Err(echo_module::ModuleMountError::Mount(
                    "会话模块 mount 缺 Ctx（裸注册表：没有服务定位器可注册）".into(),
                ));
            };
            let factory: Arc<dyn SessionFactory> = Arc::new(DefaultSessionFactory);
            let keep_factory = ctx
                .provide(&factory_key(), factory)
                .map_err(|error| echo_module::ModuleMountError::Mount(error.to_string()))?;
            // 接缝是**可选**的：嵌入式部署（无 Agent）照样挂载，只是命令域
            // 无人认领 → 命令泵会回落到宿主兜底分支并明确报错。
            let keep_host = bind_host.bind(mctx, &SESSION_COMMAND_HOST_KEY)?;
            // 面板服务（2026-11）：把会话列表登记成 `echo-agent.sessions`。
            //
            // **注册表也是可选的**：嵌入式部署没有宿主注册表，这时不挂服务
            // （面板本来也不会连过来）。这里只 warn 不 fail——面板服务是
            // 附加能力，缺了不该让整个会话模块挂不上（那会连聊天一起停）。
            let catalog = panel_service::SessionCatalog::new(serve_host_for_service.clone());
            let keep_catalog = match mctx.service(&echo_defs::panel_service::PANEL_SERVICE_REGISTRAR)
            {
                Some(registrar) => match registrar.register(Arc::new(catalog)) {
                    Ok(disposer) => Some(disposer),
                    Err(error) => {
                        tracing::warn!(
                            module = MODULE_ID,
                            %error,
                            "面板服务登记失败（服务名/方法声明不合法）"
                        );
                        None
                    }
                },
                None => {
                    tracing::debug!(
                        module = MODULE_ID,
                        "宿主未提供面板服务注册表；会话列表服务不可用（嵌入式部署常见）"
                    );
                    None
                }
            };
            let mut keeps = vec![keep_factory, keep_host];
            keeps.extend(keep_catalog);
            Ok(keeps)
        })
        // 接缝是可选注入：宿主没绑也能挂（命令落兜底分支）。
        .with_commands(commands::COMMANDS)
        .with_command_handler_async(move |name, payload| {
            let serve_host = serve_host.clone();
            Box::pin(async move {
                let Some(host) = serve_host.get() else {
                    return Err(format!(
                        "命令 {name} 到 {MODULE_ID} 时模块尚未挂载（会话命令接缝未绑定）"
                    ));
                };
                commands::SessionCommandHandler::new(host)
                    .handle(&name, payload)
                    .await
                    .unwrap_or_else(|| Err(format!("命令 {name} 不属于会话命令域")))
            })
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_id_is_frozen_configuration_contract() {
        // 用户配置里写的就是这个字面量；改动即破坏 enabled_modules 兼容。
        assert_eq!(MODULE_ID, "echo-agent.session");
    }

    #[test]
    fn manifest_declares_session_kind() {
        let module = module("9.9.9");
        let manifest = module.manifest();
        assert_eq!(manifest.id, MODULE_ID);
        assert_eq!(manifest.kind, "session");
        assert_eq!(manifest.version, "9.9.9");
        assert!(manifest.builtin);
    }

    /// mount 的副作用：工厂 + 命令域接缝，两条都可撤销。
    ///
    /// 接缝是**硬依赖**（`Inject::required`）：宿主没注册它时挂载失败，而不是
    /// 静默得到一堆没人认领的命令。所以这里要先把替身注册进 `Ctx`。
    #[test]
    fn mount_provides_the_factory_and_rolls_back_on_unmount() {
        let ctx = Arc::new(echo_context::Ctx::default());
        let keep = ctx
            .provide(
                &SESSION_COMMAND_HOST_KEY,
                Arc::new(StubHost) as Arc<dyn SessionCommandHost>,
            )
            .expect("替身注册");
        let mctx = echo_module::MountContext::new().with_ctx(Arc::clone(&ctx));
        let module = module("0.1.0");
        let disposers = module.mount(&mctx).expect("mount ok");
        assert_eq!(disposers.len(), 2, "工厂 + 命令接缝");
        assert!(
            ctx.service(&factory_key()).is_some(),
            "mount 后工厂必须可取"
        );
        module.unmount().expect("unmount ok");
        drop(keep);
    }

    /// 命令域的最小宿主替身（本模块只验证挂载/撤销，不跑命令）。
    struct StubHost;

    impl SessionCommandHost for StubHost {
        fn bind_target(
            self: Arc<Self>,
            _team_id: Option<&str>,
        ) -> Result<Arc<dyn SessionCommandHost>, String> {
            Ok(self)
        }

        fn self_team_id(&self) -> Option<String> {
            None
        }
        fn resolve_trunk(&self, _team_id: &str) -> Option<Arc<TrunkStore>> {
            None
        }
        fn trunk(&self) -> Arc<TrunkStore> {
            Arc::new(TrunkStore::new(1000))
        }
        fn forget_session_provider(&self, _session_id: &str) {}
        fn quiesce_session<'a>(
            &'a self,
            _team_id: Option<&'a str>,
            _session_id: &'a str,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Box<dyn Send>, String>> + Send + 'a>,
        > {
            Box::pin(async { Ok(Box::new(()) as Box<dyn Send>) })
        }
        fn emit(&self, _event: agent_module_management::protocol::BackendEvent) {}
        fn emit_context_snapshot<'a>(
            &'a self,
            _session_id: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
            Box::pin(async {})
        }
        fn compact<'a>(
            &'a self,
            _team_id: Option<String>,
            _session_id: &'a str,
            _keep_recent: usize,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
        {
            Box::pin(async { Ok(String::new()) })
        }
        fn sessions_snapshot<'a>(
            &'a self,
            _team_id: Option<String>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<
                            Vec<agent_module_management::protocol::SessionInfo>,
                            String,
                        >,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[test]
    fn factory_creates_independent_trunks() {
        let factory = DefaultSessionFactory;
        let a = factory.create(1000, None);
        let b = factory.create(2000, None);
        a.append_event(echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                content: "a".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some("s-a".into()),
            },
        ));
        assert_eq!(a.event_log().len(), 1);
        assert_eq!(b.event_log().len(), 0, "两个人格不共享日志");
    }
}

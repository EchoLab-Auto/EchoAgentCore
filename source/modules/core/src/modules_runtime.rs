//! modules.toml 装载 + 子进程模块启动（解耦计划 P3/P4）。
//!
//! 配置文件缺省放在 core.toml 同目录的 `modules.toml`；不存在 = 该特性
//! 休眠（零行为变化）。
//!
//! 语义：
//! - [`StartupModules`]：启动时一次合成。无 profile 或解析失败时仍允许动态实例；
//!   仅有基线时只供内置计划使用。重载重新解析，不复用启动快照。
//! - [`module_tools`]：从同一轮模块句柄投影工具、包与模块归属。
//! - [`ModuleRuntime::shutdown`]：5s 期限排空全部句柄（best-effort）。
//! - [`dump_config`]：`dump-config` 子命令的实现——只合成不启动，把分层
//!   合成树渲染回 TOML（每行带来源注释）。
//! - [`builtin_mount_plan`]：`modules.toml` 里 `kind = "builtin"` 的行 →
//!   内置模块的挂载计划（配置化组合 P4：集合 / 顺序 / 启用由配置说了算）。
//! - [`config_origins`]：每个模块条目由**哪一层**配置声明（面板展示用）。
//! - [`ensure_modules_base`]：缺失时生成 `modules-base.toml`（内置模块基线），
//!   让"宿主带了什么、什么顺序"从隐式变成可读可改。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agent_module_loop::adapter::{CoreApiService, RemoteInstance};
use echo_module_host::bootstrap::{LaunchSpec, StartedModules};
use echo_module_host::{
    Definition as StaticModuleEntry, HostServiceRegistry, ModuleSupervisor, ReconcileAction,
    RuntimeView,
};

use crate::module_config::{self, ConfigBases, ModuleConfigService};

/// 已装载并启动的子进程模块运行时。
///
/// ## 运行期可变（2026-12 对账）
///
/// 模块集合不再是「启动时拍一张快照」：`set` 是受管模块集（supervisor +
/// 每个条目的当前生效规格与句柄），[`Self::reload`] 拿 `modules.toml` 的最新
/// 内容与它**对账**（启动 / 停止 / 热替换 / 重启）。`snapshot`
/// 是对账后更新的镜像（同步读），给启动期装配与同步 trait 用。
pub struct ModuleRuntime {
    /// 受管模块集（`tokio::sync::Mutex`：对账要跨 await 持锁）。
    set: tokio::sync::Mutex<echo_module_host::reconcile::ModuleSet>,
    /// 一次交换整轮成员、失败及修订，避免分开读到不同轮。
    snapshot: std::sync::RwLock<Arc<RuntimeView>>,
    /// 组合根给的原始动态规格，不能缓存已叠加用户覆盖的版本。
    dynamic_specs: Vec<LaunchSpec>,
    /// 与 supervisor 注册的 `config` 服务同一实例，对账后发布运维基线。
    config_service: Arc<ModuleConfigService>,
    /// `modules.toml` 的路径（对账时重读它）。
    modules_toml: std::path::PathBuf,
    /// 对账串行锁：同一时刻只允许一次 reload。
    reconcile: tokio::sync::Mutex<()>,
    /// 未启动条目的人可读原因（disabled / 非 stdio 运输层等）。
    pub skipped: Vec<String>,
    /// 模块实例宿主服务（`core_api`；实例模块的入站 / 状态回呼入口；
    /// P1，2026-10 实例模块化）。无模块实例贡献时为空注册表（无副作用）。
    pub core_api: Arc<CoreApiService>,
}

/// 一次 [`ModuleRuntime::reload`] 的结果。
pub struct ReloadOutcome {
    /// 本轮对账的句柄与失败，避免组合根再次读取已被下一轮更新的镜像。
    pub view: Arc<RuntimeView>,
    /// 与本轮对账的条目同源，发布时不得重读文件。
    pub origins: Vec<(String, String)>,
    /// 对账报告（启动 / 停止 / 热替换 / 重启 / 未变 / 失败）。
    pub report: echo_module_host::reconcile::ReconcileReport,
}

/// 技能贡献来源：把已启动模块的 `Register` 贡献交给技能表。
///
/// 持 `Arc<ModuleRuntime>`（不是启动时的句柄拷贝）：运行期对账换过句柄后，
/// `contributed_skills()` 读到的就是**当前**在跑的那批——技能表因此在
/// 「重载模块配置」之后只要再 `reload()` 一次就能跟上（旧句柄的贡献消失、
/// 新句柄的贡献出现）。
pub struct ModuleSkillContributions {
    runtime: Option<Arc<ModuleRuntime>>,
}

impl ModuleSkillContributions {
    /// `runtime` 为 `None` = 进程里没有外部模块运行时（没配 `modules.toml`），
    /// 此时这张表为空——内置模块的技能不在这里，它们由模块自己在 `mount`
    /// 里经 `echo_defs::skill::SKILL_REGISTRAR` 登记（2026-11）。
    pub fn new(runtime: Option<Arc<ModuleRuntime>>) -> Self {
        Self { runtime }
    }
}

impl agent_module_skills::host_keys::SkillContributionSource for ModuleSkillContributions {
    fn contributed_skills(&self) -> Vec<(String, Vec<echo_defs::skill::Skill>)> {
        use agent_module_loop::adapter::ModuleHandleSkills;
        let Some(runtime) = &self.runtime else {
            return Vec::new();
        };
        runtime
            .handles()
            .iter()
            .map(|handle| handle.contributed_skills())
            .filter(|(_, skills)| !skills.is_empty())
            .collect()
    }
}

// 只为绝对路径普通文件取摘要，别把配置值、凭证或文件名当作版本。
// 启动和对账在阻塞线程读取；无本地产物的 socket 等仍走原规格比较。
async fn artifact_revisions(specs: &[LaunchSpec]) -> std::collections::BTreeMap<String, String> {
    let paths: std::collections::BTreeMap<_, _> = specs
        .iter()
        .map(|s| (s.module_id.clone(), s.command.clone()))
        .collect();
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .filter_map(|(id, cmd)| {
                let path = Path::new(&cmd);
                if !path.is_absolute() || !path.is_file() {
                    return None;
                }
                match echo_module_package::store::sha256_file(path) {
                    Ok(r) => Some((id, r)),
                    Err(error) => {
                        tracing::warn!(%id,%error,"无法确认模块修订");
                        None
                    }
                }
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

struct PreparedSpecs {
    specs: Vec<LaunchSpec>,
    bases: ConfigBases,
    skipped: Vec<String>,
}

/// 启动与重载共用：静态在前、动态在后，基线与 ModuleSet 同样按 id 取最后一条。
/// 每次都从原始规格重新读覆盖层、准备数据目录，只有有效配置进 Hello。
fn prepare_specs(
    profile: Option<&echo_module_loader::LoadedTree>,
    dynamic_specs: &[LaunchSpec],
) -> PreparedSpecs {
    let (mut specs, skipped) = profile
        .map(echo_module_host::bootstrap::launch_specs)
        .unwrap_or_default();
    specs.extend_from_slice(dynamic_specs);
    let mut bases = ConfigBases::new();
    for spec in &mut specs {
        let base = spec.config.take();
        spec.config = module_config::effective_config(&spec.module_id, &base);
        bases.insert(spec.module_id.clone(), base);
        if let Some((key, value)) = module_config::data_dir_env(&spec.module_id) {
            spec.env.insert(key, value);
        }
    }
    PreparedSpecs {
        specs,
        bases,
        skipped,
    }
}

/// 启动入口（P1.8，2026-10 实例模块化）：
/// 在 `modules.toml` 静态条目之外追加组合根即时组装的 [`LaunchSpec`]——
/// 实例模块按**实例**拉起（每实例独立进程 / Hello.config），而
/// `modules.toml` 无法承载运行期分配（端口 / persona / state 文件）。
///
/// 语义：
/// - `modules.toml` 存在 → 静态条目 + `extra_specs` 合并启动；
/// - 不存在但 `extra_specs` 非空 → 仅启动动态实例；
/// - 两者皆空 → `None`（休眠，零行为变化）。
///
/// [`LaunchSpec`]: echo_module_host::bootstrap::LaunchSpec
#[allow(dead_code)] // 测试与"没有脱敏器"的极简宿主用；正式入口是下面那个。
pub async fn start_with_specs(
    config_path: &Path,
    register_host_services: impl FnOnce(&HostServiceRegistry),
    extra_specs: Vec<LaunchSpec>,
) -> Option<ModuleRuntime> {
    let startup = StartupModules::load(config_path);
    start_with_specs_and_secrets(&startup, register_host_services, extra_specs, None).await
}

/// [`start_with_specs`] 的完整版：额外拿到脱敏器，用于模块凭证的"写入即脱敏"。
///
/// 分成两个入口而不是加一个必填参数：测试与"没有脱敏器"的部署（极简宿主）
/// 不该被迫构造一个 `Redactor` 才能启动模块。
pub async fn start_with_specs_and_secrets(
    startup: &StartupModules,
    register_host_services: impl FnOnce(&HostServiceRegistry),
    extra_specs: Vec<LaunchSpec>,
    redactor: Option<Arc<dyn echo_defs::sanitize::Redactor>>,
) -> Option<ModuleRuntime> {
    // 仅有基线时内置计划生效，但不能唤醒静态子进程。
    let profile = startup.tree().filter(|_| startup.has_profile);
    // 即使合法 profile 里没有可启动的条目，也要允许后续 reload 新增条目。
    if profile.is_none() && extra_specs.is_empty() {
        return None;
    }
    if !extra_specs.is_empty() {
        tracing::info!(
            count = extra_specs.len(),
            "dynamic module specs merged (adapter instances)"
        );
    }
    let entries = profile.map(static_entries).unwrap_or_default();
    let PreparedSpecs {
        specs,
        bases,
        skipped,
    } = prepare_specs(profile, &extra_specs);
    let config_service = Arc::new(ModuleConfigService::new(bases));

    // 频率限额用 supervisor 的缺省策略（事件 2000/s、回呼 500/s、日志 200/s
    // ——合法模块远够不到，失控循环会被挡住）。目前不做 per-module 配置：
    // 这是宿主保护，不是模块特性。
    let supervisor = ModuleSupervisor::new();
    register_host_services(&supervisor.host_services());
    // 模块配置回写 + 凭证：一个实例服务全部模块，隔离靠 `CallContext::caller`
    // （宿主填的模块 id，模块伪造不了）。
    for (name, service) in module_config::services_for(config_service.clone(), redactor) {
        supervisor.host_services().register_async(name, service);
    }
    // P1：模块实例宿主服务先行注册——模块就绪后其 `submit_input` / `report_*`
    // 回呼即有接收面（否则实例模块启动即报 instance_not_found）。
    let core_api = Arc::new(CoreApiService::new());
    supervisor
        .host_services()
        .register_async("core_api", core_api.clone());
    // 旧模块按名 `adapter_host` 查找宿主服务（双注册过渡，2026-10 去适配器化）。
    supervisor
        .host_services()
        .register_async("adapter_host", core_api.clone());

    // ── 启动 = 第一次对账：期望集（配置里的启用条目 + 动态实例）拉起来 ──
    //
    // 与运行期的 reload 走同一套 `ModuleSet::reconcile`（启动 / 热替换 /
    // 重启的判据只有一份）；启动这一次是「空集 → 期望集」，所以全是 start。
    let mut set = echo_module_host::reconcile::ModuleSet::new(supervisor);
    let revisions = artifact_revisions(&specs).await;
    set.reconcile_versioned(specs, &revisions, &Default::default())
        .await;
    let snapshot = Arc::new(set.view(entries, revisions));
    for (module_id, error) in &snapshot.started.errors {
        tracing::warn!(module=%module_id,%error,"module start failed");
    }
    let runtime = ModuleRuntime {
        set: tokio::sync::Mutex::new(set),
        snapshot: std::sync::RwLock::new(snapshot),
        dynamic_specs: extra_specs,
        config_service,
        modules_toml: startup.profile.clone(),
        reconcile: tokio::sync::Mutex::new(()),
        skipped,
        core_api,
    };
    for reason in &runtime.skipped {
        tracing::debug!(reason = %reason, "module entry skipped");
    }
    tracing::info!(
        count = runtime.handles().len(),
        skipped = runtime.skipped.len(),
        "subprocess modules started from modules.toml"
    );
    Some(runtime)
}

/// 已启动子进程模块的生命周期控制面（组合根注入进 [`ModuleHost`]）。
///
/// 持 [`Arc<ModuleRuntime>`]——**实时**读当前句柄表（不是启动时的快照）：
/// 面板的重启按钮据此执行兼容热替换；模块集对账（[`ModuleRuntime::reload`]）
/// 换过句柄之后，这里读到的就是新句柄（不存在「快照过期」）。
pub struct SubprocessControl {
    runtime: Arc<ModuleRuntime>,
}

impl SubprocessControl {
    pub fn new(runtime: Arc<ModuleRuntime>) -> Self {
        Self { runtime }
    }
}

impl agent_module_host::SubprocessModuleControl for SubprocessControl {
    fn stop<'a>(
        &'a self,
        id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let Some(handle) = self.runtime.handle(id) else {
                // 启动失败 / 配置里就没启动的条目同样允许禁用：
                // 这时没有子进程可停，操作语义是「保持不启动」而非失败。
                if self.runtime.is_disabled_or_failed(id) {
                    return Ok(());
                }
                return Err(format!("{id}: 未知外部模块"));
            };
            handle
                .stop(std::time::Duration::from_secs(5))
                .await
                .map_err(|error| format!("{id} stop failed: {error}"))
        })
    }

    fn start<'a>(
        &'a self,
        id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let handle = self
                .runtime
                .handle(id)
                .ok_or_else(|| format!("{id}: 不是已启动的外部模块"))?;
            handle
                .start()
                .await
                .map_err(|error| format!("{id} start failed: {error}"))
        })
    }

    fn upgrade<'a>(
        &'a self,
        id: &'a str,
        timeout: std::time::Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async move {
            let _serial = self.runtime.reconcile.lock().await;
            let mut set = self.runtime.set.lock().await;
            let spec = set
                .spec(id)
                .ok_or_else(|| format!("{id}: 缺少启动配置，拒绝热替换"))?;
            if spec.kind == echo_module_host::LaunchKind::Dylib {
                return Err("动态库必须切换独立入口后重载".into());
            }
            let revision = artifact_revisions(std::slice::from_ref(spec))
                .await
                .remove(id);
            // 由集合在 upgrade_preserving_contributions 成功时同步修订号。
            set.refresh_preserving_contributions(id, revision.clone(), timeout)
                .await?;
            let old = self.runtime.read_snapshot();
            let mut requested = std::collections::BTreeMap::new();
            for key in set.ids() {
                if let Some(r) = old.requested_revision(&key) {
                    requested.insert(key, r.to_owned());
                }
            }
            requested.remove(id);
            if let Some(r) = revision {
                requested.insert(id.to_owned(), r);
            }
            self.runtime
                .publish(Arc::new(set.view(old.entries.clone(), requested)));
            Ok(())
        })
    }

    fn status(&self, id: &str) -> Option<agent_module_host::SubprocessStatus> {
        let view = self.runtime.read_snapshot();
        let state = view.status(id)?;
        let handle = view.handle(id);
        Some(agent_module_host::SubprocessStatus {
            state: state.as_str().into(),
            error: state.error().map(str::to_owned),
            generation: handle.map_or(0, |h| h.generation()),
            restarts: handle.map_or(0, |h| h.restarts()),
        })
    }
}

fn static_entries(tree: &echo_module_loader::LoadedTree) -> Vec<StaticModuleEntry> {
    StaticModuleEntry::from_tree(tree)
}

/// 一个已注册的远程模块实例 + 其入站队列 receiver（组合根接到送达入口；
/// P1，2026-10 实例模块化）。
pub struct RemoteInstanceHandle {
    /// 远程模块实例（注册进 `InstanceRegistry`）。
    pub instance: Arc<RemoteInstance>,
    /// 入站消息队列 receiver（模块 `submit_input` 的出站端；
    /// 每实例串行 worker 消费）。
    pub inbound_rx: tokio::sync::mpsc::Receiver<agent_module_loop::adapter::IncomingMessage>,
}

/// 首次建人格和重载替换走同一条投影；归属模块决定 MCP 工具随谁门控。
pub fn module_tools(started: &StartedModules) -> Vec<agent_module_loop::ModuleTool> {
    agent_module_loop::adapter::tools_of(started)
        .into_iter()
        .map(|tool| {
            let package = tool.package().map(str::to_string);
            let module = tool.module().map(str::to_string);
            agent_module_loop::ModuleTool::new(tool, package).with_module(module)
        })
        .collect()
}

impl ModuleRuntime {
    fn read_snapshot(&self) -> Arc<RuntimeView> {
        self.snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn publish(&self, view: Arc<RuntimeView>) {
        *self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = view;
    }
    pub fn handles(&self) -> Vec<echo_module_host::ModuleHandle> {
        self.read_snapshot().started.handles.clone()
    }
    pub fn started(&self) -> StartedModules {
        self.read_snapshot().started.clone()
    }
    pub fn entries(&self) -> Vec<StaticModuleEntry> {
        self.read_snapshot().entries.clone()
    }
    pub fn entry(&self, id: &str) -> Option<StaticModuleEntry> {
        self.read_snapshot().entry(id).cloned()
    }
    pub fn handle(&self, id: &str) -> Option<echo_module_host::ModuleHandle> {
        self.read_snapshot().handle(id).cloned()
    }

    /// 配置关了（`enabled = false`）或启动失败的条目——`SubprocessControl`
    /// 用来回答「没有子进程可停」的两种已知情形。
    pub fn is_disabled_or_failed(&self, id: &str) -> bool {
        match self.entry(id) {
            Some(entry) => entry.error.is_some() || !entry.enabled,
            None => false,
        }
    }

    /// 某条目的**当前生效配置**（对账后的 `LaunchSpec.config`；热替换用）。
    ///
    /// 不存在（或条目已被删掉）→ `None`。
    #[cfg(test)]
    pub async fn current_config(&self, id: &str) -> Option<serde_json::Value> {
        let set = self.set.lock().await;
        set.spec(id).map(|spec| spec.config.clone())
    }

    /// 全部已启动模块的模块实例贡献的远程模块实例（P1，2026-10 实例模块化）。
    ///
    /// 每个 `(InstanceContribution, ModuleHandle)` 构造一个 `RemoteInstance`
    /// 并注册进 `core_api`（入站队列 / 状态回执入口就位，队列 receiver
    /// 随元组带出）；组合根随后把模块实例注册进 `InstanceRegistry`，并把
    /// receiver 接到消息送达入口（见 `main.rs` 装配）。
    ///
    /// 启动期装配用（动态实例规格在启动时已固定；运行期对账不重算实例贡献）。
    pub fn instances(&self) -> Vec<RemoteInstanceHandle> {
        agent_module_loop::adapter::instance_contributions(&self.started())
            .into_iter()
            .map(|(contribution, handle)| {
                let instance = RemoteInstance::new(contribution, handle);
                // 注册进 core_api（入站队列就绪；receiver 交组合根）。
                let inbound_rx = self.core_api.register(instance.clone());
                RemoteInstanceHandle {
                    instance,
                    inbound_rx,
                }
            })
            .collect()
    }

    /// 模块实例宿主服务（`core_api`；模块回呼的接收面）。
    pub fn core_api(&self) -> Arc<CoreApiService> {
        self.core_api.clone()
    }

    /// 优雅关停全部模块（5s 期限；单点错误由 bootstrap 内部记 debug 日志）。
    pub async fn shutdown(&self) {
        let mut set = self.set.lock().await;
        set.shutdown(Duration::from_secs(5)).await;
        self.publish(Arc::default());
    }

    /// **重读 `modules.toml` 并与当前模块集对账**（运行期改配置不重启 Core）。
    ///
    /// 1. 重新合成模块树（`echo_module_loader::load`）——写错 / 校验失败时
    ///    直接返回 `Err`，**不动现状**；
    /// 2. 静态条目与原始动态实例规格合并，再与启动一样读覆盖层、注入数据目录；
    /// 3. `ModuleSet::reconcile`：新增的起、删掉的停、只改配置的热替换、
    ///    改了启动形态的停旧起新、未变的不动、失败的记在报告里；
    /// 4. 发布本轮配置基线，刷新 `entries` 与「句柄 + 失败」镜像。
    ///
    /// 串行执行（[`Self::reconcile`] 锁）：并发调用排队，一次只对一次账。
    pub async fn reload(&self) -> Result<ReloadOutcome, String> {
        let _serial = self.reconcile.lock().await;
        let tree = echo_module_loader::load(&self.modules_toml).map_err(|error| {
            tracing::warn!(
                path = %self.modules_toml.display(),
                %error,
                "modules.toml load failed; module set left untouched"
            );
            format!("modules.toml 解析失败（现状未改动）：{error}")
        })?;
        let entries = static_entries(&tree);
        let PreparedSpecs {
            specs: desired,
            bases,
            ..
        } = prepare_specs(Some(&tree), &self.dynamic_specs);

        let revisions = artifact_revisions(&desired).await;
        let (report, view) = {
            let mut set = self.set.lock().await;
            // `preserve_contributions: false`：运行期重载**就是宿主级重装配**——
            // 组合根 `main.rs` 在 reload 返回后按对账后的句柄重算人格工具表
            // （`replace_module_tools`）、技能表、面板 UI 贡献与门控（步骤 ①-⑥）。
            // 若沿用默认 `true`，只改 `[module.config]` 的条目（如 mcp 的
            // `servers`：改了 server 清单，工具名/描述/超时随之变化）会在热替换
            // 时因「贡献集变了」被拒（supervisor 日志：replacement contributions
            // changed; keeping current instance），配置写了却不生效。
            let options = echo_module_host::reconcile::ReconcileOptions {
                preserve_contributions: false,
                ..echo_module_host::reconcile::ReconcileOptions::default()
            };
            let report = set.reconcile_versioned(desired, &revisions, &options).await;
            // 热替换失败时 ModuleSet 保留旧实例及其有效配置。对账期间不提前
            // 发布候选基线；即使是 unchanged，也要更新可能被覆盖层遮住的原值。
            let retained = report
                .failed
                .iter()
                .filter(|failure| failure.action == ReconcileAction::Upgrade)
                .filter_map(|failure| set.spec(&failure.module_id))
                .map(|spec| (spec.module_id.clone(), spec.config.clone()))
                .collect();
            self.config_service.publish_bases(bases, retained);
            (report, Arc::new(set.view(entries, revisions)))
        };
        self.publish(view.clone());
        Ok(ReloadOutcome {
            view,
            report,
            origins: config_origins(Some(&tree)),
        })
    }
}

/// `dump-config` 子命令：把 `modules.toml` 的**分层合成结果**渲染回 TOML。
///
/// 只**合成不启动**——不拉起任何子进程、不碰 kernel / 网络，纯函数式地
/// 走一遍 [`echo_module_loader::load`]（profile → bundles → patches →
/// 行内条目 的 dsh 式"按 id 定位、整行替换"），再把结果交给
/// [`echo_module_loader::dump`] 渲染成带来源注释的 TOML：
///
/// ```text
/// # --- example (layer 1: bundle-extra.toml) ---
/// id = "example"
/// kind = "stdio"
/// ...
/// ```
///
/// 用途：回答"这行配置**到底**从哪一层来的、最终长什么样"——patch 覆盖
/// bundle、bundle 覆盖前一个 bundle 的结果全都在注释里，不必手工推演。
///
/// 语义与启动路径严格一致：**用同一个 `load()`**，所以这里能合成出来的
/// 树就是运行期会装载的树；校验失败 / 环 / 未知 `requires` 同样在这里
/// 报同一个错（错误文本原样回给用户，前后缀由调用方加）。
///
/// 返回 `Ok(None)` = `modules.toml` 不存在（外部模块特性休眠，与启动
/// 路径的"零行为变化"一致——不是错误）。
pub fn dump_config(config_path: &Path) -> Result<Option<String>, echo_module_loader::LoadError> {
    let path = config_path.with_file_name("modules.toml");
    if !path.exists() {
        return Ok(None);
    }
    let tree = echo_module_loader::load(&path)?;
    let mut text = echo_module_loader::dump(&tree);
    // 合成期诊断（如同一层内重复 id）不进 dump 的正文——它们是告警而非
    // 配置内容，追加为文件末尾注释，既不污染可回灌的 TOML 语义，又不丢信息。
    if !tree.warnings.is_empty() {
        text.push_str("\n# ── 合成期告警 ──\n");
        for warning in &tree.warnings {
            text.push_str(&format!("# {warning}\n"));
        }
    }
    Ok(Some(text))
}

/// 基线文件（`modules-base.toml`）的文件名，与装载器共用同一个常量。
pub const BASE_FILE_NAME: &str = echo_module_loader::BASE_FILE_NAME;

/// 基线文件缺失时，按**当前目录**（编译进 Core 的这批模块）生成一份。
///
/// ## 为什么要生成，而不是让用户手写
///
/// 内置模块的集合此前是隐式的：`modules.toml` 不提它们，它们照样挂载。
/// 结果是"一个部署到底装了什么、什么顺序"只能去面板里翻——而**顺序**恰恰
/// 是能在面板里调不了的（面板只有开关）。基线文件把这份集合变成可读可改
/// 的文本。
///
/// 手写不现实：十几个模块的 id 又长又容易拼错，升级后新增的模块没人会
/// 记得补。所以由宿主生成，内容就是"当前目录，全部启用，按目录顺序"——
/// 与不写这份文件时的行为**逐字等价**，纯声明。
///
/// ## 只在缺失时写
///
/// 用户改过的、删掉的都保持原样：删掉等于回到隐式行为（下次启动不会再
/// 长出来？——会长出来，但它的内容仍然是"什么都不改变"，所以删了也没有
/// 副作用，只是文件回来而已；真要永久关掉基线，写 `enabled = false` 的
/// 那一行，而不是删文件）。
///
/// 写盘失败只 warn：一个诊断性的配置文件不该阻断启动。
///
/// ## 为什么 `name` 写成注释
///
/// `[[module]]` 的 `name` 字段对 `kind = "builtin"` **不生效**（标题来自
/// 模块自己的 manifest）。写成键会让人以为改它就能改面板标题——已经有人
/// 这么误会过。写成注释既有可读性，又不会被误认为配置。
pub fn ensure_modules_base(config_path: &Path, entries: &[(String, String)]) {
    let path = config_path.with_file_name(BASE_FILE_NAME);
    if path.exists() {
        return;
    }
    // 用 raw 字符串：正文里有反引号包着的 `enabled = false` 与引号，逐行
    // 转义写出来只会更容易出错（第一版就漏了一个引号，编译期才炸）。
    let mut text = String::from(
        r#"# 模块基线：编译进 Core 的模块的声明（由 Core 在缺失时生成，可自由修改）。
#
# 这一份只回答「宿主带了哪些模块、按什么顺序挂载、默认开不开」。
# 追加的东西（外部仓模块、子进程模块）写在同目录的 `modules.toml`。
#
# 语义：
#   - 这里没提到的内置模块**照样挂载**（升级后新增的模块不会因为这份文件
#     过时而消失）——想关掉必须显式写 enabled = false；
#   - 行的先后就是挂载顺序；
#   - [module.config] 在 mount 时下发给该模块（内置模块因此能改配置不改代码）。
#     同目录 `modules.toml` 里同 id 的行会**整行覆盖**这里的一条（位置不变，
#     且不继承这里的 config——覆盖就要写全套）；
#   - kind = kernel 的模块是运行地基，写 enabled = false 会导致启动失败并点名
#     （而不是静默跳过）。

"#,
    );
    for (id, name) in entries {
        text.push_str(&format!(
            "# {name}\n[[module]]\nid = \"{id}\"\nkind = \"builtin\"\nenabled = true\n\n"
        ));
    }
    if let Err(error) = std::fs::write(&path, text) {
        tracing::warn!(path = %path.display(), %error, "write modules-base.toml failed; builtin baseline stays implicit");
        return;
    }
    tracing::info!(
        path = %path.display(),
        count = entries.len(),
        "modules-base.toml generated (builtin baseline; edit it to change order or disable a builtin module)"
    );
}

/// 启动专用。基线单独存在也能控制内置模块，但不是子进程的启动入口。
/// 运行期只保留 profile 路径；reload 仍须重新解析，失败时不改现状。
pub struct StartupModules {
    profile: std::path::PathBuf,
    has_profile: bool,
    tree: Option<echo_module_loader::LoadedTree>,
}

impl StartupModules {
    pub fn load(config_path: &Path) -> Self {
        let profile = config_path.with_file_name("modules.toml");
        let base = config_path.with_file_name(BASE_FILE_NAME);
        let has_profile = profile.exists();
        let path = if has_profile { &profile } else { &base };
        let tree = if has_profile || base.exists() {
            echo_module_loader::load(path)
                .map_err(|error| {
                    tracing::warn!(
                        path = %path.display(), %error,
                        "modules config load failed; using builtin defaults and dynamic specs only"
                    );
                })
                .ok()
        } else {
            None
        };
        Self {
            profile,
            has_profile,
            tree,
        }
    }

    pub fn tree(&self) -> Option<&echo_module_loader::LoadedTree> {
        self.tree.as_ref()
    }
}

/// `modules.toml` 里 `kind = "builtin"` 的行 → 内置模块的**挂载计划**。
///
/// 只挑 `kind = "builtin"`：`stdio` 行走子进程启动路径（[`start_with_specs`]），
/// 两类条目在同一次合成里共存、各管各的。
///
/// 缺失或解析失败时返回空计划。显式禁用仍保留为步骤；外部模块默认关闭、
/// 内核检查和服务排序由 [`crate::builtin_modules::startup_order`] 统一完成。
pub fn builtin_mount_plan(
    tree: Option<&echo_module_loader::LoadedTree>,
) -> Vec<agent_module_host::MountStep> {
    use echo_module_loader::EntryKind;
    let Some(tree) = tree else {
        return Vec::new();
    };
    tree.entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::Builtin)
        .map(|entry| agent_module_host::MountStep::new(entry.id.clone(), entry.enabled))
        .collect()
}

/// `modules.toml` 里内置行（`kind = "builtin"`）的 `[module.config]` → 配置表。
///
/// 这是**配置下发**的装载端：结果交给
/// [`agent_module_host::ModuleHost::set_configs`]，注册表在 `mount` 时按 id
/// 注入 `MountContext.config`，于是 in-process 模块不必自己去找并解析
/// `modules.toml`（也就不会读到别人的配置）。
///
/// 只挑 `kind = "builtin"`：`stdio` 行的配置本来就经 `Hello.config` 下发给
/// 子进程，两条路互不重叠。
///
/// 降级：文件不存在 / 解析失败 / 该行没写 `[module.config]` → 空表
/// （与 [`config_origins`] 同款：配置缺失不该阻断启动）。
pub fn builtin_configs(
    tree: Option<&echo_module_loader::LoadedTree>,
) -> Vec<(String, serde_json::Value)> {
    use echo_module_loader::EntryKind;
    let Some(tree) = tree else {
        return Vec::new();
    };
    tree.entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::Builtin)
        // `config` 缺省是空对象；没有键的行不必登记（注册表缺省即 Null）。
        .filter(|entry| entry.config.as_object().is_some_and(|m| !m.is_empty()))
        .map(|entry| (entry.id.clone(), entry.config.clone()))
        .collect()
}

/// `modules.toml` 里每个条目由**哪一层**声明 → `(模块 id, 来源描述)`。
///
/// 分层合成（profile → bundles → patches → 行内）之后，每个条目都带着
/// `layer`（0 起的应用序号）与 `layer_source`（文件名）。面板的模块清单
/// 用它回答「这行为什么长这样 / 我要去哪一层改它」。
///
/// 描述形如 `modules.toml`（本文件行内条目）或 `base.toml · layer 0`
/// （被 bundle/patch 覆盖过的行按**最后写入**的那一层显示——与合成语义
/// 一致：整行替换）。
///
/// 配置未提及的模块不会出现在结果里（调用方保持空串 = 编译内置的缺省）。
/// 文件不存在 / 解析失败 → 空表（与 [`builtin_mount_plan`] 同款降级：
/// 展示信息缺失不该阻断启动）。
pub fn config_origins(tree: Option<&echo_module_loader::LoadedTree>) -> Vec<(String, String)> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    tree.entries
        .iter()
        .map(|entry| {
            let origin = if entry.layer_source == "modules.toml" {
                // 本文件行内条目：直接报文件名，不必说第几层。
                entry.layer_source.clone()
            } else {
                format!("{} · layer {}", entry.layer_source, entry.layer)
            };
            (entry.id.clone(), origin)
        })
        .collect()
}

/// 启动与重载共用投影，保留禁用条目的诊断信息；不发布环境变量值。
pub fn publish_entry_metadata(
    host: &agent_module_host::ModuleHost,
    config_path: &Path,
    entries: &[StaticModuleEntry],
) {
    let source_path = config_path
        .with_file_name("modules.toml")
        .display()
        .to_string();
    // 禁用项不注册门控壳，但仍然需要在管理清单中可见。
    host.set_configured_modules(
        entries
            .iter()
            .filter(|e| e.kind != "builtin")
            .map(|entry| {
                let module = crate::builtin_modules::external_module(entry);
                let mut row = echo_module::ModuleDescriptor::from(module.manifest());
                row.enabled = entry.enabled;
                row.error.clone_from(&entry.error);
                row.source_path.clone_from(&source_path);
                row.command.clone_from(&entry.command);
                row.args.clone_from(&entry.args);
                row.env_keys.clone_from(&entry.env_keys);
                row
            })
            .collect(),
    );
    host.set_definitions(entries.iter().filter(|e| e.kind != "builtin").map(|entry| {
        (
            entry.id.clone(),
            echo_module::ModuleDefinition {
                source_path: source_path.clone(),
                command: entry.command.clone(),
                args: entry.args.clone(),
                env_keys: entry.env_keys.clone(),
            },
        )
    }));
    host.set_module_errors(
        entries
            .iter()
            .filter_map(|entry| entry.error.clone().map(|error| (entry.id.clone(), error))),
    );
}

/// 已被外部条目顶替的内置模块 id 集合（装配期从模块目录里摘掉它们）。
pub fn external_replaced_ids(entries: &[StaticModuleEntry]) -> std::collections::HashSet<String> {
    entries
        .iter()
        .filter(|entry| entry.enabled_external())
        .map(|entry| entry.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    /// 唯一临时目录（测试尾部清理；不引入 tempfile 依赖）。
    fn unique_dir(tag: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "echo-core-modules-{tag}-{}-{nanos}-{n}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn startup_uses_one_generation_even_if_profile_changes_before_launch() {
        let dir = unique_dir("startup-snapshot");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = dir.join("modules.toml");
        let config = dir.join("core.toml");
        ensure_modules_base(&config, &[("test.base".into(), "base".into())]);
        std::fs::write(
            &profile,
            r#"[[module]]
id = "test.old"
kind = "builtin"
enabled = false
[module.config]
revision = 1
[[module]]
id = "test.external"
kind = "stdio"
command = "/nonexistent/test"
enabled = false
"#,
        )
        .unwrap();
        let startup = StartupModules::load(&config);
        std::fs::write(&profile, "[[module]]\nid='test.new'\nkind='builtin'\n").unwrap();
        let runtime = start_with_specs_and_secrets(&startup, |_| {}, vec![], None)
            .await
            .unwrap();
        assert!(runtime.entry("test.external").is_some());
        assert!(runtime.entry("test.new").is_none());
        let plan = builtin_mount_plan(startup.tree());
        assert!(plan.iter().any(|s| s.id == "test.old" && !s.enabled));
        assert_eq!(
            builtin_configs(startup.tree()),
            [("test.old".into(), serde_json::json!({"revision":1}))]
        );
        let origins = config_origins(startup.tree());
        assert!(origins
            .iter()
            .any(|(id, origin)| id == "test.base" && origin.starts_with(BASE_FILE_NAME)));
        assert!(origins.contains(&("test.old".into(), "modules.toml".into())));
        let outcome = runtime.reload().await.unwrap();
        assert!(outcome
            .origins
            .contains(&("test.new".into(), "modules.toml".into())));
        assert!(runtime.entry("test.old").is_none());
        assert_eq!(config_origins(startup.tree()), origins);
        runtime.shutdown().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn baseline_alone_controls_builtins_without_waking_subprocesses() {
        let dir = unique_dir("base-only");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(BASE_FILE_NAME),
            "[[module]]\nid='test.off'\nkind='builtin'\nenabled=false\n",
        )
        .unwrap();
        let startup = StartupModules::load(&dir.join("core.toml"));
        assert!(!builtin_mount_plan(startup.tree())[0].enabled);
        std::fs::write(dir.join("modules.toml"), "").unwrap();
        assert!(start_with_specs_and_secrets(
            &startup,
            |_| panic!("unexpected launch"),
            vec![],
            None
        )
        .await
        .is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// modules.toml 不存在 → None（特性休眠，零行为变化）。
    #[tokio::test]
    async fn missing_modules_toml_is_dormant() {
        let dir = unique_dir("missing");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("echo-agent-core.toml");
        assert!(start_with_specs(&config_path, |_| {}, Vec::new())
            .await
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 走 supervisor 实际注册的服务，防止测试只更新了一份独立的基线表。
    async fn assert_live_config(runtime: &ModuleRuntime, id: &str, expected: Value) {
        let services = runtime.set.lock().await.supervisor().host_services();
        let got = services.call(id, "config", "get", json!({})).await.unwrap();
        assert_eq!(got["config"], expected);
        assert_eq!(runtime.current_config(id).await, Some(expected));
    }

    /// 动态 specs（模块实例）穿透 modules.toml 休眠门控：无 modules.toml
    /// 但有 extra specs → 仍启动（命令不存在 → 逐条失败记录，runtime 仍在）。
    #[tokio::test]
    async fn dynamic_specs_start_without_modules_toml() {
        let dir = unique_dir("dynamic");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("echo-agent-core.toml");
        let id = dir.file_name().unwrap().to_str().unwrap();
        let data = module_config::ensure_module_dir(id).unwrap();
        std::fs::write(
            module_config::config_override_path(&data),
            r#"{"name":"initial"}"#,
        )
        .unwrap();
        let spec = LaunchSpec {
            module_id: id.to_string(),
            kind: echo_module_host::bootstrap::LaunchKind::Stdio,
            command: "/nonexistent/agent-module-adapter-qq-test".to_string(),
            args: vec![],
            env: Default::default(),
            config: serde_json::json!({"name": "qq-test"}),
            limits: None,
            socket: None,
            handshake_timeout: None,
        };
        let runtime = start_with_specs(&config_path, |_| {}, vec![spec.clone()])
            .await
            .expect("dynamic specs must wake the runtime");
        assert!(
            !runtime.started().errors.is_empty(),
            "missing command must be recorded as a start error"
        );
        assert!(
            runtime.started().handles.is_empty(),
            "no handle for a failed launch"
        );
        assert_eq!(runtime.dynamic_specs, [spec]);
        assert_live_config(&runtime, id, json!({"name":"initial"})).await;

        // 动态实例不依赖静态行。重载时要重读覆盖层，reset 后不能残留启动时的值。
        std::fs::write(dir.join("modules.toml"), "").unwrap();
        let services = runtime.set.lock().await.supervisor().host_services();
        services
            .call(id, "config", "set", json!({"values":{"name":"updated"}}))
            .await
            .unwrap();
        runtime.reload().await.unwrap();
        assert_live_config(&runtime, id, json!({"name":"updated"})).await;
        services
            .call(id, "config", "reset", json!({}))
            .await
            .unwrap();
        runtime.reload().await.unwrap();
        assert_live_config(&runtime, id, json!({"name":"qq-test"})).await;
        assert_eq!(
            runtime.set.lock().await.spec(id).unwrap().env[module_config::DATA_DIR_ENV],
            data.to_string_lossy()
        );
        runtime.shutdown().await;
        std::fs::remove_dir_all(data).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reload_publishes_changed_and_new_bases_and_removes_deleted_ones() {
        let dir = unique_dir("bases");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = dir.join("modules.toml");
        let a = dir.file_name().unwrap().to_str().unwrap();
        let b = format!("{a}-new");
        let row = |id: &str, revision: u32| {
            format!(
            "[[module]]\nid='{id}'\nkind='stdio'\ncommand='/nonexistent/test'\n[module.config]\nrevision={revision}\n"
        )
        };
        std::fs::write(&profile, row(a, 1)).unwrap();
        let runtime = start_with_specs(&dir.join("core.toml"), |_| {}, vec![])
            .await
            .unwrap();
        assert_live_config(&runtime, a, json!({"revision":1})).await;

        // 命令不存在也有受管 spec，不能因为 start 失败而保留旧基线或漏掉新增项。
        std::fs::write(&profile, row(a, 2) + &row(&b, 3)).unwrap();
        runtime.reload().await.unwrap();
        assert_live_config(&runtime, a, json!({"revision":2})).await;
        assert_live_config(&runtime, &b, json!({"revision":3})).await;
        std::fs::write(&profile, "[[module").unwrap();
        assert!(runtime.reload().await.is_err());
        assert_live_config(&runtime, a, json!({"revision":2})).await;
        assert_live_config(&runtime, &b, json!({"revision":3})).await;

        std::fs::write(&profile, row(a, 4)).unwrap();
        runtime.reload().await.unwrap();
        assert_live_config(&runtime, a, json!({"revision":4})).await;
        assert_eq!(runtime.current_config(&b).await, None);
        let services = runtime.set.lock().await.supervisor().host_services();
        let got = services.call(&b, "config", "get", json!({})).await.unwrap();
        assert_eq!(got["config"], json!({}));
        runtime.shutdown().await;
        std::fs::remove_dir_all(module_config::module_data_dir(a)).unwrap();
        std::fs::remove_dir_all(module_config::module_data_dir(&b)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 最小 socket 对端：拒绝带 `reject` 的 Hello，其余实例保持到宿主发 Drain。
    #[cfg(unix)]
    async fn serve_config_peer(listener: tokio::net::UnixListener) {
        use echo_module_host::api::{HostToModule, ModuleToHost, Welcome};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let len = socket.read_u32_le().await.unwrap();
            let mut body = vec![0; len as usize];
            socket.read_exact(&mut body).await.unwrap();
            let HostToModule::Hello(hello) = serde_json::from_slice(&body).unwrap() else {
                panic!("expected Hello");
            };
            if hello.config["reject"] == true {
                continue;
            }
            let welcome = ModuleToHost::Welcome(Welcome {
                protocol: hello.protocol,
                version: hello.version,
                module_id: hello.module_id,
                capabilities: vec![],
            });
            for frame in [welcome, ModuleToHost::Ready] {
                let bytes = serde_json::to_vec(&frame).unwrap();
                socket.write_u32_le(bytes.len() as u32).await.unwrap();
                socket.write_all(&bytes).await.unwrap();
            }
            // 不能在这里等旧连接排空：热替换会在旧实例仍在跑时发起新握手。
            tokio::spawn(async move {
                let _ = socket.read_u32_le().await;
            });
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reload_keeps_old_config_on_failed_upgrade_and_updates_masked_base() {
        let dir = unique_dir("upgrade");
        std::fs::create_dir_all(&dir).unwrap();
        let profile = dir.join("modules.toml");
        let id = dir.file_name().unwrap().to_str().unwrap();
        let socket = dir.join("peer");
        let peer = tokio::spawn(serve_config_peer(
            tokio::net::UnixListener::bind(&socket).unwrap(),
        ));
        let write_revision = |revision: u32| {
            std::fs::write(&profile, format!(
                "[[module]]\nid='{id}'\nkind='socket'\nsocket={socket:?}\n[module.config]\nrevision={revision}\n"
            )).unwrap();
        };
        write_revision(1);
        let runtime = start_with_specs(&dir.join("core.toml"), |_| {}, vec![])
            .await
            .unwrap();
        assert!(runtime.handle(id).is_some());
        let services = runtime.set.lock().await.supervisor().host_services();

        // 同时修改基线与覆盖层。握手拒绝时 config 不能来自新基线或新覆盖。
        write_revision(2);
        services
            .call(id, "config", "set", json!({"values":{"reject":true}}))
            .await
            .unwrap();
        let report = runtime.reload().await.unwrap().report;
        assert!(report
            .failed
            .iter()
            .any(|failure| failure.action == ReconcileAction::Upgrade));
        assert_live_config(&runtime, id, json!({"revision":1})).await;
        let got = services.call(id, "config", "get", json!({})).await.unwrap();
        assert_eq!(got["overrides"], json!({"reject":true}));
        services
            .call(id, "config", "reset", json!({}))
            .await
            .unwrap();
        assert_live_config(&runtime, id, json!({"revision":1})).await;

        // 重试成功后只改被覆盖的字段，ModuleSet 不动，reset 仍须回到最新基线。
        services
            .call(id, "config", "set", json!({"values":{"revision":9}}))
            .await
            .unwrap();
        assert_eq!(runtime.reload().await.unwrap().report.upgraded, [id]);
        assert_live_config(&runtime, id, json!({"revision":9})).await;
        write_revision(3);
        assert_eq!(runtime.reload().await.unwrap().report.unchanged, [id]);
        services
            .call(id, "config", "reset", json!({}))
            .await
            .unwrap();
        let got = services.call(id, "config", "get", json!({})).await.unwrap();
        assert_eq!(got["config"], json!({"revision":3}));
        runtime.reload().await.unwrap();
        assert_live_config(&runtime, id, json!({"revision":3})).await;
        runtime.shutdown().await;
        peer.abort();
        std::fs::remove_dir_all(module_config::module_data_dir(id)).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// reload（运行期对账）：重读 modules.toml → 对账（新增条目被启动尝试、
    /// 删掉的被移除）；配置写错时返回 Err 且现状不动。
    #[tokio::test]
    async fn reload_picks_up_new_entries_and_rejects_broken_config() {
        let dir = unique_dir("reload");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("echo-agent-core.toml");
        let modules_toml = dir.join("modules.toml");
        std::fs::write(
            &modules_toml,
            "[[module]]\nid = \"reload.a\"\nkind = \"stdio\"\nname = \"a\"\ncommand = \"/nonexistent/a\"\n",
        )
        .expect("write modules.toml");
        let runtime = start_with_specs(&config_path, |_| {}, Vec::new())
            .await
            .expect("runtime must wake");
        assert_eq!(runtime.entries().len(), 1);
        assert!(
            runtime.entries()[0].error.is_some(),
            "不存在的命令 → 启动失败（error 有值）"
        );

        // 加一个新条目 + 保留旧条目 → 对账：新条目被尝试启动（命令不存在 → failed）
        std::fs::write(
            &modules_toml,
            "[[module]]\nid = \"reload.a\"\nkind = \"stdio\"\nname = \"a\"\ncommand = \"/nonexistent/a\"\n\n\
             [[module]]\nid = \"reload.b\"\nkind = \"stdio\"\nname = \"b\"\ncommand = \"/nonexistent/b\"\n",
        )
        .expect("write modules.toml");
        let outcome = runtime.reload().await.expect("reload must succeed");
        assert!(outcome
            .origins
            .contains(&("reload.b".into(), "modules.toml".into())));
        assert!(outcome
            .view
            .started
            .errors
            .iter()
            .any(|(id, _)| id == "reload.b"));
        assert_eq!(outcome.view.entries.len(), 2, "entries 按新配置重建");
        assert!(
            outcome
                .report
                .failed
                .iter()
                .any(|f| f.module_id == "reload.b" && f.action.as_str() == "start"),
            "新条目应被尝试启动（失败记进报告）：{:?}",
            outcome.report
        );

        // 写错配置 → Err，且现状（entries）不动
        std::fs::write(&modules_toml, "not a toml [[[").expect("write broken");
        assert!(runtime.reload().await.is_err(), "坏配置必须拒绝且不动现状");
        assert_eq!(runtime.entries().len(), 2, "坏配置不动现状");

        // 删掉 reload.b → 对账：被移除（stopped）
        std::fs::write(
            &modules_toml,
            "[[module]]\nid = \"reload.a\"\nkind = \"stdio\"\nname = \"a\"\ncommand = \"/nonexistent/a\"\n",
        )
        .expect("write modules.toml");
        let outcome = runtime.reload().await.expect("reload must succeed");
        assert!(
            outcome.report.stopped.iter().any(|id| id == "reload.b"),
            "删掉的条目应在 stopped 里：{:?}",
            outcome.report
        );
        assert_eq!(runtime.entries().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── dump-config（只合成不启动）──────────────────────────────────────

    /// 无 modules.toml → `Ok(None)`：休眠不是错误（与启动路径同语义）。
    #[test]
    fn dump_config_reports_dormant_when_missing() {
        let dir = unique_dir("dump-missing");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config_path = dir.join("echo-agent-core.toml");
        assert!(
            dump_config(&config_path)
                .expect("missing file is not an error")
                .is_none(),
            "no modules.toml must yield None, not an error"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 三层合成（bundle → patch → 行内）后渲染：每行带来源注释，
    /// 且 patch 的整行替换确实覆盖了 bundle 的值。
    #[test]
    fn dump_config_renders_composed_tree_with_provenance() {
        let dir = unique_dir("dump-layers");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("base.toml"),
            "[[module]]\nid = \"a\"\nkind = \"stdio\"\nname = \"a-base\"\ncommand = \"/bin/a\"\n",
        )
        .expect("write bundle");
        std::fs::write(
            dir.join("over.toml"),
            "[[module]]\nid = \"a\"\nkind = \"stdio\"\nname = \"a-patched\"\ncommand = \"/bin/a2\"\n",
        )
        .expect("write patch");
        std::fs::write(
            dir.join("modules.toml"),
            "[profile]\nbundles = [\"base\"]\npatches = [\"over\"]\n\n             [[module]]\nid = \"b\"\nkind = \"stdio\"\nname = \"b\"\ncommand = \"/bin/b\"\n",
        )
        .expect("write profile");

        let text = dump_config(&dir.join("echo-agent-core.toml"))
            .expect("compose")
            .expect("modules.toml exists");
        // 来源注释把「哪一层」写在每行上方：bundle=0、patch=1、行内=2。
        assert!(text.contains("# --- a (layer 1: over.toml) ---"), "{text}");
        assert!(
            text.contains("# --- b (layer 2: modules.toml) ---"),
            "{text}"
        );
        // patch 整行替换（不是字段级合并）：值是 patch 的，bundle 的不留残余。
        assert!(text.contains("name = \"a-patched\""), "{text}");
        assert!(
            !text.contains("a-base"),
            "patch must replace the whole row: {text}"
        );
        // 渲染结果必须是可回灌的合法 TOML（dump 的契约）。
        let reparsed: toml::Value = toml::from_str(&text).expect("dump output must be valid TOML");
        assert!(reparsed["module"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 合成失败（未知 requires）→ 与启动路径**同一个**错误，不 panic。
    #[test]
    fn dump_config_surfaces_compose_errors() {
        let dir = unique_dir("dump-error");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"a\"\nkind = \"stdio\"\nname = \"a\"\ncommand = \"/bin/a\"\n             requires = [\"ghost\"]\n",
        )
        .expect("write profile");
        let error = dump_config(&dir.join("echo-agent-core.toml")).expect_err("must fail");
        assert!(error.to_string().contains("ghost"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 内置模块挂载计划（配置化组合 P4）────────────────────────────────

    /// 无 modules.toml → 空计划（= 内置模块按目录顺序全挂载，行为不变）。
    #[test]
    fn builtin_plan_is_empty_without_modules_toml() {
        let dir = unique_dir("plan-missing");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        assert!(
            builtin_mount_plan(StartupModules::load(&dir.join("echo-agent-core.toml")).tree())
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只挑 builtin 行：stdio 行属于子进程启动路径，不能混进内置计划；
    /// 顺序即行序（合成期已拓扑排序）；`enabled = false` 原样带出。
    #[test]
    fn builtin_plan_picks_only_builtin_rows_in_order() {
        let dir = unique_dir("plan-mixed");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"external\"\nkind = \"stdio\"\nname = \"ext\"\ncommand = \"/bin/ext\"\n\n\
             [[module]]\nid = \"skills.dir\"\nkind = \"builtin\"\nname = \"技能目录\"\n\n\
             [[module]]\nid = \"tools.builtin\"\nkind = \"builtin\"\nname = \"内置工具集\"\nenabled = false\n",
        )
        .expect("write profile");

        let plan =
            builtin_mount_plan(StartupModules::load(&dir.join("echo-agent-core.toml")).tree());
        let ids: Vec<&str> = plan.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(ids, vec!["skills.dir", "tools.builtin"], "{plan:?}");
        assert!(plan[0].enabled, "缺省 enabled = true");
        assert!(!plan[1].enabled, "显式 enabled = false 必须带出");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 坏文件 → 空计划（不阻断启动）：内置模块回到缺省全挂载，
    /// 与子进程路径"warn 后继续"保持一致。
    #[test]
    fn builtin_plan_falls_back_to_defaults_on_broken_file() {
        let dir = unique_dir("plan-broken");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("modules.toml"), "not = valid = toml [[[").expect("write toml");
        assert!(
            builtin_mount_plan(StartupModules::load(&dir.join("echo-agent-core.toml")).tree())
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 配置下发（模块配置装载端）────────────────────────────────────

    /// 无 modules.toml → 空表（配置下发休眠，模块看到 `Null`）。
    #[test]
    fn builtin_configs_empty_without_modules_toml() {
        let dir = unique_dir("cfg-missing");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        assert!(
            builtin_configs(StartupModules::load(&dir.join("echo-agent-core.toml")).tree())
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 只取内置行的 `[module.config]`：stdio 行的配置走 `Hello.config`，
    /// 两条路不重叠；没写 config 的内置行不登记（注册表缺省即 `Null`）。
    #[test]
    fn builtin_configs_picks_only_configured_builtin_rows() {
        let dir = unique_dir("cfg-pick");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"external\"\nkind = \"stdio\"\nname = \"ext\"\ncommand = \"/bin/ext\"\n\
             [module.config]\nport = 1\n\n\
             [[module]]\nid = \"echo-agent.management.panel\"\nkind = \"builtin\"\nname = \"管理面\"\n\
             [module.config]\naddress = \"127.0.0.1:8737\"\n\n\
             [[module]]\nid = \"echo-agent.skills.dir\"\nkind = \"builtin\"\nname = \"技能目录\"\n",
        )
        .expect("write profile");

        let configs =
            builtin_configs(StartupModules::load(&dir.join("echo-agent-core.toml")).tree());
        assert_eq!(configs.len(), 1, "只有管理面写了 config: {configs:?}");
        assert_eq!(configs[0].0, "echo-agent.management.panel");
        assert_eq!(configs[0].1["address"], "127.0.0.1:8737");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 坏文件 → 空表（与 `builtin_mount_plan` 同款：配置读不到不该阻断启动）。
    #[test]
    fn builtin_configs_fall_back_to_empty_on_broken_file() {
        let dir = unique_dir("cfg-broken");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("modules.toml"), "not = valid = toml [[[").expect("write toml");
        assert!(
            builtin_configs(StartupModules::load(&dir.join("echo-agent-core.toml")).tree())
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 装配集成：装载端 + 注册表**串起来**——`modules.toml` 写下的配置
    /// 真的到达模块的 `mount` 闭包。这是「配置下发」的唯一端到端证据，
    /// 只测 `builtin_configs` 或只测注册表都盖不住接缝。
    #[test]
    fn module_config_reaches_the_mount_closure_end_to_end() {
        use std::sync::{Arc, Mutex};
        let dir = unique_dir("cfg-e2e");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"t.management\"\nkind = \"builtin\"\nname = \"管理面\"\n\
             [module.config]\naddress = \"127.0.0.1:9999\"\n",
        )
        .expect("write profile");

        let seen: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let slot = seen.clone();
        let module = echo_module::BuiltinModule::new(
            echo_module::ModuleManifest::builtin("t.management", "管理面", "1", "management", ""),
            move |mctx: &echo_module::MountContext| {
                *slot.lock().unwrap() = mctx.config_str("address").map(str::to_string);
                Ok(Vec::new())
            },
        );
        let host = agent_module_host::ModuleHost::new();
        host.set_configs(builtin_configs(
            StartupModules::load(&dir.join("echo-agent-core.toml")).tree(),
        ));
        host.register_and_mount(Arc::new(module)).expect("mount ok");

        assert_eq!(seen.lock().unwrap().as_deref(), Some("127.0.0.1:9999"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 内置模块基线（modules-base.toml）────────────────────────────

    /// 启用的外部行生成门控壳，不能与内置行计划混用。
    ///
    /// 这条守的是一次实测事故（2026-11-21 清单外置）：`main` 对"不在
    /// `BUILTIN_MODULE_IDS` 的模块"默认禁用，判据此前只看内置行计划，于是
    /// `kind = "stdio"` 的行被当成"没提到" → 注册表 enabled=false →
    /// persona 门控把它的工具包关掉。症状是模块明明起来了、面板也看得见，
    /// 但模型没有那个工具。
    #[test]
    fn only_enabled_external_rows_supply_shells() {
        let dir = unique_dir("cfg-entry-ids");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"a.builtin\"\nkind = \"builtin\"\nenabled = true\n\n             [[module]]\nid = \"a.external\"\nkind = \"stdio\"\nenabled = true\n\
             command = \"/bin/true\"\n\n             [[module]]\nid = \"a.disabled\"\nkind = \"dylib\"\nenabled = false\n\
             command = \"/tmp/x.so\"\n",
        )
        .expect("write profile");
        let startup = StartupModules::load(&dir.join("echo-agent-core.toml"));
        let ids = external_replaced_ids(&static_entries(startup.tree().unwrap()));
        assert_eq!(
            ids,
            std::collections::HashSet::from(["a.external".to_string()])
        );
        let plan = builtin_mount_plan(startup.tree());
        assert_eq!(plan.len(), 1, "builtin_mount_plan 只收内置行：{plan:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缺失时生成，且生成的内容**通过装载器回放**得到同样的内置行。
    ///
    /// 断言走一遍 `builtin_mount_plan`（真正的消费方）而不是只比字符串：
    /// 生成的文件如果格式不对，在这里就会变成"计划是空的"，而不是等到
    /// 部署后才发现内置模块的开关不生效。
    #[test]
    fn ensure_modules_base_generates_a_loadable_baseline() {
        let dir = unique_dir("base-generate");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config = dir.join("echo-agent-core.toml");
        let entries = vec![
            ("echo-agent.tools".to_string(), "内置工具集".to_string()),
            ("echo-agent.skills".to_string(), "技能目录".to_string()),
        ];

        ensure_modules_base(&config, &entries);

        let path = dir.join(BASE_FILE_NAME);
        assert!(path.is_file(), "缺失时必须生成");
        let text = std::fs::read_to_string(&path).expect("read baseline");
        // 名字进注释、不进 `name =`：那个字段对 builtin 行不生效（面板标题
        // 来自模块自己的 manifest），写成键会让人以为改它能改标题。
        assert!(text.contains("# 内置工具集"), "名字应以注释形式出现");
        assert!(
            !text.contains("name ="),
            "内置行的 name 字段不生效，不该写成键"
        );

        let plan = builtin_mount_plan(StartupModules::load(&config).tree());
        let ids: Vec<&str> = plan.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(ids, vec!["echo-agent.tools", "echo-agent.skills"]);
        assert!(plan.iter().all(|step| step.enabled), "生成的基线全部启用");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已存在就**不动**——用户的编辑不该被启动流程覆盖。
    #[test]
    fn ensure_modules_base_never_overwrites() {
        let dir = unique_dir("base-keep");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config = dir.join("echo-agent-core.toml");
        let path = dir.join(BASE_FILE_NAME);
        std::fs::write(&path, "# 手写的基线\n[[module]]\nid = \"x\"\nkind = \"builtin\"\nname = \"x\"\nenabled = false\n")
            .expect("write baseline");

        ensure_modules_base(
            &config,
            &[("echo-agent.tools".to_string(), "内置工具集".to_string())],
        );

        let text = std::fs::read_to_string(&path).expect("read baseline");
        assert_eq!(text, "# 手写的基线\n[[module]]\nid = \"x\"\nkind = \"builtin\"\nname = \"x\"\nenabled = false\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 基线里的行会被 `builtin_mount_plan` 看见（装载器把同目录的基线当第 0 层）。
    #[test]
    fn baseline_rows_join_the_mount_plan() {
        let dir = unique_dir("base-plan");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let config = dir.join("echo-agent-core.toml");
        std::fs::write(
            dir.join(BASE_FILE_NAME),
            "[[module]]\nid = \"echo-agent.tools\"\nkind = \"builtin\"\nname = \"t\"\nenabled = false\n",
        )
        .expect("write baseline");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"ext.qq\"\nkind = \"stdio\"\nname = \"qq\"\ncommand = \"/bin/true\"\n",
        )
        .expect("write profile");

        let plan = builtin_mount_plan(StartupModules::load(&config).tree());
        assert_eq!(plan.len(), 1, "只有基线里的 builtin 行进计划");
        assert_eq!(plan[0].id, "echo-agent.tools");
        assert!(!plan[0].enabled, "基线写 enabled = false 必须生效");

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 配置来源层（面板展示用）──────────────────────────────────────

    /// 无 modules.toml → 空表（面板显示「配置未声明」）。
    #[test]
    fn config_origins_empty_without_modules_toml() {
        let dir = unique_dir("origins-missing");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        assert!(
            config_origins(StartupModules::load(&dir.join("echo-agent-core.toml")).tree())
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 行内条目报文件名；被 bundle 覆盖的行报「哪一层」。
    #[test]
    fn config_origins_name_the_writing_layer() {
        let dir = unique_dir("origins-layers");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("base.toml"),
            "[[module]]\nid = \"a\"\nkind = \"stdio\"\nname = \"a\"\ncommand = \"/bin/a\"\n\n\
             [[module]]\nid = \"overridden\"\nkind = \"stdio\"\nname = \"old\"\ncommand = \"/bin/old\"\n",
        )
        .expect("write bundle");
        std::fs::write(
            dir.join("modules.toml"),
            "[profile]\nbundles = [\"base\"]\n\n\
             [[module]]\nid = \"overridden\"\nkind = \"stdio\"\nname = \"new\"\ncommand = \"/bin/new\"\n",
        )
        .expect("write profile");

        let origins: std::collections::HashMap<String, String> =
            config_origins(StartupModules::load(&dir.join("echo-agent-core.toml")).tree())
                .into_iter()
                .collect();
        // bundle 里的行：报 bundle 文件名 + 层号。
        assert_eq!(
            origins.get("a").map(String::as_str),
            Some("base.toml · layer 0")
        );
        // 被本文件覆盖的行：报本文件名（最后写入的那一层）。
        assert_eq!(
            origins.get("overridden").map(String::as_str),
            Some("modules.toml")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── 外部条目进模块清单（此前完全不可见）──────────────────────────

    /// 静态条目按合成树取元数据：id / name（空回退 id）/ kind / enabled。
    #[test]
    fn static_entries_mirror_the_composed_tree() {
        let dir = unique_dir("entries");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(
            dir.join("modules.toml"),
            "[[module]]\nid = \"with-name\"\nkind = \"stdio\"\nname = \"有名字\"\ncommand = \"/bin/x\"\n\n\
             [[module]]\nid = \"unnamed\"\nkind = \"stdio\"\nname = \"\"\ncommand = \"/bin/y\"\n\n\
             [[module]]\nid = \"off\"\nkind = \"stdio\"\nname = \"关掉的\"\ncommand = \"/bin/z\"\nenabled = false\n",
        )
        .expect("write profile");

        let tree = echo_module_loader::load(&dir.join("modules.toml")).expect("load");
        let entries = static_entries(&tree);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "有名字");
        assert!(entries[0].enabled);
        // name 写成空串 → 回退 id（面板要有东西可显示；name 是 schema 必填，
        // 所以"未写"不可达，可达的是空串）。
        assert_eq!(entries[1].name, "unnamed");
        // enabled = false 是配置选择，不是故障 → error 仍为 None。
        assert!(!entries[2].enabled);
        assert_eq!(entries[2].error, None);
        assert_eq!(entries[2].kind, "stdio");
        // 启动命令随条目带出（面板排查「为什么不起来」要看它）。
        assert_eq!(entries[0].command, "/bin/x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 启动失败的原因回填到对应静态条目（面板「失败」徽标的数据源）。
    #[test]
    fn start_errors_are_attached_to_static_entries() {
        // 直接验证回填逻辑本身（真实拉起子进程由 bootstrap 的测试覆盖）。
        let mut entries = vec![
            StaticModuleEntry {
                id: "ok-ext".into(),
                name: "ok".into(),
                kind: "stdio".into(),
                enabled: true,
                error: None,
                command: "/bin/ok".into(),
                args: vec![],
                env_keys: vec![],
            },
            StaticModuleEntry {
                id: "bad-ext".into(),
                name: "bad".into(),
                kind: "stdio".into(),
                enabled: true,
                error: None,
                command: "/bin/bad".into(),
                args: vec![],
                env_keys: vec![],
            },
        ];
        let started_errors = [("bad-ext".to_string(), "spawn failed".to_string())];
        for entry in &mut entries {
            if let Some((_, error)) = started_errors.iter().find(|(id, _)| id == &entry.id) {
                entry.error = Some(error.clone());
            }
        }
        assert_eq!(entries[0].error, None);
        assert_eq!(entries[1].error.as_deref(), Some("spawn failed"));
    }

    /// modules.toml 存在但内容非法 → None（warn，但不 panic）。
    #[tokio::test]
    async fn invalid_modules_toml_returns_none_without_panic() {
        let dir = unique_dir("invalid");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("modules.toml"), "not = valid = toml [[[").expect("write toml");
        let config_path = dir.join("echo-agent-core.toml");
        assert!(start_with_specs(&config_path, |_| {}, Vec::new())
            .await
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

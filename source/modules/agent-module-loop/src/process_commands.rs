//! **进程级命令**：不属于任何人格、也不该经过 `Agent` 的那些命令。
//!
//! ## 为什么这些命令不该进 `Agent`
//!
//! 改造前 `SaveTeam` / `DeleteTeam` / `ToggleTeam` 走 `Agent::apply_command` 的
//! 分支，内部再 `self.require_admin()` 拿回 `AgentManager` 代办。这有两个问题：
//!
//! 1. **能力放错了层**：人格的增删改是**进程级**操作，但它挂在"某个人格"上；
//! 结果是每个人格都得持有一份管理面引用，而它们永远用不到（命令泵只把命令
//! 交给 `core_agent`）。
//! 2. **静默降级**：`ToggleTeam` 原本是 `None => {}`——未绑定时用户点"启用"
//! 什么都不会发生，也没有日志（2026-10-20 事故的同款形状）。
//!
//! 搬出来之后：`Agent` 的字段里不再有 `admin`，`require_admin()` 删除，
//! `set_host()` 只需绑查询面。**命令泵在路由到 agent 之前先问这里**——问不到
//! 就继续走原来的路径，所以这不是"抢命令"，只是把该在进程层的东西挪回来。
//!
//! ## 与模块命令的关系
//!
//! 顺序是：**模块自我管理面**（[`ModuleAdminHost`]）→ **进程级命令**（本模块）
//! → **人格命令**（`Agent::apply_command` 的内置分支）。管理面排最前是因为
//! 它连人格管理器都不需要（面板一连上就会问模块清单，那时 manager 可能还没
//! 起来）；进程级命令排第二是因为它们**没有归属人格**，落到 agent 上只会多绕一圈。

use std::sync::Arc;

use agent_module_management::protocol::BackendCommand;

use crate::agent::registry::{AgentRegistry, TeamAdmin};
use crate::agent::Agent;
use crate::event::BackendEvent;

/// **模块自我管理面**的执行环境（`RequestModulesList` / `RestartModule`）。
///
/// ## 为什么单独一个结构，而不是并进 [`ProcessCommandHost`]
///
/// 命令泵里那两条命令的处理位置在 `AgentManager` 就绪检查**之前**：
/// 面板一连上管理面就会问清单，而人格管理器可能还没起来。并进
/// `ProcessCommandHost` 会强迫调用方先备好 `admin` / `registry`——那是这两条
/// 命令根本用不到的两样东西。
///
/// ## 为什么这两条命令不在 `Agent::apply_command` 里
///
/// 它们没有 `team_id`、不读任何人格状态、只问宿主"现在挂了什么 / 帮我重启
/// 这个"。此前住在 `apply_command` 里，纯粹因为模块宿主曾是 `Agent` 的字段；
/// 宿主搬去 `agent-module-host` 之后剩下的唯一理由是"命令泵先把命令交给
/// core_agent 再进 apply_command"——那只是**路由路径**，不是归属。
///
/// `emitter` 仍然是 `Arc<Agent>`：事件汇聚点在 `Agent` 上，这是泵这一层的
/// 既有事实（`TeamsList` / `Error` 也走它），不是本命令域的领域依赖。
pub struct ModuleAdminHost {
    /// 事件出口（没有人格归属的事件都从这里发）。
    pub emitter: Arc<Agent>,
    /// 模块宿主。`None` = 未接线（嵌入式部署 / 裸装配）：两条命令回明确错误，
    /// 而不是假装成功——空清单在面板上读作"没装任何模块"，与"链路断了"是两回事。
    pub modules: Option<Arc<agent_module_host::ModuleHost>>,
    /// 运行期重载模块配置的回调（`ReloadModules`）：由组合根注入（读
    /// `modules.toml` → 与当前模块集对账 → 回填宿主各处）。`None` = 未接线。
    /// 运行期重载模块配置的回调（`ReloadModules`）：由组合根注入（读
    /// `modules.toml` → 与当前模块集对账 → 回填宿主各处）。`None` = 未接线。
    pub reload: Option<ModuleReloadFn>,
    /// 模块安装（`InstallModule`）：后台任务本体，由组合根注入。
    pub install: Option<ModuleInstallFn>,
    /// 模块卸载（`UninstallModule`）：后台任务本体，由组合根注入。
    pub uninstall: Option<ModuleUninstallFn>,
}

/// 运行期重载模块配置的回调（`ReloadModules` 命令的实现）。
///
/// 由组合根注入：读 `modules.toml` → 与当前模块集对账 → 回填宿主各处
/// （门控壳 / 外部 handles / 工具 / 技能）。返回面向用户的一句话（成功时）
/// 或错误原因（失败时）。
///
/// 定义在命令层而不是模块里：`ReloadModules` 是**宿主自管命令**
/// （`HOST_RESERVED_COMMANDS`），实现细节（哪里读配置、怎么对账）属于
/// 组合根；这里只要一个可调用的钩子。
pub type ModuleReloadFn = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

/// 模块安装任务的回调（`InstallModule` 命令的实现）。
///
/// 由组合根注入，返回的 future 会被 `tokio::spawn` 成后台任务（git clone /
/// cargo build 可能持续数分钟，不能占住命令泵）。进度、最终 `Notice` 与
/// `ModulesList` 刷新都由这个任务自己发。
pub type ModuleInstallFn = Arc<
    dyn Fn(
            agent_module_management::protocol::ModuleSource,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// 模块卸载任务的回调（`UninstallModule` 命令的实现）。同 [`ModuleInstallFn`]。
pub type ModuleUninstallFn = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

impl ModuleAdminHost {
    fn emit(&self, event: BackendEvent) {
        self.emitter.emit(event);
    }

    fn error(&self, message: impl Into<String>) {
        self.emit(BackendEvent::Error {
            session_id: None,
            message: message.into(),
        });
    }

    /// 认领并处理一条模块自我管理面命令；返回 `true` = 已处理。
    pub async fn try_handle(&self, cmd: &BackendCommand) -> bool {
        match cmd {
            BackendCommand::RequestModulesList => {
                self.emit_modules_list();
                true
            }
            BackendCommand::RestartModule { id } => {
                self.restart_module(id).await;
                true
            }
            BackendCommand::ReloadModules => {
                self.reload_modules().await;
                true
            }
            BackendCommand::InstallModule { source } => {
                match &self.install {
                    Some(install) => {
                        tokio::spawn(install(source.clone()));
                    }
                    None => self.error("安装模块命令未在进程级被处理（模块包管理未接线）"),
                }
                true
            }
            BackendCommand::UninstallModule { id } => {
                match &self.uninstall {
                    Some(uninstall) => {
                        tokio::spawn(uninstall(id.clone()));
                    }
                    None => self.error("卸载模块命令未在进程级被处理（模块包管理未接线）"),
                }
                true
            }
            _ => false,
        }
    }

    /// 回一份模块清单（`ModulesList`）。
    ///
    /// 投影由宿主出（`ModuleHost::modules_list`）——这里只负责把它接到事件出口上。
    fn emit_modules_list(&self) {
        let Some(modules) = &self.modules else {
            self.error("模块清单命令未在进程级被处理（模块宿主未接线）");
            return;
        };
        self.emit(BackendEvent::ModulesList {
            modules: modules.modules_list(),
        });
    }

    /// 重载模块配置：调组合根注入的钩子（重读 modules.toml + 对账 + 回填）。
    ///
    /// 成败都回 `Notice`（`session_id: None` = 全局操作，所有窗口可见）并重发
    /// 一份 `ModulesList`——面板的清单在重载后立刻反映新集合。失败时同样刷新：
    /// 对账可能是**部分**成功（有的起、有的失败）。
    async fn reload_modules(&self) {
        let Some(reload) = &self.reload else {
            self.error("重载模块配置命令未在进程级被处理（模块重载器未接线）");
            return;
        };
        let result = reload().await;
        let ok = result.is_ok();
        let message = match result {
            Ok(message) => message,
            Err(error) => error,
        };
        self.emit(BackendEvent::Notice {
            team_id: None,
            session_id: None,
            ok,
            message,
        });
        self.emit_modules_list();
    }

    /// 重启一个模块，并把结果与刷新后的清单都推给面板。
    ///
    /// 成败都回 `ModuleOpResult`：面板无法从"没有回执"区分"操作成功"与
    /// "命令丢了"，只能靠超时猜。
    async fn restart_module(&self, id: &str) {
        let Some(modules) = &self.modules else {
            self.error("重启模块命令未在进程级被处理（模块宿主未接线）");
            return;
        };
        let result = modules.restart_module(id).await;
        self.emit(BackendEvent::ModuleOpResult {
            id: id.to_string(),
            op: "restart".into(),
            ok: result.is_ok(),
            message: match &result {
                Ok(()) => format!("{id} 已重启"),
                Err(error) => format!("restart {id} failed: {error}"),
            },
        });
        // 两种结果都刷新列表：失败时状态同样可能已变（停下来了但没起来）。
        self.emit_modules_list();
    }
}

/// 凭证索取命令的执行环境（`RequestCredential` / `SubmitCredential` …）。
///
/// ## 为什么单独一个结构，而不是并进 [`ProcessCommandHost`]
///
/// 和 [`ModuleAdminHost`] 同一条理由：**凭证不属于任何人格**，也不需要人格
/// 管理器。并进 `ProcessCommandHost` 会让这些命令在"manager 尚未就绪"的窗口里
/// 落到 agent 上——而那正是用户第一次配置凭证的时刻（装上就配）。
///
/// ## `admin: None` 的语义
///
/// 嵌入式部署没有组合根，也就没有凭证库。那时这五条命令回**明确错误**，
/// 而不是假装成功：静默成功会让面板显示"已保存"，而磁盘上什么都没有。
pub struct CredentialHost {
    /// 事件出口：凭证请求与结果都没有人格归属。
    pub emitter: Arc<Agent>,
    /// 凭证库（组合根装配；`None` = 未接线）。
    pub admin: Option<Arc<dyn echo_defs::credential::CredentialAdmin>>,
}

impl CredentialHost {
    fn emit(&self, event: BackendEvent) {
        self.emitter.emit(event);
    }

    fn error(&self, message: impl Into<String>) {
        self.emit(BackendEvent::Error {
            session_id: None,
            message: message.into(),
        });
    }

    /// 认领并处理一条凭证命令；返回 `true` = 已处理。
    ///
    /// **每条命令都必有回执**：`RequestCredential` 回 `CredentialRequested`
    /// 或 `Error`；`SubmitCredential` 回 `CredentialResolved`（成功与失败都回）。
    /// 失败不回落的话面板会一直停在"提交中"，用户只能刷新页面——这条教训在
    /// `InvokeModuleOp` 上已经付过一次。
    pub async fn try_handle(&self, cmd: &BackendCommand) -> bool {
        match cmd {
            BackendCommand::RequestCredential { target } => match &self.admin {
                Some(admin) => match admin.request(target) {
                    Ok(request) => self.emit(BackendEvent::CredentialRequested { request }),
                    Err(error) => self.error(error),
                },
                None => self.error("凭证库未接线（嵌入式部署无此能力）"),
            },
            // 专用提交不走长期凭证库，也不把明文交给聊天或模块分发。
            BackendCommand::SubmitCredential { id, values } if id == "configure-github-release" => {
                if let Err(message) = self.emitter.submit_release_secret(values).await {
                    self.error(message);
                }
            }
            BackendCommand::SubmitCredential { id, values } => match &self.admin {
                Some(admin) => match admin.submit(id, values.clone()) {
                    Ok(target) => {
                        self.emit(BackendEvent::CredentialResolved {
                            id: id.clone(),
                            target,
                            ok: true,
                            error: None,
                        });
                        // 顺手回一份新清单：面板提交完必然要刷新状态，让它少发
                        // 一条命令，也少一个"清单与事实不一致"的窗口。
                        self.emit_list();
                    }
                    Err(error) => self.emit(BackendEvent::CredentialResolved {
                        id: id.clone(),
                        target: String::new(),
                        ok: false,
                        error: Some(error),
                    }),
                },
                None => self.emit(BackendEvent::CredentialResolved {
                    id: id.clone(),
                    target: String::new(),
                    ok: false,
                    error: Some("凭证库未接线（嵌入式部署无此能力）".into()),
                }),
            },
            BackendCommand::CancelCredential { id } => {
                if let Some(admin) = &self.admin {
                    admin.cancel(id);
                }
                // 取消也回一条 Resolved：面板据此收掉弹层。没有它的话，用户点
                // 「取消」后弹层要等超时才消失——看起来像按钮没反应。
                self.emit(BackendEvent::CredentialResolved {
                    id: id.clone(),
                    target: String::new(),
                    ok: true,
                    error: None,
                });
            }
            BackendCommand::RequestCredentialList => self.emit_list(),
            BackendCommand::DeleteCredential { target } => match &self.admin {
                Some(admin) => {
                    // 删一个不存在的：幂等成功。用户视角"它已经没了"，报错只会
                    // 让他怀疑自己点错了。
                    admin.remove(target);
                    self.emit_list();
                }
                None => self.error("凭证库未接线（嵌入式部署无此能力）"),
            },
            _ => return false,
        }
        true
    }

    fn emit_list(&self) {
        let items = match &self.admin {
            Some(admin) => admin.list(),
            None => Vec::new(),
        };
        self.emit(BackendEvent::CredentialList { items });
    }
}

/// 进程级命令的执行环境。
///
/// 前三个都是组合根在装配期就能拿到的：`admin` / `registry` 是同一个
/// `AgentManager` 的两个面向，`emitter` 是那个"没有人格身份"的管理面 agent
/// （命令泵本来就把它当默认接收者）。
pub struct ProcessCommandHost {
    /// 团队管理面（增删改人格）。
    pub admin: Arc<dyn TeamAdmin>,
    /// 兄弟查询面（保存后要找回目标 agent 应用新能力）。
    pub registry: Arc<dyn AgentRegistry>,
    /// 事件出口：没有人格归属的 `TeamsList` / `Error` 从这里发。
    pub emitter: Arc<Agent>,
    /// 面板服务分发面（`InvokeService`，2026-11）。
    ///
    /// `Option` 是**部署差异**而不是"待回填"：嵌入式部署（没有 Core 组合根）
    /// 不装服务表，那种部署里 `InvokeService` 应当回一条明确错误，而不是假装
    /// 成功（空结果会被人误读成"这个服务没有数据"）。
    pub panel_services: Option<Arc<dyn echo_defs::panel_service::PanelServiceInvoker>>,
}

impl ProcessCommandHost {
    /// 发一条事件（走管理面 agent 的出口，与改造前一致）。
    fn emit(&self, event: BackendEvent) {
        self.emitter.emit(event);
    }

    fn error(&self, message: impl Into<String>) {
        self.emit(BackendEvent::Error {
            session_id: None,
            message: message.into(),
        });
    }
}

/// 尝试按**进程级**语义处理一条命令。
///
/// 返回 `true` = 已处理（调用方不要再路由给任何 agent）；`false` = 不归这里，
/// 继续走原路径。**不 panic、不吞错**：处理失败一律回可见的 `Error` 事件。
pub async fn try_handle(cmd: &BackendCommand, host: &ProcessCommandHost) -> bool {
    match cmd {
        BackendCommand::SaveTeam { .. } => {
            save_team(cmd, host).await;
            true
        }
        BackendCommand::DeleteTeam { id } => {
            delete_team(host, id).await;
            true
        }
        BackendCommand::ToggleTeam { id, enabled } => {
            toggle_team(host, id, *enabled).await;
            true
        }
        // API 改名：改的是**全局供应商池**（`[agent].api_profiles`），不是某个
        // 人格的私有状态；它还要把 `[agent.teams.*].api_profile` 的引用一起改。
        // 所以它同样是进程级的——但具体逻辑留在 `Agent`（它要动 ModelService
        // 与配置持久化），这里只负责把管理面递进去。
        BackendCommand::RenameApi { from, to } => {
            host.emitter.rename_api(from, to, Some(&host.admin)).await;
            true
        }
        // 面板服务调用（`InvokeService`，2026-11）：与上面几条同一层级——
        // 服务由模块登记、没有归属人格，落到 `Agent::apply_command` 只会多绕
        // 一圈（且人格被禁用的部署里根本没人接）。
        //
        // **必回一条 `ServiceInvokeResult`**：服务未登记 / 方法未声明 / 服务
        // 自己失败都要让调用方拿到显式原因。这是 2026-11 `InvokeModuleOp` 的
        // 教训——面板曾经因为"命令发出去了、没人应答"一路等到 20s 超时。
        BackendCommand::InvokeService {
            service,
            method,
            payload,
            request_id,
        } => {
            let result = match &host.panel_services {
                Some(invoker) => invoker.invoke(service, method, payload.clone()).await,
                None => {
                    Err("面板服务通道未接线（宿主未装服务注册表；嵌入式部署无此能力）".to_string())
                }
            };
            match result {
                Ok(data) => host.emit(BackendEvent::ServiceInvokeResult {
                    service: service.clone(),
                    method: method.clone(),
                    request_id: request_id.clone(),
                    ok: true,
                    data,
                    error: None,
                }),
                Err(error) => host.emit(BackendEvent::ServiceInvokeResult {
                    service: service.clone(),
                    method: method.clone(),
                    request_id: request_id.clone(),
                    ok: false,
                    data: serde_json::Value::Null,
                    error: Some(error),
                }),
            }
            true
        }
        _ => false,
    }
}

/// 保存（新建或覆盖）一个人格，并对运行中的它立即应用新能力。
async fn save_team(cmd: &BackendCommand, host: &ProcessCommandHost) {
    let BackendCommand::SaveTeam {
        id,
        name,
        description,
        system_prompt,
        enabled,
        system_skills,
        disabled_tools,
        disabled_skills,
        enabled_modules,
        enabled_tools,
        enabled_skills,
        memory_limit_tokens,
        context_window_tokens,
        api_profile,
    } = cmd
    else {
        return;
    };
    let profile = crate::config::AgentProfile {
        system_skills: system_skills.clone(),
        name: name.clone(),
        description: description.clone(),
        system_prompt: system_prompt.clone(),
        enabled: *enabled,
        disabled_tools: disabled_tools.clone(),
        disabled_skills: disabled_skills.clone(),
        enabled_modules: enabled_modules.clone(),
        enabled_tools: enabled_tools.clone(),
        enabled_skills: enabled_skills.clone(),
        memory_limit_tokens: *memory_limit_tokens,
        context_window_tokens: *context_window_tokens,
        api_profile: api_profile.clone(),
    };
    match save_profile_and_apply(&host.admin, host.registry.as_ref(), &host.emitter, id, profile).await {
        Ok(()) => host.error(format!("agent {id} saved")),
        Err(message) => host.error(message),
    }
}

/// 保存一份人格配置，并对运行中的实例立即应用（`SaveTeam` 与 `manage_agents` 工具共用）。
///
/// 返回 `Ok(())` = 已落盘、已应用、已广播 `TeamsList`；`Err(原因)` = 没存成。
/// 回执文案（`Error{"agent X saved"}` / 面板提示）留给调用方——命令泵要回执，
/// 工具把自己的结果文本交回模型。
pub async fn save_profile_and_apply(
    admin: &Arc<dyn TeamAdmin>,
    registry: &dyn AgentRegistry,
    emitter: &Arc<Agent>,
    id: &str,
    profile: crate::config::AgentProfile,
) -> Result<(), String> {
    // 保存可能**重建**这个实例（新建 / 从禁用转启用）。先等上一代的下线
    // 收尾跑完（停后台任务 + 等 turn 排空 + 最终保存）：否则新一代的加载与
    // 上一代的最终落盘会交错，旧代后落地就把新代的数据盖回旧快照（2026-11 C）。
    //
    // 等不干净（收尾失败）→ **放弃**这次重建：`save_profile` 里也有同一把
    // 入口闸，但这里先给出可读的失败原因（命令泵只回一条 Error 事件）。
    if profile.enabled {
        if let Err(error) = admin.await_retirement(id).await {
            tracing::error!(team = %id, %error, "rebuild refused: previous retirement incomplete");
            return Err(format!(
                "agent {id} 的上一代收尾未完成，暂不能保存/启用：{error}"
            ));
        }
    }
    Arc::clone(admin)
        .save_profile(id, profile.clone())
        .map_err(|e| format!("save agent failed: {e}"))?;
    // 勾选变化立即生效：对运行中的目标 agent 重新发现技能文件（覆盖用户手动
    // 新增/修改的 SKILL.md），再应用新的启用/禁用白名单，最后推送技能列表。
    if let Some(target) = registry.resolve(id) {
        let dir = target.model.config.read().await.skills_dir.clone();
        if let Err(e) = target.reload_skills(&dir).await {
            tracing::warn!(error = %e, agent = %id, "skill reload after team save failed");
        }
        target.apply_capabilities(&profile).await;
        // 技能清单要**从 `emitter`（进程级核心服务代理）发，不能从 `target` 发**：
        // `SkillsList.enabled` 是**全局启停态**（面板技能页的开关读它），而
        // `target` 的注册表刚被 `apply_capabilities` 按人格白名单过滤过——从
        // 人格发等于把「这个人格没勾的技能」广播成「全局已禁用」：面板上其它
        // 技能整片变暗（实测保存 Coder-001 后 13 个技能只剩 3 个 enabled）。
        emitter.emit_skills_list().await;
        // Persona 级 API 引用变更：立即重建该 persona 的 provider（以管理面
        // agent 的全局配置为池基准）。
        target.set_persona_api(profile.api_profile.clone()).await;
        let global_cfg = emitter.model.config.read().await.clone();
        target.apply_persona_api(&global_cfg).await;
        // token 预算热更（2026-10 审计 🔴 修复）：此前只在构造 TrunkStore 时
        // 取一次，保存后运行中 agent 仍用旧预算直到重启。与工厂（main.rs 装配）
        // 同口径：per-persona 覆盖全局 cfg 后再算有效预算（None = 继承）。
        let mut budget_cfg = global_cfg;
        if profile.memory_limit_tokens.is_some() {
            budget_cfg.memory_limit_tokens = profile.memory_limit_tokens;
        }
        if profile.context_window_tokens.is_some() {
            budget_cfg.context_window_tokens = profile.context_window_tokens;
        }
        target
            .trunk
            .set_memory_limit_tokens(budget_cfg.effective_memory_limit_tokens());
        // 后台任务（周期保存 + 模块热重载）在**最终配置之后**启动：此刻才刚
        // 应用完能力门控 / persona API / 预算（2026-11 C 复审）。幂等，已起的
        // 一代不会因此多出第二个写者；已退场的一代会被拒绝。
        target.start_background_tasks();
    }
    // 2026-12 修：`emit_teams_list` 原在 `if let Some(target) = resolve(id)`
    // 里面——保存一个**已停用**（不在运行）的人格时根本没有 `target`，整条
    // 分支不执行，一条 `TeamsList` 都不发（只回 `Error{"agent X saved"}`）。
    // 面板上表现为：改完停用的人格保存，列表/详情都不动，只能 F5。
    emitter.emit_teams_list().await;
    Ok(())
}

/// 删除一个人格。
async fn delete_team(host: &ProcessCommandHost, id: &str) {
    match host.admin.delete_profile(id) {
        Ok(()) => {
            host.emitter.emit_teams_list().await;
            host.error(format!("agent {id} deleted"));
        }
        Err(e) => host.error(format!("delete agent failed: {e}")),
    }
}

/// 启用 / 禁用一个已存在的人格。
async fn toggle_team(host: &ProcessCommandHost, id: &str, enabled: bool) {
    let Some(factory) = host.admin.factory_ref() else {
        tracing::warn!(
            team = %id,
            "agent factory not injected; cannot rebuild persona"
        );
        host.error("agent factory not injected; cannot rebuild persona");
        return;
    };
    // `set_enabled` 的接收者是 `Arc<Self>`（它要把 manager 交给重建出来的
    // agent 做绑定），所以 clone 一份。
    if enabled {
        // 重新启用前先等上一代的收尾（见 save_team 的同款理由）。等不干净
        // 就放弃重建——`set_enabled` 的入口闸会再挡一次，这里先给出原因。
        if let Err(error) = host.admin.await_retirement(id).await {
            tracing::error!(team = %id, %error, "enable refused: previous retirement incomplete");
            host.error(format!(
                "agent {id} 的上一代收尾未完成，暂不能启用：{error}"
            ));
            return;
        }
    }
    match Arc::clone(&host.admin).set_enabled(id, enabled, factory) {
        Ok(()) => {
            // 重新启用的人格：补应用启动期门控（名单 + 全局禁用），否则新实例
            // 以"全开"状态运行到下次保存/重启。
            if enabled {
                if let Some(running) = host.admin.get_running(id) {
                    running.agent.apply_capabilities(&running.profile).await;
                    // 最终配置（能力门控）应用完之后才起后台任务（2026-11 C 复审）。
                    running.agent.start_background_tasks();
                }
            }
            host.emitter.emit_teams_list().await;
            host.error(format!(
                "agent {id} {}",
                if enabled { "enabled" } else { "disabled" }
            ));
        }
        Err(e) => host.error(format!("toggle agent failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 捕获事件出口（`Agent::emit` 的第一站）。
    fn capturing_agent() -> (
        Arc<Agent>,
        Arc<parking_lot::Mutex<Vec<agent_module_management::protocol::BackendEvent>>>,
    ) {
        let agent = Arc::new(Agent::new(
            Arc::new(NullProvider),
            crate::config::AgentConfig::default(),
            crate::skill::SkillRegistry::new(),
            agent_module_tools::ToolRegistry::new(),
            Arc::new(echo_defs::module_instance::InstanceRegistry::new()),
        ));
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        agent.attach_event_sink(Arc::new(move |event| captured.lock().push(event)));
        (agent, seen)
    }

    /// 只满足 `Agent::new` 的最小 provider：这些测试不跑模型。
    struct NullProvider;

    #[async_trait::async_trait]
    impl crate::llm::LlmProvider for NullProvider {
        fn name(&self) -> &str {
            "null"
        }
        fn default_model(&self) -> &str {
            "null"
        }
        async fn chat(
            &self,
            _request: &crate::llm::ChatRequest,
        ) -> Result<crate::llm::ChatResponse, crate::llm::LlmError> {
            Err(crate::llm::LlmError::Config("not used".into()))
        }
        async fn chat_stream(
            &self,
            request: &crate::llm::ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::llm::ChatChunk>,
        ) -> Result<crate::llm::ChatResponse, crate::llm::LlmError> {
            self.chat(request).await
        }
    }

    fn host_with(
        modules: Option<Arc<crate::modules::ModuleHost>>,
    ) -> (
        ModuleAdminHost,
        Arc<parking_lot::Mutex<Vec<agent_module_management::protocol::BackendEvent>>>,
    ) {
        let (agent, seen) = capturing_agent();
        (
            ModuleAdminHost {
                emitter: agent,
                modules,
                reload: None,
                install: None,
                uninstall: None,
            },
            seen,
        )
    }

    /// 未接线 = 明确报错，**不发空清单**。
    ///
    /// 空清单在面板上读作"这个部署一个模块都没装"，与"这条链路断了"是两回事
    /// ——后者要靠一条能看见的错误才查得出来。
    #[tokio::test]
    async fn unwired_host_errors_instead_of_an_empty_list() {
        let (host, seen) = host_with(None);
        assert!(host.try_handle(&BackendCommand::RequestModulesList).await);
        let events = seen.lock();
        assert!(
            matches!(events.as_slice(), [BackendEvent::Error { .. }]),
            "{events:?}"
        );
    }

    /// 接线后回的是宿主算出来的清单（含 `gating` 派生列）。
    #[tokio::test]
    async fn modules_list_comes_from_the_host_projection() {
        let modules = Arc::new(crate::modules::ModuleHost::new());
        modules
            .register_and_mount(Arc::new(echo_module::BuiltinModule::new(
                echo_module::ModuleManifest::builtin(
                    "test.module",
                    "测试模块",
                    "0.0.0",
                    "tool",
                    "只用来验证清单投影",
                ),
                |_ctx| Ok(vec![]),
            )))
            .expect("register + mount");

        let (host, seen) = host_with(Some(modules));
        assert!(host.try_handle(&BackendCommand::RequestModulesList).await);
        let events = seen.lock();
        let Some(BackendEvent::ModulesList { modules }) = events.first() else {
            panic!("期望 ModulesList，得到 {events:?}");
        };
        assert_eq!(modules.len(), 1, "{modules:?}");
        // 作用域由 kind 派生（`tool` → persona），说明投影走的是宿主的算法，
        // 而不是这里另抄了一份。
        assert_eq!(modules[0].gating, "persona");
        assert!(
            modules[0].install.is_none(),
            "没写过 install_info 的模块就没有安装信息（非面板安装）"
        );
    }

    #[test]
    fn builtin_never_inherits_a_stale_install_record() {
        let modules = crate::modules::ModuleHost::new();
        let manifest = echo_module::ModuleManifest::builtin("same.id", "内置", "1", "tool", "");
        modules
            .register_and_mount(Arc::new(echo_module::BuiltinModule::new(manifest, |_| Ok(vec![]))))
            .unwrap();
        modules.set_install_info([(
            "same.id",
            agent_module_management::protocol::ModuleInstallInfo {
                kind: "git".into(),
                ..Default::default()
            },
        )]);
        let list = modules.modules_list();
        assert!(list[0].builtin && list[0].install.is_none());
    }

    /// 面板安装信息经 `set_install_info` 投影到 `ModuleInfo.install`。
    #[tokio::test]
    async fn modules_list_carries_panel_install_info() {
        let modules = Arc::new(crate::modules::ModuleHost::new());
        modules
            .register_and_mount(Arc::new(echo_module::BuiltinModule::new(
                echo_module::ModuleManifest::builtin(
                    "test.module",
                    "测试模块",
                    "0.0.0",
                    "tool",
                    "只用来验证清单投影",
                )
                .with_runtime(echo_module::ModuleRuntime::Subprocess)
                .with_builtin_flag(false),
                |_ctx| Ok(vec![]),
            )))
            .expect("register + mount");
        modules.set_install_info([(
            "test.module",
            agent_module_management::protocol::ModuleInstallInfo {
                kind: "git".into(),
                detail: "https://github.com/EchoLab-Auto/agent-module-x.git".into(),
                branch: Some("main".into()),
                installed_at: 1_700_000_000,
            },
        )]);

        let (host, seen) = host_with(Some(modules));
        assert!(host.try_handle(&BackendCommand::RequestModulesList).await);
        let events = seen.lock();
        let Some(BackendEvent::ModulesList { modules }) = events.first() else {
            panic!("期望 ModulesList，得到 {events:?}");
        };
        assert!(!modules[0].builtin);
        assert_eq!(modules[0].runtime, "subprocess");
        let install = modules[0].install.as_ref().expect("install 字段应有值");
        assert_eq!(install.kind, "git");
        assert_eq!(
            install.detail,
            "https://github.com/EchoLab-Auto/agent-module-x.git"
        );
        assert_eq!(install.branch.as_deref(), Some("main"));
        assert_eq!(install.installed_at, 1_700_000_000);
    }
    /// 不认领别的命令——`try_handle` 返回 false 才会让命令泵继续往下路由。
    #[tokio::test]
    async fn other_commands_are_not_claimed() {
        let (host, seen) = host_with(None);
        for cmd in [
            BackendCommand::RequestTeamsList,
            BackendCommand::RequestToolsList,
        ] {
            assert!(!host.try_handle(&cmd).await, "{cmd:?} 不该被认领");
        }
        assert!(seen.lock().is_empty(), "不该发任何事件");
    }

    /// 重启管理面模块 = 自锁，必须**带原因**拒绝。
    ///
    /// 面板据此把原因显示给用户；一条只说 "failed" 的回执等于让人去翻日志。
    #[tokio::test]
    async fn restart_of_the_management_module_is_refused_with_a_reason() {
        let modules = Arc::new(crate::modules::ModuleHost::new());
        let (host, seen) = host_with(Some(modules));
        let cmd = BackendCommand::RestartModule {
            id: crate::modules::MANAGEMENT_PANEL_MODULE_ID.into(),
        };
        assert!(host.try_handle(&cmd).await);

        let events = seen.lock();
        let Some(BackendEvent::ModuleOpResult {
            ok,
            message,
            op,
            id,
        }) = events.first()
        else {
            panic!("期望 ModuleOpResult，得到 {events:?}");
        };
        assert!(!ok, "管理面模块不许重启");
        assert_eq!(op, "restart");
        assert_eq!(id, crate::modules::MANAGEMENT_PANEL_MODULE_ID);
        assert!(message.contains("Panel"), "原因要讲清后果: {message}");
    }

    /// 重启不存在的模块：失败也回执，且随后刷新清单（失败时状态同样可能已变）。
    #[tokio::test]
    async fn restart_of_an_unknown_module_acks_and_refreshes() {
        let modules = Arc::new(crate::modules::ModuleHost::new());
        let (host, seen) = host_with(Some(modules));
        let cmd = BackendCommand::RestartModule {
            id: "does.not.exist".into(),
        };
        assert!(host.try_handle(&cmd).await);

        let events = seen.lock();
        assert!(
            matches!(
                events.as_slice(),
                [
                    BackendEvent::ModuleOpResult { ok: false, .. },
                    BackendEvent::ModulesList { .. }
                ]
            ),
            "期望 [ModuleOpResult(失败), ModulesList]，得到 {events:?}"
        );
    }

    /// 重启未接线的宿主：明确报错，不回"重启成功"。
    #[tokio::test]
    async fn restart_without_a_host_errors() {
        let (host, seen) = host_with(None);
        let cmd = BackendCommand::RestartModule { id: "any".into() };
        assert!(host.try_handle(&cmd).await);
        assert!(
            matches!(seen.lock().as_slice(), [BackendEvent::Error { .. }]),
            "未接线应回 Error"
        );
    }

    /// 安装 / 卸载命令：由本层认领并 spawn 后台任务（不阻塞命令泵）。
    #[tokio::test]
    async fn install_and_uninstall_commands_are_dispatched_in_background() {
        let (agent, _seen) = capturing_agent();
        let installed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let uninstalled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let install: ModuleInstallFn = {
            let installed = installed.clone();
            Arc::new(move |_source| {
                let installed = installed.clone();
                Box::pin(async move {
                    installed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
        };
        let uninstall: ModuleUninstallFn = {
            let uninstalled = uninstalled.clone();
            Arc::new(move |_id| {
                let uninstalled = uninstalled.clone();
                Box::pin(async move {
                    uninstalled.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
        };
        let host = ModuleAdminHost {
            emitter: agent,
            modules: None,
            reload: None,
            install: Some(install),
            uninstall: Some(uninstall),
        };
        assert!(
            host.try_handle(&BackendCommand::InstallModule {
                source: agent_module_management::protocol::ModuleSource::Dir {
                    path: "/tmp/x".into()
                },
            })
            .await
        );
        assert!(
            host.try_handle(&BackendCommand::UninstallModule { id: "x".into() })
                .await
        );
        tokio::task::yield_now().await;
        assert_eq!(installed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(uninstalled.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// 未接线时安装命令回明确错误（不是静默成功）。
    #[tokio::test]
    async fn install_without_wiring_errors() {
        let (host, seen) = host_with(None);
        assert!(
            host.try_handle(&BackendCommand::InstallModule {
                source: agent_module_management::protocol::ModuleSource::Dir { path: "/x".into() },
            })
            .await
        );
        assert!(matches!(
            seen.lock().as_slice(),
            [BackendEvent::Error { .. }]
        ));
    }

    /// 保存人格后广播的技能清单必须是**全局视角**（从进程级核心服务代理发），
    /// 不能从目标人格发。
    ///
    /// 回归：`SkillsList.enabled` 是全局启停态（面板技能页读它），而目标人格的
    /// 技能注册表刚被 `apply_capabilities` 按**人格白名单**过滤过——从人格发会
    /// 把「这个人格没勾的技能」广播成「全局已禁用」。实测保存 Coder-001（白名单
    /// 3 个技能）后，13 个技能只剩 3 个 enabled，面板上其它技能整片变暗。
    #[tokio::test]
    async fn save_emits_global_skills_list_not_the_personas_gated_view() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// 只记录「谁被要求广播技能清单」的最小型控制器（其余方法用缺省的 no-op）。
        struct CountingController(Arc<AtomicUsize>);

        #[async_trait::async_trait]
        impl echo_defs::prompt::NamedCapabilityController for CountingController {
            async fn apply(&self, _enabled: Vec<String>, _disabled: Vec<String>, _global: Vec<String>) {}
            async fn emit_list(&self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        struct NoopRefresher;

        impl echo_defs::prompt::PromptRefresher for NoopRefresher {
            fn refresh(&self, _context: &serde_json::Value) {}
        }

        let (target, _target_events) = capturing_agent();
        let target_for_factory = Arc::clone(&target);
        let mut raw = crate::config::AgentConfig::default();
        raw.teams.insert(
            "coder".to_string(),
            crate::config::TeamMember {
                name: "Coder".into(),
                enabled: true,
                enabled_skills: vec!["only-this".into()],
                ..Default::default()
            },
        );
        let manager = Arc::new(crate::agent_manager::AgentManager::build(
            &raw,
            move |_id, _profile| Arc::clone(&target_for_factory),
        ));

        let persona_emits = Arc::new(AtomicUsize::new(0));
        target.attach_prompt_pipeline(
            Arc::new(NoopRefresher),
            Arc::new(CountingController(Arc::clone(&persona_emits))),
        );
        let (emitter, _emitter_events) = capturing_agent();
        let core_emits = Arc::new(AtomicUsize::new(0));
        emitter.attach_prompt_pipeline(
            Arc::new(NoopRefresher),
            Arc::new(CountingController(Arc::clone(&core_emits))),
        );

        let admin: Arc<dyn super::TeamAdmin> = Arc::clone(&manager) as Arc<dyn super::TeamAdmin>;
        super::save_profile_and_apply(
            &admin,
            manager.as_ref(),
            &emitter,
            "coder",
            crate::config::TeamMember {
                name: "Coder".into(),
                enabled: true,
                enabled_skills: vec!["only-this".into()],
                ..Default::default()
            },
        )
        .await
        .expect("save ok");

        assert_eq!(
            core_emits.load(Ordering::SeqCst),
            1,
            "应当从进程级核心服务代理广播一次全局技能清单"
        );
        assert_eq!(
            persona_emits.load(Ordering::SeqCst),
            0,
            "不能从人格（白名单已生效的注册表）广播技能清单"
        );
    }
}

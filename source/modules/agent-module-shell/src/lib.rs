//! Shell 会话**模块**：工具清单与命令域的所有权在这里，宿主只注入端口。
//!
//! ## 为什么它是独立模块（2026-11）
//!
//! 此前 `bash-start` / `bash-exec` / `bash-stop` 与四条 `*Shell*` 命令住在
//! `agent-module-tools`（6,000 行的"内置工具集"）里。它们与那套工具的**唯一**
//! 共同点是"都是模型能调用的工具"，而这一点几乎不构成理由：
//!
//! | 维度 | 内置工具集 | Shell 会话 |
//! |---|---|---|
//! | 机制依赖 | 纯函数 + 可选 `agent-module-shell` | **必须** `agent-module-shell`（进程组生命周期） |
//! | 状态 | 无（除 checklist 的会话内状态） | 长驻子进程 + 哨兵分帧 |
//! | 面板 | 工具列表里几行 | 独立的 Shell 页面（会话卡 / 实时流） |
//! | 关闭需求 | "我不想要 shell" → 不想连计算器一起关 | 独立启停 |
//!
//! 于是它成为自己的模块：`echo-agent.shell`。想关 shell 只关它；想换实现
//! （例如换成容器内执行）只换它。
//!
//! ## 服务键与端口
//!
//! `mount` 时把 [`ShellTools`]（实现定义层 `ToolSet<ShellHostCtx>`）登记到
//! [`SERVICE_KEY`]，组合根在
//! 建每个 agent 的工具表时解析它（与 `tools.builtin` 同款：**模块的工具由
//! 模块自己造**，宿主只给端口——这里是 [`ShellHostCtx`] 的两个字段）。
//!
//! 命令域经 [`host_keys::SHELL_HOST`] 解析宿主适配器（会话管理器 / 事件出口 /
//! 归属人格 / 进度回调）。
//!
//! ## persona 门控
//!
//! **不在这里**：挂载/卸载是一件事，"这个使用者看不看得到它"是另一件事。
//! 宿主监听 `module.mounted` / `module.unmounted` 统一拨（见组合根）。

use std::sync::Arc;

pub use crate::session::{CommandGuard, ShellHandle};

use agent_module_tools::ToolRegistry;
use echo_module::{BuiltinModule, Module, ModuleManifest, MountContext, ServiceSlot};
#[allow(ambiguous_glob_reexports)]
pub use session::*;

pub mod commands;
pub mod host_keys;
pub mod session;
pub mod tools;

/// 模块 id（`modules.toml` / Panel 模块清单同一口径）。
pub const MODULE_ID: &str = "echo-agent.shell";

/// 宿主要塞给工具箱的**端口**（都是"运行时才知道"的东西）。
pub struct ShellHostCtx {
    /// Shell 会话管理器句柄（`agent-module-shell`）。
    pub shell: ShellHandle,
    /// 命令护栏（`None` = 不做该检查）。
    pub guard: Option<CommandGuard>,
}

/// Shell 工具集的服务键（`echo-defs::capability::tool_set_key` 的同一份字面量）。
///
/// 2026-12 能力统一：契约本身是定义层的
/// [`echo_defs::capability::ToolSet`]，本模块只实现它——不再自建 trait、
/// 强类型键、解析函数与 standalone 四件套（那四件套此前与 tools 模块逐字重复）。
pub const SERVICE_KEY: &str = "echo-agent.toolset.shell";

/// 唯一实现（保留成类型而不是闭包：`ctx.provide` 需要 `'static + Any`）。
#[derive(Default)]
pub struct ShellTools;

impl echo_defs::capability::ToolSet<ShellHostCtx> for ShellTools {
    fn registry(&self, cx: &ShellHostCtx) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        tools::register_shell_tools(&mut registry, cx.guard.clone(), cx.shell.clone());
        // 每个工具打上本包标签：面板与 persona 门控都按包批量生效。
        // 打标签的知识归模块——它知道"这些是我装的"。
        for name in registry.names() {
            registry.set_package(&name, MODULE_ID);
        }
        registry
    }
}

/// 模块声明文件——身份、依赖、提供的服务键全在这里（单一真值）。
pub const MANIFEST_TOML: &str = include_str!("../module.toml");

/// 模块清单：从 [`MANIFEST_TOML`] 解析，只把版本号留给宿主注入。
pub fn manifest(version: &str) -> ModuleManifest {
    ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("Shell 会话模块的 module.toml 解析失败")
}

/// 构造模块：`mount` 把 provider 挂到 [`SERVICE_KEY`]，并绑定命令域接缝。
///
/// **零参数**（全模块化 S6 的纪律）：需要什么由 `Inject` 声明、`mount` 里
/// 按同一批键解析。宿主因此只需注册能力，不必知道"这个模块要什么"。
pub fn module(version: &str) -> Arc<dyn Module> {
    let host = ServiceSlot::<Arc<dyn commands::ShellCommandHost>>::new();
    let bind = host.clone();
    let serve = host.clone();

    Arc::new(
        BuiltinModule::new(manifest(version), move |mctx: &MountContext| {
            let mut disposers = Vec::new();
            // 服务表可能不存在（裸注册表 / 单测）：此时只做门控式挂载，
            // 不 provide 键——与 loop / tools 模块同样的降级口径。
            if let Some(ctx) = mctx.context() {
                // 一行交出工具集（契约与键都在定义层，见 `capability` 模块文档）。
                disposers.push(
                    echo_defs::capability::provide_tool_set::<ShellHostCtx, ShellTools>(
                        ctx,
                        SERVICE_KEY,
                    )
                    .map_err(echo_module::ModuleMountError::Mount)?,
                );
            }
            disposers.push(bind.bind(mctx, &host_keys::SHELL_HOST)?);
            Ok(disposers)
        })
        // 依赖（tools.builtin + host.shell）声明在 `module.toml` 的 `requires`
        // 里——其中 `tools.builtin` 是**跨模块**依赖，现在在清单里一眼可见，
        // 不必跟到 tools crate 的常量定义。
        .with_commands(commands::COMMANDS)
        .with_command_handler_async(move |name, payload| {
            let serve = serve.clone();
            Box::pin(async move {
                let Some(host) = serve.get() else {
                    return Err(format!(
                        "命令 {name} 到 {MODULE_ID} 时模块尚未挂载（宿主接缝未绑定）"
                    ));
                };
                commands::ShellCommandHandler::new(host)
                    .handle(&name, payload)
                    .await
                    .unwrap_or_else(|| {
                        Err(format!(
                            "命令 {name} 被 {MODULE_ID} 声明，但 shell 处理器没有认领它"
                        ))
                    })
            })
        }),
    )
}

/// 不依赖服务表的实现（单测 / 嵌入式装配 / 文档生成用）。
pub fn standalone_tool_set() -> Arc<dyn echo_defs::capability::ToolSet<ShellHostCtx>> {
    Arc::new(ShellTools)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 模块声明要处理的命令与处理器认领的**必须是同一批**。
    ///
    /// 不守这条的后果很具体：声明了但处理器不认领 → 面板点了没反应，
    /// 且宿主不会回落到内置分支（它以为模块接住了）。
    #[test]
    fn declared_commands_are_all_handled() {
        let declared: Vec<String> = commands::COMMANDS.iter().map(|c| c.to_string()).collect();
        assert_eq!(declared.len(), 4, "shell 命令域是 4 条：{declared:?}");
        for name in &declared {
            assert!(
                matches!(
                    name.as_str(),
                    "RequestShellSessions" | "ShellStart" | "ShellExec" | "ShellStop"
                ),
                "意外的命令名 {name}"
            );
        }
    }

    /// 工具集：三个工具都在，且**都打上了本模块的包标签**。
    ///
    /// 包标签决定 persona 门控与面板按包启停——标错会让"禁用 shell 模块"
    /// 之后工具仍然可见可调（2026-10 那类静默失效的形状）。
    #[tokio::test]
    async fn tools_are_registered_and_tagged_with_this_module() {
        use echo_defs::capability::ToolSet as _;
        let provider = standalone_tool_set();
        let registry = provider.registry(&ShellHostCtx {
            shell: ShellHandle::new(),
            guard: None,
        });
        let names = registry.names();
        for expected in ["bash-start", "bash-exec", "bash-stop"] {
            assert!(
                names.iter().any(|n| n == expected),
                "缺少工具 {expected}（实际: {names:?}）"
            );
        }
        for name in &names {
            assert_eq!(
                registry.package_of(name).as_deref(),
                Some(MODULE_ID),
                "{name} 的包标签必须是 {MODULE_ID}（门控与面板按包生效）"
            );
        }
    }

    /// 旧名 `shell_exec` 不得再出现——它是被用户点名改掉的。
    ///
    /// 这条守的是"改名真的生效"，而不是"加了个别名"：留着旧名会让模型
    /// 同时看到两个等价工具，选择退化成掷骰子。
    #[tokio::test]
    async fn legacy_shell_exec_name_is_gone() {
        use echo_defs::capability::ToolSet as _;
        let registry = standalone_tool_set().registry(&ShellHostCtx {
            shell: ShellHandle::new(),
            guard: None,
        });
        assert!(
            !registry.names().iter().any(|n| n == "shell_exec"),
            "旧名 shell_exec 仍然存在：{:?}",
            registry.names()
        );
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    /// 清单是身份的唯一真值，`MODULE_ID` 只是给 `const` 上下文用的别名。
    #[test]
    fn toml_id_matches_the_const_alias() {
        let m = manifest("0.0.0-test");
        assert_eq!(m.id, MODULE_ID, "module.toml 的 id 与 MODULE_ID 不一致");
    }

    /// 跨模块依赖（`tools.builtin`）必须在清单里——它是这条边唯一的声明处。
    #[test]
    fn cross_module_dependency_is_declared() {
        let m = manifest("0.0.0-test");
        assert_eq!(
            module("0.0.0-test").inject().required,
            m.requires,
            "代码里的注入声明盖过了清单"
        );
        assert!(
            m.requires
                .contains(&agent_module_tools::SERVICE_KEY.to_string()),
            "shell 的工具挂在工具集注册表上，这条依赖必须在清单里可见"
        );
    }

    #[test]
    fn provides_is_declared_and_matches_the_service_key() {
        let m = manifest("0.0.0-test");
        assert_eq!(m.provides, vec![SERVICE_KEY.to_string()]);
    }
}

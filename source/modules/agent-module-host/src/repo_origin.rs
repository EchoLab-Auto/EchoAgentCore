//! 模块**代码归属的仓库**（「外部来源」判据，2026-12）。
//!
//! ## 为什么需要这个维度
//!
//! 面板的「外部来源」徽标此前读 `ModuleDescriptor::builtin`（manifest 是否
//! 编译进本二进制）。但 `builtin` 回答的是「manifest 从哪来」，不是「代码
//! 住在哪个仓库」——本仓的 `echo-agent.mcp` 走 `modules.toml` 的 stdio 条目
//! （`builtin = false`），就被标成了「外部来源」，而它明明在
//! `source/modules/agent-module-mcp`。用户要的语义是：**仓库外**（独立仓）
//! 的模块才叫外部来源。
//!
//! ## 三个维度别混
//!
//! | 字段 | 回答 |
//! |---|---|
//! | `builtin` | manifest 是否编译进本二进制 |
//! | `runtime` | 实现在不在本进程跑 |
//! | `repo_origin` | **代码住在哪个仓库**（本模块） |
//!
//! ## 判据
//!
//! 仓库外（[`EXTERNAL`]）——
//! - 独立仓以 git 依赖编译进二进制的模块：workspace / prodoc / subagent；
//! - EchoAgentPanel 仓的 `agent-module-panel`（`echo-agent.panel.web`）；
//! - 平台实例模块（`echo-agent.instance.<平台>`）：门控壳在本仓，实现进程
//!   `echo-adapter-*` 在独立仓；
//! - 其余 `modules.toml` 的 stdio 条目（checklist 等）：默认仓库外，
//!   除非列在 [`SELF_REPO_SUBPROCESS_IDS`] 里（本仓 `source/modules/*`
//!   构建出来的进程外模块）。
//!
//! 编译进本二进制、且不在上面的独立仓清单里的模块 = 本仓（[`SELF`]）。

/// 本仓（EchoAgentCore，`source/modules/*`）。
pub const SELF: &str = "self";
/// 仓库外（独立仓）。
pub const EXTERNAL: &str = "external";

/// 平台实例模块 id 前缀（实现 `echo-adapter-*` 在独立仓）。
pub const INSTANCE_MODULE_PREFIX: &str = "echo-agent.instance.";

/// 本仓提供的**进程外**（stdio）模块：其余 `modules.toml` stdio 条目一律
/// 仓库外。目前只有 MCP 客户端（`source/modules/agent-module-mcp`）。
pub const SELF_REPO_SUBPROCESS_IDS: [&str; 1] = ["echo-agent.mcp"];

/// 编译进本二进制、但代码住在**独立仓**的模块（Cargo.toml 的 git 依赖）。
///
/// 前三个用各 crate 自己的 `MODULE_ID` 常量（模型 id 的单一真值）；
/// `echo-agent.panel.web` 来自 EchoAgentPanel 仓的 `agent-module-panel`——
/// 本 crate 不依赖它，字面量由 `core` 的单测盯住与
/// `agent_module_panel::MODULE_ID` 一致。
pub fn external_repo_builtin_ids() -> [&'static str; 4] {
    [
        agent_module_workspace::MODULE_ID,
        agent_module_prodoc::MODULE_ID,
        agent_module_subagent::MODULE_ID,
        "echo-agent.panel.web",
    ]
}

/// 模块代码的仓库归属：`self` = 本仓，`external` = 仓库外。
///
/// `builtin` 取 `ModuleDescriptor::builtin`（manifest 是否编译进本二进制）。
pub fn of(id: &str, builtin: bool) -> &'static str {
    if id.starts_with(INSTANCE_MODULE_PREFIX) {
        return EXTERNAL;
    }
    if external_repo_builtin_ids().contains(&id) {
        return EXTERNAL;
    }
    if builtin {
        return SELF;
    }
    if SELF_REPO_SUBPROCESS_IDS.contains(&id) {
        return SELF;
    }
    EXTERNAL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_repo_builtin_modules_are_self() {
        assert_eq!(of("echo-agent.shell", true), SELF);
        assert_eq!(of("echo-agent.tools.builtin", true), SELF);
    }

    #[test]
    fn git_dep_modules_are_external_even_when_builtin() {
        assert_eq!(of(agent_module_workspace::MODULE_ID, true), EXTERNAL);
        assert_eq!(of(agent_module_prodoc::MODULE_ID, true), EXTERNAL);
        assert_eq!(of(agent_module_subagent::MODULE_ID, true), EXTERNAL);
        assert_eq!(of("echo-agent.panel.web", true), EXTERNAL);
    }

    /// MCP 客户端是本仓代码（`source/modules/agent-module-mcp`），走 stdio
    /// 条目（`builtin = false`）也不算仓库外（2026-12 用户报障的口径）。
    #[test]
    fn in_repo_subprocess_module_is_self() {
        assert_eq!(of("echo-agent.mcp", false), SELF);
    }

    #[test]
    fn external_stdio_and_unknown_modules_are_external() {
        assert_eq!(of("echo-agent.checklist", false), EXTERNAL);
        assert_eq!(of("vendor.custom.tool", false), EXTERNAL);
    }

    #[test]
    fn instance_modules_are_external() {
        assert_eq!(of("echo-agent.instance.qq", true), EXTERNAL);
    }
}

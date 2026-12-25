//! 面板管理命令：`mcp.servers` / `mcp.servers.set` / `mcp.servers.reset`。
//!
//! # 为什么走 `Contribution::Command`（宿主 `InvokeModuleOp`）
//!
//! 服务器清单是**本模块自己的领域数据**（哪些 server、怎么启动、连上没有）。
//! 面板「设置 → 工具 → MCP 服务器」要读它、改它、清它——按框架的分工，模块的
//! 私有方法归模块（点分小写词汇），面板经 `InvokeModuleOp` 点名，宿主的门控把
//! 它归为 Frontend-only（模型永远碰不到）。
//!
//! # 写哪儿：用户覆盖层，不是 `modules.toml`
//!
//! 写盘走宿主 `config` 服务（`HostCall service = "config"`），落点是模块自己的
//! **用户覆盖层** `config.json`（`<data>/modules/echo-agent.mcp/config.json`，
//! 宿主合并顺序 `config.json > modules.toml [module.config]`）。`modules.toml`
//! 是运维手写的基线，面板不碰它：覆盖层一清（`mcp.servers.reset` → `config
//! reset`）就回到基线。
//!
//! # 生效
//!
//! 写完只回 `saved: true`。真正生效靠面板随后发 `ReloadModules`：宿主重读
//! `modules.toml` + 覆盖层（`effective_config`）→ 配置变了 → 热替换本模块（新
//! `Hello.config`）→ 刷新每个人格的模块工具表。**不用重启 Core**。
//!
//! # 状态从哪来
//!
//! `mcp.servers` 的 `servers[].status` 读的是各 `ServerHandle` 的实时状态
//! （`idle` / `connecting` / `ready` / `failed`）；`override` 是「覆盖层里有
//! 没有 `servers` 键」（无法确认时 `null`，比如宿主回呼不可用）。

use std::time::Duration;

use echo_module_sdk::{HostClient, InvokeOutcome};
use serde_json::{json, Value};

use crate::client::{ServerHandle, ServerStatus};
use crate::config::parse_servers;
use crate::serve::McpModule;

/// 读服务器清单 + 连接状态（`{servers:[…], override: bool|null}`）。
pub const LIST_METHOD: &str = "mcp.servers";
/// 写一份新的服务器清单到用户覆盖层（`{servers:[…]}`）。
pub const SET_METHOD: &str = "mcp.servers.set";
/// 清空本模块的用户覆盖层（回到 `modules.toml` 的配置）。
pub const RESET_METHOD: &str = "mcp.servers.reset";

/// HostCall `config` 的超时：写覆盖层是本机文件，正常毫秒级；给 10 秒富余，
/// 但不让面板的一次读清单被宿主卡死（面板那边另有 30 秒超时）。
const HOST_CONFIG_TIMEOUT: Duration = Duration::from_secs(10);

/// 这个方法名是不是本模块的管理命令。
pub fn is_admin_method(name: &str) -> bool {
    matches!(name, LIST_METHOD | SET_METHOD | RESET_METHOD)
}

/// 分发一条管理命令。
pub(crate) async fn handle(module: &McpModule, method: &str, payload: Value) -> InvokeOutcome {
    match method {
        LIST_METHOD => list(module).await,
        SET_METHOD => set(module, payload).await,
        RESET_METHOD => reset(module).await,
        other => fail(
            "unknown_method",
            format!("MCP 模块没有这个管理方法：{other}"),
        ),
    }
}

fn fail(code: &str, message: impl Into<String>) -> InvokeOutcome {
    InvokeOutcome::Error {
        code: code.to_string(),
        message: message.into(),
    }
}

/// `mcp.servers`：正在生效的清单（`running_config` = 握手拿到的有效配置）+ 各
/// server 的实时状态 + 覆盖层有没有 `servers` 键。
async fn list(module: &McpModule) -> InvokeOutcome {
    let config = module.running_config();
    let handles = module.handles_snapshot();
    let mut servers = Vec::with_capacity(config.servers.len());
    for spec in &config.servers {
        let mut item = serde_json::to_value(spec).unwrap_or(Value::Null);
        let status = match handles.iter().find(|handle| handle.name == spec.name) {
            Some(handle) => status_json(handle).await,
            // 没有句柄 = 这条没启用（只有 active_servers 才建句柄）。
            None => Value::Null,
        };
        if let Value::Object(map) = &mut item {
            map.insert("status".to_string(), status);
        }
        servers.push(item);
    }
    let override_active = match module.host_client() {
        Some(host) => config_call(&host, "get", json!({}))
            .await
            .ok()
            .map(|value| {
                value
                    .get("overrides")
                    .and_then(|overrides| overrides.get("servers"))
                    .is_some()
            }),
        None => None,
    };
    InvokeOutcome::data(json!({ "servers": servers, "override": override_active }))
}

/// `mcp.servers.set`：校验（与启动同一套 `validate`）→ 归一化成完整形状 →
/// 经宿主 `config` 服务写覆盖层。
async fn set(module: &McpModule, payload: Value) -> InvokeOutcome {
    let Some(raw) = payload.get("servers") else {
        return fail(
            "mcp_bad_config",
            "缺少 servers 数组（载荷形状：{servers:[…]}）",
        );
    };
    let servers = match parse_servers(raw) {
        Ok(list) => list,
        Err(message) => return fail("mcp_bad_config", message),
    };
    // 用模块当前在跑的其它配置拼候选：只换 servers，其余字段（startup_budget_ms
    // / data_dir / tool_prefix / max_result_bytes）保持当前值。
    let candidate = match module.running_config().with_servers(servers) {
        Ok(candidate) => candidate,
        Err(message) => return fail("mcp_bad_config", message),
    };
    // 写回**含缺省值的完整形状**（而不是用户发来的那份可能缺字段的 JSON）：
    // 覆盖层读出来就是一份自解释的清单，将来缺省值改了也不会悄悄变。
    let normalized = match serde_json::to_value(&candidate.servers) {
        Ok(value) => value,
        Err(error) => return fail("mcp_bad_config", format!("servers 序列化失败：{error}")),
    };
    let Some(host) = module.host_client() else {
        return fail(
            "mcp_no_host",
            "宿主回呼不可用（模块没有收到 HostClient），无法写配置",
        );
    };
    match config_call(&host, "set", json!({ "values": { "servers": normalized } })).await {
        Ok(result) => InvokeOutcome::data(json!({
            "saved": true,
            "restart_required": true,
            "host": result,
        })),
        Err(message) => fail(
            "mcp_config_write_failed",
            format!("写入模块用户覆盖层失败：{message}"),
        ),
    }
}

/// `mcp.servers.reset`：清空本模块的用户覆盖层（`config.reset` 删掉整个
/// `config.json`，不只是 `servers` 键——覆盖层里别的键也一并回到
/// `modules.toml` 的值）。
async fn reset(module: &McpModule) -> InvokeOutcome {
    let Some(host) = module.host_client() else {
        return fail(
            "mcp_no_host",
            "宿主回呼不可用（模块没有收到 HostClient），无法清配置",
        );
    };
    match config_call(&host, "reset", json!({})).await {
        Ok(result) => InvokeOutcome::data(json!({
            "cleared": true,
            "restart_required": true,
            "host": result,
        })),
        Err(message) => fail(
            "mcp_config_write_failed",
            format!("清除模块用户覆盖层失败：{message}"),
        ),
    }
}

/// 一个 server 句柄的状态 → 面板可读的 JSON。
async fn status_json(handle: &ServerHandle) -> Value {
    match handle.status().await {
        ServerStatus::Idle => json!({ "state": "idle" }),
        ServerStatus::Connecting => json!({ "state": "connecting" }),
        ServerStatus::Ready { tools, note } => {
            json!({ "state": "ready", "tools": tools, "note": note })
        }
        ServerStatus::Failed { error } => json!({ "state": "failed", "error": error }),
    }
}

async fn config_call(host: &HostClient, method: &str, payload: Value) -> Result<Value, String> {
    host.call_with_timeout("config", method, payload, HOST_CONFIG_TIMEOUT)
        .await
        .map_err(|error| error.to_string())
}

/// 三个管理命令的贡献声明（`contributions()` 里拼在工具之后）。
pub(crate) fn command_contributions() -> Vec<echo_module_sdk::echo_module_api::Contribution> {
    use echo_module_sdk::echo_module_api::{CommandContribution, Contribution};
    vec![
        Contribution::Command(CommandContribution {
            name: LIST_METHOD.to_string(),
            description: "读取 MCP 服务器清单与连接状态（→ {servers:[…], override: bool|null}）"
                .to_string(),
        }),
        Contribution::Command(CommandContribution {
            name: SET_METHOD.to_string(),
            description:
                "写入 MCP 服务器清单到用户覆盖层（{servers:[…]} → {saved, restart_required}）"
                    .to_string(),
        }),
        Contribution::Command(CommandContribution {
            name: RESET_METHOD.to_string(),
            description: "清空本模块的用户覆盖层（回到 modules.toml 的配置）".to_string(),
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admin_methods_are_recognised() {
        assert!(is_admin_method(LIST_METHOD));
        assert!(is_admin_method(SET_METHOD));
        assert!(is_admin_method(RESET_METHOD));
        assert!(!is_admin_method("mcp__memory__create_entities"));
        assert!(!is_admin_method("mcp.servers.unknown"));
    }

    #[test]
    fn command_contributions_name_the_three_methods() {
        let names: Vec<String> = command_contributions()
            .into_iter()
            .map(|contribution| match contribution {
                echo_module_sdk::echo_module_api::Contribution::Command(command) => command.name,
                other => panic!("只应为 Command 贡献：{other:?}"),
            })
            .collect();
        assert_eq!(names, vec![LIST_METHOD, SET_METHOD, RESET_METHOD]);
    }
}

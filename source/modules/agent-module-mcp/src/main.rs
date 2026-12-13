//! `agent-module-mcp` —— MCP 客户端模块的**独立产物**入口。
//!
//! 宿主经 `modules.toml` 的 `kind = "stdio"` 条目拉起它：
//!
//! ```toml
//! [[module]]
//! id = "echo-agent.mcp"
//! kind = "stdio"
//! name = "MCP 客户端"
//! command = "/home/me/.local/libexec/echo-agent-core/modules/agent-module-mcp/agent-module-mcp"
//! enabled = true
//!
//! [module.config]
//! servers = [
//!   { name = "fs", command = "npx", args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"] },
//! ]
//! ```
//!
//! 退出码约定由 SDK 决定：0 = 正常排空 / 收到 `Dispose`，非 0 = 协议或模块
//! 自身出错（宿主按崩溃处理并重启）。

use agent_module_mcp::serve::McpModule;
use echo_module_sdk::serve_stdio;

#[tokio::main]
async fn main() {
    // 日志走 stderr：stdout 是协议帧的独占通道，混进去就是帧损坏。
    //
    // 顺带一提，MCP server 的 stderr 是**继承**的（见 `client::spawn_transport`），
    // 所以它们的日志也会出现在这里，被宿主逐行转发并打上本模块的前缀——
    // 排查"某个 server 为什么起不来"时，第一现场就在 Core 日志里。
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tracing::info!("MCP 客户端模块启动（独立产物）");

    if let Err(error) = serve_stdio(McpModule::new()).await {
        tracing::error!(%error, "MCP 客户端模块异常退出");
        std::process::exit(1);
    }
}

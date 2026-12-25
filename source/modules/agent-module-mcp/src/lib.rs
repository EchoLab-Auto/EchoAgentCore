//! # agent-module-mcp — MCP 客户端模块（`echo-agent.mcp`）
//!
//! 把外部 [Model Context Protocol](https://modelcontextprotocol.io) server 的
//! 工具接进宿主的工具表。模块自己**不实现任何 MCP 语义**：工具名、参数、
//! 返回内容全由那个 server 决定——换一个 server 就是换一批工具，本模块代码不变。
//!
//! ## 为什么是"客户端模块"而不是"把所有内置工具改成 MCP"
//!
//! MCP 的价值是**跨供应商互通**：全世界已经有几百个 server，接进来就白得一
//! 批能力。反过来把自己的工具暴露成 MCP 的收益接近零——没有人会为了调用
//! 内置的 `edit_file` 去装一个 IDE。
//!
//! 所以本模块只做出站（inbound）方向，且是**进程外模块**：零 Core 改动、
//! 第三方 server 崩了不连累宿主。
//!
//! ## 形态
//!
//! ```text
//! Host ──Invoke(tools/call)──▶ 本模块 ──tools/call──▶ MCP server（子进程 / 远程 HTTP）
//!      ◀──InvokeResult────────         ◀──result────
//! ```
//!
//! - 传输：`transport = "stdio"`（缺省，拉起本地子进程）或 `transport = "http"`
//!   （远程 streamable HTTP，配 `url`）。两条路的握手之后完全共用一份代码。
//! - 工具名：`mcp__<server>__<tool>`，压成 `[A-Za-z0-9_-]` 且 ≤64
//!   （provider 的 function-calling 硬约束，见 [`naming`]）。
//! - 工具清单：握手时上报（框架要求 `contributions()` 同步）。慢 server 靠
//!   [`cache`] 在第二次启动时补齐，靠 [`client`] 的监督循环在后台连上。
//! - 图片结果：落媒体库，正文里留 `/media/<id>`（与入站图片、`share_file`
//!   同一个目录，链路上不传 base64）。
//!
//! ## 未做的部分（明确的边界，不是遗漏）
//!
//! - **鉴权的刷新**：`headers` 里写的 token 是静态的（没有 OAuth 流程、不会
//!   自动续期）。token 过期表现为握手/调用失败，需要改配置重启。
//! - **代理**：宿主只给子进程模块注册了 `sanitizer` 一个 HostCall 服务，
//!   `echo-agent.host.proxy` 是进程内的 `Ctx` 服务，本模块够不着。远程 server
//! - **代理**：宿主只给子进程模块注册了 `sanitizer` 一个 HostCall 服务，
//!   `echo-agent.host.proxy` 是进程内的 `Ctx` 服务，本模块够不着。远程 server
//!   要走代理只能自己在 `[module.env]` 里配 `HTTPS_PROXY`（注意是**模块进程**
//!   的环境，不是 `servers[].env`——http 没有子进程）。这条路径有效：rmcp 用
//!   `reqwest::Client::default()` 建 client，而 reqwest 默认就启用系统代理
//!   （只有显式 `add_proxy` 才会关掉），所以环境变量会被读到。这是刻意的取舍：
//!   为了拿一个地址而把模块改成进程内，会让"第三方 server 崩了连累宿主"变成
//!   真实风险。
//!   persona）。所以新增 server / server 升级工具之后要**重载模块配置**
//!   （`ReloadModules`；面板「MCP 服务器」保存后会自动发）。
//! - **`sampling` / `roots` / `elicitation`**（服务端反向请求）：rmcp 的客户端
//!   handler 是 `()`，这些能力没协商，server 也就不会发。

// 不启用 `missing_docs`：本 crate 的公开面是"给宿主协议层用的实现细节"
// （`ToolTable` / `ServerHandle` 之类），逐字段写文档只会产出 "工具名" 这种
// 复述型注释。真正需要解释的东西——为什么这样接线、失败形态长什么样——写在
// 各模块头部的长注释里，那些才是下次改代码时要读的部分。

/// 面板管理命令（`mcp.servers` / `mcp.servers.set` / `mcp.servers.reset`）。
pub mod admin;
/// 工具清单缓存（`tools-cache.json`）。
pub mod cache;
/// 一个 server 的连接与监督循环。
pub mod client;
/// `[module.config]` 的形状。
pub mod config;
/// `CallToolResult` → 宿主结果。
pub mod invoke;
/// 模块身份（`module.toml`）。
pub mod manifest;
/// 工具名映射（合规 + 去重 + 长度上限）。
pub mod naming;
/// 协议侧入口（`ModuleHandler`）。
pub mod serve;
/// 工具表装配（多 server 合成一张表）。
pub mod tools;

/// 模块 id（`modules.toml` 与面板模块清单同一口径）。
pub const MODULE_ID: &str = "echo-agent.mcp";

pub use manifest::manifest;
pub use serve::McpModule;

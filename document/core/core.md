---
prodoc: true
id: core
title: "Core 后端"
x: 348
y: 1722
link: ["frame | 框架（内核）", "modules | 模块化设计"]
---

# Core 框架

> **定位**：本文是 **Core 后端**的入口页——Core 是什么、由哪两支组成、进程与运行速览、配置从哪读。读者：初次接触 Core 的开发者。
> 组成细节：[框架（内核）](./frame.md)、[模块化设计](../modules/modules.md)；运维见 [部署与自更新](../ops/deploy.md)，配置机制见 [配置持久化](./config-persistence.md)。

## Core 的组成

Core（EchoAgentCore）是 Agent 后端核心服务，Rust 实现。组合根在 `source/modules/core/src/main.rs`；框架核心与循环在 `source/modules/agent-module-loop`（`agent/`）；模块机制在 `source/modules/`，内置模块实现各自成 crate；宿主侧 `packages/` 只剩三个仍内联的包（在 `agent-module-loop/src/packages/`）：`tools_builtin`（只做端口接线——工具实现全在 `agent-module-tools`）/ `instance_ops`（入站桥）/ `federation`（兼容面）），协议定义在 `source/modules/agent-module-management`。

Core 由两支组成：

- [框架（内核）](./frame.md)：让一切模块都能挂上去的最小机制集——组合与装配、服务定位、事件总线、模块宿主、进程结构；运行时子系统见 [多 Agent 与会话](./agents.md)、[Agent 循环](./agent-loop.md)、[会话记忆](./memory.md)、[多模态输入](./multimodal.md)、[配置持久化](./config-persistence.md)
- [模块化设计](../modules/modules.md)：全部能力以模块装载——内置模块清单、能力开关、外部进程模块、Package 门控

## 进程与运行速览

- 由 systemd 用户服务运行；组合根为 `source/modules/core/src/main.rs`——二进制 / libexec 命名与启动装配顺序见 [框架（内核）](./frame.md)「进程结构」「组合根与启动装配」
- Panel 经 management WebSocket 与 Core 通信（管理面模块提供，见 [模块化设计](../modules/modules.md)）——所有人格事件直投进程级汇聚点，单连接即可看到全部活动，机制见 [框架（内核）](./frame.md)「服务定位与事件」；运维命令与服务管理见 [部署与自更新](../ops/deploy.md)

## 配置入口

配置为 `~/.config/echo-agent-core/core.toml`，主要分段：

| 段 | 内容 |
|---|---|
| `[agent]` | provider/model 与 api profile 池、`memory_limit_tokens`（trunk 记忆预算）与 `context_window_tokens`（配置为正值时，历史预算按窗口的 80% 封顶，最低 200 tokens）、`max_tokens`、`stream_output`、`tool_timeout_secs`、`skills_dir`（+ 只读附加层 `skills_dirs`） |
| `[agent.context]` | 主循环每步强制检查预算；`routes` 配置路由额度，`tool_result_folding` 默认开启，仅折叠符合条件的结果。`budget_mode` 仅用于兼容读取旧配置。见[会话记忆](./memory.md) |
| `[agent.teams.*]` | 各人格定义与能力白名单（`enabled_skills` / `enabled_tools` / `enabled_modules`），可覆盖记忆预算与 `api_profile` |
| `[core]` | management WS 地址与访问令牌 |
| `[instances.<platform>]` | 该平台的模块实例配置（任意平台名均可，宿主按名解析）。**端口分配与门控/名单不在这里**——它们归模块的实例 state 文件（`<配置目录>/<platform>-<实例>.toml`），Core 只透传（`platform` 段是透传表，宿主只读 `enabled` / `command_prefix` / `server.access_token` / `instances` / `module`） |
| `[federation]` | Core↔Core 联邦（`listen` / `node_name` / `[federation.peers.*]`） |
| `[modules.*]` | 模块级配置（如 `[modules.system_prompt]`） |

进程外模块**与内置模块的组合**清单都是同目录的 `modules.toml`（`kind = "stdio"` 登记子进程模块、`kind = "builtin"` 决定内置模块的集合 / 顺序 / 启用态）——装载语义与 `dump-config` 的用法见 [框架（内核）](./frame.md)「组合根与启动装配」；持久化机制、原子写与改名语义见 [配置持久化](./config-persistence.md)。

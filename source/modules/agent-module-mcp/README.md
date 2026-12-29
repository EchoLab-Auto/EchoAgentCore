# agent-module-mcp — MCP 客户端模块

宿主 id `echo-agent.mcp`。把外部 [Model Context Protocol](https://modelcontextprotocol.io)
server 的工具接进宿主的工具表。

模块**不实现任何 MCP 语义**——工具名、参数、返回内容全由 server 决定。换一个
server 就是换一批工具，本模块代码不变。

## 为什么在 Core 仓里，而不是独立仓

它是**协议适配层**（跟 `agent-module-shell`、`agent-module-provider-llm` 同类），
不是业务模块：没有自己的状态模型、持久化与面板 UI。所以不需要独立仓库与独立
发布节奏——`install.sh` / `update.sh` 的 `MODULE_BINARIES` 已经支持"仓内但
进程外"的模块，源码安装会顺带装它。

对照：`agent-module-checklist` 是独立仓，因为它有自己的一套持久化真值。
装上来之后仍要在 `modules.toml` 里写启用行才会真跑——那是部署方的选择，
不是安装器的。

## 配（`modules.toml`）

```toml
[[module]]
id = "echo-agent.mcp"
kind = "stdio"
name = "MCP 客户端"
enabled = true
command = "/home/me/.local/libexec/echo-agent-core/modules/agent-module-mcp/agent-module-mcp"

[module.config]
data_dir = "/home/me/.config/echo-agent-core/mcp"
startup_budget_ms = 3500
max_result_bytes = 262144

[[module.config.servers]]
name = "memory"
[[module.config.servers]]
name = "playwright"
command = "npx"
args = ["-y", "@playwright/mcp@latest", "--headless", "--no-sandbox"]
call_timeout_secs = 180

# 远程 server：走 streamable HTTP 而不是拉起本地进程。
# 主流 SaaS（Notion / Linear / Sentry…）只有这一种形态。
[[module.config.servers]]
name = "linear"
transport = "http"
url = "https://mcp.linear.app/mcp"
[module.config.servers.headers]
Authorization = "Bearer lin_api_xxx"
```

| 键 | 缺省 | 说明 |
|---|---|---|
| `servers[].name` | —— | 参与工具名（`mcp__<name>__<tool>`），必须唯一 |
| `servers[].module` | `echo-agent.mcp` | 归属模块 id：该 server 的工具**随这个模块的人格勾选**生效（没有独立开关，面板折叠显示在模块名下）。不写 = 归属本模块（`echo-agent.mcp`，即「MCP 客户端」）；写 `echo-agent.prodoc` 就是 prodoc 的 MCP |
| `servers[].transport` | `"stdio"` | `"stdio"` 拉起本地子进程；`"http"` 连远程 streamable HTTP 端点 |
| `servers[].command` / `args` | —— | `stdio` 必填：怎么拉起这个 server（`http` 下写它会报错） |
| `servers[].url` | —— | `http` 必填：端点地址（`stdio` 下写它会报错） |
| `servers[].headers` | `{}` | `http` 每次请求附带的头。`Authorization` 要把 scheme 自己写全 |
| `servers[].env` | `{}` | **附加**环境变量（宿主透传的 PATH 仍有效） |
| `servers[].cwd` | 模块进程 cwd | 工作目录 |
| `servers[].call_timeout_secs` | 120 | 单次 `tools/call` 超时 |
| `servers[].enabled` | `true` | 临时停用一个 server 而不删配置 |
| `startup_budget_ms` | 3500 | 握手阶段等 server 就绪的预算；**必须小于宿主的 5 秒握手超时** |
| `data_dir` | `$ECHO_MCP_DATA_DIR` 或 `./mcp` | 工具清单缓存目��� |
| `tool_prefix` | `mcp__` | 工具名前缀 |
| `max_result_bytes` | 262144 | 单次结果文本上限，超出截断并注明 |

**两种传输的"断了"含义不同**：`stdio` 后面是一个子进程，它退出就是能力消失，
模块会退避重连；`http` 是无状态的（每次 `tools/call` 一次独立 POST），端点
中途挂掉不会有日志，失败只从调用侧暴露——错误消息里带 URL。工具表两种情况下
都**不撤**。

**改 `servers` 之后要重载模块配置**（`ReloadModules`，不用重启 Core）：宿主
重读 `modules.toml` + 用户覆盖层 → 本模块热替换重启（新 `Hello.config`）→ 每个
人格的模块工具表从新贡献重建。面板「设置 → 工具 → MCP 服务器」保存时自动发这
条命令。注意：新加的 server 若在握手预算（`startup_budget_ms`）内没连上，它的
工具还不在新贡献里——等它连上后再重载一次（面板会自动补一次）。

## 工具长什么样

- 宿主侧名字：`mcp__<server>__<tool>`，压成 `[A-Za-z0-9_-]` 且 ≤64 字符
  （provider 的 function-calling 硬约束；不合规的名字在宿主注册表里不报错，
  一路到 provider 才把整个请求拒掉）。
- 描述里附一行 `（来自 MCP server「<name>」）`，让模型知道该优先用内置工具
  还是外部工具。
- MCP 工具**没有自己的包**：`package` / `module` 都是归属模块 id（默认 `echo-agent.mcp`）——
  面板的「包（Package）」勾选区不出现 `mcp:<server>`，它们随所属模块在「模块」区的勾选
  生效，并在模块名下折叠显示（见 [工具系统](../../../document/modules/tools.md)）。
- 同一页顶部的「MCP 服务器」区可以新增 / 编辑 / 启停 / 删除 server：读的是本
  模块的 `mcp.servers` 命令，写入走宿主 `config` 服务落在**用户覆盖层**
  （`<data>/modules/echo-agent.mcp/config.json`，不改 `modules.toml`），保存后
  面板自动发 `ReloadModules`。

## 三个设计取舍

### 一、进程外，不是进程内

第三方 server 崩了不连累 Core，且**零 Core 改动**（工具走既有的
`echo-agent.tool` 贡献通道）。代价是拿不到宿主的 `Ctx` 服务——最直接的影响
是**代理要自己配**（见下）。

### 二、代理自己配

宿主只给子进程模块注册了 `sanitizer` 一个回呼服务；`echo-agent.host.proxy`
是进程内的 `Ctx` 服务，模块够不着。远程 server 要走代理时：

```toml
[module.config.servers.env]
HTTPS_PROXY = "http://127.0.0.1:17897"
```

（rmcp 底下的 reqwest 认这个变量。）为了拿一个地址把模块改成进程内并不划算：
那会让"第三方进程崩溃"变成"宿主崩溃"。

### 三、缓存兜底握手预算

宿主握手总超时 5 秒，而 `npx -y` 冷启动常常十几秒。所以工具表缓存到
`<data_dir>/tools-cache.json`：

- **第一次**启动：预算内没连上的 server，它的工具缺席（日志里有原因）；
- **之后**每次启动：先用缓存把工具表填满，慢的 server 在后台连——工具立刻
  可见、可调用，调用时若还没连上会得到"正在连接，会自动重连"的明确错误。

## 失败长什么样

| 现象 | 原因 | 去处 |
|---|---|---|
| 面板看不到任何 `mcp__*` 工具 | server 没连上 | Core 日志里搜 `MCP server 连接失败`，带完整命令行 |
| 调用返回「当前不可用（正在连接）」 | 连接断了或在重连 | 等几秒；反复出现就看日志里 server 的 stderr |
| 调用返回「超过 N 秒没有返回」 | 工具本身慢 | 调大 `call_timeout_secs` |
| 调用返回「server 报的工具级错误」 | server 回 `isError: true` | 那是它自己的业务失败，不是接线问题 |
| 工具名带 `_2` 后缀 | 同 server 两个工具映射后同名 | 换 server，或改 `tool_prefix` |

## 测

```bash
cargo test -p agent-module-mcp
```

三组：

- **单测 37 条**：配置校验、名字映射（合规 / 长度 / 去重）、结果映射、
  缓存失效、工具表确定性重建；
- **`tests/stdio_e2e.rs`**：真拉起一个 MCP server 子进程，走握手 → 列表 →
  调用 → 工具级失败 → 断线检测；
- **`tests/host_protocol.rs`**：像宿主那样用帧协议驱动模块二进制（握手 /
  贡献载荷 / Invoke / 结果编码），以及"起不来的 server 不拖死握手"。

后两组需要 `node`（`test/fake-server.mjs` 是手写 JSON-RPC 的假 server，
故意不用 SDK——两个独立实现能对上，才说明都遵守同一份规范）。没有 `node`
时自动跳过。

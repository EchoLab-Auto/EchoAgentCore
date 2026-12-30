---
prodoc: true
id: architecture
title: "架构总览"
x: 348
y: 0
---

# 架构总览

> **定位**：本文是 EchoAgent 的**架构脊柱**——设计原则、crate 布局与依赖方向、能力接缝、运行时一览、扩展点地图。读者：需要理解系统骨架、准备修改 `source/` 的开发者（治理门禁见 [开发指南](../dev/guide.md)）。
> 阅读入口：[Core 后端](../core/core.md)；内核机制见 [框架（内核）](../core/frame.md) 与 [模块化设计](../modules/modules.md)；运行时子系统见 [多 Agent 与会话](../core/agents.md)、[Agent 循环](../core/agent-loop.md) 等（各见正文链接）。

## 设计原则（dsh 模式）

本仓库按 DeepSeek Harness 的设计模式组织，五条核心原则：

1. **一切皆模块、无特权核心**：agent 循环、模型模块实例、工具、技能、平台模块实例都可挂载/替换；注册是可逆副作用（返回 disposer）。
2. **服务定位 + 依赖注入**：服务以稳定键登记在 `Ctx`（`ctx.llm` / `ctx.loop` / `ctx.sanitizer`）供**可发现性与诊断**；实际消费走显式参数（`AgentBuilder` 收 provider、`set_loop_runner` 收 runner）。宿主以 `modules.toml` 为初始计划，再按模块声明的服务依赖调整挂载顺序。
3. **类型化事件 = 扩展点**：`EventBus` 的 Observe/Waterfall/Parallel/Serial 四种分发；waterfall 是 around-middleware（`next()` 委托、不调即短路）。
4. **能力接缝**：Service Definition / Service Provider / Consumer 三角独立演进、独立成 crate；依赖方向单向无环。
5. **事件溯源会话日志**：日志是唯一事实来源，模型上下文由日志投影——**"模型可见 ⇒ 已记录"**（模型上下文里的每条内容都能在日志中找到出处）；反向不成立：推理（thinking）正文同样入日志以保住显示时序，但投影时跳过、永不进入模型请求。精简只影响工作窗口，旧摘要事件仍可重放。

## Crate 布局与依赖方向

```prodoc-flow
graph BT
  Bin[echo-agent-core<br>组合根]
  Loop[agent-module-loop<br>Agent 编排与领域适配]
  Host[agent-module-host<br>模块挂载与作用域]
  Transport[echo-module-host<br>传输与监督]
  Provider[agent-module-provider-llm]
  Management[agent-module-management<br>管理面 WS]
  Proto[echo-protocol<br>线契约]
  Session[echo-session<br>事件溯源]
  Defs[echo-defs<br>领域词汇与 trait]
  Ctx[echo-context<br>服务与事件]
  Bin --> Loop
  Bin --> Host
  Loop --> Host
  Loop --> Provider
  Loop --> Session
  Host --> Transport
  Host --> Management
  Provider --> Management
  Management --> Proto
  Proto --> Defs
  Session --> Defs
  Defs --> Ctx
```

> 箭头从使用方指向直接依赖，只画主干。完整运行时依赖见各 crate 的 `Cargo.toml`（`[dependencies]`）；允许的依赖方向见 `scripts/deps-policy.txt`。

> **归属（框架外迁）**：下表里带「框架仓」标记的 crate **不在本仓**，
> 而是独立仓库 [echo-fabric-arch](https://github.com/EchoLab-Auto/echo-fabric-arch)
> 提供，具体 git tag 见根 `Cargo.toml` 的 `[workspace.dependencies]`。本仓运行时 crate 位于 `source/modules/`，目录名通常与包名相同，组合根 `core/` 的包名是 `echo-agent-core`。
> **代码来源不决定默认启用状态**：内置清单中的模块默认挂载，外部仓的工作区也默认挂载，内嵌 Panel 则需显式启用。

| Crate | 角色 | 职责 |
|---|---|---|
| `echo-defs` | Service Definition 层 | 全部词汇与 trait：LLM / 工具 / 技能 / 平台消息 / **模块实例** / 媒体 / 会话事件 / 联邦节点；提供 `registry::ToolRegistry`，不依赖 Agent 编排层。模块实例模块（`module_instance`）持有 `ModuleInstance` trait（`tool_specs() -> Vec<ToolSpec>`）/ `InstanceManagement` / `ToolSpec` / `InstanceRegistry` / 状态与错误类型，**平台中立**：没有平台名、没有部署形状——QQ 实现是独立进程模块（独立仓库，stdio 协议，宿主经 `RemoteInstance` 接入） |
| `echo-context` **（框架仓）** | 机制层 | `Ctx` 服务定位、`EventBus` 类型化事件、`Disposer` 可逆注册、`ScopedRegistry`。**零全局态**：不持有进程级单例表——需要共享状态的调用方经 `Ctx` 显式注入 |
| `echo-session` | 事件溯源会话 | `SessionEvent` 事件集（含模型不可见的推理事件）、`EventLog` append-only 持久化、`derive_messages` 投影、**按会话切片投影**（append 的重投影代价只与本次会话相关）、工作窗口选择、旧摘要兼容、`SessionHeader`、v1-v4 兼容迁移。**词汇层**：只导出类型与纯函数，实例与生命周期在 `agent-module-session` |
| `agent-module-host` | **模块宿主**（2026-11 从 `agent-module-loop` 拆出） | 模块注册表 + 挂载计划（`modules.toml` 的行序 / 服务依赖拓扑排序 / kernel 不可禁用）、**人格作用域**（每 persona 一层独立 `Ctx` + 独立注册表）、模块事件回流、命令按作用域分发、子进程模块生命周期控制面、`BUILTIN_MODULE_IDS` / `HOST_RESERVED_COMMANDS` 两张宿主词汇表。**它不认识 `Agent`**：人格身份是令牌 `PersonaKey`（同令牌 = 同一实例，换令牌 = 作用域重建），适配器注册是回调 `PersonaHostProvider`（由持有 `Arc<Agent>` 的那一层注入）——两条接缝都是为了断掉"宿主 ↔ Agent 互相持有"的环 |
| `agent-module-loop` | Agent 编排与循环 | `Agent` / `AgentManager`、提示词与命令分发、`TurnRunner` / `ToolPipeline`，以及进程外贡献的领域适配（`adapter`）。`echo-agent.loop.single` 提供 `loop` 服务，同一会话按 FIFO 串行执行，见 [Agent 循环](../core/agent-loop.md) |
| `echo-protocol` | 线契约 | 定义 `BackendCommand` / `BackendEvent`，Panel 仓的 `web/src/protocol.ts` 镜像协议 |
| `agent-module-provider-llm` | 内置模块：LLM provider（Phase 3 ①） | provider 工厂（OpenAI 兼容 / Anthropic Messages / Ollama，含 DeepSeek `/anthropic` 自动路由、Kimi base_url 归一、OpenCode Go/Zen 会话头注入）+ 计量装饰器（`UsageRecorder` 出口）+ 脱敏装饰器；**API 设置面策略**：池规则（`admin`）、18 条命令域（`commands`）、探针配置解析 / `core.toml` agent 表补丁 / `ApiConfigUpdated` 事件装配 / 「测试 API」全流程（`api_admin`）；**供应商通道能力表**（`channels`：每条通道读哪些字段、能不能查余额——经 `ApiChannels` 事件下发，面板只渲染，见 [前后端职责边界](../dev/frontend-boundary.md)） |
| `agent-module-skills` | 内置模块：技能目录（Phase 3 ③） | `SkillRegistry`（递归发现 + 多目录分层合并 + 热重载状态）、SKILL.md frontmatter 解析、Git 来源安装与 `.sources.json`；模块 id 归一走 `echo_defs::module_id` |
| `agent-module-subagent` | 独立仓内置模块：Subagent 委派（Phase 3 ⑥） | `spawn_subagent` 工具（异步受理 + 立即回执）、`SubagentStore`（取消句柄 + TTL 清扫）、`run_subagent_turn`（隔离上下文的一次性 turn，剥离 spawn 能力防递归）；远程委派经注入的 `RemoteDelegationSink` 上报，模块不依赖联邦实现 |
| `agent-module-workspace` | **独立仓**模块：工作区会话（2026-11 迁出 Core，git 依赖引入） | `WorkspaceStore`（每 persona 一份 JSON，原子写）、`workspace` 工具、只读 git 与文件采集、浏览沙箱解析；宿主只留**只读镜像**（`WorkspaceMirror`）+ 工具代理，模块经 `workspace.changed` 等三条模块事件驱动宿主的会话通道；跨机目录降级为占位（模块不依赖联邦实现） |
| `agent-module-session` | 内置模块：会话子系统（解耦计划 S6） | `TrunkStore` 的实现归属：append-only 事件日志、按会话上下文投影、持久化（tmp+rename 原子写、`save_lock` 串行）、归档轮转（`archives/` 保留 20 份）、按会话维护进程内工作窗口、按需派生显示历史、**会话命令域**（`ClearHistory` / `ArchiveHistory` / `TrimContext`，2026-11 S6 补口自宿主迁入）。mount 只 provide 工厂 `echo-agent.session.factory`（每人格一份 trunk，不是单例）；依赖 `echo-defs`/`agent-module-management`/`echo-session` 词汇 + 模块机制 |
| `agent-module-transcript` | 内置模块：显示层（解耦计划 S8） | 时间线实时投影（`timeline`：哪些事件进面板、字段怎么映射、工具完成态原地合并）+ 会话视图命令域（`session_view`：5 条 `Request*`）。2026-11 自 `agent-module-management` 外置：连接面（WS 中继）与显示面（"面板看到什么"）分轴；与 `agent-module-session` 的历史派生共用 `agent_module_management::timeline_text`。只依赖词汇层与机制层 |
| `agent-module-management` | 内置模块：管理面 WS（Phase 3 ⑧） | 协议再导出、事件桥 `bridge`、显示文本工具 `timeline_text`、Panel 连接中继（`EventBroker` 单接收者 → 每连接一订阅、按序分配 `seq`）、token 鉴权与常量时间比较、端口合并规划 `plan_federation_listen` + fail-closed `validate_merged`、心跳保活；**不需要 Agent 句柄**，只认线契约。显示层已外置到 `agent-module-transcript` |
| `agent-module-tools` | 内置模块：内置工具集（Phase 3 之后的延续工作） | 再导出 `echo_defs::registry::ToolRegistry`，提供 `echo-agent.tools.builtin` 的实现：计算/检索（`calculator`/`web_search`）、模块实例管理（`instance_*`）、编码（`read_file`/`write_file`/`edit_file`/`list_files`/`search_code`/`bash`）。两个外部能力**经注入**：`RemoteInvoker`（`node://` 远程调用）、工作区根——未注入时显式降级（「联邦未接线」），不静默换实现 |
| `agent-module-prodoc` | 独立仓内置模块 | 文档群查询与定位 |
| `agent-module-panel` | 独立仓可选模块 | 内嵌 Panel 服务 |
| `agent-module-proxy` | 出口代理 | 管理网络代理并提供代理地址 |
| `agent-module-mcp` | 进程外模块 | 将 MCP server 工具接入宿主 |
| `echo-module-package` | 模块包 | 打包、安装存储与 `echo-module-pack` 二进制 |
| `agent-module-shell` | 内置模块：Shell 会话 | `echo-agent.shell` 管理持久 Shell 进程、哨兵分帧与进程组生命周期，提供 `bash-start` / `bash-exec` / `bash-stop` 和面板命令；依赖 `agent-module-tools` |
| `agent-module-federation` | 内置模块：联邦执行层（`echo-agent.federation`） | 调用调度路由表（`call_id → oneshot`）、`RemoteTool` 代理工具（`<peer>__<tool>`）、白名单裁决与执行端、工作区跨机查询、联邦命令域；链路握手、认证、心跳与重连见 [联邦](../federation/federation.md) |
| `agent-module-sanitize` | 内置模块：脱敏（`echo-agent.security.sanitize`，`kind = security` → **进程级**） | 脱敏的**实现 + 装配**：宿主收集秘密表（`[agent]` / profiles / env / 实例凭据 / `extra_*`），模块用 `build(&RedactorSpec)` 构造 `RegistryRedactor`——组合根不再认识任何脱敏实现。唯一的特殊性：构造必须在**挂载之前**（脱敏是 LLM 出口的装饰器，`llm` 服务要以已脱敏形态进 `Ctx`），所以 `mount` 是纯身份声明。契约见 [脱敏模块](../modules/sanitize.md) |
| `agent-module-self-update` | 内置模块：自更新（`echo-agent.selfupdate`） | `RequestSelfUpdate` / `RequestSelfUpdateStatus` 两条命令的归属模块，连同 updater 单元名、状态文件布局与重入判定；零参数（宿主能力经服务表解析），只经事件出口说话。做成内置模块而非「宿主自我管理面」的理由：命令认领不该由一张保留名单守卫，而「第三方不得劫持自更新」用编译进本二进制 + 启动即挂载满足更准确 |
| `echo-module` / `-api` / `-loader` / `-sdk` / `-host` **（框架仓）** | 模块契约、协议与宿主 | 生命周期钩子（`Module`/`ModuleManifest`/`ModuleRegistry`）；宿主↔模块消息（握手/调用/取消/事件/排空）、贡献类型与版本协商；模块装载与 SDK；Transport（inproc/stdio）、监督与崩溃重启、子进程限额与入站频率限额、可逆停止、conformance 测试。**`echo-module-host` 只依赖 `echo-module-api` + `echo-module-loader`——不认识 `echo-defs`、不认识任何领域词汇**，因此可作领域中立的模块机制复用 |
| `echo-config` | TOML 原子读改写 | `ConfigStore` / `ensure_table`（串行化 + tmp+rename）。**不知道任何 section 的含义**——调用方各自拥有自己的段 |
| `echo-agent-core`（bin） | 组合根 | 配置加载、Ctx 装配、`ctx.llm` 注册、模块宿主装配与挂载、挂载后解析 `loop` 服务、联邦链路泵、启动 |

> `source/test/utils/` 的 `echo-test-utils` 提供跨 crate 测试夹具，不进运行时依赖链。

组合根装配 [Agent 循环](../core/agent-loop.md) 与各模块；领域定义层 `echo-defs` 使用框架的 `echo-context`，不反向依赖业务实现。三条容易记错的归属：

- **`ModuleInstance` 在 `echo_defs::module_instance`**。`agent_module_loop::adapter::contract` 定义 `InstanceContribution`，其中的 `ToolContribution` 是 `echo_defs::capability::ToolDecl` 的别名。框架只传递通用贡献，不定义这些业务类型。
- **`echo-config` 只做 TOML 原子读改写**，不认识任何配置段的语义（旧 `echo-adapter` crate 已删除，其注册表并入 `echo-defs::module_instance`）
- **入站过滤与平台细节都在实例模块进程内**：宿主侧不持有过滤管道、不认识平台名
- **`echo-module-host` 与 `agent-module-host` 不是一回事**：前者（框架仓）管子进程**怎么活**（传输 / supervisor / 崩溃重启），后者（本仓）管模块**挂到哪一层、命令归谁**

**依赖白名单的单一真值是 `scripts/deps-policy.txt`**（`scripts/check-deps.sh` 与 `source/modules/core/tests/module_dependency_direction.rs` 双门禁共读，新增 crate 未登记即 fail-closed）。

### 定义层（echo-defs）

定义层持有领域词汇与 trait，可独立测试。模块覆盖：消息/LLM（`ChatMessage`/`ChatRequest`/`LlmProvider` 等）、工具、技能、聊天（`ChannelType`/`IncomingMessage`/`MessageTarget` 等跨边界消息词汇）、模块实例（`module_instance` 模块：`ModuleInstance` trait、`InstanceManagement`、`InstanceInfo`/`InstanceError`）、门控与思考模式、token 纯函数、媒体卫生（文本内嵌 base64 → 占位符、图片只走独立 image 块）与入站图片落盘缓存（`/media/<id>` 引用）、会话事件契约、联邦节点词汇（`NodeId`、`node://` 跨机命名空间）。

### 机制底座（echo-context）

最底层机制 crate（仅依赖 tokio/dashmap，不依赖任何 echo-* crate）：

- **`Ctx` 服务定位**：按字符串 key 注册/解析；注册 `Arc<dyn Trait>`（trait 对象存入 `Box<dyn Any>`，resolve 时 downcast 回同一类型）或具体 `Clone + 'static` 值——字符串键便于配置与诊断，且允许同一 trait 多实例按名共存
- **`Disposer` 可逆注册**：`Ctx::register` / `EventBus::subscribe` / 注册表方法都返回 `Disposer`；注册必须持有 disposer 才生效（组合根持有 `ctx` 注册），装配方需明确管理生命周期
- **`EventBus` 类型化事件**：`Event` trait（Any + Clone + Debug + Send + Sync），按事件 `TypeId` 分组监听器；四种分发——`Observe`（扇出）/ `Waterfall`（around-middleware，不调 `next()` 即短路）/ `Parallel`（每监听器一份事件副本并发）/ `Serial`（按序；**当前实现与 `Observe` 等价**，「首个拒绝即停止」为预留语义）。`emit_sync` 覆盖同步热路径（Observe/Waterfall），`emit` 支持全部模式；`echo-protocol` 为 `BackendEvent` 实现 `Event`（依赖方向仍为 context ◄ protocol）
- **`ScopedRegistry` 作用域注册**：全局条目 + per-scope 条目，lookup 先 scoped 后 global（shadowing），scope 卸载时条目随 disposer 撤销

### LLM provider 实现（`agent_module_provider_llm::providers`）

三个协议的客户端（OpenAI 兼容 / Anthropic Messages / Ollama）是 `agent-module-provider-llm` 的**私有模块**，不再是独立 crate：

```text
source/modules/agent-module-provider-llm/src/providers/
├── openai.rs  OpenAI 兼容（含 DeepSeek / Moonshot / vLLM）
├── anthropic.rs  Anthropic Messages
└── ollama.rs  Ollama（薄包装，复用 openai 指向 {base}/v1）
```

协议差异由 `echo_defs::LlmProvider` 隔离。`agent_module_loop::llm::create_provider_with_lookup` 投影 Agent 配置，将代理查询入口传给 `agent_module_provider_llm::create_provider_with`。新增协议时在 `providers/` 增加客户端，并在工厂中接入。

## 能力接缝

一个可替换能力 = 三角色。当前接缝：

| Seam | Service Definition | Provider | Consumer |
|---|---|---|---|
| LLM | `echo_defs::LlmProvider` | `agent-module-provider-llm`（内置 `providers::{openai,anthropic,ollama}`；外部 provider 自行实现 trait） | `agent-module-loop` 配置适配 + `agent-module-loop` runner |
| 工具 | `echo_defs::Tool` | `echo_defs::registry::ToolRegistry`、`agent-module-tools` 内置工具 + 外部模块贡献经 `agent_module_loop::adapter::RemoteTool` | agent 循环 |
| 技能 | `echo_defs::skill::{Skill, SkillMetadata}`（词汇） | `agent-module-skills` 的 `SkillRegistry`（本地文件 + 多目录分层合并；`agent-module-loop` 再导出） | prompt 组装 |
| 模块实例模型工具 | `echo_defs::module_instance::ToolSpec`（`ModuleInstance::tool_specs`）；wire 侧对应 `echo_defs::capability::ToolDecl` | 实例模块贡献（`InstanceContribution.tools`） | `agent_module_tools::instance_bridge`（合并 / `account` 寻址 / 出站闸门 `gate_outbound` / `invoke_custom` 透传） |
| 平台生命周期 | `echo_defs::module_instance::ModuleInstance` | 实例模块（**进程外**，宿主经 `agent_module_loop::adapter::RemoteInstance` 接入——当前唯一样本是 `echo-agent.instance.qq`，实现在独立仓库） | agent + 实例工具 |
| 默认驱动 | `agent_module_loop::TurnRunner` | `agent-module-loop`（mount 期构造并 `provide` `loop` 服务键） | 组合根挂载后解析 `loop`，再经 `Agent::set_loop_runner` 注入全体人格；**解析失败即启动失败**（没有驱动的 agent 只收消息不干活，静默比崩溃难查） |

## 运行时一览

内核之上的运行时子系统综述——每节只留要点与边界，机制细节见对应子系统文档。

### 事件模型

四类事件各有归属：**生命周期事件**（`agent-module-loop` 经 `EventBus` 分发，`TurnStart` … `TurnEnd`；清单与拦截点见 [Agent 循环](../core/agent-loop.md)）；**会话事件**（`echo-session` 的 append-only 日志，见下节）；**协议事件**（`agent-module-management` 的 `BackendEvent`，经 management WS 供 Panel 消费，见 [协议与数据流](../protocol/protocol.md)）；**能力事件**（timeline 投影是 `EventBus` 的 observe 监听器——`Agent` 不直接写 timeline，显示历史是事件的投影消费者，可独立演进与测试）。

### Turn/Step 循环

`TurnRunner` 驱动 `turn/start → agent/pre-step → step/start → agent/request → llm.chat → tool/call → pipeline(pre/execute/post) → step/end →（循环）→ turn-stopping → turn/end`。这是**唯一**循环实现（单轨化）：全部输入（含平台 hook / 定时器）经该状态机执行，差异只在提示词边界块；runner 在人格启动与运行期新建时无条件注入，同一会话的 turn 由 FIFO 串行闸门排队（唯一模式，没有模式可切）。工具策略（超时 / 审批 / 审计 / 限流）的设计位置是 `ToolPipeline` 中间件（当前生产路径未注册任何中间件，超时由 harness `tool_guard_timeout` 守卫）。细节与边界见 [Agent 循环](../core/agent-loop.md)。

### 会话与持久化

`EventLog` 是权威（append-only，整档 JSON v6，tmp+rename 原子写）；`SessionEvent` 七类（`UserMessage` / `AssistantMessage` / `ToolCall` / `ToolResult` / `Reasoning` / `ModelStep` / `Compaction`），其中 `Compaction` 仅用于读取旧摘要。手动和自动精简都不再生成摘要或改写事件。三条边界值得记住：

- **投影是唯一的模型上下文出口**：`derive_messages` 跳过 `Reasoning` 与 `ModelStep`（两者只服务显示与观测）；历史投影和主循环每步的工作窗口可以分别裁剪，均不破坏日志；追加按会话切片重投影，代价不随会话总数增长
- **显示时间线带两个序号**：`seq`（增量同步用，就地更新会推进它，故非单调）与 `ord`（push 时分配、此后永不改变，作**分页锚点**——复用 `seq` 会让运行中工具条目的就地更新造成乱序并漏条目）
- **归档与保留**：显式 `ArchiveHistory` 要求 `session_id`，将人格完整快照写入 `archives/` 后只清空指定会话。旧归档仍可读，默认轮转保留最新 20 份；工作窗口精简不会触发归档

细节见 [会话记忆](../core/memory.md)（日志 / 投影 / 工作窗口）与 [配置持久化](../core/config-persistence.md)（文件布局）。

### 媒体库

入站图片（平台消息图、面板上传图）**落盘为媒体文件，链路上只传引用**：`~/.local/share/echo-agent-core/media/`（`$ECHO_MEDIA_DIR` 可覆盖），引用为 `/media/<id>`（Panel 后端同源提供，浏览器懒加载 + 强缓存）。发往 LLM 前在投影出口把引用还原为 data URI——模型侧与内嵌时代无差别。细节见 [多模态输入](../core/multimodal.md)。

### 命令分发

**分层顺序**（命令泵里自上而下，命中即停）：

| 层 | 处理者 | 判据 |
|---|---|---|
| 模块自我管理面 | `ModuleAdminHost`（`agent_module_loop::process_commands`） | `HOST_RESERVED_COMMANDS`：`RequestModulesList` / `RestartModule`。**排在所有 `Agent` 路由之前**——它们没有 `team_id`、不读人格状态，也不依赖人格管理器就绪（面板一连上就会问清单） |
| 进程级命令 | `ProcessCommandHost`（同模块） | 人格增删改（`SaveTeam` / `DeleteTeam` / `ToggleTeam`）、`RenameApi`、`InvokeService`——都属于"进程"而不是"某个人格" |
| 模块命令域 | 各模块的 `handle_command` | 模块在 `with_commands(...)` 里声明过；命中即由模块处理，未装/被禁用则继续下落 |
| 人格命令 | `Agent::apply_command` 的内置 match | 剩下的会话 / 聊天 / 控制类命令，按 `team_id` 路由到目标人格 |

后两层的关系写在 `agent_module_loop::process_commands` 的模块文档里：**模块排在人之前**，因为"某个命令域归某个模块"是注册关系，模块被禁用时命令自然回落到内置分支——这就是我们要的"命令域归模块"。

`BackendCommand` 是封闭枚举；**命令扩展只有一条路径**：写一个模块、用 `Contribution::Command` 声明它认领的命令名（工具域在 `agent-module-tools`、Shell 域在 `agent-module-shell`、模块实例域在 `agent_module_tools::instance_commands`、联邦域在 `agent-module-federation`、自更新域在 `agent-module-self-update`）。此前另有一套 `CommandRegistry` + `CommandHandler`（按注册顺序问「谁认领」），在模块命令域落地后已删除。宿主保留面（自管理 / 会话写 / turn 控制）仍在主分发器的 match 里加分支；平台专属动作走 `InvokeInstanceOp{instance, method, payload}` 透传给模块，**不新增变体**。

### 结构化输入标记

标记的单一事实来源是 `echo_defs::input_marker`：构造（`wrap_hook` / **`format_instance_hook`**——一条入站消息 → 完整 payload 信封）、判定、解析（`structured_message_sequence`，限制在标记开头、防普通文本误读）集中一处，改格式只改一处。**构造与解析必须同住一个模块**：`format_instance_hook` 写的 `"message_sequence"` 正是 `structured_message_sequence` 读的那个字段，两侧分居不同 crate 时靠字符串字面量对齐——改字段名不会有任何编译错误，只会静默丢序号。**判定不依赖平台名**——`platform_hook_of` 按位置匹配任意 `<X_message_hook>` 并返回平台名，`FIXED_INPUT_MARKERS` 只列宿主内部的两类并优先排除；新增平台因此不需要改这个模块。演进方向：来源判定从 content 字符串改为 `MessageReceived` 的结构化 origin 字段。

平台无关的**控制命令词汇**同样在定义层：`echo_defs::control_command::cancel_scope`
（`"取消当前任务"` → 只停最新一个 / `"全部停止"` → 全停 / 其余 → `None` 交给模型）。
判据是**用户打了什么字**，与平台无关；若各入口各写一份，会出现"取消在 A 平台
生效、在 B 平台不生效"的跨平台不一致。宿主只负责**执行**（按令牌取消 turn），
不负责**识别**。匹配口径刻意严格：只认整条输入等于某个词条，不认包含——伪装
成命令的自由文本会让 agent 静默不回复，比漏判更难被用户理解。

## 扩展点地图

| 目标 | 机制 |
|---|---|
| 新增 LLM provider | 实现 `echo_defs::LlmProvider`，在 `agent-module-provider-llm` 的 `create_provider_with` 加一个分支（工厂产物登记为 `ctx.llm` 供诊断） |
| 新增工具 | 内置：实现 `echo_defs::Tool` 并注册进 `ToolRegistry`（现役实现在 `agent-module-tools`）；外部：由进程外模块通过 `echo-agent.capability` 贡献工具声明，经 `agent_module_loop::adapter` 适配（MCP 走桥接模块） |
| 新增平台 | 写一个**实例模块**（`InstanceModule` + `InstanceContribution`：能力位 / UI 描述符 / 会话标签 / **模型工具声明**），在 `[instances.<platform>]` 配好 `enabled` 与 `module.command`。宿主侧无需改代码——配置、门控、工具桥、提示词边界都是平台中立的（见 [模块开发指南](../modules/module-authoring.md)「实例模块」） |
| 拦截请求/工具/turn | EventBus 上注册 lifecycle 事件监听器 |
| 工具策略 | 超时已由 harness `tool_guard_timeout` 守卫（定义在 `source/modules/agent-module-loop/src/agent/tool_exec.rs`、在 `source/modules/agent-module-loop/src/agent/turn.rs` 装配进工具执行）；`ToolPipeline` 中间件机制已备、生产路径未接线 |
| 新增命令 | 新域 → 写模块并声明 `Contribution::Command`；宿主保留面（自管理 / 会话写 / turn 控制）仍在 `apply_command` 的 match 里加分支；平台专属动作优先走 `InvokeInstanceOp` 方法名而非新增变体 |
| 会话状态扩展 | 扩展 `SessionEvent` 枚举（echo-session），从日志渲染 |

## 关键文档

- [文档总览](../index.md)：文档群入口与阅读路径；[开发指南](../dev/guide.md)：仓库结构、关键抽象、构建与测试、治理门禁
- [Core 后端](../core/core.md) → [框架（内核）](../core/frame.md) / [模块化设计](../modules/modules.md)：框架与模块两支主线
- 运行时子系统：[多 Agent 与会话](../core/agents.md)、[Agent 循环](../core/agent-loop.md)、[会话记忆](../core/memory.md)、[多模态输入](../core/multimodal.md)、[配置持久化](../core/config-persistence.md)
- 数据流与部署：[协议与数据流](../protocol/protocol.md)、[部署与自更新](../ops/deploy.md)

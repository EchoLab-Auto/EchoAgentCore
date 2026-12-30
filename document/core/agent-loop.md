---
prodoc: true
id: agent-loop
title: "Agent 循环"
x: 1248
y: 168
---

# Agent 循环

> **定位**：本文描述 **Agent 循环**——可插拔驱动（agent-module-loop `TurnRunner`）的 turn/step 状态机、会话内串行准入（同一会话 FIFO 排队）、工具管道，以及 harness（`agent/turn.rs`）如何把一条输入交给唯一的循环驱动执行。读者：需要理解消息如何被循环执行的开发者。
> 相关：[多 Agent 与会话](./agents.md)（会话归属与入站投递）、[模块化设计](../modules/modules.md)（loop 模块治理）、[工具系统](../modules/tools.md)（工具执行与超时）。

Agent 循环只有**一个驱动**：agent-module-loop `TurnRunner`（turn/step 状态机 + 工具
管道）。循环模块也只有**一个**：`echo-agent.loop.single`（`kind = loop`），它
表达的策略就是"同一会话的 turn 串行排队"，不切换驱动。

> 单轨化（架构评审）：此前存在第二套"内置循环"（`process_message_inner`
> 内联实现），QQ hook / 定时器 / QQ 会话输入走它、普通输入走 agent-module-loop；两者
> 靠"逐项同口径"维持一致并多次漂移。内置循环已删除，边界输入的唯一差异
> （提示词边界块）由 harness 统一注入。

## 会话内准入：单会话串行（唯一模式）

循环只有一种模式：**同一会话的 turn 串行排队，一条会话只有一条时间线**。

- **串行闸门**：`Session.turn_queue`（tokio Mutex，公平 FIFO）是准入闸门；turn
  在拿到闸门之后才记录输入并取上下文快照，因此排队的第二个 turn 看到的是第一轮
  结束后的上下文，而不是"读到一半的历史"。不同会话互不排队——**另启一个会话
  就是另一条并行通道**；进程级另有一道并发限流（`reply_branch_slots` 信号量，
  上限 8），它是限流而非排他。
- **排队期间可取消**：turn 在等待闸门**之前**就注册进 `active_inbound_turns`，
  取消命令按 turn **实际注册的会话**过滤，因此排队中的 turn 也能被中断（该 turn
  不执行、不留残回复）。模块实例入站把注册放进后台任务，入站 hook 本身不因排队
  阻塞。（2026-11 修复：此前取消按平台会话过滤，而 turn 实际跑在默认本地会话，
  于是永远取消不到。）
- **模块**：`echo-agent.loop.single`（`kind = loop`）是**唯一**循环模块，也是
  `loop` 服务的提供方——mount 时构造唯一的 `TurnRunner` 并 `provide`，卸载即撤销
  该服务（组合根解析不到就是启动失败）。`kind = loop` 属**进程级**作用域：
  persona 白名单不管它，`enabled_modules` 里写 loop 类 id 不表达任何模式；驱动
  本体与模块启停无关，始终注入给每个 Agent。
- **已删除（2026-11）**：并行多会话模式整体移除——`echo-agent.loop.parallel`
  模块、`LoopMode::Parallel`、`ReplyBranch*` 可见性事件、`ActiveBranchInfo`、
  `Agent::shows_reply_branches` 一并不存在。旧配置 `enabled_modules` 里残留的
  `echo-agent.loop.parallel` 只是一条没有任何效果的旧条目
  （`agent_module_loop::REMOVED_PARALLEL_MODULE_ID` 仅留作识别用字面量）。

## Turn 循环
- 每条入站消息经[多 Agent 与会话](./agents.md)的入站闸门（登记 → 排队 → 取快照）
  进入 `process_message_inner`；本层只负责循环本身
- 系统提示词按块构建（`agent/prompt.rs` 的 `build_prompt_blocks`，
  [模块化设计](../modules/modules.md) 的能力门控作用于各层）：
  基础提示词、**system 技能层**（system:true，见 [技能系统](../modules/skills.md)）、
  **persona 级系统技能**（`TeamMember.system_skills` 引用）、技能清单、
  常驻/触发技能、**工作区会话**
  （workspace 模块启用且有激活会话时注入名称 + 目录清单）、输入边界规则
  （`agent/boundary.rs` 的 `BoundaryKind`：QQ hook / 定时器 / 后台输入三块文案）
- 提示词构建的锁纪律：`skills` 的 tokio Mutex guard
  只在 `build_prompt_blocks` 调用作用域内持有，构建完即 drop——guard 跨过
  LLM await 会让其他会话的 turn 在 `skills.lock()` 上干等（闸门只串行化本会话，
  进程内各会话的 turn 是并发的）
- 循环迭代（`max_tool_iterations`，随附配置缺省 1024；`AgentConfig::default` 代码缺省为 5）：发 LLM 请求 → 有工具调用则逐个执行并回填结果 → 直至产出最终回复或达上限
- 请求预算：主循环每一步（含续写）先选取工作窗口，再对 `AgentRequest` 钩子处理后的请求做最终校验。精简只作用于请求用的消息，不改写会话日志，也不发起摘要调用。受保护内容仍超预算时以 `context_overflow` 拒发，见[会话记忆](./memory.md)「主循环请求预算」。
- 输出预算：`[agent].max_tokens` 为 0 表示未显式指定，并非无限输出；若配置了共享窗口，按窗口预留输出，路由的 `output` 也可限制输出；响应被 `max_tokens` 掐断（finish_reason = length/max_tokens）时自动续跑（最多 4 次，提示"继续上次输出"喂回模型；半截工具调用丢弃后重发完整调用）
- 达上限未完成时报错收尾；工具的超时/失败不中断 loop（见 [工具系统](../modules/tools.md)）

## agent-module-loop：可替换的默认驱动（TurnRunner）

`agent-module-loop` crate 把驱动抽象为 **turn/step 状态机**（对齐 dsh 的 turn/step 模型）：turn 消化一条输入直到不再欠债；step = 一次模型请求 + 它引发的工具执行。驱动实例由 `agent-module-loop` 在 mount 期构造并 `provide` 成 `loop` 服务（`LoopOptions`：`max_tokens` 与 `max_tool_iterations` 来自配置），组合根在挂载完成后解析它——**解析失败即启动失败**；换驱动 = 换一个 `provide` 同一服务键的模块。消费方（agent、UI、hook）只依赖生命周期事件。

- **生命周期事件**（全部经 `EventBus` 分发）：`TurnStart` / `AgentPreStep`（waterfall，可改写消息或拒绝 step）/ `StepStart` / `AgentRequest`（waterfall，可改写请求）/ `ToolCallRequested` / `ToolResult` / `StepEnd` / `TurnStopping`（Observe——`Serial` 目前无生产发射方）/ `TurnEnd`
- **工具执行管道**（`ToolPipeline`）：`pre-execute → execute → post-execute` 的 waterfall around-middleware；每个阶段收 `&ToolCall` + `next()` 句柄，不调 `next()` 即短路。审批、审计、限流等策略的设计接入方式为管道中间件（非循环代码，新策略 = 一次 `push_pre`/`push_post`；机制已备，当前生产路径未注册任何中间件）；**工具超时守卫**由 harness 侧统一实施（`Agent::tool_guard_timeout`：配置 `tool_timeout_secs` base + 工具自声明 `timeout_hint`）——超时只中止该工具、不中断 turn，结果以 notice 喂回模型，事件日志补记中断结果保持成对
- 工具经 harness 提供的 `ToolExecutor` 闭包执行，runner 本身不含任何策略代码

### 注入与分派

**注入**：全场只有一个共享 `TurnRunner`（由 `agent-module-loop` `provide`，其 provider
已包计量 + 脱敏装饰），组合根解析后在两处无条件注入（`Agent::set_loop_runner`）：

- **启动期**：人格启动循环（`apply_capabilities` 之后）；
- **运行期新建人格**：`AgentManager::set_factory` 注入的重建闭包里同样的注入。

未注入 runner 的 `Agent`（单元测试 / 独立嵌入）在首个 turn 按自身 provider
与配置惰性构建一个默认 runner（`turn::turn_runner`）。

**分派**：所有输入（普通 / QQ hook / 定时器 / QQ 会话后台输入）都经
`process_message_inner`（`agent/turn.rs`）进入 runner：

  - **输入边界**：`input_boundary` 判 `BoundaryKind` 有三条，**前两条按内容标记、第三条按会话平台**：
    ① 内容含 `<X_message_hook>` 标记 → `PlatformHook { platform }`；② 含定时器开启标记 → `Timer`；
    ③ 以上都不匹配、且会话不是本地会话（`!session_key.is_local()`）→ `BackendInput`。
    命中即注入提示词边界块，普通输入不注入。投递纪律由提示词与 qq-transport 技能引导。
    QQ 并发回复的细节见 [多 Agent 与会话](./agents.md)。
- `RunExtras` 携带工具 schema（模型可见）、推理回调（`on_reasoning` → 发
  `AgentReasoning` 事件）、**每 turn 模型名**、**每 turn 迭代上限**
  （`max_iterations`，运行期调整下一 turn 生效）与 **ChatExecutor**（每 step
  解析当前 provider/预算——运行期 persona API 切换即时生效）、turn 标识
  `branch_id`（事件归属：同一会话的 turn 串行、不同会话的 turn 并发，一条事件
  属于哪个 turn 靠它）；
- 工具执行经异步 `ToolExecutor` 直连 `run_tool`（ToolCall/ToolResult 事件与
  事件日志），**超时守卫 + turn 取消竞速**（在途工具可立即中止）、工具产出
  图片透传、成功 `send_*` 触发 visible_reply 抑制；
- **UI 事件翻译**：订阅 runner 总线把 `AgentRequest`/`ModelResponse` 转发为
  `LlmRequest`/`LlmResponse`，并直接发 `AgentThinking`/`AgentCompleted`、
  失败时发 `Error`，写 `last_prompt_blocks`（/context 视图）。

工具路径（`run_tool`）与提示词构建（`agent/prompt.rs` 的 `build_prompt_blocks` /
`join_prompt_blocks`，`agent/boundary.rs` 的边界块）只有一份。
  「等待回复」不是独立调用路径：它由常规请求 + 工具循环自然产生（旧实现里的
  `generate_wait_reply` 已随循环重构删除，仓库内零命中）。

### agent 模块拆分

`agent/mod.rs` 只保留 `Agent` 结构体、装配与运行期接线；按职责拆出的子模块
（架构评审后，`impl Agent` 分布在各文件）：

- `agent/turn.rs`：turn 驱动（上文「注入与分派」）+ `input_boundary`
- `agent/inbound.rs`：入站 turn 生命周期（在飞登记 / 串行闸门 / 取消 / 回答合并、
  `process_message`、模块实例入站 `process_inbound_branch` → `run_inbound_turn`）
- `agent/tool_dispatch.rs`：`run_tool` 统一分派、参数预检、中断结果补记
- `agent/streaming.rs`：流式增量转发（`AgentContentDelta` / `AgentReasoningDelta`）
- `agent/module_reload.rs`：数据模块热重载

- `agent/boundary.rs`：`PromptBlock`（提示词命名块，供面板 token 用量可视化）+
  `BoundaryKind`（三种输入边界的提示词文案）
- `agent/prompt.rs`：`build_prompt_blocks`（分层构建：base → system 技能 →
  persona 技能 → 技能清单 → 常驻/触发技能 → 工作区 → 边界）+ `join_prompt_blocks`
- `agent/tool_exec.rs`：`tool_arguments_error` / `invalid_tool_arguments`
  （schema 必需字段预检，错误文案说清"你发了什么、应该发什么"）+ `tool_timeout`
  （尊重工具自声明 `timeout_hint`，硬上限 600s）

`Agent::build_prompt_blocks`（无参版）保留为 `/context` 在无最近 turn 时的
代表性回退构建薄封装。

- 用户取消（`CancelRequestedWork`）时正在执行的工具被外层 select 中止，
  turn 以取消收尾
- **按 agent 路由**：`CancelRequestedWork` 携带 `team_id`（`#[serde(default)]` 向后兼容），
  命令泵按 team 路由到对应 persona——self-coding 的消息只有在 self-coding 的 Agent 中才能取消
- **取消即收尾**：TUI 路径取消同样 emit `AgentCompleted`（与 QQ 路径一致），前端据此把
  activity phase 置 completed；前端同时做乐观中断（见 [Panel 前端](../panel/panel.md)）
- 优雅排空（见 [部署与自更新](../ops/deploy.md)）：收到 SIGTERM 后排空模式拒绝新消息、等待活跃 turn 完成（最多 120s）
- 重启后 turn 不恢复；悬空工具调用在投影时由 `repair_tool_pairing` 补合成结果（只作用于投影副本，不回写事件日志），显示时间线的悬空 running 条目标注为"已中断"

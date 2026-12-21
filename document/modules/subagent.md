---
prodoc: true
id: subagent
title: "Subagent 模块"
x: 948
y: 2184
---

# Subagent

> 实现已迁至独立仓库 `EchoLab-Auto/agent-module-subagent`，Core 通过 git 依赖引入。 模块

> **定位**：本文描述 `echo-agent.subagent` 模块（kind=Tool）——让模型把独立子任务**委派给隔离上下文的子 agent 执行**（子任务有自己的系统提示词与工具循环），结论经结构化 hook **作为新的入站 turn** 回灌主会话、子上下文不回合并。覆盖动机与边界、生命周期、工具与技能、hook 机制、事件与观测、包门控与测试守护。读者：Agent 使用者与模块维护者。
>
> 实现位置：独立 crate `agent-module-subagent`（解耦计划 Phase 3 ⑥，只依赖定义层 `echo-defs` 与工具机制 `agent-module-tools`）；宿主经 `echo_agent::subagent::…` 兼容路径引用，Agent 侧的接线与执行在 `agent/subagent_runtime.rs`。远程委派的聚合登记经宿主注入的 `RemoteDelegationSink`（组合根实现为 `federation::aggregator::AggregatorDelegationSink`）——模块本身不认识联邦。与 [Agent 循环](../core/agent-loop.md) 的同会话排队 turn（共享主上下文）互为对照；装载与包门控见 [模块化设计](./modules.md)。

## 动机与边界

- **上下文隔离**：探索性任务（如"在这个仓库里找出所有 X 的用法"）会产生大量
  中间工具调用；委派给 subagent 后主上下文只保留受理回执与结论，不被中间
  过程烧掉预算
- **聚焦**：子任务的系统提示词 = base + subagent 边界说明 + 任务描述；
  历史为空，不受主会话已触发技能的干扰
- **不做**：子 agent 的工具集**剥离 `spawn_subagent`**（单层委派，防递归失控）；
  子任务不能投递外部平台——结论经 hook 回灌后由主 agent 转述

与既有概念的对照：

| 概念 | 上下文 | 回写 trunk | 用途 |
| --- | --- | --- | --- |
| 同会话排队 turn（唯一循环模式） | 主上下文（前一轮结束后的快照） | 是（同会话轮次串行，回答随轮次追加在末尾） | 常规对话：同一会话一条时间线 |
| **subagent** | 全新隔离上下文 | 否（结论作为 hook 事件入站） | 委派独立子任务 |

## 生命周期

1. 模型调用 `spawn_subagent`（task + 可选 timeout_secs + 可选 node / profile）——
   **同步受理**：注册进 `SubagentStore`（携带主 turn 的取消令牌子令牌）并立即返回
   子任务 id 回执；子任务在后台以隔离上下文执行。这次调用与回执按普通工具口径
   落 `ToolCall` / `ToolResult` 事件（见「事件与观测」）
2. 子 turn 走独立循环（`agent-module-subagent` 的 `run_subagent_turn`：与主循环同源的
   迭代/截断续跑/取消语义，但**不回写 trunk**、不发会话级 LLM 事件）
3. 完成/失败/超时/取消 → 发射 `SubagentCompleted`，并把结论包进
   `<subagent_event>` hook 经 `dispatch_subagent_hook` 注入主会话——
   作为**全新的入站 turn**（复用 `process_inbound_branch` 的完整生命周期：登记 → 排队 → 执行，
   `group_id=None` = 后台来源，不推送外部平台）
4. 主 agent 在新 turn 里消化结论（转告用户/继续推理）；子任务条目保留
   1 小时供观测查询，由注册表后台清扫任务回收

并发与取消：子 turn 不占用主 turn 的进程级并发限流（`reply_branch_slots`；异步任务，主 turn 已结束）；
同时运行的子任务上限 `MAX_CONCURRENT_SUBAGENTS = 8`（超限时 `spawn_subagent` 直接返回工具错误，
不注册、不启动）。主 turn 取消与注册表条目的取消令牌是两条独立链，执行体同时等待
（`wait_cancelled`）——任一触发即中止子任务；`Agent::shutdown` 经
`SubagentStore::cancel_all` 兜底取消全部运行中子任务。包门控（工具勾选）关闭只停用
`spawn_subagent`（已受理的运行中子任务不随之取消，由 `Agent::shutdown` 兜底）。
远程委派时若对端拒绝（`SubagentSpawn` 回 `SubagentEvent(Failed)`），大脑侧按
`call_id` 取消本地仍在运行的对应子任务——`allow_subagent = false` 真的会停下。

## 工具与技能（`echo-agent.subagent` 包）

| 工具 | 说明 |
| --- | --- |
| `spawn_subagent` | 委派子任务（同步受理、异步执行）。参数：`task`（必填，完整自含描述——子上下文看不到主对话）、`timeout_secs`（可选，默认 600；**传 `0` = 不设墙钟上限**，给慢模型/长检索任务用——此时仍有「连续 1800s 无进展」看门狗兜底；正值钳制 30..=86400）、`node`（可选，联邦远程节点名/peer 配置名——填入后子任务在该节点执行；来源：工具列表中 `<peer>__<tool>` 代理工具前缀名（如 `A100-40g__bash` → `A100-40g`），或工作区会话的 `[remote:<peer>]` 标注；填错/离线会立即失败，fail-closed 不会静默回本机；多节点并行委派时结果自动聚合汇报）、`profile`（可选，子代理模型——填全局供应商池 `[agent].api_profiles` 中的名称，如 `"kimi"`；单次生效，不改父 agent 模型；名字不存在/缺 key 时**立即失败**并回报可用清单，fail-closed 不会静默回退主模型；缺省 = 继承父 agent 模型）。返回受理回执（含子任务 id；指定 profile 时回执标注模型） |

设计要点：

- **自含任务描述**：`task` 是唯一传给子上下文的用户消息；缺参/空白时返回
  纠正性文案（"子 agent 看不到当前对话，任务描述必须自含"）
- **取消传播**：主 turn 取消与注册表条目的取消令牌是两条独立链，执行体同时
  等待（任一中止即停）；取消的子任务记为 `Cancelled` 并同样发 hook（主 agent
  感知"没有结论会来"）
- **子任务工具上下文**：子任务内的工具调用携带父会话的会话 / 人格 / 分支坐标
  与子任务自己的取消令牌（`Tool::execute_in`），并走与主循环同口径的参数预检
  （非法 JSON / 缺必需参数返回纠正文案）、单次工具超时守卫（`tool_timeout_secs`
  与工具自报 `timeout_hint` 取大、封顶 600s）和多模态结果回传（图片随 tool 消息）
- **单层委派的执行侧护栏**：不仅从工具清单剥离 `spawn_subagent`，执行前也按名字
  （含 `<peer>__` 前缀变体）拒绝，防止模型绕过清单递归委派
- **模型继承**：未传 `profile` 时与主循环同一口径——会话级模型覆盖优先，否则
  persona 的 `active_model`；provider 与请求模型成对解析，避免模型/端点错配
- **并发上限**：同时运行的子任务最多 `MAX_CONCURRENT_SUBAGENTS`（8）个，超限时
  受理直接失败（工具错误文案提示等待已有回报）
- **panic 兜底**：子任务内 panic 由内层 task 捕获并补发失败终态（Started 若未发过
  一并补）与 `<subagent_event>`，不让条目永久停在 Running、父 agent 不会空等；
  已完成条目保留 1 小时，TTL 从**终态时刻**起算（不再用 `started_at_ms`）
- **结果截断**：子任务回复超过 8K 字符（`MAX_SUBAGENT_RESULT_CHARS`，
  `agent-module-subagent` 的 `truncate_result`）时截断并标注总字符数，防单个
  结论反过来烧掉主上下文。与 hook 信封 `task` 字段的 4000 字符上限是两回事：
  后者限**任务描述**的可审计长度，前者限**结论**回灌体量
- **子代理模型覆盖（`profile`）**：执行体按名从供应商池解析并
  构建独立 provider（经计量 + 脱敏装饰，与主 provider 同标准；计量归属 =
  profile 名，余额/用量图表可直接看到子代理消耗）。池以**共享 ConfigStore
  （core.toml）为首选事实源**读取（管理面每次变更都会写回；persona 侧
  启动快照可能过期——见 `agent-module-loop/src/api_pool.rs` 模块文档），文件读不到
  时回退本 agent 配置快照。解析失败在**执行前**被拒绝：store 落 `Failed`、
  通知对端（联邦下同时销账聚合组）、emit `SubagentCompleted{success:false}`、
  经 `<subagent_event>` 回报——与正常完成同一条收尾链，面板委派行不会悬挂
- **可用供应商查询**：`list_api_profiles` 工具（`echo-agent.tools.builtin`
  包）列出供应商池（名称/服务商/模型/端点/密钥就绪状态 + 顶层默认），
  输出不含明文密钥；数据源同为共享 ConfigStore（`api_pool::read_snapshot`）

### 同包技能

| 技能 | 触发 | 内容 |
| --- | --- | --- |
| `subagent-delegation` | 常驻（`metadata.always: true`，每轮注入） | 委派与并行化指南：开工前扫"可委派块"、何时该委派、并行手法（`spawn_subagent` 是唯一真并行）、task 必须自含、单层委派、等回报期间不空转、结果截断 |
| `model-profiles` | 常驻（`metadata.always: true`，每轮注入） | 模型供应商与子代理模型选择规范：**默认一律不传 `profile`**（继承主 agent 模型），仅当用户明确点名某模型时按名切换；`list_api_profiles` 查询可用清单；`profile` 名不存在/缺 key 时 fail-closed 立即失败并回报清单（规则随技能文件演进，直接编辑即可调整） |

技能 frontmatter 声明 `package: echo-agent.subagent`，随包级门控与工具一起
启停（见 [模块化设计](./modules.md)「Package」章节）。

**正文随模块注册**（2026-11）：`subagent-delegation` 的 SKILL.md 由本 crate
`include_str!` 持有，`mount` 时经 `echo_defs::skill::SKILL_REGISTRAR` 登记，
卸载时撤销（`crates/agent-module-subagent/src/module.rs`）。因此在
`modules.toml` 里 `enabled = false` 的部署，提示词里**不会**出现这个技能——
改造前它在宿主的硬编码清单里，关掉模块技能照样在。`model-profiles` 属于
文件层（`skills/` 目录，frontmatter 标 `package:`），不走这条接缝。

## Hook 机制（注入接口）

子任务完成通知与 QQ 消息/定时器同族：**结构化 hook → 新入站 turn**。
`<subagent_event>` 包装由 `agent-module-subagent` 的 `wrap_subagent_event` 承担，
宿主经 `Agent::dispatch_subagent_hook` 把 hook 文本作为新入站分支投递
（`MessageReceived { instance_name: "subagent" }` → `process_inbound_branch`）。

`spawn_subagent` 是普通注册工具，不是独立编排通道：它覆写 `Tool::execute_in`
取得会话 / 人格 / 分支 / 取消信号（`ToolContext`），经统一工具执行链
（`agent-module-tools` 的 execute + 宿主 `tool_dispatch`）落 `ToolCall` /
`ToolResult` 事件；受理后由后台 `tokio::spawn` 执行体跑隔离的
`run_subagent_turn`，完成时直接调用宿主注入的 `deliver_hook`。
（历史上存在过 `SubagentToolHooks` / `execute_async_subagent` 的并行通道，已随
普通工具化删除。）

## 事件与观测

委派有三条观测面：**调用面**（一次普通的工具调用）、**任务面**（子任务自身的
生命周期）与**回灌面**（结论如何进入主会话）。

- **调用面**：`spawn_subagent` 走普通工具执行链（`Tool::execute_in` + 统一
  `ToolExecutor`）：先写 `ToolCall`（`arguments` 出口脱敏，带 `started_at_ms`）→
  受理或拒绝后写配对的 `ToolResult`（回执文本，带 `elapsed_ms`）。于是 spawn
  时延可算，`task` / `profile` / `node` / `timeout_secs` 实参可查，面板委派行与
  普通工具行同源同账
- **任务面**：`SubagentStarted { session_id, subagent_id, task, profile?, model?, team_id? }` /
  `SubagentCompleted { session_id, subagent_id, success, team_id? }`（`echo-protocol`
  事件，Panel 据此渲染子任务状态并按 `subagent_id` 精确配对并行任务；`started` 的
  `task` 是全文、不受下面的 4000 字符上限约束；受理前拒绝也先发 Started 再发
  Completed，失败任务在面板上可见；入口：会话视图入口行「任务」弹层，按当前会话
  与人格过滤展示）
- **回灌面**：完成 hook 作为 `MessageReceived { instance_name: "subagent" }`
  进入显示时间线与 trunk（会话历史含完整委派轨迹：调用 → 回执 → 结论事件）

`<subagent_event>` 信封字段（`agent-module-subagent` 的 `wrap_subagent_event`
包装，payload 由 `agent/subagent_runtime.rs` 的完成链与受理前拒绝链产出）：

| 字段 | 说明 |
| --- | --- |
| `event` | 固定 `subagent_event` |
| `subagent_id` / `session_id` | 子任务 id 与所属会话 |
| `task` | 任务描述，上限 4000 字符（见下） |
| `success` / `result` | 成败与结论文本（受理前拒绝时 `result` 形如「子任务受理失败：…」） |
| `parent_branch_id` | 发起本次委派的 turn 标识（`branch_id`） |
| `completed_at_ms` | 收尾时刻（epoch 毫秒） |

**`task` 字段的 4000 字符上限**（`subagent_runtime.rs::subagent_task_field`）：
不超过 4000 字符原样透传（783 字符这类实测常见长度、恰好 4000 的边界都原样）；
超过 4000 则保留前 4000 并追加「…[task 过长已截断，共 N 字符；完整文本见该
spawn_subagent 调用的 arguments]」。任务全文始终可从该次调用的
`ToolCall.arguments` 读到（沿革：此前固定截到 500 字符，长描述在 hook 里只剩
开头一段）。

## 门控与测试守护

### 包门控与装配

- 包级门控：`SUBAGENT_MODULE_ID` 在 `BUILTIN_MODULE_IDS`；它的 `kind = "tool"` 即
  决定勾选区可见性（Core 随 `ModuleInfo.gating` 下发，Panel 只显示）
  镜像；更新器 `scripts/update.sh` 校验清单含 `echo-agent.subagent`
- 装配（`core/main.rs`）：每 persona 注册 `SpawnSubagentTool`（注册表路径为
  兜底）+ `attach_subagent_runtime` 注入 store 与 spawn 闭包（弱引用 agent，
  不构成循环）；模块 mount/unmount 经 `reapply_module_gating` 逐 persona
  启停（`allows_dynamic_tool` 双重判定：运行态已装配 ∧ persona 白名单允许）

### 测试守护

- 单元（`agent-module-subagent`）：受理注册/回执、空任务纠正性拒绝、超时钳制、
  `truncate_result` 结果截断、cancel_all 幂等、hook 信封结构；子任务工具拿到
  调用上下文（会话/人格/分支）并回传图片、参数预检（缺必需参数 / 非法 JSON）、
  单层委派拒绝（含远程前缀）、终态不被覆盖、并发上限
- 单元（`agent/subagent_runtime.rs::subagent_task_field_keeps_long_descriptions_verbatim`）：
  信封 `task` 字段的边界——783 与 4000 字符原样、4001 截断且标注总字符数
- 协议（`echo-protocol/src/envelope.rs`）：`SubagentStarted` / `SubagentCompleted`
  的 WS 信封往返（含 `subagent_id`）
- 宿主（`agent-module-loop/src/agent/tests.rs`）：工具名唯一性、`spawn_subagent`
  的 `ToolCall`/`ToolResult` 成对落账（即便运行态未接线被拒）、`profile` 解析
  fail-closed、共享 ConfigStore 池优先
- 委派落账（`agent/tests.rs::spawn_subagent_call_and_receipt_are_recorded_in_event_log`）：
  受理被拒时 `ToolCall` 与 `ToolResult` 也成对落库，实参含 `task` 全文与
  `timeout_secs`、`started_at_ms` 非空

<!-- 自动生成：服务与命令 开始（刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`） -->

## 服务与命令

本节由测试从真实模块目录生成（`Module::manifest()` + `Module::handled_commands()`），手改会被覆盖。

| 模块 | 提供 | 硬依赖 | 软依赖 | 认领的管理面命令 |
| --- | --- | --- | --- | --- |
| `echo-agent.subagent` | — | — | `echo-agent.host.skill_registrar` | — |

> 空（`—`）= 这一栏没有内容。**服务键**是 `Ctx` 服务表的字符串键（不是模块 id）：硬依赖缺失 = 拒绝挂载，软依赖缺失 = 照常挂载但那一半能力不接线。**命令**是管理面 WebSocket 的 `BackendCommand` 变体名。

`RequestModulesList` / `RestartModule` 是**宿主自管**命令（`HOST_RESERVED_COMMANDS`）：查询与重启模块的能力不能交给被管理的一方，所以它们不出现在任何模块的行里。两者由 `agent-module-loop` 的 `ModuleAdminHost`（`process_commands`）在**命令泵最前面**处理——没有 `team_id`、不读人格状态，也不经过任何 `Agent::apply_command` 分支；数据来源是 `agent-module-host` 的 `ModuleHost::modules_list()` / `restart_module()`。

<!-- 自动生成：服务与命令 结束 -->

---
prodoc: true
id: memory
title: "会话记忆"
x: 948
y: 336
---

# 会话记忆

> **定位**：本文描述**会话记忆**——事件溯源日志（`echo-session`）、模型上下文投影、压缩与归档、显示时间线。读者：需要理解"模型看到了什么、为什么"的开发者。
> 相关：[多 Agent 与会话](./agents.md)（会话模型与工作区通道）、[Agent 循环](./agent-loop.md)（上下文的消费方）、[配置持久化](./config-persistence.md)（会话文件布局）、[多模态输入](./multimodal.md)（媒体引用还原）。

每个 agent 的"记忆"由**事件溯源会话日志**（`echo-session`）承担：日志是唯一事实来源，
模型上下文与显示时间线都是它的投影。记录与可见是**单向**关系——**"模型可见 ⇒ 已记录"**：
模型能看到的每条事实必须能从日志重放；反之不成立，日志同样记录模型永远看不到的
显示层事实（推理）。可见性分工见 §可见性边界。

## TrunkStore：日志、投影与文件

- 每个 agent 独立 `TrunkStore`：**事件日志**（append-only）、**显示时间线**、
  会话持久化文件（`echo-sessions-{id}.json`，每个 persona 一份）
- `SessionEvent` 七类：`UserMessage`（带 `message_sequence`：请求的身份字段，不参与排序）、
  `AssistantMessage`（保留 `reasoning_content` / `tool_calls`）、`ToolCall`、
  `ToolResult`（`tool_call_id` 回链 + `elapsed_ms` 耗时；`started_at_ms` 在上一跳的 `ToolCall` 上）、
  `Reasoning`（一步的思考正文；带产出时刻 `timestamp`，serde 标签 `kind = "reasoning"`）、
  `ModelStep`（一次模型往返的观测事实：`step_index` / 模型 / token / 请求→响应
  `elapsed_ms` / 本步 `tool_call_ids`；serde 标签 `kind = "model_step"`，wire
  kind 为 `step/model`）、
  `Compaction`（压缩是显式事件，日志保持可重放；`[历史摘要]` 前缀在投影期恰好渲染一次）
- `ModelStep` 是**观测缺口的补丁**：此前日志只有逐个 `ToolCall`，
  没有"这一响应里带了几个工具"的事实，审计只能用相邻 `started_at_ms` 间隔 <1s 猜
  同轮打包（实测 95% 的响应被判定为单调用轮，无法区分"模型只发一个"与"框架丢弃
  并行"）；它还带每步 token 与往返延迟，替代此前只能从 `echo-usage.jsonl` 全局汇总
  的口径。事件由 harness 在 `step/model` 总线事件里落库——`ModelResponse` 现在携带
  `tool_calls` 全集，`AgentRequest` 观察者记起点算耗时
- 推理落成事件是为了保住时序：显示历史由日志派生，推理只活在实时窗口时，
  历史快照与窗口形状不对称，刷新后"思考条目堆到正文之后"无法根治。落盘前按
  `MAX_REASONING_EVENT_CHARS` 截断（2 万字/步）——日志是整份 JSON、30s 一次
  整体重写，不封顶时少数超长推理就能把文件撑到几十 MB
- 该变体是向后兼容的增量：**不升日志格式版本**，旧日志没有 `Reasoning` 事件照常解析
  （读取侧按缺省处理，见 §显示时间线）
- **顺序不变量（2026-12）**：事件日志只追加（`append_event`），同会话轮次由
  会话闸门串行 → 该会话的顺序 = 它在日志里的先后；回答在轮次最后。曾经有
  `insert_after_sequence` 把回答插回某条用户事件之后（并发分支归位）——它跨
  会话扫描、把别会话的事件当轮次边界，把回答插进了本轮中间（实测 34 条回复
  里 7 条）。已删；任何"往日志中间插事件"的路径都不要再引入
- `SessionHeader` 携带 fork/resume 元数据（parent/seed_length/origin/delegation_depth），随日志持久化
- 持久化：v6 整档 JSON（`events` 为权威，每事件带 `session` 归属；
  `identities`/`timeline` 为持久化投影；v6 起**不再存 `trunk_histories`**，加载时按 `events` 重投影），tmp+rename 原子写；
  30s 周期保存（dirty 时）+ 关闭时 flush；**v5 及更旧**格式加载时自动迁移（v1-v4 先经事件化迁移再按 `session` 归因，写回即 v6）——口径与触发条件见 [配置持久化](./config-persistence.md)「Session 持久化」

## 可见性边界

同一份日志被三类投影消费，各自可见的事件种类不同——**事件落库不等于所有消费方都能看到**：

| 事件 | 模型上下文 | 显示历史 / 时间线 | 压缩转录 |
|---|---|---|---|
| `UserMessage` | ✓（媒体引用在出口还原） | ✓ | ✓ |
| `AssistantMessage` | ✓（正文 + `tool_calls`） | ✓（空正文的纯工具轮不落条目） | ✓（正文） |
| `ToolCall` / `ToolResult` | ✓（严格配对，悬空调用补合成错误结果） | ✓（工具行，按 `tool_call_id` 就地更新） | ✓ |
| `Reasoning` | — | ✓（独立 `reasoning` 条目，与工具行真实交错） | — |
| `ModelStep` | — | —（审计事实，不造条目；实时侧也不发） | — |
| `Compaction` | ✓（`[历史摘要]` 渲染一次） | ✓（「上下文已压缩 · 替换 N 条事件」系统行） | ✓（`[更早摘要]`） |

- 推理对模型不可见：它是中间草稿，对"接下来该写什么"没有边际信息量，体积却常是
  正文的数倍——放进请求只烧预算。`project_messages` 直接跳过该变体，也不触发
  tool_call 缓冲的 flush（推理处在一步开头，夹在 `ToolCall` 与其结果之间也不会打断配对）
- 推理对显示可见：只有落成事件，历史回填才能与实时投影同形状，前端不必为推理
  保留"只存在于实时窗口"的特殊路径
- 推理不进压缩转录：与"assistant 消息的 `reasoning_content` 从不渲染"一致，
  避免思考正文吃满 transcript 预算
- 这层不对称是**有意设计**而非遗漏：以后新增"派生不含"的条目种类时，必须同步把
  它排除在历史水位线之外（见 §显示时间线），否则实时条目会被误判成"快照已覆盖"

## 模型上下文（投影）

- 模型上下文 = 事件日志的投影（`derive_messages` / `derive_messages_for` /
  `derive_messages_from_filtered` / `project_messages`）：
  多会话按 `session` 归属过滤后**逐会话投影**，token 预算逐会话生效；
  历史视图在投影期裁剪（`trim_to_budget`），主循环可另做请求级筛选，两者均不改日志
- 推理不进上下文：`project_messages` 遇 `Reasoning` 直接跳过（见 §可见性边界）；
  `ModelStep` 同口径
- **不可见事件不重建投影**：`SessionEvent::affects_projection()` 为假的变体
  （`Reasoning` / `ModelStep`）追加时跳过 `reproject`（只物化会话句柄 + 标脏）——投影
  重建是 O(本会话事件数) 的整份克隆，观测事件（每步一条）不该摊这份成本
- **投影切片**：切片键是事件自带的 `session` 归属。单次 append 只重投影本会话——
  `append_event` → `reproject(Some(id))` → `EventLog::events_for_session` →
  `install_projection`，克隆量 O(本会话) 而非 O(全部会话)；全量路径只用于加载 /
  压缩 / 未归因事件（`session = None` 的旧事件不属于任何会话，`reproject_all` 与
  `install_projection_from_log` 取一次全量后在内存里逐会话切分）；持久化序列化走
  `with_events` 持锁只读，不克隆整份日志
- 不同会话的上下文互不可见（QQ 私聊 / QQ 群 / 本地对话是独立对话；
  本地工作区通道见 [多 Agent 与会话](./agents.md)§工作区会话与项目通道）
- 同一会话的轮次串行：一轮的事件（user → 工具/推理/模型步 → 回答）在日志里
  连续，回答天然在最后（只追加；没有并发分支的插入路径，见上文「顺序不变量」）
- 发往 LLM 前在**投影出口**把媒体引用还原为 data URI（见 [多模态输入](./multimodal.md)）

## 主循环请求预算

以下是 `core.toml` 示例，模型键和容量必须按实际端点填写。未配置时为 `observe`，只在 debug 日志报告估算，不主动改写请求。`off` 关闭该观测；`enforce` 在发送前执行限制。以下配置按启动时加载，撤回时改回 `observe` 并关闭折叠。历史查询的正文隐藏、权限和总量限制不随开关放宽。

```toml
[agent.context]
budget_mode = "enforce"
tool_result_folding = true

[agent.context.routes."local:test"]
window = 8192
output = 1024
```

- 路由键为 `配置名:实际模型`（未用配置池时为 `provider:实际模型`）。`window` 是输入输出共享窗口，`input` 是可选的独立输入上限，`output` 是可选输出上限；零值视为未知。非会话覆盖路由还受 `context_window_tokens` 限制。不要把人格的窗口当成会话覆盖模型的容量：覆盖模型缺少准确映射时，仅按历史上限管理，不能保证不会遭上游拒绝。
- 已知共享窗口时，未指定 `max_tokens` 则暂按四分之一窗口（最高 131072）给出显式预留，受 `output` 限制。共享窗口减去输出后与独立输入上限取小，再减 5%（至少 512）安全量。示例允许输入 6656。系统、工具定义、调用、结果和图片都计入；历史仍受 `memory_limit_tokens` 限制。这里是统一 `ChatRequest` 的本地估算，不是上游精确分词或输出保证。
- 强制模式从本轮入站时的未截断历史出发，在每一步、续写及请求钩子改写后检查。先按完整旧轮次移出，单轮过长再移出已完成工具组，不拆开配对。尽量保留两轮近期任务。超过高水位时目标回落至约 60%，按会话记录入站起点；切换路由、历史预算变化或重建时可重算。当前输入或最近工具组本身太大则 `context_overflow` 拒发，缩小素材、减少启用的工具或切换到更大窗口后再试。
- `tool_result_folding` 默认关闭，只在强制模式且 `read_tool_result` 可用时折叠。优先保留首尾和原文引用，重复结果用短引用。工具本身照常执行。参见[工具系统](../modules/tools.md)。不生成自动摘要、不替换历史，不适用于独立子代理和手动摘要调用。Panel 与 `read_session(view=model)` 仍是会话历史视图，不等于最后发出的请求。
- 回放：`cargo test -p agent-module-loop --test context_replay -- --nocapture`。使用模拟模型，不读私人会话；累计输入估算不代表真实计费或任务质量。

## 压缩与归档

- 压缩三件套：`compact_preview`（只读预览）→ `archive_snapshot`（压缩前快照）→
  `apply_compaction`（落地为 `Compaction` 事件）
- 摘要为 LLM 交接摘要（逐会话组生成，固定四节）。归档失败默认中止；摘要请求失败、空输出、被输出预算截断或意外返回工具调用时，先尝试备用出口，仍失败的组保留原事件，不再以统计文案替换。全部失败则不提交。
- 压缩预览同时捕获历史代次和各组前缀 SHA-256 指纹。提交在 `commit_barrier` 写锁和 `EventLog::transform` 内核对代次、条数与指纹：尾部追加允许；插入改变前缀、清理或重复提交会拒绝过时组。没有可选的无凭据提交路径；凭据仅在内存中传递，不改变磁盘格式。
- 清理和压缩使用 `save_now_checked` 返回本次保存结果；内存已修改但保存失败时保留 dirty 状态，不盲目回滚内存。命令明确报告未落盘，重启可能恢复旧文件历史。
- 压缩转录逐事件取文（`render_with_caps`）：推理**不进**转录（与 §可见性边界一致），
  但 `replaced_count` 仍按事件条数统计（含推理）——"已压缩 N 条事件"贴合事实，
  同样的 `keep_recent` 覆盖的**轮次**相应变少，语义仍是按事件计
- 归档：手动 `ArchiveHistory` 与压缩前自动快照都写入
  `archives/{stem}-{ts}[-precompact].json`（v6 完整快照；数据来自**内存
  快照**——不复制可能落后一个保存周期的磁盘文件）；保留最新 20 份
  （最旧先删；文件名匹配锚定时间戳段，防跨 stem 误删）；
  **恢复** = 把归档文件复制回原会话文件名并重启 Core
- `ArchiveHistory` 要求 `session_id`：仅归档并清空该会话
  （其他会话不受影响）。命令先取消目标会话已登记 turn，限时 30 秒取得该会话串行闸门并持有到操作与回执结束；超时拒绝操作。存储层采用两阶段归档：短临界区捕获结构化快照，锁外序列化并写备份，再在提交屏障内核对历史代次、目标事件完整指纹和时间线；任何变化均拒绝清空并保留备份。其他会话追加不会被归档 IO 阻塞；全量归档则核对全量历史。归档文件使用 `create_new` 防覆盖并同步文件（Unix 同步目录），写备份失败不清空。已脱离 turn 的后台任务及其他 Agent 实例不在该串行闸门的保护范围内。缺失 session = **拒绝**（迁移期 fail-closed——旧语义的
  降级执行是"整档归档 + 全量清空"，误清代价不可恢复）
- 每条会话写命令先绑定目标 Agent 的强引用，加载、暂停、压缩、清理覆盖及快照均使用该绑定实例，不在异步阶段重查注册表。人格重建不会把旧 trunk 与新队列混用；清理同时删除目标人格的 provider 缓存及持久化覆盖意图，不影响其他人格的同名会话。此绑定不是跨实例写盘租约；存储文件冲突仍由陈旧快照检查拒绝。
- 命令入口：`RequestContext`（快照）/ `CompactHistory`（按会话压缩）/
  `ClearHistory`（按会话清理；缺失 `session_id` 拒绝）/ `ArchiveHistory`（归档）

## 显示时间线

- 与模型上下文同源，额外携带来源/工具/推理元数据；条目级 `seq` 支持**增量同步**
  （`since_seq`）——切换 agent / 重连只传增量
- **历史回填**：`RequestSessionHistory` 的 `SessionHistory` 按会话从事件日志派生
  （`display_history_for_session`）——推理是独立 `reasoning` 条目，按事件自带的
  `timestamp` 排序（旧数据缺失时退回 carry-forward 时间），与工具行真实交错；
  快照与实时窗口形状一致，刷新 / 切会话不再丢思考、也不再堆到正文之后
- **合并水位线**：`SessionHistory.max_seq` = `history_watermark`——该会话中
  **派生会覆盖的 kind** 的最大条目 `seq`（显示端按 `seq ≤ 水位线` 判"快照已覆盖"）。
  水位线**排除 reasoning**：旧日志没有 `Reasoning` 事件，计入会让那些会话的实时
  推理被判成"已有"而整条消失（"看不到思考 chip"）；显示端另有"推理永不按 seq
  过滤"的独立防线，两处判据刻意互不依赖
- 工具条目就地更新（完成态带计时字段）；发往前端的快照做**推理瘦身**
  （近 40 条保全文、更早截断），持久化不动（落盘按步封顶 2 万字，截断处有标注）
- 加载恢复：`timeline_seq` 从条目最大 seq 重建；悬空 running 工具条目标注"已中断"

> 在架构中的位置见 [架构总览](../overview/architecture.md)§会话与持久化；持久化文件布局见 [配置持久化](./config-persistence.md)§Session 持久化。

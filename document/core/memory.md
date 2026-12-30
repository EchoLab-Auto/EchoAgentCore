---
prodoc: true
id: memory
title: "会话记忆"
x: 948
y: 336
---

# 会话记忆

> **定位**：本文描述**会话记忆**——事件溯源日志（`echo-session`）、模型上下文投影、工作窗口精简、归档与显示时间线。读者：需要理解"模型看到了什么、为什么"的开发者。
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
  `Compaction`（仅兼容旧日志中的摘要事件，工作窗口精简不产生此事件）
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

同一份日志派生出不同视图。下表的模型投影表示可供选择的历史，不保证每一条都进入本次请求。

| 事件 | 模型投影 | 显示历史 / 时间线 |
|---|---|---|
| `UserMessage` | ✓（媒体引用在出口还原） | ✓ |
| `AssistantMessage` | ✓（正文 + `tool_calls`） | ✓（空正文的纯工具轮不落条目） |
| `ToolCall` / `ToolResult` | ✓（严格配对，悬空调用补合成错误结果） | ✓（工具行，按 `tool_call_id` 就地更新） |
| `Reasoning` | — | ✓（独立 `reasoning` 条目，与工具行真实交错） |
| `ModelStep` | — | —（审计事实，不造条目；实时侧也不发） |
| 旧 `Compaction` | ✓（`[历史摘要]` 前缀只渲染一次） | ✓（「上下文已压缩 · 替换 N 条事件」系统行） |

- 推理对模型不可见：它是中间草稿，对"接下来该写什么"没有边际信息量，体积却常是
  正文的数倍——放进请求只烧预算。`project_messages` 直接跳过该变体，也不触发
  tool_call 缓冲的 flush（推理处在一步开头，夹在 `ToolCall` 与其结果之间也不会打断配对）
- 推理对显示可见：只有落成事件，历史回填才能与实时投影同形状，前端不必为推理
  保留"只存在于实时窗口"的特殊路径
- 这层不对称是**有意设计**而非遗漏：以后新增"派生不含"的条目种类时，必须同步把
  它排除在历史水位线之外（见 §显示时间线），否则实时条目会被误判成"快照已覆盖"

## 模型上下文（投影）

- 模型上下文来自按会话分组的事件日志（`project_messages` → `repaired_messages`）：
  多会话按 `session` 归属过滤后**逐会话投影**，token 预算逐会话生效；
  历史视图、手动精简和主循环都用 `WindowCursor` 选择完整轮次与工具组，不改日志。
- 推理不进上下文：`project_messages` 遇 `Reasoning` 直接跳过（见 §可见性边界）；
  `ModelStep` 同口径
- **不可见事件不重建投影**：`SessionEvent::affects_projection()` 为假的变体
  （`Reasoning` / `ModelStep`）追加时跳过 `reproject`（只物化会话句柄 + 标脏）——投影
  重建是 O(本会话事件数) 的整份克隆，观测事件（每步一条）不该摊这份成本
- **投影切片**：切片键是事件自带的 `session` 归属。单次 append 只重投影本会话——
  `append_event` → `reproject(Some(id))` → `EventLog::events_for_session` →
  `install_projection`，克隆量 O(本会话) 而非 O(全部会话)；全量路径用于加载、
  未归因事件等场景（`session = None` 的旧事件不属于任何会话，`reproject_all` 与
  `install_projection_from_log` 取一次全量后在内存里逐会话切分）；持久化序列化走
  `with_events` 持锁只读，不克隆整份日志
- 不同会话的上下文互不可见（QQ 私聊 / QQ 群 / 本地对话是独立对话；
  本地工作区通道见 [多 Agent 与会话](./agents.md)§工作区会话与项目通道）
- 同一会话的轮次串行：一轮的事件（user → 工具/推理/模型步 → 回答）在日志里
  连续，回答天然在最后（只追加；没有并发分支的插入路径，见上文「顺序不变量」）
- 发往 LLM 前在**投影出口**把媒体引用还原为 data URI（见 [多模态输入](./multimodal.md)）

## 主循环请求预算

**每一步都强制检查预算，包括工具回填后的下一步和截断续写。** 主循环从本轮入站时按会话投影、尚未按历史上限裁剪的消息出发，选出本次请求的工作窗口。`AgentRequest` 钩子改写后、发送前再校验。上下文面板和 `read_session(view=model)` 展示的是会话历史视图，不是实际发出的请求；精简后历史条数不必减少。

### 预算来源

`core.toml` 中的 `[agent.context]` 按启动时的配置生效。旧 `budget_mode` 仅为兼容读取，不再选择执行分支；旧值 `off`、`observe` 也不会关闭预算检查或改为只观测。新配置无需写该字段。以下路由和容量仅作示例：

```toml
[agent.context]
tool_result_folding = true

[agent.context.routes."local:test"]
window = 8192
output = 1024
```

- 路由键为 `配置名:实际模型`（未用配置池时为 `provider:实际模型`）。`window` 是输入输出共享窗口，`input` 是独立输入上限，`output` 是输出上限；零值或缺省表示该项未知。未使用会话级 API 覆盖时，共享窗口还受 `context_window_tokens` 限制。不能把人格窗口当作覆盖模型的容量。缺少有效窗口和输入上限时，仍限制历史，但无法保证上游接受请求。
- 有共享窗口且未指定输出额度时，按窗口的四分之一（最高 131072）预留输出，再受 `output` 限制。共享窗口扣除输出后，与独立输入上限取已知值中的较小者，再减 5%（至少 512）的安全量。示例在未指定 `max_tokens` 时允许输入 6656。系统提示、工具定义、调用、结果和图片都计入；历史另受 `memory_limit_tokens` 限制。这是本地估算，不是上游精确分词。

### 自动精简

1. 默认尝试折叠符合条件的长文本或重复工具结果。需要请求中有 `read_tool_result`，并能在当前会话日志中核对允许回读的脱敏原文。能节省预算时，长结果尽量保留首尾和引用，重复结果可只留短引用。`tool_result_folding = false` 只关闭折叠，不关闭预算检查。工具照常执行，引用有有效期限制，见[工具系统](../modules/tools.md)。
2. 超预算先移出完整旧轮次，目标回落到约 60%，能放下时尽量保留最近两轮历史。单轮过长再移出较早的已完成工具组，不拆散调用与结果。会话的窗口起点可在进程内复用；路由、历史预算变化或实例重建时可重算。
3. 若固定提示、当前输入和最近工具组等仍放不下，以 `context_overflow` 拒发。可缩小素材、减少启用的工具或改用更大窗口。以上规则针对主循环，不代表独立子代理也使用同一窗口。

回放：`cargo test -p agent-module-loop --test context_replay -- --nocapture`。使用模拟模型，不读私人会话；累计输入估算不代表真实计费或任务质量。

## 手动精简、归档与清空

**手动和自动精简都只改变工作上下文**：不调用 LLM 生成摘要，不改写或删除事件，不新增 `Compaction` 事件，也不生成 `precompact` 快照。需要备份或删除历史时，必须显式选择归档或清空。

| 操作 | 对目标会话的影响 |
|---|---|
| 手动精简（`TrimContext`，兼容旧名 `CompactHistory`） | 按钮提前触发同一套选择规则，尝试收至当前可用工作量的约 60%，保留受保护内容。成功后刷新上下文快照并回报前后估算值，供下轮使用。仅在当前进程内生效，不改变在途请求；旧参数 `keep_recent` 被忽略，不按固定条数保留历史。 |
| 归档（`ArchiveHistory`） | 先将该人格的**整份内存快照**写入 `archives/`，核对成功后**只清空指定会话**，不清理其他会话。 |
| 清空（`ClearHistory`） | 直接清理指定会话的事件、上下文投影和时间线条目，不先写归档。 |

三条命令都要求非空 `session_id`，缺失时拒绝，不回退到整个人格。每条命令在加载前绑定目标 Agent，后续操作不重新查询注册表。该绑定不是跨实例写盘租约；存储文件冲突仍由陈旧快照检查拒绝。

- **破坏性操作**：归档和清空先取消目标会话已登记的 turn，限时 30 秒取得该会话串行闸门并持有到操作和回执结束；超时拒绝操作。已脱离 turn 的后台任务及其他 Agent 实例不受该闸门保护。`ClearHistory` 同时清除目标人格下该会话的 provider 缓存和持久化覆盖意图。内存已清理但保存失败时保留 dirty 状态并报告未落盘，重启可能恢复旧历史。
- **两阶段归档**：短临界区捕获结构化快照，锁外序列化并写备份，不阻塞其他会话追加。用 `create_new` 防覆盖并同步文件（Unix 同步目录），写备份失败不清空。提交时核对历史代次、目标会话事件指纹和时间线；有变化则保留备份并拒绝清空。
- **旧数据永久兼容可读**：已有 `Compaction` 仍按原规则投影；关联的旧 `*-precompact*.json` 存在且可读时，可按该会话的 `replaced_count` 回看被替换的事件前缀（按事件而非消息或轮次计数）。回看不会写回在线历史。归档缺失时仍可读日志中已有的摘要，不能凭摘要还原原文。
- **兼容不等于永久保留文件**：显式归档写入 `archives/{stem}-{时间戳}[-序号].json`（v6 完整快照），按同一文件名前缀对应的人格轮转，默认保留最新 20 份。恢复整档会影响该人格的所有会话：请在外部维护窗口内备份并恢复，不要在当前对话中停止服务。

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

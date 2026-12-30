---
prodoc: true
id: agents
title: "多 Agent 与会话"
x: 948
y: 168
link: ["agent-loop | Agent 循环"]
---

# 多 Agent 与会话

> **定位**：本文描述 Core 的**多 Agent 人格与会话**机制——Persona 装配、会话模型与归属、工作区会话与项目通道、入站 turn 与串行准入、能力隔离。读者：需要理解多 agent 运行方式、会话归属与人格配置的开发者。
> 相关：[框架（内核）](./frame.md)（内核机制）、[Agent 循环](./agent-loop.md)（循环驱动与准入）、[会话记忆](./memory.md)（日志与投影）、[模块化设计](../modules/modules.md)（能力门控）。

Core 支持**多 agent 人格**：`[agent.teams.*]` 每项 = 一个独立 Agent（独立 trunk、会话文件、系统提示词、能力白名单）。

> **无「主智能体」**：所有智能体一律平等，没有受保护的"主/默认"角色。进程级职责（管理面、模块宿主、全局策略、Shell、模块实例）由组合根的**核心服务代理**（`__core`，非人格、不出现在 TeamsList）承担；会话类命令必须显式携带 `team_id`，缺失直接报错。
>
> **未配置 `[agent.teams.*]` = 零人格**（按用户要求）：新建/新装 Core **不再自动合成 "default" 人格**（此前每台新节点都会凭空多出一个"默认" agent）。空配置启动即零智能体，由 Panel「设置 → 智能体 → 新建智能体」按需创建。

> **单一注册表 + `(core, team_id)` 身份**：persona 注册表由 `echo_agent::AgentManager` **独占持有**（单一真源），`AgentSupervisor` 只是它的薄适配（`get`/`personas`，不另持第二份 HashMap）。多接入点（联邦网络多节点）下人格身份是 **`(core, team_id)`**：Panel 的 `TeamsList` 按 core 合并、命令按人格归属 core 路由（显式 `targetCore` > 会话归属 > 人格归属 > 当前运行区域 `currentRegion`），并带一致性守卫（目标 core 不拥有该人格时重定向到拥有它的 core）——**解析不出目标就拒发并提示，不兜底"首个上游"**——详见 [联邦](../federation/federation.md)。

## Persona 装配

- `AgentSupervisor` 按配置创建所有人格；`make_agent` 闭包为每人格独立组装工具注册表（内置工具 + 该人格模块实例**声明的**工具 + 包元数据）
- 每人格独立事件总线；**所有人格**（含运行期新建）的 `emit` 都直投进程级事件汇聚点（`EventSink`），Panel 单连接即可看到全部活动（无「镜像进默认人格」转接）
- 会话文件隔离：统一 `echo-sessions-{id}.json`（旧 `echo-sessions.json` **只在存在 `default` 人格时**于首次启动改名迁移，迁移条件与版本口径见 [配置持久化](./config-persistence.md)「Session 持久化」）；会话持久化路径与配置 TOML **解耦**（`set_config_store` 只管 `[agent]` TOML，`set_session_persist_path` 另设 JSON 事件溯源文件，绝不可同路径互写）
- **Persona 级 API**：`[agent.teams.{id}].api_profile = "<供应商池名>"` 只做**引用**，值存于全局 `[agent].api_profiles`；配置了引用的人格启动时用 `apply_named_profile` 解析并**独立构建自己的 provider**（不共享默认 provider）；未配置 = 跟随全局默认（顶层 + active_api）。引用可写成 `供应商:模型`（如 `kimi:k3`）临时指定模型——只覆盖 `model` 这一项，不改那条供应商配置

## 会话模型

- 会话（Session）= 对话身份，由 `SessionKey`（`{platform}:{scope}:{scope_id}:{user_id}[@{account}]`，如 `qq:group:987654:123456`）标识，带昵称/群名/最后活跃/team_id
- **会话归属的三层保证**：① 运行期创建时按 trunk 归属打标（`get_or_create` 取 `TrunkStore::team_id`）；② `get_or_create` 命中既有会话时若 team_id 为空就地补标（persona 组装顺序中 set_team_id 可能晚于会话恢复）；③ 恢复兜底——identities 元数据持久化/恢复 team_id，且事件日志里出现但元数据缺失的会话按事件归属补建注册（`ensure_identities_for_events`：事件是事实来源，元数据只是缓存）。缺任一层的后果：Panel 按 team 过滤会话时该 persona 的持久化会话全部消失（入口行「会话」按钮不出现）
- **每个会话拥有独立的模型上下文**（多会话）：事件日志是唯一事实来源，事件带 `session` 归属；`TrunkStore` 按会话投影出各自的 `history`（token 预算逐会话生效），不同会话的上下文互不可见——QQ 私聊、QQ 群、本地 TUI 是独立对话（投影机制详见 [会话记忆](./memory.md)）
- **本地工作区通道**：本地来源（`platform=local`）的工作区专属对话上下文（`local:workspace:<workspace_id>:local_user`）——激活工作区即切换到的对话，见下节
- 不同 agent 的上下文完全隔离（各自独立的事件日志与投影）
- `RequestContext` 按会话返回快照（`ContextSnapshot` 回带 `session_id`）。快照不是在途请求；主循环每步按预算选择工作窗口。手动精简使用 `TrimContext`（接收旧名 `CompactHistory`），忽略 `keep_recent`，只影响当前会话在本进程内后续使用的工作窗口，不改变在途请求，不生成摘要、不改写事件、不写归档。
- `ArchiveHistory` 先备份该人格的整份内存快照，再只清空目标会话；`ClearHistory` 不备份，直接清理目标会话的事件、投影和时间线。精简、归档、清空均要求非空 `session_id`，缺失时拒绝。旧摘要与归档的兼容读取见[会话记忆](./memory.md)。
- `RequestState` 返回**所有人格**的会话（各会话携带自身 team_id），Panel 按当前 agent 过滤展示
- **平台入站投递**：hook 格式化的消息（`<X_message_hook>`，X = 平台名，带完整平台/发送者元数据）**永远**投递到该 persona 的**默认本地会话**（`local:tui::local_user`）排队跑 turn——不发平台临时回复；普通输出不回流平台，**是否回复由 agent 自行判断**（平台模块自己的技能教它怎么回：走哪个发送工具、哪些消息不必回）。平台会话键仍按作用域注册，用于**来源聚类**（Panel 会话列表可见）与**控制回执**（取消等命令的回执记在平台会话上），**不承载 turn**。QQ 侧的具体纪律见 [QQ 实例门控](https://github.com/EchoLab-Auto/agent-module-adapter-qq/blob/main/document/qq-gating.md)
- **Panel 前端切换**：当前 agent 持久化于 localStorage（`echo-panel-active-team`），刷新/重连后停留原 agent；切换 agent 先渲染该 agent 的时间线缓存（零等待），再以 `since_seq` 增量刷新

### 入站 turn 与串行准入

每条入站消息 = 一个 turn（携带 `branch_id` 标识，用于事件归属与流式对账）。

- 同一会话的 turn 走 **FIFO 串行闸门**：拿到闸门后才记录输入并取上下文快照，因此排队的第二个 turn 看到的是第一轮结束后的上下文（见 [Agent 循环](./agent-loop.md)§会话内准入）。不同会话的 turn 可并发，进程级另有并发限流（`reply_branch_slots`）
- 排队中也可取消：取消命令按 turn **实际注册的会话**过滤，还在排队等闸门的与正在执行的 turn 都能中断，且不留残回复
- 不再有"临时回复分支"这层可见性机制：`ReplyBranch*` 事件、侧栏分支卡与「全局」会话项、`ActiveBranchInfo` 已随并行多会话模式（2026-11）一并删除；会话切换统一在入口行「会话」按钮
- turn 的运行期活动实时进主时间线（推理/工具/回答按序穿插）


## 工作区会话与项目通道

工作区会话（`echo-agent.workspace` 模块）是**项目上下文**：「激活」不只是换提示词，而是**进入项目对话**。

**① 对话会话扩展——本地工作区通道**。本地来源的对话会话分两种形态：

| 形态 | id | 说明 |
| --- | --- | --- |
| 默认本地会话 | `local:tui::local_user` | 未进入任何项目时的本地对话（原状） |
| 工作区通道（存量主对话） | `local:workspace:<workspace_id>:local_user` | 工作区主对话的专属本地对话；昵称 = 工作区名；**惰性注册**（首次激活时注册并广播 `SessionUpdated`，此后常驻） |
| 工作区通道（多对话） | `local:workspace:<workspace_id>/<conv_id>:local_user` | 工作区内其余对话的通道；昵称 = 「工作区名 · 对话名」；同样惰性注册 |

通道与其他会话完全平等：独立上下文投影、独立 token 预算、出现在会话列表 Local 分组，同样支持按会话精简工作窗口、归档和清空。`<workspace_id>` 为工作区 id（创建时由名称 slug 派生、改名不变），`<conv_id>` 为对话 id（slug、工作区内唯一、不含 `/`），通道 id 因此永久稳定。**存量通道 id 原样保留**（事件日志 append-only 不可改写）：每个工作区的首条对话（含旧数据的主对话）`legacy = true`、通道 id 为裸 ws 格式，唯一例外收敛在 `channel_scope_id()` 一个函数。

**② 工作区会话 = 项目上下文 + 多对话**。项目上下文三要素：**目录组**（多目录 + git 状态）、**激活状态**（per-persona 单例 `active` 标记）、**对话清单**（`conversations`，读取期惰性补位存量主对话、不落盘）。**每条对话 = 一条独立通道会话**（上下文和预算独立，可单独精简工作窗口、归档或清空；`workspace` 工具 `conversations` 子命令可 list/create/rename/delete，模型可自主开任务线）。新版 Workspace 删除对话入口时保留历史，并拒绝删除最后一条。

**③ 激活 = 进入项目对话**（激活单位 = `(工作区, 对话)`）：
- 激活工作区（不带对话）= 进入其 `last_conversation`（无有效值取首条；列表为空物化存量主对话）；激活指定对话 = 同时激活所属工作区；
- 本地对话切换到该对话的专属通道——上下文随之切换，通道历史从激活起独立积累；
- 系统提示词注入该通道自己的项目信息（**按会话解析**，见下「提示词解析粒度」）；
- `workspace` 工具默认操作该工作区；`use` 支持可选 `conversation` 直接激活某对话。

**提示词解析粒度**（多窗口语义）。每轮 turn 组装系统提示词时，工作区块按**本次 turn 的 `session_id`** 解析（`agent-module-workspace` 的 `WorkspaceStore::prompt_text_for`），不再无条件读 per-persona 全局 `active`。

这个块**不是**装配函数的位置参数：它以 `Contribution::Text` 的形式由 `ModuleHost::collect_text_blocks` 收集后交给 `agent/prompt.rs`，块 `kind` 取模块的 `key`（`workspace`）——装配与"有几个模块要注入内容"解耦，新增这类模块不用改装配签名。

| 本次 turn 的会话 | 注入内容 | 解析路径 |
| --- | --- | --- |
| 工作区通道 `local:workspace:<ws>[/<conv>]:<user>` | 该通道所属工作区与对话（名称/描述、当前对话名与 id、目录清单） | `prompt_text_for` |
| 非通道会话（默认本地会话 `local:tui::local_user`、QQ 会话等） | 回退全局 `active`——单窗口旧语义：激活工作区后默认本地会话仍看得到项目上下文 | `prompt_text` |
| workspace 模块未启用，或不在该 persona 白名单 | 不注入（该模块不产出文本贡献） | 模块启用态 + persona 白名单 |

- **多窗口语义**：`active` 仍是 per-persona 单槽，但它只记录「最后被激活的是谁」，用于本窗口视图跟随（见「前端联动规则」）与非通道会话兜底；**它不再决定某个通道会话拿到哪个项目的上下文**。A 窗口激活 W2 后，B 窗口在 W1 通道发消息仍只拿到 W1 的目录与对话名——按全局 active 注入时，B 的请求会被塞进 W2 的项目上下文（前端无法修正的语义级串台）
- 两条路径共用 `render_prompt_text` 拼文案，避免同一段提示词在两处漂移；通道 id 解析走 `parse_workspace_channel`，legacy 裸通道（scope 段无 `/`）按 `legacy == true` 定位对话，而不是猜 id 恰好是 `main`
- 边界：会话尚无 turn 记录时，`/context` 的代表性提示词仍回退全局 `active`（仅预览，不影响实际请求）

**④ 单一事实来源 = `active` + `active_conversation` 标记**（`echo-workspaces-{id}.json`）。所有激活来源——面板按钮、会话切换器、模型 `use` 工具——共用**同一条广播路径**：store 变更钩子（`WorkspaceStore::set_on_change`，由 `Agent::set_workspace_store` 装配期接线，弱引用不构成循环）。任何成功变更（新建/重命名/删除/激活）→ 确保通道会话注册 + `SessionUpdated`（active 存在时）→ 广播 `WorkspaceSessions`；面板的「本地当前对话」是 active 的**投影**（active 空 → 默认会话；active=W → W 通道），不是独立状态。重启恢复：宿主通过 `RequestWorkspaceSessions` 从模块读取持久快照，初始化尚未有来源的镜像，再走通道注册与状态广播。

**⑤ 前端联动规则**：
- 会话切换器 Local 分组 = 默认会话 + 已注册通道：**选通道 = 激活对应工作区；选默认会话 = 取消激活**；
- 收到 active 变化时**只跟随本窗口自己发起的激活**（多窗口修复）：`active` 是 per-persona 全局单例、广播发给所有 Panel 连接，而「本窗口在看哪个会话」是**本地视图状态**——无条件跟随会让 A 窗口的点选把其他所有窗口一起跳走（实测两个浏览器窗口无法各看各的）。Panel 在发 `ActivateWorkspaceSession` 前登记本窗口意图（含 **5s TTL** 与目标对话），回推时按 `(active, active_conversation)` 匹配消费：匹配 = 自己的切换，跟随投影；不匹配（另一窗口 / 模型 `use` / 意图已过期）= 只同步工作区状态（面板高亮、切换器激活标记），**不改本窗口当前会话**。TTL 是必需项——消费点会因 `workspaceTeamId` 尚未同步而跳过，无 TTL 的意图会永久残留，导致该窗口此后被任意窗口的同目标激活带走；
- 安全网：本地停留的通道因工作区/对话被删而失效时，**回退到默认本地会话**（`local:tui::local_user`）——不能回退到 active 投影，那是他人正在看的地方，观感与串台无异；
- 代价（有意）：模型 `use` 激活工作区时其他窗口不自动跳转，需手动点选；
- 正在查看 QQ 等非 Local 来源会话时，本窗口自己的激活回推也不抢回视图（切回 Local 时落到 active 对应通道）；
- QQ 等外部来源不受切换影响：查看/切换不改 active，独立上下文照旧按会话隔离，激活只改变其提示词注入。

**⑥ 文件浏览器（Panel 侧）**：工作区面板左栏提供**只读文件浏览器**（`RequestWorkspaceFiles` → `WorkspaceFiles`）——多根切换、面包屑导航、目录下钻与回退、文件大小展示。服务端以 canonical 路径前缀校验把浏览范围**限定在会话声明的工作区目录及其子孙内**（符号链接按解析后的真实路径比较；`/a/bc` 不会被 `/a/b` 误放行），越界或不存在经 `WorkspaceFiles.error` 回传；隐藏项（`.` 开头）跳过、单目录超 `FILES_CAP`（500）截断。前端实现与其门控见 [Panel 双侧边栏](../panel/chat-rail.md)「卡片清单与门控」。

**⑦ 边界**：
- 既有历史留在默认会话，**不自动迁移**；通道历史从激活起从头积累；
- 删除工作区不清历史；新版 Workspace 删除对话入口也不清历史。清除历史是单独的会话操作；
- 未激活时本地新消息落默认会话；
- 通道机制与循环准入无关（循环只有单会话串行一种）；会话切换器可见性 = 存在可切换会话（含通道）。

## 能力隔离

- `enabled_*` 白名单：非空时仅列出的能力可见（空表 = 全部启用）；工具/技能另有 `disabled_tools`/`disabled_skills` 黑名单细化。**模块维度只有白名单**——persona 级的 `TeamMember` 没有模块黑名单字段（旧配置里写了会被 serde 静默忽略），但**全局的 `[agent].disabled_modules` 仍然生效**（启动期 `apply_disabled` → 该模块只注册不挂载，`ToggleModule` 会持久化到它）。两者语义不同：白名单是「这个 persona 看不到」，全局禁用是「整个进程不挂载」。
- 模块/工具/技能三个维度独立配置；未配置白名单时默认全部启用
- **保存即热生效**：`SaveTeam` 后目标人格立即重算门控（工具/技能逐名双向：取消勾选禁用、重新勾选恢复；模块包维度按 `kind` 派生的门控集合）；`ToggleTeam` 重新启用的人格也会补应用门控。全局禁用（`ToggleTool`/`ToggleSkill`/`ToggleModule` 卸载）优先级高于 persona 名单，且这些全局开关会逐 persona 重算而不是只作用于管理面
- **Package 跨维度**：勾选/取消勾选一个门控模块 = 启停整个包（module + 同名包工具 + 同名包技能，QQ 包示例：send_* 工具与 qq-management/qq-transport 一起开关）；详见 [模块化设计](../modules/modules.md)「Package」章节
- **循环没有模式开关**：`echo-agent.loop.single`（`kind = loop`）是进程级模块——同一会话的 turn 串行排队，一条会话只有一条时间线。它不在 persona 门控集合里，`enabled_modules` 写不写 loop 类 id 都不改变任何行为（并行多会话模式已于 2026-11 删除，见 [Agent 循环](./agent-loop.md)§会话内准入）
- 全局 `[agent].disabled_tools`（Panel ToggleTool 持久化）启动时逐人格应用
- **工作区提示注入同受门控**：`workspace` 模块未启用或不在该 persona 白名单时，它不产出文本贡献，提示词里也就没有项目上下文（与 `workspace` 工具的可见性由**同一份白名单**推导）——不会出现「工具已禁用、项目上下文还在」

## 智能体管理工具（`manage_agents`）

模型侧的「管理智能体」入口：内置工具 `manage_agents`（`list` / `create` / `update` /
`delete`），与面板「设置 → 智能体」同一份配置（`[agent.teams.*]`），落盘走 `AgentManager`。

护栏由宿主强制（`agent-module-loop::agent_admin`）：新智能体的能力不得超过调用者（模块 /
工具 / 技能名单只能更紧、模型供应商必须一致、`system_skills` 只限调用者可见的技能）；只能
改 / 删能力不高于自己的智能体，不能动自己；数量上限 32、不能删最后一个；每次变更写日志并
广播 `Notice`。调用者身份只取执行上下文（`ToolContext.team_id`），不从工具参数读。
详见 [工具系统](../modules/tools.md)「智能体管理：`manage_agents`」。

## 典型配置

```toml
[agent.teams.alix]
name = "Alix"
description = "管理型人格"
# 空 enabled_modules = 全部启用（persona 门控集合按模块 kind 派生）
# （纯对话型人格：enabled_modules 列全部模块、唯独去掉 tools.builtin 与
#   skills.dir——黑名单已移除，唯一名单就是白名单）

[agent.teams.self-coding]
name = "self-coding"
enabled_modules = ["echo-agent.tools.builtin", "echo-agent.management.panel"]
# 可选：persona 级 API（引用全局供应商池 [agent].api_profiles 中的 profile 名）
# api_profile = "openai"   # 不配置 = 跟随全局默认配置
# 循环没有模式可切：`echo-agent.loop.single` 是进程级模块（kind = loop），
# 不受 persona 白名单支配，写进 enabled_modules 也不产生任何效果。
```

## 设计取舍与边界

- **多实例而非单实例多上下文**（对人而言）：每个人格一辆"车"（独立 `Agent::new` + 事件溯源日志），复用现有结构、互不干扰
- **人格内多会话上下文**：同一人格内再按来源（本地/QQ 私聊/QQ 群）分区上下文——单份事件日志 + `session` 归属字段 + 按会话投影（`derive_messages_for`），避免"每个聊天一份完整 Agent"的内存与调度开销
- **配置驱动**：人格在配置文件中定义，`enabled=false` 跳过实例化；运行时可通过 `ToggleTeam` 启停、`SaveTeam`/`DeleteTeam` 新建/删除（写回 `[agent.teams]`，立即生效）
- **兼容性**：无 `[agent.teams]` 配置 = **零 agent**（按用户要求：不再自动合成 `default` 人格；显式配置 `[agent.teams.default]` 时它也只是普通 id、无特权）；`SendMessage`/会话类命令缺少 `team_id` 会被明确拒绝（Panel 与 Core 同版本部署）
- **删除保护**：仅"至少保留一个智能体"；不再有受保护成员
- **Provider 粒度**：支持 persona 级 API 引用（见上「Persona 装配」）；运行期 `SaveTeam` 改 `api_profile` 立即经 `apply_persona_api` 重建该人格 provider（全局 `UpdateApiConfig`/`SwitchApi` 只作用于管理面/全局默认，不自动广播到其他人格）
- 平台消息按**实例归属人格**路由：每个启用某个实例模块的人格拥有自己的平台实例（容器 + 反向 WS 通道）。平台语义、容器形状与多实例细节全在实例模块仓——Core 只按平台名装配。QQ 的例子见 [QQ 实例门控](https://github.com/EchoLab-Auto/agent-module-adapter-qq/blob/main/document/qq-gating.md)「多实例」
- 每人格可独立配置记忆预算：`[agent.teams.{id}].memory_limit_tokens` / `context_window_tokens`（未配置 = 继承全局）

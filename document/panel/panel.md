---
prodoc: true
id: panel
title: "Panel 前端"
x: 348
y: 6132
link: ["desktop-layout | 桌面端布局", "mobile-layout | 移动端布局", "icons | 图标体系", "constants | 常量与边界", "interaction | 交互定义", "ui-contract | 模块的面板 UI 契约"]
---

# Panel 前端

> **定位**：Panel（EchoAgentPanel）是 EchoAgent 的 Web 管理面板——Rust 后端（axum）托管 Vue 3 + TypeScript 前端（`@echolab-auto/ui-frame` 新拟态组件库），并把浏览器 WebSocket 中继到 Core 的 management WS。默认 `:8080` 提供服务；Core 连不上时页面照常加载并显示「连接中…」（指数退避自动重连）。读者：需要了解 Panel 前后端结构、中继模型（含事件流连续性契约与丢帧诊断）、多窗口状态归属、配置运维的开发者。
> **职责边界（准则）**：Panel **只渲染**——能力与事实（有哪些供应商通道、字段是否生效、能不能查余额、限值多少）一律由 Core 经事件下发，前端不保留第二份判断。写任何 Panel 代码前先读 [前后端职责边界](../dev/frontend-boundary.md)。
> 本页之下分三支：**交互与视图契约**见 [交互定义](./interaction.md)（→ 会话视图 / 设置视图 / 实例任务 · Shell / 系统反馈）；**呈现与参考**见[桌面端布局](./desktop-layout.md)、[移动端布局](./mobile-layout.md)（各带一篇模态与覆盖层）、[图标体系](./icons.md)、[关键常量与设计边界](./constants.md)；外壳几何与连接生命周期见[桌面端布局](./desktop-layout.md)，窄屏形态见[移动端布局](./mobile-layout.md)。
>
> 📌 **协议名**：Core 与 Panel 已统一用 `Instance*`（`StartInstance` / `RequestInstanceStatus` /
> 事件 `InstanceList` / `InstanceState` / `InstanceOpResult` / `InstanceStateChanged`）。
> 早期叫 `Adapter*`，改名过程与两端契约测试见[协议与数据流](../protocol/protocol.md)「协议名迁移」。

## 仓库布局

```text
EchoAgentPanel/
├── config/echo-agent-panel.toml     # 面板配置模板
├── source/echo-web-server/          # Rust 后端（axum + WS 中继）
│   ├── src/main.rs                  # 服务入口（路由装配：/ws、/media、/api/logs、/api/upstreams + 静态兜底）
│   ├── src/static_files.rs          # 静态资源（gzip 协商 / 弱 ETag-304 / 分级缓存）
│   ├── src/proxy.rs                 # 浏览器 ↔ 接入点 Core 帧中继（多接入点 {core, frame} 信封、10s 写超时）
│   ├── src/upstreams_api.rs         # 接入点管理 API（/api/upstreams 增删查）+ Bearer 认证中间件
│   ├── src/ssh.rs                   # SSH 接入（russh 隧道 direct-tcpip + 远程 exec：日志/媒体回源）
│   └── src/config.rs                # 面板配置加载
├── web/                             # Vue 3 + TypeScript + Vite 前端
│   ├── vendor/ui-frame/             # ui-frame 组件库本地快照（dist + package.json，入库）
│   ├── scripts/use-ui-frame.mjs     # 引用方式切换（本地快照 ⇄ npm 包，见下）
│   └── src/
│       ├── protocol.ts              # agent-module-management 线格式的 TS 镜像
│       ├── state.ts                 # 状态 + reducer
│       ├── state_domains/           # timeline / helpers
│       ├── connection.ts            # WS 连接（重连退避 + Bootstrap）
│       ├── pending.ts               # 请求-响应跟踪（加载三态：150ms/6s/20s）
│       ├── extensions/registry.ts    # 扩展注册表（入口/覆盖层/主区视图/卡片/钩子）
│       ├── extension-api.ts          # 模块唯一允许依赖的壳 SDK
│       └── components/              # 聊天 / 设置 / 实例 / 任务 / 上下文（**无业务模块实现**）
└── scripts/                         # install.sh / update.sh / uninstall.sh
```

**ui-frame 引用方式**：默认以 `file:./vendor/ui-frame`（仓库内提交的本地快照）引用；
`web/scripts/use-ui-frame.mjs` 提供 `ui-frame:local` / `ui-frame:npm` / `ui-frame:sync`
/ `ui-frame:diff` 命令，在本地快照与 npm 已发布包之间切换（依赖行是唯一事实来源，
切换会体现在 git diff）；`sync` 支持从 ui-frame 源码仓库重建快照，`diff` 列出
快照中尚未发版的改动。日常开发/CI 无需切换（CI 用 `npm ci` + 提交的快照）。

**前端分包与首屏**：ui-frame 组件按**子路径按需导入**（`components/<Name>` /
`composables/<useXxx>`，不使用全量 `app.use` 注册）——首屏只含实际使用的
组件；设置视图 / 分支弹窗 / 右栏卡片 / Markdown 渲染（`MarkdownLazy`）等
按 import 边界自然分包、按需加载。`index.html` 内联骨架屏（纯内联样式、
主题跟随）在 JS/CSS 传输期间即给出首帧反馈，挂载后被应用替换。慢网实测
（1.5 Mbps / RTT 150ms）首屏传输约 180KB、1.2s 内可交互。

## 中继模型

每个浏览器 WS 连接同时中继到**全部**接入点 Core 的 management WS（`[[cores]]`，单接入点 = 一条）；**单接入点时帧按原文转发，不解析、不记录负载**；多接入点时事件按来源节点加壳 `{core, frame}` 信封、命令按信封路由到目标节点（仅信封层，不触碰负载）——协议细节与日志、命令队列完全隔离。协议演进只需同步 core 的 `agent-module-management` 与 `web/src/protocol.ts`，后端零改动。中继对上下行均做 30s Ping 心跳并透传 Ping/Pong；**半死收割**：一侧超过 90s（3 个心跳周期）无任何帧即断开整条链路，设备休眠留下的僵尸连接不会悬挂累积；转发另有 **10s 写超时**（`SEND_TIMEOUT`）——对端写阻塞超时即断链，冻结标签页不会挂住中继、Core 发送缓冲不再无界积压。

- 中继仍无状态（`echo-web-server/src/proxy.rs`，含接入点聚合、信封路由与令牌校验），可独立测试（`tests/proxy.rs` 用假 Core 验证双向帧透传；`tests/relay-diag.rs` 用假 Core + 真中继 + 真浏览器验证诊断只观察、不改转发）
- 多标签页 = 多条 Core 连接（Core 的 management 支持多 Panel，每条连接独立订阅通道，互不抢事件）；窗口之间如何各看各的见本文「多窗口语义」与[桌面端布局](./desktop-layout.md)「多窗口语义」

### 事件流连续性与丢帧诊断

**概念**：Core 是事件流的唯一产生方——`management::EventBroker` 给每条广播事件分配**进程内单调递增的扇出序号**，`agent-module-management` 的 `serialize_event_sequenced` 把它作为帧顶层字段 `seq` 附上（放顶层而非塞进 `BackendEvent`，不动事件契约，旧版 Panel 忽略未知字段即可）。序号对同一 Core 的所有连接是**同一条流**（中途订阅者从当前进度起收），因此「跳号」精确等价于「这条链路中途丢了帧」；中继与前端据此各自独立检测，互不依赖。

**机制**（诊断只观察、不改变转发；补齐一律由客户端按游标补拉完成）：

1. **中继侧**（`proxy.rs::decode_core_frame`）：中继唯一解析帧的地方，一次 `serde_json` 解析同时完成「多接入点加壳」与「取顶层 `seq`」（单接入点仍原样透传，非 JSON 帧照旧发出）。读泵内 `check_seq` 判定 `First` / `Contiguous` / `Gap{missed}` / `Reset`（回退即 Core 重启归 1 或补发旧帧，不报警）；重连后首帧用 `resume_gap` 算出「断开期间 Core 发了多少条中继没收到」（序号归 1 时饱和减法自然返回 0，不误报）。
2. **前端侧**（`event-seq.ts::observeEventSeq`）：`baseline`（本连接/本 core 首帧）/ `contiguous` / `gap`（`missed` = 缺几条）/ `reset` / `ignored`（旧版 Core 无序号，跳过校验、向后兼容），**按 core 分桶**（多接入点各有计数器，混桶会把交替发帧误判成持续跳号）。`connection.ts::parseFrame` 顺带取序号（信封内层 / 单接入点顶层都认），`onmessage` 先 dispatch 再校验；`gap` 时 `requestTimelineResync` 按本窗口缓存游标补拉 `RequestTrunkTimeline{since_seq}`——带游标走增量（追加、工具完成态按 `tool_call_id` 就地修补），不会触发全量替换导致的 key 重建与 DOM 回顶；**4s 节流**（一次半死往往连跳数十号，逐帧补拉无意义）。`onopen` 调 `resetEventSeq` 重建基线：重连窗口丢的帧由引导 `since_seq` 负责，不该在重连首帧被误判成跳号。
3. **契约**：跳号不影响后续帧的转发与渲染，缺的内容靠 `since_seq` 增量补拉找回；诊断只看序号，不解析业务载荷。

参考细节（三段日志联合即可定位丢在哪一跳）：

| 信号 | 出处 | 含义与结论 |
|---|---|---|
| `frames` / `last_seq` | `proxy.rs::LinkStats`（链路关闭日志，异常走 WARN、正常走 INFO） | 本连接从 Core 收到多少帧、最后序号；连续即 Core 侧正常发过 |
| `seq_gaps` / `missed` | 同上（WARN「event frames lost inside the upstream link」） | core→relay 之间真丢帧，条数 = 缺口 |
| `non_json` | 同上 | 多接入点加壳时无法解析、无法归属 core 而丢弃的帧 |
| `browser_stalled` | 同上 + `browser_write` 的写超时 WARN | 浏览器侧写不动（10s）被拆链，排队帧等客户端重连后 `since_seq` 补拉 |
| `missed` / `last_seq` / `next_seq` | `proxy.rs::resume_gap` 的重连告警 | 断链期间 Core 发了多少条中继没收到 |
| `sent` / `close_reason` | `browser_write` 收尾 debug 日志 | 出口投递计数与退出原因（`browser gone` / `browser write timed out`） |
| `[events] 事件流跳号` warn | `connection.ts` 的 `onmessage` | 前端收到的帧序号跳号 + 缺几条，已按游标补拉 |

判读口诀：**Core 没发** → 中继 `last_seq` 连续而前端报跳号；**中继没收到** → `seq_gaps`/`missed` > 0；**中继没转给浏览器** → `browser_stalled` + 写超时 WARN，缺口由重连补拉兜住。

### SSH 接入

接入点可配「**SSH 隧道**」接入方式（`[[cores]]` 内 `[cores.ssh]` 段）——针对只开 SSH 端口的云服务器：Panel 后端以 [russh](https://crates.io/crates/russh) 直连 SSH 并复用同一条连接做两件事（Panel 仓 `source/echo-web-server/src/ssh.rs`，Core 零改动）：

1. **本地端口转发**（direct-tcpip）：每条隧道在 `127.0.0.1` 上监听一个**进程生命周期内稳定**的本地端口，转发到远端 `127.0.0.1:<remote_port>`（默认 3132）；中继把 `ws://127.0.0.1:<本地端口>` 当普通接入点拨号——协议、Bearer 认证、退避重连全部复用既有路径。隧道断线自动指数退避重连（1s→30s，15s keepalive × 3 判死）；配置变更（主机/端口/密钥…）＝ 重建（新端口）。
2. **远程 exec**：远端 Core 日志（日志页 `?core=<上游名>` → journalctl，两代单元名合并取最新 N 行）与**媒体文件回源**（`/media/<id>` 本地未命中时经隧道 `cat` 拉取 → 落 `media_cache_dir` 缓存 → 同源返回；`?core=` 提示优先，其余 SSH 接入点顺序兜底）。

主机密钥默认 TOFU（首连写入 `~/.ssh/known_hosts`；之后变更一律拒绝，防 MITM；`accept_new_host_key = false` 关闭自动接受）。认证顺序：私钥文件 → ssh-agent → `~/.ssh/id_ed25519`、`~/.ssh/id_rsa` → 密码（全部可选；失败原因分类上报 UI）。隧道阶段（连接中/已连接/离线 + 原因）与固定本地端口经 `/api/upstreams` 的 `ssh` 字段回传（凭据仅 `password_set` 标记）；测试面：`tests/ssh.rs` 用**进程内假 sshd**（russh server）端到端验证转发/exec/媒体/TOFU/认证失败。
- 已知限制：无会话恢复——刷新页面先由磁盘缓存（`trunk-cache.ts`）立即可渲染，再经 `RequestState` / `RequestTrunkTimeline{since_seq}` 增量 Bootstrap
- 否决的备选：后端做协议层转发/会话管理（等于重写 Core 桥接层）；浏览器直连 Core :3132（跨域 + 暴露 management 端口）

## 外壳边界：只提供布置 UI 的接口

**Panel 只提供"布置 UI 的接口"供模块调用；Panel 的概念空间里没有外部模块的
具体实现。**

这条边界是硬约束，不是风格偏好。判据只有一条：**新增一个模块时，改的是模块仓
（或它的 `panel-ui/`），不改 Panel 源码**。反过来检查也成立——在壳里 `grep` 某个
模块的 id / 工具名 / 事件名，应当**零命中**。

| 壳提供（机制） | 壳不提供（业务） |
| --- | --- |
| 入口按钮位（含数字徽标）、覆盖层外壳、主区视图、边栏卡片（`extensions/registry.ts`） | 任何模块的数据类型与 reducer |
| 事件钩子：`acceptEvent` / `setup` / `teamLanding` / `beforeSessionPick` | 按模块名 / 工具名的特判分支 |
| 查询钩子：`sessionBusy`（还有事在做吗）/ `toolPresentation`（工具行怎么呈现） | 模块面板组件与它的样式 |
| 生命周期钩子：`cancelSessionWork` / `onCoreRemoved` | 模块的任务、清单、文档树等投影 |
| 命令发送（`sendCommand`）与身份上下文（`teamId` / `sessionId` / `core`） | 某个模块的专用命令或专用事件 |
| 通用模块通道：`InvokeModuleOp` 发命令、`ModuleEvent` / `ModuleInvokeResult` 收应答 | — |

**为什么需要查询/生命周期钩子**：壳里有些通用机制天然要知道"这个会话还有事在做吗"
（回合收尾时决定是否把工具行收尾）、"这次工具调用该显示成什么"（工具行标签与
图标）、"用户取消后要清什么"。这些**问句**留在壳（与模块无关），**答案**由扩展给
——壳因此既不需要持有模块状态，也不需要认任何工具名。

三条推论：

1. **模块投影不进 `AppState`**。壳的状态只描述壳自己（连接、时间线、选择、
   时间线缓存）；清单列表、文档树这类业务投影住在模块扩展自己的 store 里。
   派生键（`sessionScopedKey` 之类）留在壳是允许的——它是机制。
2. **壳不解释 payload**。`ModuleEvent.name` / `payload` 与 `ModuleInvokeResult.data`
   的形状是模块与扩展之间的约定；壳只搬运（存进 `state.moduleEvents` 供活动流
   展示，或交给 `acceptEvent` 扩展钩子）。
3. **不为一个模块加一条协议**。想加专用命令/事件就是"让宿主替模块定义业务
   接口"——那会让可插拔退化成壳里加分支。缺能力时补**通用**通道，不补专用变体。

现状核对（2026-11-22）：workspace / prodoc / checklist / subagent 四个模块的界面
与投影全部在各自仓的 `panel-ui/` 里——入口按钮与徽标、覆盖层、边栏卡片、事件
归约、任务/清单/工作区数据，壳里一份都不留。壳源码里这些模块的 id、工具名、
状态字段的**代码路径**为零（只剩解释历史的注释）。

迁移顺序与遇到的两个坑（都值得记住）：
1. **壳里的"通用机制"可能偷偷依赖模块状态**——回合收尾要读 `state.tasks`、
   工具行要按 `spawn_subagent` 分支、重连要清工作区缓存。这些不是"壳的业务"，
   而是**问句归壳、答案归模块**：补 `sessionBusy` / `toolPresentation` /
   `onCoreRemoved` 之后才能搬。
2. **模块投影不是响应式对象**：搬出 `reactive` 的 `AppState` 后，写普通对象
   不会触发重算。做法是模块自己维护一个结构版本号（`ref`），读投影的 computed
   **各自**读它——只让上层 computed 读会踩 Vue 的短路（布尔没变 → 下游不重算）。

## 状态管理与数据流

- `store.ts`：全局响应式单例（Vue `reactive`），`dispatch(event)` 逐事件归约——「全局」指本标签页内只有一份（每个窗口各一份，见「多窗口语义」）
- `state.ts`：reducer 按事件类型分派，原地深变异
- `state_domains/`：timeline（时间线转换/增量/工具配对）、orchestration（活动相位、子代理/后台任务、临时回复分支）、helpers
- 连接管理 `connection.ts`：WS 自动重连；重连后清空运行期状态（分支/任务/活动），时间线保留（内存 + `trunk-cache.ts` 磁盘缓存）并按游标 `since_seq` 增量补齐（响应 `full` 标志时整体替换）
- **加载态跟踪 `pending.ts`**：面板是 fire-and-forget 命令模型（无请求 id），等待态由「请求命令→响应事件」关联表统一登记与销账——`sendPending(cmd, key)` 发命令并登记（key 为视图本地命名，重复发送即覆盖=重试语义）；`dispatch` 收到响应事件自动销账；阶段按时间推进：**0–150ms 不显示**（快请求不闪）→ `pending`（骨架/转圈）→ **>6s `slow`**（附「Core 可能正在重启」提示）→ **>20s `timeout`**（错误 + 重试；请求幂等、重发安全），已显示的加载态保证**最短可见 400ms**。视图以 `usePending(key)` 读取（key 可传 getter，动态键如实例面板的 `adapter:<op>:<core>:<实例>`），以 `LoadHint` 组件渲染；聊天区时间线用状态标志判定（`state.timelineArrivedOnce`）不走本表
- 实时事件按 `team_id` 归一化过滤后才进主时间线（跨 agent 不串显）；`TrunkTimeline` 按 `full` 标志区分全量替换/增量追加

### 多窗口语义

多个浏览器窗口同时连 Panel 是**正常用法**（多标签页 = 多条 Core 连接）。每个窗口有独立的 `state`（`store.ts` 模块级 reactive 单例，天然 per-tab）与独立 WS 连接；串台的根因不是「共享了状态」，而是**把窗口态当成全局态**——「本窗口在看哪个视图/会话/Agent」只属于窗口，工作区 `active`、模块实例运行态、配置属于 Core。归属判据如下：

| 类别 | 归属 | 跨窗口行为与实现 |
| --- | --- | --- |
| 视图与选择（当前视图 / 当前会话 / 当前 Agent / 草稿 / 滚动位置） | 窗口 | 内存 per-tab；持久化走 `tab-prefs.ts` 两层：`readPref` / `writePref` = 本标签页 `sessionStorage` 权威 + `localStorage` 作新标签默认（`echo-panel-view`、`echo-panel-active-team` / `-core`，新标签继承最近默认、刷新恢复自己）；`readTabOnly` / `writeTabOnly` = **严格 per-tab**（`echo-panel-session` 当前会话只写 `sessionStorage`，绝不被别的窗口继承） |
| 边栏布局与列表宽 | 全部窗口 | 仍是共享 `localStorage` 键（`echo-panel-rail-cards` / `echo-panel-rail-layout` / `echo-panel-caps-list-width`）：**最后写者胜**，另一窗口刷新后才生效 |
| 业务状态（teams / sessions / 时间线 / 活动 / 分支 / 清单 / 模块实例 / Shell） | Core | 同一事件广播给每条连接，各窗口按 `(core, team_id)` 过滤后渲染 |
| **单槽服务器状态**（工作区 `active` / `active_conversation`） | Core（per-persona 单例） | **必须按来源区分**：本窗口发 `ActivateWorkspaceSession` 前登记意图（`workspace.ts::noteLocalActivateIntent`），回推时按 `(active, active_conversation)` 匹配并**一次性消费**（`takeLocalActivateIntent`，5s TTL + 对话维度严格匹配）；`decideOnWorkspaceBroadcast` 给三态——自己的激活 `follow`、他端变更 `keep`（只同步面板高亮与切换器激活标记）、本地通道失效 `reset` 到**中立默认会话**（`LOCAL_DEFAULT_SESSION`，不是 active 投影） |
| 共享键（`echo-panel-token`、`echo-panel-trunk-cache`） | 全部窗口 | 令牌共享是设计；时间线缓存**合并写**——本窗口条目优先、预算余量内保留他窗口的 `(core, team)` 条目（`trunk-cache.ts::serializeTrunkCache` / `foreignTeamEntries`），`activeTeamKey` 读内存 `state.activeTeamId`（仅引导期回落共享默认键），两窗口不再互相冲掉「零等待首屏」 |
| 服务端动作（启停模块实例 / 改配置 / 自更新 / 重启） | Core | 动作本身全局生效，**多窗口无从隔离**（属预期） |

广播型副作用另需三条同源过滤，否则「他端的操作」会以别种形态出现在本窗口：

- **广播事件按归属落地**：`WorkspaceSessions` 在 reducer 里按 `team_id` 过滤（`state.ts` 的 `WorkspaceSessions` 分支；缺省帧放行、本端 Agent 未定时不猜）——工作区状态在 Panel 是单槽，不过滤会让他 Agent 的快照覆盖本窗口（文件浏览器卡门控失败、落点错）。
- **广播提示按意图过滤**：Core 用 `Error{session_id: null}` 广播「已激活工作区会话：X」，只在 `workspace.ts::hasRecentLocalActivateIntent`（本窗口刚发起，**窥探不消费**）为真时显示。
- **广播响应幂等**：`TrunkTimeline` 由各窗口按自己的游标请求、Core 只 emit 一次全量广播，增量条目按游标下界去重（`msgSeq <= cached.seq` 跳过，`state.ts` 的 `TrunkTimeline` 分支），避免重复行与消息 key 重建（观感像「被换了会话」）。

约束（写代码时要守）：

1. **reducer 里带 `team_id` / `core` 的事件必须过滤或按复合键存储**，不得写进无键的
   单槽——`WorkspaceSessions` 曾因不过滤 `team_id` 而被他 agent 的通播覆盖；其余事件用
   `belongsToActiveTeam` 或 `teamKey` / `sessionScopedKey` 已满足。
2. **不要把「窗口在看什么」写进服务器状态或共享 localStorage 后再无条件跟随**，
   改动需带「本窗口意图」判别：工作区的 5s TTL 意图（消费点可能被前置条件跳过，
   无 TTL 的残留会让本窗口被任意窗口的同目标激活带走）与 `team-select` / `team-reset` /
   `global-fallback` 三种落点 reason（`App.vue::setActiveSession` 是 `activeSessionId` 唯一写入口）是范式。
3. 跨窗口的 localStorage 写入应当**合并**而非整体覆盖，避免互相清除对方数据。
4. 多窗口类问题的排障入口：`window.__echoPanelSessionLog`（会话变更 + reason + 调用栈）与 `window.__echoPanelWorkspaceLog`（工作区广播决策：active / current / mine / decision / next），各留最近 20 条，纯内存、无 IO。

视图渲染与交互细节见[会话视图](./chat.md)及其子文档（消息区 → 列表 / 历史 / 时序 / 工作行 → 工具卡与推理块、输入区、入口行、双侧边栏）、[桌面端布局](./desktop-layout.md)（「持久化的界面状态」、§3.7 跟随判据与缓存共存）。

## 运维与开发

### 接入点、访问令牌与调度

**一套架构，Panel 只是用户入口**：联邦网络是唯一实体（所有 Core 节点对等互联，见 [联邦](../federation/federation.md)）；Panel 是接入这个网络的**用户面板 / 客户端**。`[[cores]]` 不是「另一套架构的上游」，而是 **Panel 的接入点配置**——它连哪些 Core 节点以看到 / 操作联邦网络。中继把浏览器单连接复用到全部接入点：事件按来源节点带 `{core, frame}` 信封、会话列表带来源徽标；命令按当前会话所属节点路由（`connection.ts::resolveTargetCore`），未选中会话时全局类只读命令（如 `RequestTeamsList`）裸广播全部接入点、各端各回一份聚合。接入点可在设置·Core 连接页在线增删（写回 `[[cores]]` 段持久化，中继动态并入 / 摘除，无需重启）；单接入点（`[core]` 或一条 `[[cores]]`）无信封、按原文转发，行为与单上游模式一致。

- **Bearer 访问令牌**：`[server].access_token` 非空时全站（WS 握手 / `/api/*` / `/media`）要求 `Authorization: Bearer <token>` 或 `?token=` 查询参数，静态前端豁免以加载登录页（`proxy.rs::authorized`、`upstreams_api.rs::require_auth`）；前端 URL `?token=` 播种一次后存 localStorage `echo-panel-token`，后续 HTTP 经 `panelFetch` 自动带 Bearer 头（`connection.ts::panelFetch`）。另有 `[core].access_token` 是连 Core management WS 的认证头，须与 Core 侧配置一致
- **失效转移 `failover.ts`**：主节点（`activeRegion`）**连续**离线
  ≥ 3 轮（≈24s，比"WS 断一下"长得多）且存在在线候选时，自动**换节点、换
  会话**（不是会话迁移：旧节点上的会话不可达——它恢复后仍在，不自动切回）；
  切回必须手动（与地址漂移一键修复同取向，避免抖动）。`echo-failover-enable`
  持久化开关（设置·Core 连接页）；`activeRegion == null`（未选定/单上游）不
  介入。
- **分布式调度器 `scheduler.ts`**：新建会话（或向无归属新对话发首条消息）时的目标节点选择，策略持久化于 localStorage `echo-schedule-policy`：`least_busy`（默认，按 FederationStatus 各 peer 活跃 turn 数取最小，本机参与比较）/ `round_robin` / `prefer:<name>`（亲和，离线退 least_busy）；只做建议，最终路由仍走 connection.ts 的 coreForCommand 链
  - **节点身份统一**：调度器选出的「节点」与路由层认的「core」是**同一个**联邦节点身份（`local` = 本机 = null；联邦 peer 名 = 该节点）。`scheduleNode()` 在 `targetSession?.core` 为空（新会话尚无归属）时给出建议节点（`App.vue` 的 `send` 调 `scheduleNode`），随后 `resolveTargetCore` 按会话/人格归属把命令路由到该节点——该节点必须在 Panel 的接入点配置（`[[cores]]`）里可达，否则调度建议落空。因此**接入点应覆盖联邦网络里要承载工作的节点**（通常 = 全部在线 peer）。

### 面板配置与运维

- `~/.config/echo-agent-panel/panel.toml`：`[server]`（bind_address、static_dir、media_dir 媒体库目录、media_cache_dir 远端媒体缓存目录、access_token 面板访问令牌）、`[core]`（connect_url 连 Core 的 WS 地址、access_token 认证头；单上游兜底——`[[cores]]` 键出现过即以在线管理为准）、`[[cores]]`（接入点 name/url/access_token/可选 `[cores.ssh]` SSH 段，可空，设置·Core 连接页在线增删并写回）、`[logging]`（level/format；`log_file` 在 Panel 侧未实现——日志走 stdout/journald，配了会在启动时告警）
- `systemctl --user restart echo-agent-panel.service` 重启；静态资源在 `~/.local/libexec/echo-agent-panel/web`
- 更新走 `echo-agent-panel-update.service`（构建 Rust 服务 + `npm run build` + 替换静态目录 + 重启），详见 [部署与自更新](../ops/deploy.md)

### 开发与构建

```bash
cargo test --workspace          # 后端测试（含 /ws 中继集成测试）
cd web && npm run build         # 前端类型检查 + 构建
cd web && npm run dev           # 前端热更新（/ws 代理到 :8080）
```

## 延伸阅读

- 前端文档群（本页之下三支）：
  - **呈现与参考**：[桌面端布局](./desktop-layout.md)（≥768px：外壳几何、层叠秩序、双侧边栏、连接生命周期）→ [桌面端模态与覆盖层](./desktop-overlays.md)；[移动端布局](./mobile-layout.md)（<768px：顶栏与视图菜单、入口行横滚、卡片 Sheet、安全区）→ [移动端模态与覆盖层](./mobile-overlays.md)；[图标体系](./icons.md)（载体 / 尺寸线宽档位 / 语义色 / 防回归）、[关键常量与设计边界](./constants.md)（跨视图常量速查 + 未接线命令清单）
  - **功能与视图契约**：[交互定义](./interaction.md)（设备无关总入口）→ [会话视图](./chat.md)（消息区 → [列表](./chat-list.md)/[历史](./chat-history.md)/[时序](./chat-timeline.md)/[工作行](./chat-work.md) → [工具卡](./chat-tools.md)/[推理块](./chat-reasoning.md)；[输入区](./chat-input.md)、[入口行](./chat-entry.md)、[双侧边栏](./chat-rail.md)）、[设置视图](./settings.md)（[API](./settings-api.md)/[技能](./settings-skills.md)/[工具](./settings-tools.md)/[模块](./settings-modules.md)/[智能体](./settings-agents.md)/[Core 与联邦](./settings-cores.md)/[日志与系统](./settings-logs.md)）、[实例管理·任务·Shell](./instance-tasks.md)、[系统反馈](./system.md)
  - **跨主题**：[协议与数据流](../protocol/protocol.md)（WS 帧格式、命令与事件）、[部署与自更新](../ops/deploy.md)、[联邦（多机）](../federation/federation.md)

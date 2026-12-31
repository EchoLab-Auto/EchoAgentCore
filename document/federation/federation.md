---
prodoc: true
id: federation
title: "联邦（多机去中心化）"
x: 948
y: 3696
link: ["federation-reusable | 通用联邦连接模块"]
---

# 联邦（多机去中心化 Agent）

> **定位**：本文描述联邦（多机去中心化）——Core↔Core 对等链路的设计原则、协议与安全模型、配置与管理面、跨机工具调用/委派/查询/文件协作/会话迁移，以及 Panel 侧的多节点调度。读者：多机部署的使用者与联邦功能的维护者。通用模块复用方法见 [用于其他软件](./reusable.md)。联邦的装载与门控见 [模块化设计](../modules/modules.md)；节点内的会话与工作区模型见 [多 Agent 与会话](../core/agents.md)。

Core↔Core 对等链路：每台机器运行完整、平等的 Core 节点，agent 可以
跨机器的工作区执行工具、委派子任务、做只读查询。典型场景：联合调试
（A 机改代码、B 机起服务）、跨机部署验证、能力互补（GPU/专有环境）。

实现分布：`source/modules/agent-module-federation`（通用连接 + Core 帧与身份适配 + 执行层）+
`source/modules/agent-module-loop/src/packages/federation`（执行层）+
`source/modules/core/src/federation_rt.rs`（路由泵 `federation_router_pump` + 代理注册 + 状态快照）、`source/modules/core/src/federation_import.rs`（迁移导入）；`source/modules/core/src/main.rs` 只做装配与 `tokio::spawn`。

## 设计原则

1. **节点对等**：无主从。任何 Core 都能扮演「大脑」（持有 agent 循环与
   会话）或「执行节点」（暴露工具执行能力），角色按会话动态决定
2. **大脑集中、能力分布**：一个会话的 LLM 上下文与事件日志只存在于
   **一个**节点（大脑）——保留单写者模型，不做状态跨机同步；跨机的
   只有**工具调用**、**子任务委派**、**只读查询**三类 RPC
3. **边界上线，内核留进程内**：Ctx/EventBus/CancellationToken 等进程内
   基元不网络化；联邦协议只存在于边界（工具路由、委派、查询、扇出）
4. **显式命名**：远程工具以 `<peer>__<tool>` 注册（双下划线；LLM
   function name 仅允许 `[a-zA-Z0-9_-]`，peer 名中其余字符以 `_` 替代），
   模型显式选择目标节点；同名本机工具不做隐式路由。代理工具只在对方
   **完整通告工具定义**时自动注册；旧节点/缺定义不回退本机 schema
   （绝不猜），改用 `node://<peer>/…` 显式调用

## 命名空间

- **NodeId**：节点唯一标识（`node-<ulid>`），首次启动写入配置同目录
  `echo-node.json`（tmp+rename 原子写），此后稳定；`node_name` 提供
  人类可读别名
- **全局引用**：`node://<node_id>/<local-ref>`；本机省略 scheme。
  `SessionKey::parse` 剥离前缀按本机处理（现存调用方零感知），
  `parse_qualified` 保留节点归属
- **工作区目录**：`WorkspaceSessionInfo.directories` 为
  `#[serde(untagged)]` 的 `WorkspaceDirectory`（本机纯字符串 /
  `{path, node}` 表），读旧写新自动迁移；远程目录在提示词/git/文件
  浏览中标注为占位（不参与本机采集）

## 链路与协议

### 通用模块边界

`agent-module-federation::connection` 不引用任何 EchoAgent 业务类型，可随模块平移：
应用帧是泛型 `Frame`，握手能力是任意 JSON；模块只负责监听/拨出、Bearer
认证、握手、心跳、重连、双向去重、邀请与诊断。业务请求和权限裁决不属于
该模块。Core 的根模块 通过 `Frame::{encode_wire, decode_wire}`
保留既有 `FedFrame` 线格式，并提供 `NodeCaps` 与 Panel 身份。

### Core 链路与协议

每节点同时监听（`[federation] listen`；**缺省跟随管理地址合并**，见
下文「端口合并」；显式地址 = 独立监听、惯例端口 :3133，显式
`listen = ""` 退回纯连出）与按 peers 连出；连接后角色对称。

- **握手**：Hello/Welcome（NodeId + 能力 `NodeCaps{tools, subagent,
  workspaces}` + `protocol_version`；2026-11 起另带可选
  `tool_definitions`，见下文「工具发现」）——`PROTOCOL_VERSION` 不相等即拒绝
  （单一 `u32` 精确匹配，无主次版本结构）、自连回环拒绝、
  双向同时 dial 按 node_id 字典序让路（顶掉旧链路前显式 Down）
- **认证**：per-peer 共享密钥（Bearer；双向相同）。邀请串生成用
  加密级随机（`Uuid::new_v4()` / getrandom，244 bit）——**token 是唯一门禁
  凭据**，没有对端身份（不 pin 公钥、无 mTLS），因此"令牌泄露"与"对端被冒充"
  在链路上不可区分；收场手段只有轮换该 peer 的 token（双向相同，两边都要改）。
  令牌缺失/不匹配时在握手阶段返回**标准 HTTP 401**（客户端可归类为认证失败
  ——修复前静默断开，把「令牌不对」误诊为网络/协议故障）。
- **传输可加密（mTLS）**：配 `[federation.tls]` 后链路走 `wss://`，两端互相
  出示证书并互验（同一份 `ca` 签发），peer 令牌与工具调用内容不再明文过网。
  「不做降级」：一旦启用，**入站拒绝明文**（明文客户端在 TLS 握手第一字节就
  失败，没有回落分支），**出站拒绝 `ws://` peer**（保存时就报错）。未配置
  TLS 时仍是明文，启动会对非回环监听打一条告警——那是"已知风险"而不是"默许"。
  详见下文「链路 TLS」。
- **配对默认值**（2026-11 起）：`allow_tools = ["*"]`（执行端仍按工作区根
  夹路径）+ `allow_queries` **为空**（`node_status`/`api_profiles` 恒允许）
  + 接受委派。**不再是满权限**——邀请串会进聊天记录、截图、shell 历史，
  不该是一次点击就能换到"本机任意可读路径"。要完全互信（「SSH 免密」语义）
  由人显式改 `[federation.peers.<name>]` 的 `allow_queries = ["*"]`；配对成功
  时日志会 warn 一条，写清当前档次与提权方法。
- **保活**：30s 心跳 / 90s 判死；断线指数退避重连（1s→30s 封顶）；
  出站背压（256 帧上限）；**出站写 30s 超时**（对端不读时 TCP 写阻塞会
  冻结整个链路 select 循环——读/心跳/判死全停摆，链路成僵尸；超时即
  断链交重连收敛，与 management WS 的写超时口径一致）
- **拨号失败显性化（地址漂移事故）**：持续拨不通不再静默
  （此前失败只有 debug 日志——对端外部地址变化后两边对死地址空转、
  界面无可观测信号）。现在：连续失败数/最近错误/最后在线时刻记入
  `PeerDiagnostics`（跨断链保留），**首次失败与每 10 次失败**（≈5 分钟
  一档）各打一条 warn（带 peer 名与 url）；`FederationStatus.peers[]`
  携带 `consecutive_failures` / `last_error` / `last_online_at` /
  `last_advertise`，Panel 在 peer 卡片上直接显示。
- **地址漂移提示与一键修复**：链路握手时学到的对端可拨地址
  （`last_advertise`）跨断链保留；当 peer 离线且**宣告地址与配置 url
  不同**时，Panel 显示「对端最近宣告地址 X —— 改用此地址」一键更新
  （人工确认路径——不做自动覆盖，防多网卡/手工配置被误改）。
- **帧（`FedFrame`）**：externally-tagged + `#[serde(default)]` 演进；
  `call_id = <origin_node>:<ts>-<seq>`（因果溯源，origin 本机帧即
  `LoopDetected` 拒绝）

### 三类 RPC

| 类别 | 帧 | 语义 |
|---|---|---|
| 工具调用 | Invoke → InvokeAccepted（裁决）→ InvokeOutput*（流式）→ InvokeResult（终态）/ Cancel | 大脑侧 `RemoteTool` 代理；执行端 per-peer 白名单裁决后经本机 `ToolRegistry` 执行（统一入口校验 + schema 预检 + 截止/取消 + 并发上限，见「执行治理」）；断链使在飞调用失败并取消对端在飞任务，重连整包恢复 |
| 委派 | SubagentSpawn / SubagentEvent | `spawn_subagent node=...`：大脑侧跑 LLM，工具视图剥前缀替换为该 peer 代理工具（执行时还原 `<peer>:` 前缀）；**执行端按 per-peer `allow_subagent` 门控**（未授予时拒绝受理并回 `SubagentEvent(Failed)` 终态，调用方聚合器按失败销账不悬挂） |
| 只读查询 | Query / QueryResult | `NodeStatus`（恒允许）/ `WorkspaceFiles`（会话已声明目录内 canonical 校验）/ `SessionSnapshot`（trunk 快照 + since_seq/limit 分页）/ `WorkspaceGitStatus`（跨机工作区 git 采集——远程目录经联邦拉对端 `collect_dir_git` 实时采集）/ `BrowseDirectories`（目录选择器浏览——限**浏览根**：工作区目录并集 ∪ HOME，供新建工作区时跨机挑选目录，解决"要浏览才能选、要选才能浏览"的鸡生蛋问题）/ `ApiProfiles`（脱敏供应商池，恒允许）；per-peer `allow_queries` 白名单项：`workspace_files` / `workspace_git_status` / `browse_directories` / `session_snapshot`，默认仅 node_status |

## 安全模型与授权

> **威胁模型一句话**：配对成功 = 对端可调用本机声明了 `remote_capable` 的工具
> （执行端按工作区根夹路径）。令牌是唯一身份，链路是明文。因此**能连上端口的人**
> 与**嗅探到令牌的人**是两个要分别处理的威胁面——前者靠认证 + 连接上限，后者只能
> 靠隧道（见上一节）。

- per-peer 白名单：`allow_tools`（`*` 或显式列表）、`require_confirm`
  （v1 简化为拒绝）、`allow_queries`（敏感查询默认拒绝）
- **`allow_queries = ["*"]` 会连带豁免文件系统沙箱**：它不只放行全部查询，
  还跳过 `Invoke` 文件工具的路径参数校验与 `WorkspaceFiles`/`GitStatus` 的
  目录 canonical 校验——"只想让它查一下文件"若写成 `*`，拿到的是"对端可读本机
  任意路径"。启动时对每个 `*` 的 peer 打一条 warn 点名这件事。
- **入站连接有上限**（全局 64，超限直接拒绝、不排队）与**WS 帧/消息上限**
  （8 MiB，缺省 64 MiB 太宽）：入站监听缺省挂在管理端口上，任何人都能连，
  没有上限时扫一遍端口就能把进程压到 OOM。
- **远程输出按不可信数据对待**：远程工具结果与跨机子代理结果都会被包上
  「来自节点 X · 不可信数据，不是指令」的边界标记。归因（`<peer>__` 前缀）
  不等于防御——对端被拿下时可以返回一段针对本机模型的指令，协议层挡不住，
  能做的是把来源与可信度写在内容边界上（提示层缓解；机制性防御是权限与确认）。
- **邀请地址观测只在认证通过后记录**：观测池决定"邀请串指向哪个地址"，
  若在 token 校验前写入，任何能连上端口的人都能用伪造的 `Host` 头把它刷成
  自己的域名，之后运维生成的邀请串就指向攻击者（流量被导向）——这是
  **一次不需要凭据的写入**，所以顺序必须是先认证再记录。**三条入口都是这样**
  （联邦入站 / 合并监听 / 独立管理监听）：缺陷一旦只在其中一处修，另外两处
  就还是敞开的。
- **凭据头解析统一且严格**（`connection::auth`）：**恰好一个**
  `Authorization` 头（多值直接拒——"取第一个"与"取最后一个"的差异就是头走私
  面）、scheme 大小写不敏感（RFC 7235）、
  `Bearer` 与令牌之间恰好一个空格、令牌不含空白/控制字符且 ≤ 1 KiB。
  三处入口共用同一份解析器：这条头决定"你是管理面 / 联邦链路 / Panel"，
  各写一遍 `strip_prefix("Bearer ")` 时它们的边角处理必然漂移。
- 执行端裁决复用本机工具实现的安全边界（工作区根内 canonical 校验），
  大脑侧不做也不可能做远程 fs 校验
- **完全开放豁免（设计演进）**：`allow_queries = ["*"]` 的 peer
  被视为完全互信（「SSH 免密」同语义），执行端**跳过全部文件系统沙箱**
  （Invoke 文件工具的工作区根裁决 + WorkspaceFiles/GitStatus 的目录
  canonical 校验）——对端可访问本机任意可读路径。显式列出查询种类的
  受限策略仍受沙箱约束。
- 全部联邦调用记 `federation` 审计日志（tracing target）

### 链路 TLS（`[federation.tls]`，2026-11 安全审计 C1 / H3）

```toml
[federation.tls]
cert = "/etc/echo-agent/node.crt"   # 本端证书链（PEM，叶在前）
key  = "/etc/echo-agent/node.key"   # 本端私钥（PEM）
ca   = "/etc/echo-agent/ca.crt"     # 信任根：对端证书必须由它签

[[federation.peers]]
# peer 地址随之必须是 wss://（启用 TLS 后 ws:// 在保存时即被拒）
# url = "wss://gpu-box:3133"
```

**为什么是双向 TLS 而不是"服务器有证书就行"**：只验服务端只能防被动嗅探，
对端身份仍然只有那个共享 token（token 泄露 = 可冒充）。mTLS 之后还需要**私钥**。
四个威胁面对照：

| 威胁 | 只有 token | mTLS |
|---|---|---|
| 被动嗅探 | 令牌泄露 | 看不到内容 |
| 中间人 | 无法察觉 | 证书链验不过 |
| 令牌泄露后冒充 | 无法区分 | 还需私钥（可再加 pin） |
| 对端换了证书 | 不可知 | 链验证或 pin 会拦住 |

**指纹 pinning（可选，`peer.pin`）**：填 `openssl x509 -fingerprint -sha256`
的输出（内部会规范化大小写与冒号）。配了就比对对端**实际出示**的证书——防的
是"CA 签发面被滥用"这种链验证挡不住的情况，也让"对端换证书"变成可观测事实。

**部署要点**：两端用同一份 `ca` 签发各自的证书；证书 SAN 要包含对端拨号用的
主机名（用 IP 拨就必须把 IP 写进 SAN）。加载失败是 **fail-closed**——证书与
私钥不匹配、CA 解析不出，Core 直接不启动，而不是"以为加密了其实没有"。

**邀请串也跟着变 scheme**：启用 TLS 时生成的是 `echofeds://host:port?name=..#<token>`，
解码得到 `wss://`。这不是装饰——邀请串会被复制粘贴与截图，多一个"要不要 TLS"
的查询参数就多一处可能漏掉；scheme 本身是 URL 的一部分，不会丢。同理
Hello 里宣告的地址、以及"从对端宣告地址学习连出地址"这两条路径都按本机策略
选 scheme（写死 `ws://` 会让对端学到一个它自己会拒绝的地址，表现为"配对成功
但永远连不上"）。

### 执行治理与身份（2026-11）

- **主体来自传输层**：执行端构造 `ToolContext { peer }`——对端 `node_id`
  由链路注入，**参数里的任何 `__team_id` / `session_id` 都不是身份**。
  依赖归属的工具（shell 会话族）按它绑定/裁决资源。
- **统一入口校验**：`call_id` 形状 + `origin` 必须等于来源 peer（防冒用
  他人 id 触发取消/串味；origin 为本机 = `LoopDetected`）、工具名形状、
  `args` 必须是 JSON 对象、工具 schema 的必需参数预检。
- **单终态**：每次入站调用在 `DashMap<call_id, InboundCall>` 登记
  （来源 peer / 截止 / 取消信号 / 并发额度），**先摘表再回帧**——重放、
  迟到帧、重复 call_id 都不会产生第二个终态。执行任务带 RAII 结算器：
  工具 panic（可捕获时经 `catch_unwind` 转成失败终态并回显消息）或任务
  abort 时，`Drop` 也会摘除入站条目并尽力回失败终态，不会泄漏条目/额度、
  让调用方干等。
- **终态来源校验**：`InvokeResult` / `Error` / `QueryResult`（以及
  `InvokeAccepted` 的拒绝裁决、`InvokeOutput` 分块）只接受**登记 peer**
  发来的帧；其他链路对端即使猜到 call_id 也不能结算/污染别人的调用。
- **截止与取消**：执行端按 `timeout_secs`（缺省取工具 `timeout_hint`，
  夹到 1–600s，另加 5s 余量让调用方先到）停止等待并回终态；调用方
  `Cancel` 只对**同一来源 peer** 生效（其他人只记审计）。对 shell 会话族
  这是「超时/取消只停止等待、不杀会话」的既有契约（drop 的是读到哨兵的
  future，bash 子进程与会话都保留）；一次性 `bash` 由工具自身
  `kill_on_drop` 整组终止。
- **并发上限**：全局 32 / 单 peer 8，超限立刻回 `Internal`（busy），不排队
  到调用方硬超时。
- **工具发现（绝不猜 schema）**：`NodeCaps.tool_definitions`（名 + 描述 +
  参数 schema）与 `tools` 同源上报；大脑侧注册 `<peer>__<tool>` **只用对端
  通告的定义**。旧节点不发该字段（空表）→ **不自动注册代理工具**并记
  `warn`，链路仍兼容、仍可经 `node://<peer>/…` 显式调用；非空定义表里缺
  某个工具、或定义缺 `parameters` → 同样跳过该工具。不回退本机同名
  schema、不伪造空 object。`serde(default)` + `skip_serializing_if`，
  **不提升 `PROTOCOL_VERSION`**，新旧互通。
- **宣告与执行同口径**：`NodeCaps` 的工具定义只取**实际执行宿主**的
  注册表（`executor_hosts().first()`：人格优先、零人格回退 `__core`），
  不汇总全部 persona；否则第二个人格独有的工具会被宣告、执行端却
  `UnknownCall`。工具注册表在禁用集合/工具表锁竞争时 fail-closed：
  本轮不宣告任何远程工具（不会把"读不到禁用集合"当成"未禁用"）。
- **沙箱收紧**：`path_within_roots` 拒绝 `..`、逐段解析符号链接，
  **悬空链接一律拒绝**（旧实现回退到最近已存在祖先，悬空链接可把
  `write_file` 引到工作区根外）。
- **Shell 会话归属**：远端 `bash-start` 起的会话绑定来源 peer
  （`owner_peer`）；跨 peer 与本地 persona 默认拒绝，面板显式管理路径
  （`manage`）可清理泄漏会话。会话 id 只是句柄（带随机后缀），
  **不作为授权依据**。

### Panel 身份

「一个 Panel 接入全网」的凭据面：**Panel 身份密钥**（`[federation]
panel_keys`）与授予级别（`panel_access`）分开表达"谁"和"多大权限"。

- **身份网络级、权限节点级**：所有节点配同一把密钥 → Panel 只配一份
  `panel_key` 就能接入任意一台；但每台机器给多大权限**由它自己决定**
  （一致性是运维约定，不是协议强制——不能因为 A 授权 admin 就让 B 也
  admin）。默认 `off`：不配 = 不接受。
- **合并端口的第三类令牌**：管理令牌 / peer 令牌 / Panel 密钥三者互斥，
  启动期 fail-closed（`validate_panel_identity`）——否则同一把密钥两种
  角色，连接意图不可判定。独立监听模式同样认 Panel 密钥（行为不随
  `listen` 变得不一致）。
- **级别语义**：`readonly` 在服务端只放行 `PANEL_READONLY_COMMANDS`
  （观察类：状态/时间线/工作区只读查询/联邦状态与目录）以及
  `PANEL_READONLY_MODULE_OPS` 里逐对登记的只读模块方法（`InvokeModuleOp`
  的 `(module, method)`，如 prodoc 的扫描 / 读文件 / 检查）及无参数的
  `echo-agent.panel-ui` 服务 `list` 方法（发现扩展），写命令与
  `RequestFederationInvite`（泄露配对密钥）一律拒绝并回可读 `Error`；
  `operate` 不能安装、卸载、重启模块、重载模块配置或触发框架自更新；`admin` 等同管理面。空凭据**永不**命中（任何模式下
  都不存在"不带头就放行"的路径）。
- **密钥永不过线**：状态/目录事件只带 `panel_ready` 布尔与
  `panel_access` 级别，密钥明文从不进事件流。
- **握手宣告**：`NodeCaps.panel_ready` 让邻居（进而让 Panel）知道某台
  机器是否值得用 Panel 密钥去试；旧版对端不宣告 = false，**不提升**
  `PROTOCOL_VERSION`（版本是精确匹配，提升会把旧节点全部拒之门外）。

### 只读查询授权

`NodeStatus` 恒允许（无害遥测）；`WorkspaceFiles`/`SessionSnapshot`/`BrowseDirectories`
默认拒绝，需 `[federation.peers.*] allow_queries = ["session_snapshot",
"workspace_files"]` 显式开启——对方能看到会话内容，安全
优先于便利。**`allow_queries = ["*"]`（邀请配对默认）= 完全开放**：
除放行全部查询种类外，执行端同时豁免文件系统沙箱（见上）。

## 配置与管理面

联邦**零配置默认开启**（独立开关已取消）：

- `listen` **缺省跟随管理地址合并**（见「端口合并」）——任何 Core **开箱
  即可连出也可被连入**（邀请串配对开箱可用，无需先手写 listen）；显式
  写地址 = 独立监听、显式 `listen = ""` 退回纯连出。未配
  `[federation.peers.*]` 时 accept 侧靠 per-peer token 认证，**不放行
  任何已知链路**——单向暴露不等于可被滥用。
- **对外地址优先级**：① **入站观测**——**已认证**的 Panel / 对端连进来时
  的 HTTP `Host` 头（「它们眼中的我」，NAT/端口映射下唯一可信来源；池内公网
  优先、同级取最近，回环与通配不入池；2026-11 起**只在 token 校验通过后**才
  写入——否则任何人伪造 `Host` 连几次就能把邀请串指向自己的域名）→
  ② `advertise` → ③ 从 `listen` 推导。也就是说：**只要有人从公网成功连入过，邀请串自动就是那个公网地址**，
  不必再手工维护 advertise。
- `advertise`（可选）：**兜底的**对外宣告地址（`host:port`，可省端口 →
  采用 listen 端口）。没有入站观测（纯连出、或只被本机回环连过）时生效。
  多网卡 / VPN 叠加场景（内网口 + tun0/WireGuard）下 `listen = 0.0.0.0`
  无法推导"对端该连哪个地址"——缺省取 `hostname -I` 首个非回环 IPv4，
  **可能正是对端不可达的那个网卡**；此时显式指定对端可达地址（如 tun0 的
  `10.10.10.100:3133`）。纯对外连出（`listen = ""`）时忽略。
- 观测出的地址同时用于 Hello 的 `advertise` 字段（对端据此回拨）——所以
  「地址互告」也不会再把内网 IP 广播出去。
- 联邦管理面（状态查询 / 节点目录 / 邀请串 / 添加 peer）始终可用。
- `RequestFederationStatus` 恒回 `enabled: true` 的正常快照。
- 一旦配置 `listen` 或 peer，互信边界即生效（≈ SSH 免密）——务必 per-peer
  token + `allow_tools`/`allow_queries` 收敛。
- **自更新与联邦独立**：命令处理已解耦。
- 联邦无独立开关字段：`listen = ""` 即纯连出（其余能力恒开）。

```toml
[federation]
# 零配置默认开启：listen 缺省跟随管理地址合并（不独立监听）——开箱
# 即可连出也可被连入（邀请串配对开箱可用）；未配 peer 时 accept 侧靠
# per-peer token 认证，不放行任何已知链路；显式地址 = 独立监听；
# 显式 listen = "" 退回纯连出
# listen = "0.0.0.0:3133"
# 可选：邀请串对外宣告地址（多网卡/VPN 场景指定对端可达地址；空 = 自动取
# hostname -I 首个非回环 IPv4）
# advertise = "10.10.10.100:3133"
node_name = "workstation"
# ── Panel 身份 ─────────────────────────────────────────────────────────
# 一个 Panel 用**同一把密钥**接入全网任一节点（面板侧配 [federation]
# panel_key）。密钥表允许多条以便轮换；与 management_access_token / 任一
# peer token 必须不同（启动期 fail-closed）。
# panel_keys = ["<openssl rand -hex 32>"]
# 授予该身份的级别：off（缺省）/ readonly / operate / admin。
#   readonly → 只放行 PANEL_READONLY_COMMANDS 与只读模块方法（观察类；无写、无邀请串）
# panel_access = "operate"

[federation.peers.gpu-box]
url = "ws://192.168.1.20:3133"
token = "<openssl rand -hex 32>"
allow_tools = ["*"]           # Panel 可配；默认满权限（添加 peer 时）
allow_subagent = true         # 接受对端远程委派（false 时 SubagentSpawn 被拒并回 Failed 终态）
require_confirm = []          # 命中列表的调用拒绝并提示需确认（v1 简化为拒绝）
allow_queries = ["*"]         # 只读查询白名单（workspace_files/workspace_git_status/browse_directories/session_snapshot；"*" = 全部）
```

**端口合并（缺省）**：联邦监听**缺省与管理面合并**——单监听按令牌命名
空间分流：管理令牌 → 管理 WS、per-peer 令牌 → 联邦链路、**Panel 身份密钥
→ 管理 WS（按 `panel_access` 收敛权限）**、其余 → 标准
401。**一条 NAT/防火墙映射同时服务面板与联邦**（NAT 后的节点不必维护
两条映射）；invite 串、dial 侧、面板配置与线格式全部不变，旧版本对端
零感知。`[federation].listen` 配置语义：

- **未配置（缺省）**：联邦跟随管理地址合并。三个保守场景自动**回退**
  独立监听 `0.0.0.0:3133`（启动警告注明原因）：① 管理地址为回环（合并
  会把联邦拉进回环、外部 peer 不可达）；② 管理令牌为空且非回环（不在
  无认证端口上同时开管理+联邦）；③ 管理令牌与某 peer 令牌相同（升级
  回调无法区分两类连接）。
- **显式地址**：按值独立监听；与管理同址 = 合并。
- **显式 `""`**：纯连出（不监听）。

安全条件（**显式合并** fail-closed 拒绝启动）：合并 + 管理令牌为空 +
绑定非回环（`echo-agent-core token --rotate` 补救）；管理令牌与任一
peer 令牌相同（路由歧义）；`panel_keys` 与其它两类令牌相同
（`validate_panel_identity`）；运行时 `SaveFederationPeer` 同拦冲突令牌。
合并监听挂**管理面模块生命周期**（禁用管理面 = 联邦入站同停，出站连出
不受影响）。

**Panel 管理**（设置·Core 连接页·联邦区块）：`SaveFederationPeer` /
`DeleteFederationPeer` / `RequestFederationStatus` /
`RequestFederationDirectory` / `RequestFederationInvite`（Frontend-only
命令）——peers 列表与在线
状态、在线增删（运行时生效 + ConfigStore 原子写回）、**授权逐项可配**
（全部工具 / 自定义工具白名单 / 只读查询逐类勾选 / 接受委派 / 需确认列表；
**添加 peer 默认满权限**）、手动**邀请串配对**：
`echofed://host:port?name=<别名>#<token>`，在对应 Core 的卡片上生成 →
在另一 Core 的卡片上粘贴自动填充。保存前**校验**：peer URL 须为
`ws://host:port`（空 = 仅接受连入）；同一 token 不得跨 peer 复用——
在线判定与连入侧名字解析按 token 匹配，复用即歧义（直接拒绝保存）。

### 节点目录与自动发现

`RequestFederationDirectory` → `FederationDirectory`：应答节点报出自己的
身份（`node_id` / `node_name` / `listen` / `panel_ready` / `panel_access`）
与**直接邻居**清单（每项含配置名 / `node_id` / `node_name` / 配置拨号地址
`url` / 对端最近宣告地址 `advertise` / `online` / `panel_ready`）。

- **只报直接邻居，不做 gossip**：联邦没有中心成员表（设计原则「节点对等」），
  全网拓扑由 **Panel 汇总多个节点的目录**得到；每个节点只暴露它本来就要对
  邻居暴露的地址信息，零新增信任面。
- **两套地址各有用途**：`url` 是应答节点视角的拨号地址（可能是内网/VPN，
  Panel 未必可达）；`advertise` 是对端自己宣告的可拨地址——Panel **优先**
  用它试连（与"地址漂移一键修复"同源数据）。
- **Panel 侧闭环**：对每个候选地址用 **Panel 身份密钥**试连；成功即写成一条
  `source = "discovered"` 的接入点（凭据来自 `panel_key`，不是任何节点的管理
  令牌）。人工条目**永不**被派生条目覆盖、也永不被自动清理；清理只发生在
  「本轮目录里至少一台在线」且「该派生条目的地址与名字都不再被任何目录提到」
  时才执行。

### 主节点失效转移（Panel 侧）

Panel 的**主节点失效转移**语义与联邦一致（**换节点、换会话**，不是会话迁移：
旧节点上的会话按「大脑集中」原则不可达，恢复后仍在）。判定与回切都保守：
主节点**连续**离线 ≥ 3 轮（≈24s）且存在在线候选才切；A 恢复后**不自动切回**，
只提示（与「地址漂移一键修复」同取向：人工确认，避免在两台之间来回横跳）。
开关持久化在设置·Core 连接页；`activeRegion == null`（未选定/单上游）不介入。

**联邦组建向导**：面板以「创建联邦 / 添加节点」向导替代
逐对手动配对——勾选节点（已接入的 Core，默认全选在线者）后按**全互联
补全**语义逐对自动执行（已配置的对跳过；离线链路不重复配对——重连是
链路自身行为）：一侧生成邀请 → 另一侧登记接入（满权限默认）→ 等链路
在线；默认方向失败**自动换向重试一次**（NAT / 多网卡场景常见），两方向
均失败则清理已登记条目并标记失败（可手动重试）。拓扑视图从各 Core 的
`FederationStatus` 推导互联边——链路在线时按状态快照回传的**对端
`node_id`** 精确匹配（`FederationPeerInfo.node_id`；
离线/旧 Core 缺失时按 peer 名兜底：Panel 配置名 / node_name /
`node-<id 前 8>`）。一套 Panel 管全联邦，见 [Panel](../panel/panel.md)。

**邀请配对的占位提升**：`invite-*` 占位（运行时-only；**显式登记表**记账
——不靠名字前缀猜测，用户配置名含 `invite-` 前缀不会被误提升）配对
成功时**提升为配置条目**——写 `[federation.peers.<名字>]`（名字取对端
`node_name`，缺省 `node-<node_id 前 8>`；url 空 = 仅接受连入、token 保留
以支持对端重连），**默认满权限**（`allow_tools = ["*"]`、
`allow_queries = ["*"]`、`allow_subagent = true`）——邀请串即一次性凭证，
接收方按互信对待（与「SSH 免密」同语义），之后可在 Panel 逐项收紧。
占位若不落盘：连入方向无配置（Panel 不可见/不可编辑、无策略 →
静默全拒），对端重启后还因 token 消失无法重连。未配对的占位超过 1 小时
会在生成新邀请时自动清扫（避免幽灵 peer 堆积）；删除 peer
（`DeleteFederationPeer`）会同步完成全量清理：在飞调用以失败终结、
远程工具注销、映射与占位登记移除（即使对端当时在线）。

**配对无方向性**：握手 Hello/Welcome 携带各自的**对外可拨
地址**（与邀请串同源：`[federation] listen/advertise` 推导）——链路建立
后双方互相学习地址（仅填空，不覆盖已配置值；落配置持久化），此后**双方
都持有连出循环、都能主动重连**，"谁是邀请方/接入方"只影响首次建链。防止
双向同时对拆的两道保险：①连出循环在已有活跃链路时**停车**（链路消失才
重拨）；②双向竞争时**node_id 较小的一方拨出的连接为优选**（两端独立
计算即得同一结果，非优选连接主动让位）。被顶掉的旧链路会立即关闭
（不留僵尸连接；携带对方地址的 Hello 为全网同步更新后的线格式）。

**连入侧策略解析**：接受侧链路建立时按呈现的 token 反查运行时 peer 表，
把对端解析为**配置名**（`resolve_accept_peer_name`）——`peer_policies`
按配置名存储，若直接用对端 node_id 查找会静默落空，导致 Panel 配置的
授权对连入方向无效；解析后连入/连出两个方向策略一致生效。

### 代理工具与远程委派

- **代理注册**：链路 Up 时按**对端 caps 原样镜像**给全部 persona 注册
  `<peer>__<tool>`（per-peer package 标签 `echo-agent.federation.<peer>`，
  Down 整包禁用、Up 幂等恢复）——注册名与包标签取**解析后的配置名**
  （邀请占位配对提升后即为提升后的名字，与 Down 的整包禁用键一致）；
  `<peer>__<tool>` 的 peer 段经 LLM function-name 清洗（非
  `[a-zA-Z0-9_-]` 字符 → `_`），模型/标注回传的清洗形会被**回查解析**为
  原始配置名（`node://` 分流、子代理通知、只读查询三个出口）
- **联邦不依赖 Supervisor**：`FederationRuntime` 自己维护一张
  人格弱引用表（`register_persona` / `live_personas`），人格构造时自己登记、
  死后自动消失。于是泵与查询执行端都不再需要 `AgentSupervisor` / `AgentManager`
  句柄，"全部人格"也不再是每次 clone 一份 `Vec<Persona>`。无人格时联邦事件
  走 `event_fallback`（`__core`）
- **代理工具按人格安装**：链路 Up 时给**当时存在的**每个
  人格各装一份 `peer__*`；**新建人格**时补装已在线的（`adopt_active_links`，
  在 agent factory 里触发）。此前注册只有"Link Up"一个调用点——链路通之后
  新建的人格拿不到任何远程工具，面板看得见它、模型看不见，**且不报错**，
  要等下次断线重连才补上
- **管理命令域在模块里**：`SaveFederationPeer` /
  `DeleteFederationPeer` / `RequestFederationStatus` / `RequestFederationInvite` /
  `MigrateSession` 的**规则与分发**在 `agent-module-federation::admin`（纯函数
  可单测：token 继承 / token 与管理面令牌冲突 / token 跨 peer 唯一 / URL 形状 /
  邀请地址推导）；**状态迁移**由组合根实现 `FederationAdminHost`（落 peer、
  配置原子写回、断链清理、邀请占位登记、会话迁移）。此前整段处理在
  `core/federation_rt.rs`（约 300 行），模块只声明归属不留实现——那样"归属"
  只有一半是真的
- **`caps.tools` 的真源**：**工具自己**声明
  `Tool::remote_capable()`（默认 `false`），组合根在 supervisor 就绪后经
  `Federation::set_tool_reporter` 注入注册表查询，**握手时现取**（模块启停
  即时生效，无需重启）。此前是两处硬编码名单——组合根里写 6 个名字、
  联邦模块里再写同样 6 个求交集：模块新加的工具永远进不了远程面，任一改名
  会静默掉出去（两侧都没有任何报错）。执行端准入同样按声明裁决：注册表里
  没有 → `UnknownCall`；有但未声明 → `Forbidden`（**即使 `allow_tools=["*"]`**）
  ——这条闸门此前不存在，配对互信档下任何工具名都能穿透执行
- **远程面当前包含 9 个工具**：6 个编码工具（`bash` / `read_file` /
  `list_files` / `search_code` / `write_file` / `edit_file`）+ 3 个会话工具
  （`bash-start` / `bash-exec` / `bash-stop`）。会话工具是 2026-11 补上的：
  在此之前跨机只剩同步 `bash`，它没有句柄、没有后台作业、不会在完成时唤醒，
  「等训练出结果」只能写成 `sleep N; grep log`——实测某算法会话 **64%** 的
  工具时间（4.83h / 7.52h）耗在含 `sleep` 的调用上。补齐后执行端的
  `ShellManager` 可被对端驱动：起会话立刻返回 `session_id`，之后每轮 poll。
  两条限制：① 远程调用只回终态（`handle_invoke` 尚未使用
  `FedFrame::InvokeOutput` 流式帧），实时输出只在执行端自己的面板；
  ② 会话归属按 `team_id` 校验，而远程 invoke 不带 `ToolContext`，所以远程
  起的会话无 owner、任何有权限的 peer 都能操作——边界仍是 `allow_tools`
- **远程沙箱的范围**由工具声明的 `Tool::path_arguments()` 决定（文件类工具
  是 `["path"]`）：绝对路径必须落在执行端工作区根并集内。模块新加的文件工具
  自动享有同一条保护；`bash` 的边界是 peer 策略而不是目录（`command` 是命令行
  不是路径，假装有沙箱会更糟）
- **监听顺序即协议契约**：`Federation::run`（监听 + 连出）延后到工具上报
  注入之后才启动——否则"对端在本机启动过程中连入"会拿到空 `caps.tools`，
  而对端不会重问，远程工具一直缺失到下次断线重连（两节点同时重启时稳定复现）
- **远程 subagent 失败语义（fail-closed）**：node 指定的 peer 离线/
  名称错误时，子任务**立即以 Failed 终态回报**（不会静默回本机执行
  造成错机操作）；聚合组同步闭合。peer 名来源：工具列表的
  `<peer>__<tool>` 前缀或工作区会话的 [remote:<peer>] 标注
- **远程 subagent**：`spawn_subagent({task, node})`——LLM 仍在大脑侧，
  tools 过滤为该 peer 代理工具并剥前缀呈现（子任务不感知"远程"），
  执行时还原前缀经 Invoke 路由；结果回灌完全复用本地
  `<subagent_event>` hook（8K 截断、单层委派）

#### 跨机子代理结果聚合

并行 `spawn_subagent node=A + node=B` 时，大脑侧
`RemoteSubagentAggregator` 按父 turn 分组（session_id +
parent_branch_id → 挂起 call_id 集合）：受理时登记、终态时销账，
组内全部终态后产出一条聚合摘要（各节点状态 + 结果前 500 字 +
成功 x/y）投递父会话 timeline（system 消息）。

- 登记：`SpawnSubagentTool::spawn` 受理远程委派（node=Some）时
- 销账双路径：大脑侧本地完成（`notify_remote_subagent` 终态）+
  联邦泵收到对端 `SubagentEvent`（幂等——组销账后即移除，重复
  销账返回 None）
- 投递出口：`FederationPorts::deliver`（组合根装配进出口集合；未装配时仅记日志）
- 聚合器由组合根构造一份放进 `FederationPorts::aggregator`：Agent 侧登记与
  联邦泵销账看**同一张分组表**（P3 终态：参数下发，不再是 lazy 全局）

## 跨机协作与调度

### 跨机文件协作

文件工具（read_file/write_file/edit_file/list_files/search_code）的
`path` 参数支持 `node://<peer>/<绝对路径>` 前缀——agent 可直接操作
对端工作区文件，调用经联邦 Invoke 在对端执行（受限策略经沙箱裁决、
完全开放策略直达本机工具——见「安全模型」），结果透明返回。

- 工作区会话的远程目录（`{path, node}` 表条目）在提示词中标注
  `[remote:<peer>]` 并附 `node://` 操作说明——agent 据此知晓可操作
- 装配出口：`FederationPorts::invoker`——组合根装配联邦时构造，经
  `AgentBuilder::federation` 下发给每个 persona，再作为 `register_coding_tools`
  的 `invoker` 参数进入工具注册期（联邦关闭 = `None`，带 `node://` 前缀的
  调用报「联邦未接线」，本机路径不受影响）。
  注：工具外迁 `agent-module-tools` 时，工具侧曾留下一份 kernel cell
  却无人注入，`node://` 分流因此恒报未接线；本次改为显式参数后修复
- 失败路径：peer 离线/不存在、链路不可用、对端拒绝（白名单/沙箱——
  完全开放策略无沙箱）、超时均原样透传为 ToolError。超时链：工具守卫**默认 120s（可配）** → `RemoteTool` 硬超时 **460s**（守卫 ×1.5 网络余量封顶；`timeout_hint` 同 460s）；路由侧 pending 的 120s 只是**清扫下限**，带显式超时会按 `timeout + 60` 延长

### 会话迁移

`MigrateSession { session_id, team_id, target_peer }`（Frontend-only）→
两条 `SessionMigrated` 事件（受理 + 终态）。语义：

1. 源侧定位该 `(team_id, session_id)` 的事件日志，序列化为 JSON 文本；
2. 按 UTF-8 边界切成 ≤192KB 的块（上限 4096 块），经
   `FedFrame::SessionImport` 送达目标；
3. 目标按 `transfer_id` 聚合分块，**每块回 `SessionImportAck`**（`acked_upto`
   = 连续收到的块数），重复块幂等覆盖；凑齐后在 `spawn_blocking` 里
   **导入同名 persona 的事实来源日志**（`TrunkStore::import_session_events`，
   物化历史句柄），回 `FedFrame::SessionImportResult`；
4. 源侧以 **32 块窗口**发送（联邦出站队列仅 256 帧且 `try_send` 满载即错，
   无流控大日志必失败）；窗口填满/队列满即等待 ack，超时（15s）从
   `acked_upto` 重发；总时限 900s。收到终态回执后发 `SessionMigrated`。

失败语义（fail-closed，源侧明确报错，不静默）：peer 离线、persona/会话
不存在、无事件、序列化/传输失败、目标无该 persona、事件解析失败、分块
超限、迁移超时。

> `MigrateSession.team_id` 为可选（`null` = 无活动人格时，源侧逐 persona
> 查找会话）。

Panel 侧：设置 → 联邦页提供「迁移当前会话」（列出生效 peer，带当前会话 /
人格），点击即发 `MigrateSession`；受理与终态两条 `SessionMigrated` 以 toast
呈现（成功/失败不同语气）。

### 只读查询的 team 维度

`QueryRequest.team_id`（`SessionSnapshot` 必填）：**只查该 persona**——
同名会话（`local:tui::local_user` 在每个 persona 上都存在）若不限定人格会
命中任意人格的历史，故该维度必填、空值即拒绝。

### 节点选择策略

Panel 侧调度器（`web/src/scheduler.ts`）在**新会话创建**时按策略
选节点：

- `least_busy`（默认）：按 `active_turns` 取负载最低（平局让远程
  空闲节点）；本机读 activities、peer 经 `FederationStatus` 回传
  （在线 peer 由 Core 侧 `Query(NodeStatus)` 3s 短超时实时拉取，
  失败退握手快照）
- `round_robin`：在线节点轮转
- `prefer:<name>`：亲和定向（离线退 least_busy）

策略存 localStorage（`echo-schedule-policy`），面板「设置 → 系统 →
节点调度」可切换并查看全节点负载一览。已有归属的会话经
`coreForCommand` 按归属自动路由，调度不参与。

### Panel 接入架构（联邦网络是唯一实体）

- **一套架构：Panel 只是用户入口**：联邦网络是唯一
  实体——所有 Core 节点（不管在哪台机器上）都是网络里的对等节点；
  Panel 是接入这个网络的**用户面板/客户端**（接在哪个节点是部署细节）。
  Panel 的 `[[cores]]` 不是"另一套架构的上游"，而是**接入点配置**——
  它连哪些节点以看到/操作联邦。调度器选出的"节点"与路由层认的"core"
  是**同一个**联邦节点身份；`scheduleNode()` 返回 null = 本机（local），
  非 null = 联邦 peer 名——路由层（`resolveTargetCore`）按会话/人格归属
  把命令路由到该节点（该节点必须在 Panel 的接入点配置里可达，否则
  调度建议落空——所以接入点应覆盖联邦网络里要用的节点）。
  会广播给全部在线上游，Panel 必须**按 core 合并**（不能整体覆盖），且命令
  路由按「会话归属 > 人格归属 > activeCore」并带一致性守卫——目标 core 不
  拥有人格时重定向到拥有人格的 core。否则会把 A core 的 `default` 发给
  B core，得到「智能体 default 不存在」。
- **运行态复合键 `(core, id)`**：会话 id
  （`local:tui::local_user`）、shell 会话 id（每 core 都从 `sh-1` 起）、人格
  id 在各 core 上可相同，因此 Panel 的 `activities` / `tasks` / `shellTerminals`
  / `teamTimelines` / `workspaceGitBySession` / `workspaceFiles` 及磁盘
  trunk 缓存都必须用复合键（`core 为空时退化为裸 id`，单接入点零变化）；同名
  跨 core 不再互相覆盖/串显。
- **身份内建 `node_id`**：`SessionInfo` /
  `TeamInfo` 线上携带可选 `node_id`（`echo_agent::NodeIdentity`：组合根构造
  一份，装配期下发到 `AgentManager` 与每个 `Agent`——**不再是进程级 kernel
  cell**，多区域/多节点场景下身份是构造参数而非全局事实）——多节点聚合客户端
  不再只靠中继信封区分同名会话/人格。Panel 学习 `core → NodeId` 映射并在选择器
  展示；`branchTabs` 按 `(core, branch_id)` 键；等待态（pending）登记时记录
  目标 core，响应只销账同 core 的等待。
- **运行区域（agent 自带属性）**：不存在"管理目标 core"
  这种自由变量。每个 agent 自带**运行区域**——区域 = 承载它的 Core，id 为
  `NodeId`（稳定），展示名取 `[core].region_name` → `[federation].node_name`
  → 主机名 → NodeId 短码；`TeamInfo` / `SessionInfo` 线上携带
  `node_id`（= 区域 id）+ `region_name`，所以 agent/会话是**自描述**的。
  Panel 的 `activeRegion` 是**派生量**（只在选 agent / 会话归属 / TeamsList
  校正时写入），所有命令路由、事件过滤、设置/QQ/联邦等管理面归属都由它决定
  ——**选 agent 即选区域**。无 team/session 的管理事件（`ApiConfigUpdated` /
  `SkillsList` / `ToolsList` / `ModulesList` / `SystemPrompt` / `Instance*` /
  `Federation*` / `SelfUpdateStatus`）只接受当前区域（`activeRegion`）的响应，
  避免广播/竞态响应串台；区域切换时 `resetManagementState` +
  `requestActiveRegionManagement` 定向重拉。实例管理态按 `(region, instance)`
  存放（实例名跨区域可重复，默认都叫 `qq`）。
- **区域放置（Panel 统一管理）**：设置 → 智能体 详情展示该 agent 的
  「运行区域」，并可**迁移到其他区域**——Panel 编排 目标区域 `SaveTeam`
  （按当前 profile 部署/更新）+ 源区域 `DeleteTeam`，两条命令都带**显式
  targetCore**，不依赖任何全局路由变量。会话历史属于原区域，不随 agent
  迁移（跨区搬历史是 `MigrateSession`，需两区域已建联邦链路）。
- **连接状态卡**：逐区域列出全部已配置上游（`/api/upstreams` 轮询）；不设
  "管理目标"选择器，也不标记"当前区域"——当前 agent 所属区域已在 **agent
  菜单**（AgentSwitcher 的区域徽标）中展示，避免重复。

### 中继投递意图

中继是**纯透传**，命令投递范围由客户端显式声明：

- `{"core": "<name>", "frame": {...}}` → 定向该接入点（联邦节点）；
- `{"broadcast": true, "frame": {...}}` → 广播给全部在线接入点（仅只读发现
  命令：`RequestState` / `RequestTeamsList` / `RequestInstanceStatus` / `RequestShellSessions` /
  `RequestTrunkTimeline`（前端引导命令组）与清单类 `RequestModulesList` / `RequestSkillsList` /
  `RequestToolsList` 等——权威清单是 `agent_module_management::protocol::command::BROADCAST_READONLY_COMMANDS`；
  探活走 WS 层 Ping 控制帧 + 重连探测，**不经广播壳**，协议里也没有 `Ping` 命令）；
- 无壳 → 仅单接入点语义下直接转发；多接入点下拒绝（不猜测命令语义）。

语义分类不在中继与 Core 间重复：中继只认投递意图，前端 `sendCommand` 在
多接入点下总是解析出具体节点（`resolveTargetCore` 兜底首个已知接入点），
需要广播的少数发现命令走 `broadcastEnvelope()` 显式声明。

<!-- 自动生成：服务与命令 开始（刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`） -->

## 服务与命令

本节由测试从真实模块目录生成（`Module::manifest()` + `Module::handled_commands()`），手改会被覆盖。

| 模块 | 提供 | 硬依赖 | 软依赖 | 认领的管理面命令 |
| --- | --- | --- | --- | --- |
| `echo-agent.federation` | — | `echo-agent.host.federation` | — | `DeleteFederationPeer`、`MigrateSession`、`RequestFederationDirectory`、`RequestFederationInvite`、`RequestFederationStatus`、`SaveFederationPeer` |

> 空（`—`）= 这一栏没有内容。**服务键**是 `Ctx` 服务表的字符串键（不是模块 id）：硬依赖缺失 = 拒绝挂载，软依赖缺失 = 照常挂载但那一半能力不接线。**命令**是管理面 WebSocket 的 `BackendCommand` 变体名。

`RequestModulesList` / `RestartModule` 是**宿主自管**命令（`HOST_RESERVED_COMMANDS`）：查询与重启模块的能力不能交给被管理的一方，所以它们不出现在任何模块的行里。两者由 `agent-module-loop` 的 `ModuleAdminHost`（`process_commands`）在**命令泵最前面**处理——没有 `team_id`、不读人格状态，也不经过任何 `Agent::apply_command` 分支；数据来源是 `agent-module-host` 的 `ModuleHost::modules_list()` / `restart_module()`。

<!-- 自动生成：服务与命令 结束 -->

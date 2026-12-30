---
prodoc: true
id: tools
title: "工具系统"
x: 948
y: 1512
link: ["tool-catalog | 内置工具目录"]
---

# 工具系统

> **定位**：本文描述工具系统——工具的注册与分派、文件工具路径约定、调用治理（参数预检 / 危险命令判定 / 超时）、事件持久化与后台 Shell 会话（含已废弃工具）。工具集作为模块（`echo-agent.tools.builtin`）的装载清单与 persona 门控见 [模块化设计](./modules.md)；工具调用相关的协议事件见 [协议与数据流](../protocol/protocol.md)。读者：工具系统的使用者与维护者。


## 注册与分发

> **完整工具清单**见 [内置工具目录](./tool-catalog.md)——由
> `echo-agent::tool::builtin::build_registry` **自动生成并校验**（加工具忘了
> 更新会在门禁红：`source/modules/core/tests/doc_catalog.rs` 的 `tool_catalog_is_fresh`）。
> 本文只讲机制与门控，不复述清单，避免两处漂移。

- `Tool` trait 定义在 echo-defs（Service Definition 层）；`ToolRegistry`（`agent-module-tools` crate；`agent-module-loop` 经 `tool::…` 保留兼容路径）按名注册，启停热切换（`disabled_tools` 持久化于 `[agent]`）
- 注册是可逆副作用：`register_reversible` 返回 `Disposer`，模块卸载即撤销
- 分派入口有两条：turn 内走 agent-module-loop 的工具管线（`spawn_subagent` 经其异步 hook 通道，见 [Subagent 模块](./subagent.md)）；集成测试与直接调用走 `run_tool`（对 `spawn_subagent` 同样特判）。其余工具一律走注册表

### 工具从哪来（三个来源）

`ToolRegistry` 是唯一的注册面，但工具的**声明方**有三类——框架不硬编码任何具体工具：

| 来源 | 声明方式 | 归属包 | 例子 |
| --- | --- | --- | --- |
| 内置工具 | 模块实现定义层契约 `ToolSet<ToolsHostCtx>`，在 `mount` 里 `provide_tool_set` 登记；组合根只**递端口**（实例表 / 工作区根 / 联邦出口 / 配置存储 / 会话查询） | `echo-agent.tools.builtin` | `bash` / `read_file` / `write_file` / `calculator` / `web_search` |
| 子进程模块工具 | 模块 `Contribution::Custom`（`kind = "echo-agent.capability"`，payload 为能力数组）→ 宿主 `RemoteTool` 转 `Tool`。**旧分类 `echo-agent.tool` 照旧解码** | 模块自报 `package` | 任意外部模块声明的工具（如 `hpc` 包的 18 个） |
| **模块实例声明的工具** | 实例模块 `InstanceContribution.tools` → `ModuleInstance::tool_specs()` → 宿主通用桥 | `ToolContribution.package` | QQ 的 11 个工具（见下） |

三条来源的**声明形状**已经统一（`echo-defs::capability` 的 `ToolDecl` /
`ToolSpec`）：名字、说明、参数 schema、包标签、超时提示、可见输出。差别只在
**执行通道**——进程内是 `Arc<dyn Tool>`，进程外按名字 `invoke`，实例按
`invoke_custom` 路由。为什么执行不统一：三种寻址语义本来就不同，压成一个通用
invoker 只会让每个调用点多一层判断。写法与兼容窗口见
[模块开发指南](./module-authoring.md)「交能力」。

#### 实例工具：声明驱动 + 通用桥

平台模块实例对模型暴露的工具**全部由模块声明**，宿主（`core/instance_tools.rs`）只做三件与平台无关的事：

1. **合并**——同一 persona 的多个实例声明同名工具时只注册一次；
2. **寻址**——多实例时给参数 schema 注入可选 `account`，执行时按它选实例
   （`account` 是宿主参数，**不进模块 payload**；缺省且多实例时明确报错列出可选项）；
3. **过闸**——所有实例工具都跨平台边界，统一走 `OutboundGate`
   （文本命中脱敏器按策略阻断/替换；文件参数落在配置/凭据目录直接拒发）。

执行路径是 `invoke_custom(<工具名>, <参数>)`（`InstanceManagement` 透传给模块），
返回对象带 `success: false` 时转为工具错误。

**`Tool::produces_visible_output`**：工具自声明「成功调用即产生平台可见输出」。
循环用它决定是否抑制「临时等待回复」——此前是按工具名清单判断（`send_private_msg`
/ `send_group_msg` / …），等于把平台语义写进框架；现在实例工具按
`ToolContribution.visible_reply` 给值，未知工具默认 `false`。

字段全貌与声明示例见 [模块开发指南](./module-authoring.md)「实例模块」节；
平台实例模块（如 QQ）的工具与其平台语义见模块仓自己的文档——外置模块的工具由它在握手中经 `InstanceContribution.tools` 声明，宿主不持清单。QQ 的例子见 [QQ 实例门控](https://github.com/EchoLab-Auto/agent-module-adapter-qq/blob/main/document/qq-gating.md)。

### 会话只读查询：`list_sessions` / `read_session` / `read_tool_result`

模型需要「回看历史会话 / 自己的工具调用与耗时」时用下面的工具，**不读盘**：

| 工具 | 作用 |
| --- | --- |
| `list_sessions` | 列出**当前人格**的会话（按最近活跃排序，`limit` 默认 50 / 最大 200） |
| `read_session` | 读一个会话：`view=model` 是裁剪后的会话历史（非在途请求）；`view=audit` 是原始事件审计投影（消息 / 工具调用+耗时 / 模型步骤+token+耗时） |
| `read_tool_result` | 仅按当前会话已经签发的 `ref` 分页读取日志里的脱敏结果，不接受路径、人格或其他会话 ID |

主循环默认尝试折叠过长或重复的工具文本，前提是 `read_tool_result` 对本次请求可用，且调用 ID 和脱敏正文能与当前会话日志中允许回读的结果匹配。带图片的结果、上述三个历史查询工具的结果等不参与折叠。折叠只改变请求里的文本，不改日志，不会重跑工具，也不能恢复工具自身已截掉的内容。

`read_tool_result` 的 `offset` 从 0 起，`limit` 默认 2000、最大 8000，单位均为 Unicode 字符。按 `next_offset` 续读，直到返回 `null`；不要按请求页长推算下一页。`ref` 仅在签发它的进程、会话及有效历史内可用，清空、归档后清理或重启都可能使它失效。

**数据来源是内存里的活 `TrunkStore`，不是持久化 JSON**：会话事件每 30s 才落盘一次，
直接读 `echo-sessions-*.json` 会拿到滞后快照，还要自己复刻文件格式与人格路由。
查询走 `EventLog::events_for_session`（只克隆本会话事件），不触发全量深拷。

**为什么它不在 `agent-module-session` 里直接注册工具**：模块之间不得互相依赖
（`scripts/deps-policy.txt` 第 4 条）。分工是——

- `agent-module-session`：拥有数据与查询语义（`store::query`，`SessionQueryView` 两视图）；
- `echo-defs::session_query`：存储中立的 `SessionQuery` 只读端口（定义层）；
- `agent-module-tools`：只做工具适配（schema / 参数 / 错误文案），端口未接线即不注册；
- 宿主 `AgentSessionQueryHost`：按调用者 `team_id` 解析目标 persona 的 trunk ——
  **不能跨人格读**，解析不到即报错，不回退到"自己"。

两种历史视图的 `include_tool_results` 默认 `false`，显式打开也不展开查询工具自己的回执。序列化后总返回按 4096 估算 token 限制，超出时 `budget_truncated=true`，优先保留较新的记录。会话列表只展示用户或助手文本预览，不把最后一次工具正文带回来。

默认隐藏结果的原因是：工具输出可能有 MB 级文本与 base64，默认只回
`elapsed_ms` / `completed` / `succeeded`，需要时再显式打开。老日志缺耗时字段时返回
`null`，不补零——"未记录"与"0ms"是两件事。

### 智能体管理：`manage_agents`

模型要「看 / 建 / 改 / 删」本机的**智能体（人格）**时用它——与面板「设置 → 智能体」同一份
配置（`[agent.teams.*]`，经 `AgentManager` 落盘，不另起一份真相）。四个动作：

| action | 作用 |
| --- | --- |
| `list` | 列出全部智能体（id / 名称 / 描述 / 能力名单 / 是否运行；只给系统提示词字数，不塞正文），并回带调用者自己的 id |
| `create` | 新建：`id` 必填（同面板规则：字母、数字、`-`、`_`）；**没给的字段继承调用者**（能力名单、`system_prompt` / `system_skills`、预算、模型供应商），`name` 缺省 = id。可选 `kickoff`：建完立刻给新智能体的默认本地会话投一条消息（后台执行，回复在它自己的会话里） |
| `update` | 改已有智能体：只改给出的字段（没给的保持原值） |
| `delete` | 删除 |

**为什么需要护栏**：面板里改人格的是用户；这里调用的是模型——没有上限的话，一个低权限人格
可以建一个「什么都开」的新人格，或改写高权限人格的提示词。宿主侧（`agent-module-loop`
的 `agent_admin.rs`）强制：

- **能力天花板**（`check_capability_ceiling`）：新智能体（或改完以后）的能力不得超过调用者——
  模块 / 工具 / 技能三套名单只能更紧（「空名单 = 不限制」的语义参与比较）、模型供应商必须与
  调用者一致（工具不提供选择）、`system_skills` 只能引用调用者可见的技能；
- **只能管不高于自己的**：`update` / `delete` 的目标本身必须已在调用者的能力上限内
  （否则低权限人格能改写或删掉高权限人格）；
- **不能动自己**；**不能删最后一个**（`AgentManager` 本来就拒）；
- **数量上限 32**（`MAX_TEAMS`，含已有）——防模型循环创建；
- 每次变更 `tracing::info!` + 一条 `Notice` 事件（面板可见），不静默。

**身份只取执行上下文**：调用者是 `ToolContext.team_id`（执行链注入），**绝不从工具参数读**；
无人格归属的调用（核心服务代理 / 联邦远程）直接拒绝；工具未声明 `remote_capable`，对端不
可直接调用。端口在定义层（`echo_defs::agent_admin::AgentAdmin`），宿主实现在
`agent-module-loop::agent_admin`（`AgentAdminHandle`，与 `ShellHandle` 同款「空槽 + bind」——
`make_agent` 装配工具表时 `AgentManager` 还没建），组合根在 `AgentSupervisor` 就绪后绑定；
**未接线时工具不注册**（与 `list_sessions` 同口径）。

## 文件工具的路径约定

`read_file` / `list_files` / `search_code` / `write_file` / `edit_file` 共用同一
套路径解析（`agent-module-tools/src/coding.rs::resolve_tool_path`）：

- **相对路径**：相对工作区（Core 进程 cwd）解析，解析结果必须落在工作区内
  （`guard_relative_path`：canonicalize 目标或最近的已存在祖先；`../..` 逃逸、
  指向区外的符号链接都拒绝，且写工具在**创建目录之前**校验，区外不留空目录）
- **绝对路径**：原样使用（显式意图）——多仓库工作流需要：agent 的工作区落在
  一个仓库（如 Core），同时要改另一个仓库（如 Panel、ui-frame）；若拒绝
  绝对路径，只能退回 `bash` 绕行，反而更不透明
- 相对路径限定是**防误伤**（模型手滑/提示注入导致的越界写），不是权限边界：
  `bash` 工具本身即可访问整个文件系统；需要强制隔离时应约束 `bash`/`write_file`
  的工具白名单（persona 级）

## 把文件交给用户（`share_file`）

模型能读到文件，但读到的内容只有它自己看得见。`share_file` 把一份本机文件摆进
**媒体库**，返回一条面板同源路由的链接：

返回文本形如（下面是**示意**，不带真实链接）：

- 第一行 `已共享：<文件名>（<体积>）`——给人读的；
- 第二行一条 Markdown 链接，目标是面板的 `/media/<内容哈希>.<ext>?name=<百分号编码的原名>`。

文档里不写实例链接：门禁会把 `/…` 开头的目标当成站内文件去解析，于是"链接
指向的文件不存在"直接判红（本条就是这么被抓出来的）。

- **落盘而不是内联**：媒体库 `$ECHO_MEDIA_DIR`（缺省 `~/.local/share/echo-agent-core/media`），
  内容哈希命名、同内容去重；链路上只传引用。大文件内联会把会话文件、事件流、
  面板时间线一起撑爆（2026-09 图片那次改造的同一个教训）。
- **文件名走查询参数**：媒体 id 是哈希，原名靠 `?name=` 带过去，面板后端写进
  `Content-Disposition`（RFC 5987 的 `filename*`，中文名靠它）。不落 sidecar：
  旁挂文件在 SSH 上游场景要多取一份、还要处理两者不同步。
- **沙箱与敏感目录**：相对路径按工作区解析并禁止穿越（与 `read_file` 同一判据）；
  绝对路径是显式意图，但过 `sensitive_local_path` 闸门——配置目录与
  `~/.ssh`、`~/.aws` 等一律拒发，与模块实例 `send_file` 的外发闸门同一份名单。
  「读得到」不等于「该摆到 URL 上」。
- **上游一份**：面板的 `/media/{name}` 本地没命中时经 SSH 隧道 `cat` 远端媒体库
  （`?core=` 提示优先），所以文件不必跟着面板走。
- **面板侧三处**：`?name=` → 附件响应头；聊天正文里未被扩展认领的 `/media/` 链接
  兜底下载（`MarkdownRenderer` 会拦下所有 `/` 开头链接，不兜底就是"点了没反应"）；
  工具卡出参是 `<pre>`，故额外把媒体链接渲染成下载项。

## MCP 客户端（`echo-agent.mcp`）

外部 [Model Context Protocol](https://modelcontextprotocol.io) server 的工具经
一个进程外模块接进工具表。工具名 `mcp__<server>__<tool>`，压成
`[A-Za-z0-9_-]` 且 ≤64（provider 的 function-calling 硬约束）。

**MCP 工具没有自己的「包」**：一律归属某个模块——server 在 `modules.toml` 里
显式写了 `module` 就归它（如 `prodoc` → `echo-agent.prodoc`），没写的默认归
`echo-agent.mcp`（「MCP 客户端」）。工具声明带 `ToolDecl.module` 与同名
`package`（包 = 模块）：

- 人格门控只看归属模块（`enabled_modules`，且模块全局启用、工具未被全局停用），
  不看 `enabled_tools` / `disabled_tools`；
- 面板（智能体编辑器的「包 / 工具」与 Agent 配置弹层）不出现 `mcp:<server>` 包、
  也没有逐工具勾选框——在包区**折叠显示在模块名下**（标题用模块名），标注
  「跟随模块勾选」；要开关就去「模块」区勾/取消归属模块；
- 工具页按包分组时这些工具归到模块名（不是 `mcp:<server>`）。

四条容易踩的：

- **握手预算是硬约束。** 宿主握手总超时 5 秒，而 `npx -y` 冷启动十几秒。所以
  工具表缓存到 `data_dir/tools-cache.json`：第二次启动立刻有全表，慢的 server
  在后台连。第一次启动时没连上的 server，它的工具**缺席**（日志有原因），
  不是静默消失。
- **工具清单是启动快照。** 改 `servers`、或某个 server 升级了工具集，都要重启
  Core ——`main.rs` 把模块工具抓成 `Arc<Vec<...>>` 分发给每个 persona。
- **代理拿不到。** 进程外模块没有 `Ctx`，`echo-agent.host.proxy` 够不着；远程
  server 要走代理只能在 `[module.config.servers.env]` 里写 `HTTPS_PROXY`。
- **图片落媒体库。** MCP 返回的 base64 图片写进媒体库、正文里留 `/media/<id>`
  ——与入站图片、`share_file` 同一个目录，链路上不传 base64。

契约与配置参考见 [模块目录下的 README](../../source/modules/agent-module-mcp/README.md)。

## 调用治理

模型可见的工具 schema 之外，调用落地前还有三道治理——参数能否执行、命令是否会
伤及系统、单次调用允许跑多久。三者都在工具内部实施，与 persona 门控（哪些工具
可用）正交。

### 参数预检

- 非法 JSON / 缺少必需字段时返回**纠正性错误**（说清"你发了什么、应该发什么"），让模型自我纠正而不是盲目重试
- **空/纯空白参数按 `{}` 处理**，不报 JSON 语法错误：这是两件事的共同形态——无参
  工具的正常调用，与上游把参数整块丢掉（Responses 通道并发调用时可能只发完整值
  事件、不发增量）。两种情况都该得到"缺必需参数"这条可自纠的错误；报"解析失败"
  模型只会照原样重发同样的空参
- 实现在 `source/modules/echo-defs/src/execute.rs`：`ToolExecutor::dispatch`
  （空参数归一 + JSON 解析）/ `invalid_tool_arguments`（纯函数：比对 schema
  `required` 与实参，缺失列表 + 原始参数回显 + schema 一并写入文案——只说
  "command required" 会让模型原样重试，形成空参调用退化循环）
- 异步编排工具（`spawn_subagent`）经 agent-module-loop 的 hook 通道直入管线、不经注册表
  预检，缺参由工具自身的纠正性文案兜底

### 危险命令判定

`bash` 工具（`agent-module-tools/src/coding.rs` 的 `RunCommandTool::execute`）
执行前过闸，命中即返回执行错误、命令不执行：

| 闸 | 实现 | 拦什么 |
| --- | --- | --- |
| 自停拦截 | `agent_module_tools::module::core_self_stop_guard()`（**在工具模块里**，构造 bash 工具时注入）；`bash-exec` 用机制层的默认实现 `agent_module_shell::self_stop_guard()`——两者规则同一套，各构造一份，模块间零依赖 | 从自己的进程里 `systemctl stop/kill echo-agent-core`（含 `bash -c` 包裹）——会让后续清理/启动步骤来不及跑 |
| rm 目标判定 | `coding.rs::dangerous_rm_root_target` | 递归 + 强制的 `rm` 指向根目录、根级通配 `/*`、或根下一级系统目录 |
| 危险模式 | `coding.rs` 的模式表（`mkfs.` / `dd if=` / fork bomb / `> /dev/sda`） | 对整条命令串子串匹配 |
| 提权 | `RunCommandTool::execute` 的行首 `sudo` 检测 | `bash` 无交互 tty、提权工具已废弃——直接拒绝并提示改用无需 root 的方案 |

**rm 判定按词元与目标路径语义，不按命令串子串**（`dangerous_rm_root_target`）：

- 先按 `;` `|` `&` 与换行切段，逐词扫 `rm`（也认 `/usr/bin/rm` 这类 `/rm`
  结尾写法；词元两端引号剥掉，故 `bash -c 'rm -rf /'` 同样命中）
- 生效条件：**同时**带递归（`-r` / `-R` / `--recursive`）与强制（`-f` /
  `--force`），或显式 `--no-preserve-root`；其余情形不进判定
- 只看**目标**：去掉尾部 `/` 后等于 `/`、`/*`，或落在受保护列表
  `PROTECTED_ROOT_DIRS`（`/bin` `/boot` `/dev` `/etc` `/home` `/lib` `/lib64`
  `/opt` `/proc` `/root` `/run` `/sbin` `/srv` `/sys` `/usr` `/var`）

**误拦规避**：删除落在系统目录**之下**不受限——`rm -rf /tmp/x`、
`rm -rf /var/log/myapp`、`rm -rf /home/u/.cache/x` 放行；`cd /tmp && rm -rf x`
按段切分后目标是相对路径 `x`，同样放行；不带 `-r -f` 的 `rm /` 根本不进该判定。
（沿革：早前是对整条命令串做 `rm -rf /` 子串匹配，这类正常清理会被一并误伤。）

**边界**：这是**防误伤**判定，不是权限边界——它只认词元，不解释 shell 语义
（相对路径 `rm -rf ../`、变量展开、命令替换都不追），绕过方式存在；需要强制
隔离时用 persona 级工具白名单约束 `bash`。判定目前只覆盖 `bash`：`bash-exec`
仅有自停拦截，不经 rm 判定与危险模式表。

### 超时治理

- `Tool::timeout_hint`：工具从自己的参数自声明执行超时（如 `bash` 的 `timeout_secs`，默认 120s、上限 300s）
- 外圈守卫 = `max(tool_timeout_secs（默认 120s）, hint + 15s)`（自声明硬上限 600s）；由 turn harness 的工具执行器统一实施（`Agent::tool_guard_timeout`）
- hint 计算在 `agent/tool_exec.rs` 的 `tool_timeout`
- 超时只中止单个调用：`bash` 的 `sh -c` 整组进程被 SIGKILL（不留孤儿）；结果以 notice 文本喂回模型，**不中断 turn**，模型可重试或带已有信息继续作答

## 事件与持久化

- `ToolCall` / `ToolResult` 都写入事件日志（事件溯源），重启后可完整重放
- 异步编排工具（`spawn_subagent`）与普通工具同口径：先写 `ToolCall`（参数脱敏）+ 受理/拒绝后写 `ToolResult`（回执文本），带 `tool_call_id` 与耗时（`agent/turn.rs` 的 `execute_async_subagent`）——委派事件在日志里可查、时延可算
- 协议事件携带 `tool_call_id` + `timed_out`：前端精确配对（同名并行调用不再配错对），超时渲染为失败；显示时间线就地更新会重新投递完成态（见 [协议与数据流](../protocol/protocol.md)）

## 任务清单（checklist）：持久化、补拉与重置边界

2026-11 起清单不再是“进程内、随 Agent 一起消失”的状态；同年它从内置工具集
**拆成独立模块 `echo-agent.checklist`**（先拆出 Core 内 crate，随后迁出为独立仓
`agent-module-checklist`，最后 **11-21 彻底外置**：Core 连 git 依赖都不再有它）——
清单有自己的持久化真值、自己的包标签与自己的一条命令域，"关掉清单"不再等于
"关掉整个内置工具集"。

### 现在的形态：宿主不认识的独立产物

| | |
| --- | --- |
| 在 Core 的依赖图里吗 | **不在**（根 `Cargo.toml` 刻意没有它；`cargo tree` 搜不到） |
| 有内置目录项吗 | **没有**（`BUILTIN_MODULE_IDS` 17 项，不含它） |
| 怎么启用 | `modules.toml` 写一行 `kind = "stdio"` + `command`，**默认不启用** |
| 宿主怎么知道它是什么 | 握手时模块自述身份（`Register.manifest` → `ModuleHandle::manifest_claim()`），宿主据此生成描述符（`kind` / `package` / 依赖） |
| 面板界面归谁 | **模块自己**（`panel-ui/` 扩展）：壳只提供入口行按钮与覆盖层插槽 |
| 没配置时 | **没有 `checklist` 工具**，面板没有清单入口——不是"降级"，是"这个能力不存在" |

启用示例（路径按安装方式不同；二进制安装的产物里二进制已经就位）：

```toml
[[module]]
id = "echo-agent.checklist"
kind = "stdio"
enabled = true
command = "/home/me/.local/libexec/echo-agent-core/modules/agent-module-checklist/agent-module-checklist"

[module.config]
data_dir = "/home/me/.local/share/echo-agent-core/checklists"
```

- **归属**：`agent-module-checklist` 的 `ChecklistRuntime` 持有 per-persona
  `ChecklistStore`；独立形态下实例由**模块自己**在 `serve.rs` 里构造（进程外没有
  `Ctx` 服务表可查），进程内形态已不存在。人格重建复用同一个 `Arc`，
  Agent 退场不销毁 store。
- **落盘位置**：`<core.toml 所在目录>/checklists/p-<persona UTF-8 字节 hex>.json`
  （每人格一份；统一可逆编码，`"a"` / `"a "` / 含路径分隔符的 id 不会别名）。
  写入是“临时文件 + fsync + rename”的原子提交；版本是文件级
  `epoch`（UUID）+ 每次成功修改 +1 的 `revision`，条目/清单有稳定 UUID
  （`list_id` / `item_id`），修改不依赖位置。
- **并发与取消**：同路径协作写者使用 `<状态文件>.save-lock` + 文件指纹
  （长度、纳秒 mtime、Unix inode）防止跨 Store / 跨 Core 进程的旧快照覆盖；
  指纹变化会明确拒绝写入，不能当成功。turn 取消或工具超时都会取消该次调用的
  child token（超时不取消整个 turn）；等待写门的旧写不会越过 `reset_session`
  复活，已进入原子提交的任务会完成磁盘与内存的一致发布。
- **加载失败**：损坏 / 未知版本 / 超限文件**只报错，不覆盖**；该人格的
  `checklist` 工具变为“同名失败工具”（每次调用返回可排查错误），
  补拉与摘要都跳过，不会用空清单掩盖故障。
- **补拉（`checklist.snapshot` 方法）**：面板经**通用模块调用通道**
  `InvokeModuleOp { module, method, payload }` 点名调用，应答是
  `ModuleInvokeResult { module, method, ok, data, error }`。
  `payload = { team_id, session_id? }`，`data` 是
  `{ team_id, epoch, revision, states }`（整人格权威快照：`states` 是完整
  集合，不在其中的会话视为无清单；空表也返回，且**空表同样带版本**）。
  顶层 `epoch` / `revision` 是**文件级**版本，与 `states` 来自**同一次**
  store 全量快照（`ChecklistStore::full_snapshot`，单次一致读）——绝不先读
  meta 再读 states 拼两个时刻。`revision` 跨 `reset` / 重载单调递增（reset
  同时换 `epoch`，两者不比大小），因此**低 revision 的 full 永不覆盖更高
  revision 的 live 投影，即使 epoch 不同**；前端按顶层 `revision` + 每条
  state 的 `epoch`/`revision` 拒绝旧快照。存储加载失败或快照形状异常时
  回**显式错误**（`ok=false` + `error` 原因），不会用空快照冒充“没有清单”。
- **为什么没有具名命令**：曾经的 `RequestChecklists` / `ChecklistsSnapshot` /
  `ChecklistUpdated` 是 Core 协议里的三个变体——那等于让宿主的协议词汇表替
  模块定义业务接口（前端生成的类型里也跟着出现“清单”这个概念）。2026-11-21
  起这三条由通用通道取代：Core 只搬 `module` / `method` / 自由 JSON，不认识
  清单。
- **状态广播**：写入成功后模块自己 `Emit("checklist.updated",
  { session_id, team_id, state })`，经 `BackendEvent::ModuleEvent` 到前端；
  面板把它当**模块事件**消费（`name` / `payload` 是模块与面板的约定，宿主不
  解释）。这就是“模块自己的领域事件走通用通道”的样板。
- **装配**：宿主给端口、模块造工具。`ChecklistToolProvider`（服务键
  `echo-agent.checklist.tools`）产出带 `echo-agent.checklist` 包标签的
  `checklist` 工具。进程外形态下宿主**没有**任何清单专用接线（没有命令域
  接缝、没有状态绑定）；工具本身由模块的 `Contribution::Custom` 声明、宿主
  经 `RemoteTool` 适配进注册表。
- **面板**：清单入口与面板由模块自己的 `panel-ui/` 扩展提供（运行期加载：模块
  `mount` 时经 `Contribution::Custom{custom_kind:"panel_ui"}` 登记 bundle 路径，
  Panel 从 `<static_dir>/panel-extensions/<id>/` 惰性 import），Panel 壳只给插槽
  （入口按钮 / 覆盖层 / 事件钩子 / 命令发送）。壳里**没有任何清单代码**：不认识
  的模块也能长出界面。
- **模型摘要**：模块通过 `ModuleTextBlock` 把当前会话的限额摘要注入系统
  提示词；摘要只在 `checklist` 工具对该人格**可用**时出现，工具关闭后不会
  要求模型调用不可用工具（面板仍可只读观察既有清单）。
- **历史清理边界**：`ClearHistory` / `ArchiveHistory` **保留**任务清单；
  清空某会话清单只能显式调用工具 `reset_session`（它推进 epoch，旧请求的
  预期版本随即失效，不会“复活”）。没有“整会话历史和清单一起原子重置”的
  面板操作——两者不是同一个事务。

## 后台 Shell 会话（持久 bash）

进程级 `ShellManager`（机制 crate `agent-module-shell`；`agent-module-loop/src/shell.rs` 只是兼容 re-export）管理**持久 bash 会话**：
与 Panel Shell 面板共用同一会话，LLM 与用户看到的是同一终端上下文。

- **会话模型**：每个会话 = 一个 `bash --noprofile --norc` 子进程（stdin/stdout/stderr 管道），
  spawn 时建立**独立进程组**（`process_group(0)`）；会话串行执行（一次一条命令），
  不同会话并行；上限 8（`MAX_SHELL_SESSIONS`）
- **命令执行**：写入命令 + 随机哨兵标记（**stdout/stderr 双写**，
  两路哨兵收齐才判命令结束——防末尾 stderr 被两管道读取调度竞争截断）；
  stdout/stderr 由**两路专职读取任务并发消费**（通道汇聚，缓冲 4096 行封顶施加
  背压），任一流空闲都不会拖住命令结束；迟到哨兵（前一条超时命令遗留）
  按前缀识别，不外泄进输出
- **输出**：按行流式广播（`ShellExecOutput` 事件，stderr 行带 `[stderr]` 前缀）；
  主时间线/面板终端实时可见
- **超时**：单条命令超时（默认 120s，最大 300s）只中止读取、**保留会话**；
  超时文本以 notice 语义返回（面板显示"可能仍在运行"）
- **工具**：`bash-start` / `bash-exec` / `bash-stop`（由**独立模块**
  `echo-agent.shell` 提供，按人格白名单门控；此前是 `shell_start` / `shell_exec`
  / `shell_stop`，隶属内置工具集——改名与拆分是同一轮：它们与一次性工具 `bash`
  是同一件事的两种模式，名字统一到 `bash-` 前缀后模型不再在两套命名间犹豫）
- **远程可用（2026-11）**：三个工具都声明 `remote_capable`，对端节点握手时
  出现在 `NodeCaps.tools` 里，大脑侧注册为 `<peer>__bash-start` 等代理工具。
  会话住在**执行端**进程内，`session_id` 是不透明句柄、跨机原样传回即可；
  远程调用只回终态（无流式帧），超时同样**保留会话**。归属校验需要
  `team_id`，而远程 invoke 不带 `ToolContext` → 远程会话无 owner，
  边界由 peer 的 `allow_tools` 收敛
- **常驻进程规范**：agent 需要跑常驻进程（文档/开发服务器、watch 构建、本地服务
  等）时**优先经 shell 会话启动**（`bash-start` + `bash-exec`）——会话内的常驻进程
  在 Shell 视图可见、可停止（`ShellStop` 终止**整个进程组**：bash 及其全部子孙，
  含后台任务；自行 `setsid` 脱离进程组的后代除外）、输出可回读。
  **不推荐** `nohup`/`disown` 挂野进程：脱离会话模型后不在 Shell 视图可见、无停止
  入口、机器重启即丢失且无人知晓。
  但**该人格未启用 `echo-agent.shell` 时**（模块被门控关掉），一次性 `bash` 的
  `&` + 重定向 + 哨兵是唯一可行的后台化手段，属于正确用法而非"野进程"——
  详见 `skills/coding/SKILL.md`「没有 shell 模块时」。
- **跨生命周期服务**：需要**跨 Core 重启存活 / 开机自启 / 对外长期
  可达**的进程（文档站点、长期服务等）不属于会话模型——用 `systemd-run --user
  --unit=<名称>` 交给用户级 systemd 托管（`systemctl --user status/stop <名称>`
  管理）。shell 会话是运行期资源（Core 重启即回收），刻意不承担该职责
- **命令**：`RequestShellSessions`（可选 `team_id` = 只看该 persona 的会话）/ `ShellStart` / `ShellExec` / `ShellStop`（面板直控）
- **事件**：`ShellSessionsList`（回带会话 `team_id` 归属）/ `ShellSessionStarted` / `ShellExecStarted` /
  `ShellExecOutput`（流式）/ `ShellExecDone` / `ShellSessionClosed`
- **生命周期**：`ShellStop` 销毁（killpg 整组终止 + 回收直接子进程防僵尸）；进程
  意外退出（try_wait）自动清理（含残余进程组）并广播关闭事件；Core 重启后会话不
  保留（一次性的运行期资源）

## 已废弃工具

- `run_sudo`（人机交互 sudo 授权）、`present_menu`（人机交互选单）、`framework_update`（受控自更新）三个内置工具及其全部配套（broker、协议事件、配置段 `[agent.sudo]` / `[agent.self_update]`、Panel 弹窗/选单卡片）已废弃移除
- 现状：提权执行与面板选单不再提供；自更新改经受管更新器（`update.sh` / `echo-agent-core-update.service`）执行，见 [部署与自更新](../ops/deploy.md)

<!-- 自动生成：服务与命令 开始（刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`） -->

## 服务与命令

本节由测试从真实模块目录生成（`Module::manifest()` + `Module::handled_commands()`），手改会被覆盖。

| 模块 | 提供 | 硬依赖 | 软依赖 | 认领的管理面命令 |
| --- | --- | --- | --- | --- |
| `echo-agent.tools.builtin` | `echo-agent.toolset.tools` | `echo-agent.host.tools.instance`、`echo-agent.host.tools.registry`、`loop` | — | `InvokeInstanceOp`、`RequestInstanceStatus`、`RequestToolsList`、`RestartInstance`、`StartAllInstances`、`StartInstance`、`StopAllInstances`、`StopInstance`、`ToggleTool` |

> 空（`—`）= 这一栏没有内容。**服务键**是 `Ctx` 服务表的字符串键（不是模块 id）：硬依赖缺失 = 拒绝挂载，软依赖缺失 = 照常挂载但那一半能力不接线。**命令**是管理面 WebSocket 的 `BackendCommand` 变体名。

`RequestModulesList` / `RestartModule` 是**宿主自管**命令（`HOST_RESERVED_COMMANDS`）：查询与重启模块的能力不能交给被管理的一方，所以它们不出现在任何模块的行里。两者由 `agent-module-loop` 的 `ModuleAdminHost`（`process_commands`）在**命令泵最前面**处理——没有 `team_id`、不读人格状态，也不经过任何 `Agent::apply_command` 分支；数据来源是 `agent-module-host` 的 `ModuleHost::modules_list()` / `restart_module()`。

<!-- 自动生成：服务与命令 结束 -->

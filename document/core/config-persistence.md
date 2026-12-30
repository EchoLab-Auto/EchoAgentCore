---
prodoc: true
id: config-persistence
title: "配置持久化"
x: 948
y: 672
---

# 配置持久化

> **定位**：本文描述 **Core 的配置持久化**——ConfigStore 原子落盘、Agent 配置与 QQ 门控配置的写入路径、加载期迁移，以及会话/工作区文件布局。读者：需要理解"Panel 上改的东西存到哪、怎么存"的开发者。
> 相关：[Core 后端](./core.md)（配置入口）、[会话记忆](./memory.md)（日志与投影机制）、[多 Agent 与会话](./agents.md)（人格与会话模型）。

EchoAgentCore 的运行期配置写入通过共享 `ConfigStore` 原子化落盘；启动加载不经它（`CoreConfig::load` 直接读文件）。

| 类型 | 机制 | 写入 section |
|---|---|---|
| Agent 配置（API key、模型、profiles） | `ConfigStore::patch()` 替换 `[agent]` | `[agent]` |
| 全局系统提示词 | `persist_system_prompt_module()` → `ConfigStore::patch()` | `[modules.system_prompt].text` |
| 实例门控配置（gate mode、白名单、黑名单） | **无（不写 core.toml）**——归模块自己的 state 文件，见 §实例门控配置持久化 | `<配置目录>/<platform>-<实例>.toml` 的 `[adapters.<platform>]` |

`ConfigStore` 内部使用 `std::sync::Mutex` 序列化所有写入，读写一次全文件，
各调用者（各 persona 的 Agent + 模块实例宿主视图）共享同一实例，**杜绝并发写互相覆盖**。模块自己的运行期状态（门控/名单/端口）不经过它——那是模块 state 文件的另一个 `ConfigStore` 实例。

写入流程：`read TOML → apply patch → write to .tmp → rename`（原子替换）。

## Agent 配置持久化

### 触发时机

| 操作 | 触发 |
|---|---|
| `/api switch <name>` | 切换 API profile → `persist_config()` |
| `/api key <key>` | 修改 API key → `persist_config()` |
| `/api model <name>` | 修改模型 → `persist_config()` |
| `/api provider <name>` | 修改 provider → `persist_config()` |
| `/api prompt <text>` / Panel 系统提示词保存 | 修改 system prompt → `persist_system_prompt_module()`（写 `[modules.system_prompt].text`，不动 `[agent]`） |
| `/api new <name>` | 新建 profile → `persist_config()` |
| Panel「编辑 Profile → 改名称」保存 | 原子改名（`RenameApi`）→ **单次** `ConfigStore::patch()` 同时改写 `api_profiles` 名 / `active_api` / `teams[*].api_profile`，落盘成功后重绑运行中 persona、会话级覆盖与各 persona 工作区对话引用（见下「改名语义」） |

### 改名语义（`RenameApi`）

- **校验**：`to` 去空白后非空且 ≤128 字符、无控制字符；`from` 精确存在；与现有名撞名拒绝；`from == to` 幂等 no-op（只回推事件）。任何失败零写入并以 `Error` 事件回报。
- **原子性**：先克隆算全新状态 → 单次 `ConfigStore::patch()`（write_lock + tmp→rename）落盘 → **落盘成功才提交内存**（失败 = 天然回滚）→ 再运行时传播（重建 provider——计量归属名在 provider 构建时烘焙；persona 重引用；会话覆盖重绑；运行中 persona 的工作区对话引用改写）。
- **未运行（禁用）persona**：其 `teams[*].api_profile` 引用在落盘补丁内一并改写；工作区 JSON 文件的改写仅覆盖运行中 persona（未加载文件留待后续完善版）。
- **计量历史**：`echo-usage.jsonl` / `echo-balances.jsonl` 为 append-only 历史，按 `name` 过滤查询——**不随改名迁移**：旧名历史成为孤儿序列，面板新名卡片只显示改名后的数据（文档口径，非缺陷）。
- **外部引用**：技能文档 / 其他节点按名引用（如 `spawn_subagent` 的 `profile` 参数、`model-profiles` 技能）不会自动改写，改名后需手工同步。

### 数据流

```text
Panel 操作 (/api ...)
  → BackendCommand::UpdateApiConfig / SwitchApi / ...（经 management WS）
  → Core 的 Agent::apply_command()
    → 更新内存中的 AgentConfig
    → Agent::persist_config(&cfg)
      → toml::Value::try_from(cfg)
      → ConfigStore::patch(|root| root.insert("agent", value))
        → 读取全文件 → 修改 [agent] → 写入 .tmp → rename
```

Agent 始终使用单一全局 Trunk（每个 persona 独立一份事件日志）；各平台会话按 `session` 归属投影出各自的模型上下文（token 预算逐会话生效、turn 串行闸门也按会话独立），见 [多 Agent 与会话](./agents.md)§会话模型。

### 写入的文件位置

```text
Core 启动时 --config 指定的文件（如 config/echo-agent-core.local.toml）

ConfigStore 由 main.rs 创建一次，分发给各 persona 的 Agent 与模块实例宿主视图（都指向同一 core.toml 的 `[agent]` / `[instances.<platform>]` section）：
  let config_store = echo_config::ConfigStore::new(args.config_path());
  // 模块实例的 **persona** 写回经同一 ConfigStore（段名沿用用户已用的
  // `[adapters.<platform>.instances.<id>]` 或 `[instances.<platform>.instances.<id>]`）；
  // **端口不写回**——端口由模块自己分配并持久化到实例 state 文件
  // make_agent 内：每个 persona 共享同一个 config_store（agents_config_store.clone()），
  // 会话文件路径独立设置（JSON，见下）。
```

⚠️ **`[instances.<platform>]` 与 `[adapters.<platform>]` 是同一个字段的两个名字，但别同时写**：
读取侧 `instances_section` 同时接受两者（`serde(alias)`，去适配器化后新名是 `instances`，
`adapters` 保留兼容），而 **TOML 里同时出现两个段会让 serde 报 `duplicate field`，Core 直接起不来**。
写回时 Core 会沿用你已经在用的那个名字（`instance_deploy::instance_section_key`），所以正常
演进不会踩到；手工编辑配置时二选一。

⚠️ **会话持久化与配置持久化解耦**：`Agent::set_config_store` 只接管 TOML 配置，
不连带设置 trunk 会话路径；会话路径由 `Agent::set_session_persist_path` 单独设置
（`echo-sessions-{id}.json`）——两者绝不可同路径互写（曾因共用路径导致 TOML 解析
失败、配置保存静默丢失）。

Panel 自身不读写 Core 配置文件——所有配置操作都通过 Core 的 management
WebSocket API 下发，持久化统一在 Core 进程内完成。

### 加载期迁移（内存迁移，保存自愈）

`CoreConfig::load()` 在反序列化后做一次性修正，**不回写文件**；下次
`persist_config()`/`ConfigStore::patch` 时自然落盘。现有迁移：

| 迁移 | 触发条件 | 行为 |
| --- | --- | --- |
| `api_profiles` 按名去重 | 总是 | 保留首个同名 profile（历史上重复持久化 bug 的自愈） |
| 模型清单缺省 | `api_profiles[i].models` / `[agent].models` 不存在 | 视为空清单（`#[serde(default)]`）。空 = 还没拉过，不是错误；落盘时省略（`skip_serializing_if`），所以老配置序列化后逐字不变 |
| `command_prefix` 归一化 | 值为空 | 填 `/` |
| `ECHO_ACCESS_TOKEN` 覆盖 | 环境变量存在 **且** 该平台 `enabled` | 写入共享层 `server.access_token`（覆盖配置文件里的值） |
| `mode = "builtin"` 清空 | 该平台 `mode` 为 `builtin` | 打警告并清空 → 按 `module` 模式运行（内置路径已随实例模块化移除） |
| `[federation].listen` 是否显式 | 总是 | 额外记一个 `listen_explicit` 标记——serde 填充后分不清「缺省」与「显式同值」，两者语义不同（缺省=自动合并管理端口） |
| `api_key` 环境回退 | `agent.api_key` 为空 | 按 provider 取名（`AgentConfig::effective_api_key`）：`anthropic`/`claude` → `ANTHROPIC_API_KEY`；`deepseek` → `DEEPSEEK_API_KEY`（缺失时回退 `OPENAI_API_KEY`）；`ollama` 不取环境变量（本地模型无 key）；其余 → `OPENAI_API_KEY` |

### 不持久化的内容

以下配置只在启动时从文件读取，运行时修改不持久化：
- **`[instances.<platform>.server]` / `[instances.<platform>.trigger]`** —— 这两个段整体由**模块**读取
  （bind_address / heartbeat_interval / dm_auto_reply / group_at_reply 都在模块侧消费）；
  Core 只从共享层 `server.access_token` 取管理令牌。改这些键要重启（Core 与模块各自只在启动读）
- `[logging]`

### provider 取值

`[agent].provider` 取值：`openai` / `deepseek` / `third-party`（OpenAI 兼容，base_url 以 `/anthropic` 结尾时自动走 Messages 协议）、`anthropic` / `claude`、`kimi`（Kimi Code 订阅：Anthropic 兼容端点 `https://api.kimi.com/coding`，`x-api-key` 在 Kimi Code Console 创建，推理档位 `output_config.effort` low/high/max）、`ollama`、`openai-chatgpt`（ChatGPT Plus/Pro 订阅：凭据是 OAuth 登录态而非 api_key，先跑 `echo-agent-core login-chatgpt`；协议走 Responses API，详见 [ChatGPT 订阅接入](./chatgpt-subscription.md)）。

## 实例门控配置持久化（模块侧）

> **关键区分**：门控 / 名单 / owner 的持久化**不再写 core.toml**。它们由 QQ 模块
> 写入自己的**实例 state 文件**（`state_file`，宿主经 `Hello.config` 下发，
> 路径形如 `<配置目录>/qq-<实例>.toml`（与 core.toml 同目录，不是媒体/数据目录），段落为 `[adapters.qq]`。
>
> Core 侧只剩两类写：`[agent]`（persona 名单 / provider 等，`Agent::persist_config`）
> 与实例 persona（自动建档时写回 `[instances.<p>.instances.<id>]`）。两处用**同一个**
> `ConfigStore` 实例，靠内部 `Mutex` 串行化；模块的 state 文件是**另一个文件、
> 另一个 `ConfigStore` 实例**，因此两者不可能互相覆盖。

### 触发时机

| 操作 | 模块侧动作 |
|---|---|
| Panel 切换门控模式 | `set_gate_mode()` → 落盘 `[adapters.qq].gate.mode` |
| Panel 切白名单群 / 用户 | `update_allowlist()` → 落盘 `[adapters.qq].filter.allowlist` |
| Panel 切黑名单群 / 用户 | `update_denylist()` → 落盘 `[adapters.qq].filter.denylist` |
| Panel 设 owner | `set_owner()` → 落盘 `[adapters.qq].owner_qq` |

（`command_prefix` 字段仍在模块配置里，但**当前无消费方**——Core 侧的平台消息命令随「出站面收窄」删除，模块也未实现命令解析。）

### 数据流

```text
Panel 操作（实例弹层）
  → BackendCommand::InvokeInstanceOp { instance, method, payload }
      （method = set_gate_mode / update_allowlist / update_denylist / set_owner …）
  → 命令泵 → `agent-module-tools::instance_commands`（按 instance 实例名寻址）
    → 进程外模块经 Invoke("<instance>:custom", {method, payload}) 转发
      → 模块更新内存中的 runtime 字段 + 重建过滤管道（立即生效）
      → 模块 ConfigStore::patch(|root| { 在 root["adapters"]["qq"] 下写 gate/filter/owner })
        → 读取 state 文件 → 修改 → 写入 .tmp → rename（原子）
      → 模块回推 report_ui_state（管理面快照 → InstanceState 事件）
```

### 写入的 section（实例 state 文件，**不是** core.toml）

```toml
# <数据目录>/qq-<实例>.toml
[adapters.qq.gate]
mode = "allowlist"  # "none" | "allowlist" | "denylist"

[adapters.qq.filter.allowlist]
user_ids = ["123456"]
group_ids = ["111222"]

[adapters.qq.filter.denylist]
user_ids = []
group_ids = []

[adapters.qq]
owner_qq = 1828980067

[deploy]
ports = { reverse_ws = 3131, onebot_http = 3000, webui = 6099 }
```

**回灌**：`configure()` 里 state 文件的 `[adapters.qq]` 覆盖宿主下发的基线
（`apply_persisted_state`）——崩溃重启不得回退到默认值（安全相关）；
`[deploy].ports` 由 `deploy` 模块读取，用于跨重启稳定端口。

### 线程安全

- 模块侧运行时字段（门控 / 名单 / owner）由 `StdMutex` 保护
- 落盘时锁 `config_store`（模块自己那个 `ConfigStore` 的内部 Mutex），**不阻塞消息处理**
- `ConfigStore` 的 Mutex 是 `std::sync::Mutex`（非 tokio），一次 patch 持锁时间仅限文件 I/O
- Core 与模块的 `ConfigStore` 是**两个实例、两个文件**，不存在跨进程锁竞争

### 不持久化的内容（模块侧）

- `rebuild_filter_pipeline()` 不触发持久化（只重建管道，不修改配置）
- `get_filter_config()` 只读不写

## 原子写入

两个持久化路径都使用相同的原子写入模式：

```text
1. 读取当前文件内容
2. 在内存中修改目标 section
3. 写入 {path}.tmp（临时文件）
4. std::fs::rename({path}.tmp, {path})（原子替换）
```

`rename` 在同一文件系统上是原子操作（POSIX 保证），因此：
- 写入中途崩溃 → tmp 文件残留，原文件完整无损
- 不会出现"文件写一半"的损坏状态

## Session 持久化

会话（消息历史）的持久化由 `TrunkStore` 管理，与上述配置持久化是独立子系统——格式、保存触发与加载恢复机制见 [会话记忆](./memory.md)。文件层面：每 persona 独立 `~/.config/echo-agent-core/echo-sessions-{id}.json`（严禁合并）——旧默认专用的 `echo-sessions.json` 仅当存在 `default` 人格时于首次启动自动改名迁移，配置里没有 `default` 时旧文件保持原样不动；v5 及更旧格式加载时自动迁移（无归属事件按 hook 内容归因：QQ 私聊/群/backend 推导 + 粘滞继承 + 兜底本地会话，下次保存写回 v6；v1-v4 旧格式先经事件化迁移再归因）。

**预算配置与窗口状态分开**：`core.toml` 的 `[agent.context]` 可配置按路由的输入、输出和共享窗口限制。主循环默认每步强制检查预算；旧 `budget_mode` 只为读取旧配置保留，不能切回关闭或仅观测模式。`tool_result_folding` 默认开启，仅对可回读且符合条件的结果尝试折叠，关闭折叠不关闭预算。示例见[会话记忆](./memory.md)「主循环请求预算」。

手动和自动精简的工作窗口状态、工具结果引用只在进程内有效，不写入会话文件。精简不改写事件，也不产生摘要或 `precompact` 快照。已有 `Compaction` 摘要和旧归档格式永久兼容可读；显式归档仍将整份人格快照写入会话文件旁的 `archives/`，按原规则轮转，只清空指定会话。

工作区会话（`echo-agent.workspace` 模块）独立持久化于
`~/.config/echo-agent-core/echo-workspaces-{id}.json`（每 persona 一份；
`{active, active_conversation, sessions[]}` 文档，任何变更即时原子写回）——与配置 TOML、会话
**所有激活来源（面板/工具 `use`）都必须广播 `WorkspaceSessions`**。

## API 指标数据（余额 / 用量）

余额与 token 用量由 Core 本地积累为**只增不改的 JSONL 时间序列**（与 core.toml
同目录）——面板「余额与用量」图表的唯一数据源（DeepSeek 无账单/历史 API，
图表必须本地积累）：

```text
~/.config/echo-agent-core/echo-balances.jsonl   # 余额快照：{ts_ms, name, currency, total, granted, topped_up}
~/.config/echo-agent-core/echo-usage.jsonl      # 每次 LLM 调用：{ts_ms, name, model, prompt_tokens, completion_tokens, cache_hit_tokens}
```

- **记录来源**：① 余额——周期任务 `[agent].balance_snapshot_secs`（默认 600s /
  10 分钟；0 = 关闭；下限 30s，启动即采首条）+ 手动「查余额」成功；② 用量——
  **计量 provider 装饰器**（`llm::wrap_metering`，与脱敏装饰器同一装配点，
  覆盖 turn 循环（agent-module-loop）/ 等待回复 / 子代理的 LLM 出口，
  记录成功后 `usage`）。
- **归属命名**：`name` 与 `QueryApiBalance` 同命名空间——空 = 顶层默认配置，
  否则 profile 名（provider 构建时快照 `active_api` / persona 引用名；模型名取
  每次请求 `request.model`，模型切换即时生效）。
- **保留与剪枝**：余额保留 30 天、用量 90 天（每 512 次追加触发一次过期行
  重写剪枝）；**面板读取窗口 = 近 7 天**。文件删除即重置图表（无其他副作用）。
- **费用估算**：`[[agent.pricing]]` 定价表——**注意是数组表头（双括号）**，字段类型是
  `Vec<ModelPrice>`；写成单表头 `[agent.pricing]` 会因 `invalid type: map, expected a
  sequence` 导致启动失败（缺省 = 内置 DeepSeek 公开价 +
  Kimi k3（约 ¥12/¥32 每百万 + 缓存命中 ¥2/M——查证官方定价页，
  k3 的 4.5M tokens 此前零估算）；长度前缀匹配模型名、区分高峰/空闲时段；
  含 `offpeak_*` 档位豁免）。价格可随配置覆盖或清空（`pricing = []` = 禁用
  估算）。估算由 Core 在 `QueryApiMetrics` 响应时现算（`est_cost` 字段），
  不落盘；缓存命中按命中价三段计价（未配置命中价的模型回退未命中价）。
- **token 口径（归一）**：`prompt_tokens` = **总输入**（含缓存），
  `cache_hit_tokens` 为其子集。Anthropic 协议端点（原生 / DeepSeek / Kimi
  兼容）的原始 `input_tokens` **不含**缓存读取/写入（实测：同前缀
  复调 input 234 + cache_read 128 = 首调 input 362）——provider 侧已把三者
  求和归一（`agent_module_provider_llm::providers::anthropic::normalize_usage`）；旧 JSONL 行中
  「命中数 > prompt」的行是修复前口径（prompt=未命中），`usage_slices`
  读取时归一补全。展示与估价统一按此口径（此前注释「input_tokens 包含
  命中」与实测相反，已按实测口径更正）。
- **协议**：`QueryApiMetrics{name}`（空 = 默认 + 全部 profile）→ `ApiMetrics`
  事件（`entries: [{name, balance[], usage[], cost_currency}]`；`usage` 按
  小时 × 模型聚合）。实现：`agent-module-provider-llm` 的 `metrics.rs`（存储/剪枝/定价；`agent-module-loop/src/metrics.rs` 只留 re-export）+
  `agent/api_admin.rs`（查询响应 / 周期任务）。

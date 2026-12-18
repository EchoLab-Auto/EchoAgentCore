---
prodoc: true
id: settings-modules
title: "设置 · 模块"
x: 1248
y: 5544
---

# 设置 · 模块

> **定位**：模块工作台——在哪个 Core 上管理（管理节点）、实现在不在 Core 进程内（内部 / 外部）、它门控了什么（门控语义），以及受保护模块与包规模统计。工作台骨架见[设置视图](./settings.md)「资源工作区通用契约」。读者：维护模块相关界面的开发者；相关：[模块化设计](../modules/modules.md)（模块模型与 Package）、[设置 · 工具](./settings-tools.md) / [设置 · 技能](./settings-skills.md)（成员条目）。

## 管理节点

模块工作台回答三件事：在哪个 Core 上管理、这条模块的实现在不在 Core 进程内、它门控了什么——第一个决定列表内容，第二个是默认分组维度，第三个是可切换的语义维度。

- **管理节点**（筛选栏首项，`NeumorphismSelect`，`aria-label="管理节点"`）：选项 = 已接入上游名 ∪ 人格归属 core ∪ `state.modulesByCore` 的键 ∪ `activeRegion`（`moduleCoreOptions`），标签经 `state.ts::regionLabel`（区域显示名，缺失回落节点 id）；切换即清空选中并定向 `RequestModulesList`（带目标 core）
- **显示的 = 请求的 = 修改的**：列表、筛选计数、副标题统计和 `RestartModule` 的目标 Core 统一取 `moduleCoreEffective`。
- **按节点归档的清单**（`state.modulesByCore` / `moduleCatalog`）：各节点回推的模块按上游名归档（中继不加信封的单上游场景键为空串）；`moduleCatalog` 的取数顺位 = 显式选定 / `activeRegion` 的归档 → **唯一来源**（键对不上但只有一份数据）→ `state.modules`（管理目标兼容视图）；多来源且该节点尚未回推时给空列表，**绝不回退**（否则串显别个节点）

## 分组维度

- **分组维度**（`MODULE_GROUP_OPTIONS` 分段控件）：`按仓库（内部 / 外部）`（默认）/ `按门控语义` / `按 kind` / `平铺`
- **内部 / 外部按仓库归属判定**（`moduleBucket`，2026-12 改口径）：读 Core 下发的 `ModuleInfo.repo_origin`——`self`（本仓 EchoAgentCore：编译进 Core 的模块 + 本仓 stdio 模块 `echo-agent.mcp`）→ **内部模块**；`external`（独立仓：git 依赖编入的 workspace / prodoc / subagent、EchoAgentPanel 仓的 `panel.web`、平台实例、其余 stdio 条目）→ **外部模块**。旧 Core 无 `repo_origin`（空串）时回落 `tag`（`inner` / `outside`）；两者都没有 → `未标注` 组。与 `runtime`（实现在不在本进程）/ `builtin`（manifest 是否编译进本二进制）正交，分组不再按 runtime 推
- **组头提示**：内部组 = 「本仓代码（EchoAgentCore）：编译进 Core 的模块 + 本仓 stdio 模块（echo-agent.mcp）」；外部组 = 「仓库外（独立仓）：git 依赖编入的 workspace / prodoc / subagent、Panel 仓模块、平台实例、其余 stdio 条目」；未标注组 = 「旧版 Core 未下发 repo_origin / tag 字段（升级 Core 后归位）」

**门控语义分组**（`moduleSemantic`；把影响面最大的组提到最上并带组头提示）：

| 分组 | 成员判定 | 组头提示 |
|---|---|---|
| 包维度门控 | Core 下发 `ModuleInfo.gating === "persona"`（`kind ∈ {tool, skill, instance}`） | 禁用 = 该 persona 下其包内全部工具/技能不可见（`enabled_modules` 白名单） |
| 进程级（只读展示） | `gating === "process"` 且 `kind ∈ {management, interaction}` | 恒定生效、勾不动；显示成置灰项 + 「· 进程级」标签，避免"这能力不存在"的误读 |
| 平台通道 | `kind ∈ {instance, management}` | 平台连接与管理通道；管理面禁用会切断 Panel 通信（受保护） |
| 模式模块（互斥） | `kind === 'loop'` | 循环驱动是进程级运行能力，不能靠人格白名单切换 |
| 其它 | 其余（如 provider.llm） | — |

## 行卡与受保护模块

- **行卡标记**：`独立进程`（`moduleIsSubprocess`，与外部组等价）· 包规模徽标（`N 工具 · M 技能`，经 `moduleMembers` → `packageMembers` 从 `state.modules` 与 `state.tools`/`state.skills` 反查——这两份是单份状态、只随管理目标节点更新，故切到非管理目标节点时徽标仍按管理目标口径统计）· `🔒 受保护`（management.panel，**行内渲染锁标记而不给开关**）· `模式`（loop.*）
- **状态筛选**：全部、就绪、未确认、失败；状态计数来自当前节点的同一份模块清单。
- **没有逐条的在线启停命令**（没有 `ToggleModule`）：启停一个条目 = 改 `modules.toml` 的启用位 + 点「重载模块配置」（`ReloadModules`，运行期对账，不重启 Core）；人格白名单是能力授权，不是模块进程开关。
- **运行态证据**：外部进程 `ready` 表示就绪；`pending` / `draining` / `stopped` 表示未就绪。`error` 或 `failed` 显示失败；缺少运行态只表示未观测。Core 不下发禁用条目，但条目出现也不证明挂载成功。
- **操作回执**：`ModuleOpResult { id, op, ok, message }` 区分重启是否成功。
- **重启**：`RestartModule` 不改变启用配置。进程内重启为重新挂载；静态外部条目要求 `ready`，走热替换。管理入口受保护，不允许在线重启。
- **排障**：静态外部条目在未就绪时不能热替换；改好配置后点「重载模块配置」（`ReloadModules`）——对账会重试启动失败的条目（不必重启 Core）。
- **重载模块配置**（`ReloadModules`，模块页筛选栏右侧的按钮）：重读 `modules.toml` 并与当前模块集对账——新增的起、删掉的停、只改 `config` 的热替换、改启动形态的停旧起新；Core 回一条 `Notice` 并重发 `ModulesList`（清单随之刷新）。配置写错时现状不动。

## 详情分区

1. **这个模块带来什么**：包内**工具 / 技能 chips，点击跳转到对应分类并选中**
2. **被谁使用**：`enabled_modules` 白名单反查（「已启用」/「未列入白名单」）
3. **卸载 / 重启影响**：按门控语义展示；管理入口会切断当前连接，不能在线重启
4. **技术信息**（**折叠**）：承载 ID / Package / kind·版本 / Entry / **运行形态** / Author / **配置来源**（`config_origin`：`modules.toml` 或 `base.toml · layer 0`；空 = 配置未声明，即编译内置的缺省行为）

头部左侧是语义标签（`MODULE_SEMANTIC_LABELS`），外部模块另加 `外部模块 · 独立进程` 标签。`MODULE_KIND_LABELS.loop` 为「循环驱动」（全站统一的中文 kind 名）。

## 协议契约

`ModuleInfo.runtime`（`in_process` / `subprocess`，缺失 = 进程内）与 `ModuleInfo.builtin`（manifest 是否编译进 Core，缺失按 `true` 兼容）均由 Core 回推、彼此正交；来源分组（`moduleSource`）与运行形态标签（`moduleRuntimeLabel`，`MODULE_RUNTIME_LABELS`：独立进程 / 进程内）同源于这两个字段，Panel 不做推断性改写。

`ModuleInfo.repo_origin`（`self` = 本仓 EchoAgentCore；`external` = 仓库外／独立仓；旧 Core 缺省空串）是**代码归属**维度，面板用 `moduleOrigin` 单独呈现（2026-12 改口径——此前读 `builtin`，把本仓的 `echo-agent.mcp` 也标成了外部来源）：`external` → 行卡「外部来源」徽标 + 技术信息「来源：外部来源」；`self` → 技术信息「来源：本仓」（行卡不出徽标，默认情况不占视觉）；旧 Core 空串 → 回落 `builtin` 判据（`false` → 外部来源）。判据由 Core 的 `agent-module-host::repo_origin` 出：仓库外 = git 依赖编入的 workspace / prodoc / subagent、EchoAgentPanel 仓的 `panel.web`、平台实例（`echo-agent.instance.*`）与其余 `modules.toml` stdio 条目（checklist 等）；其余编译内置 + 本仓 stdio（`echo-agent.mcp`）算本仓。与 `builtin` / `runtime` / `tag` 正交：`echo-agent.mcp` 是 `builtin = false`、`runtime = subprocess`、`tag = outside`，但 `repo_origin = self`（本仓 `source/modules/agent-module-mcp`）——不再被标成外部来源。

三个较新的可选字段（旧 Core 不发 → 空值，面板降级但不报错）：

| 字段 | 含义 | 面板落点 |
| --- | --- | --- |
| `error` | 挂载失败原因（`ModuleDescriptor::error`） | 行卡「失败」徽标 + 详情失败块 |
| `config_origin` | 声明该模块的配置层（来自 Core 的分层合成，与 `dump-config` 同源） | 技术信息「配置来源」 |
| `state` / `restarts` / `generation` | 子进程运行态（空 = 未观测） | 行卡异常态徽标 + 技术信息「运行态」行 |
| `source_path` / `command` / `args` / `env_keys` | 定义文件与启动方式（env 只给键名） | 技术信息「定义文件 / 启动命令 / 环境变量」 |
| — | `RestartModule { id }` 命令（**写命令**，不进可广播只读清单） | 行内图标按钮 / 详情按钮 |
| — | `ReloadModules` 命令（同上，宿主保留命令） | 模块页筛选栏「重载模块配置」按钮 |
| — | `ModuleOpResult { id, op, ok, message }` 事件（操作回执） | toast（success / error 分流） |

## 交叉跳转

`jumpToCategory`：模块详情成员 chip → 工具 / 技能分类并选中该条目；工具详情「所属包」按钮 → 模块分类并选中该模块——把「包 ⇄ 工具/技能」三层关系做成双向可点链路。包规模徽标与成员 chip 的成员名单取自 `state.tools` / `state.skills`（管理目标视图），切到非管理目标的节点时仍按管理目标统计。

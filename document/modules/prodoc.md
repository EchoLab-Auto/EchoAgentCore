---
prodoc: true
id: prodoc
title: "ProDoc 文档群模块"
x: 948
y: 2016
---

# ProDoc 文档群模块

> **定位**：`echo-agent.prodoc` **这个模块本身**——它负责把一棵 Markdown 目录读成文档图所需的文件映射，交给 Panel 的画布渲染。渲染、布局、搜索在浏览器里（ProDoc 的 `DocGraphViewer`），**读盘在 Core**。读者：要把文档群接进面板、或排查「文档图画布空白 / 少节点」的开发者。

## 为什么读盘在**模块**里（迁出后）

ProDoc 原本是独立 CLI（`echo-prodoc view ./document`），自带一个 Vite dev server 负责三件事：读盘成 `files` 映射、写盘（带冲突合并）、热更新推送。嵌进宿主时这三件事必须换通道。

> **2026-11 更正**：本节曾写「**读盘归 Core**」——那是迁出前的边界。模块独立成
> 仓（见下「身份」）之后，读盘、沙箱、写盘、检查**全部**在本模块里，Core 只
> 做通用接线。下表是当前归属：

边界理由：Panel 是独立进程，没有文件系统权限模型，也不该为了"看个文档"去开一个文件接口。文档根由配置给出，读写都在**拥有这个能力的模块**里完成——迁出 Core 之后就是 ProDoc 自己的 crate，Core 不再碰这块文件系统。

| 环节 | 位置 |
|---|---|
| 扫描目录 → `相对路径 → 原文` | 本模块（`bundle.rs`） |
| 路径沙箱（根内 / `.md` / 父目录 realpath） | 本模块（`paths.rs`） |
| 渲染文档图、布局、搜索、编辑 | 浏览器（`DocGraphViewer`） |
| 面板事件投递 | 宿主（`BackendEvent::ModuleEvent` 透传） |

## 身份

2026-11 迁出 Core 为独立仓库（与 `agent-module-workspace` / `agent-module-subagent`
同形）：命令域、扫描、沙箱、检查与 Panel 扩展全在那一边，Core 只留通用接线
（依赖 + `push_module` + `expected_ids`）。迁出后 Core 不再编译这块业务代码。

| 项 | 值 |
|---|---|
| 模块 id | `echo-agent.prodoc` |
| kind | `tool`（persona 白名单参与） |
| 名称 / 路由 | 「ProDoc 文档群」/ `prodoc` |
| 实现位置 | **独立仓** `EchoLab-Auto/agent-module-prodoc`（Core 以 git 依赖引入） |

## 上限：与 CLI 唯一的刻意差异（扫描侧）

| 项 | CLI（`server.ts`） | 本模块 |
|---|---|---|
| 单文件 | 无上限 | 1 MB |
| 篇数 | 无上限 | 2000 |
| 总量 | 无上限 | 32 MB |
| 跳过目录 | 5 个固定名 | 同 5 个（`node_modules` `.git` `.cache` `dist` `build`）+ `target` + 隐藏目录 |

CLI 是一次性页面加载，超量顶多慢；本模块走 WS 推送，一个几千文件的目录能瞬间生成几十 MB 的事件消息，把面板的模块事件环形缓冲（200 条）撑爆。

超限**明确报错并列出被跳过的文件**（`Bundle.skipped`），绝不静默截断——截断的文档图会缺节点，而作者看不出是"被截了"还是"本来就没写"。

## 事件协议

模块发 `prodoc.bundle`（快照）与 `prodoc.error`（失败）。宿主不认识这两个名字，于是原样包成 `BackendEvent::ModuleEvent` 推给面板，扩展在 `state.moduleEvents` 里按名字取。

这条路**不需要**给线协议加变体，也就不需要改 Panel 的类型定义——是"模块事件通道"这个既有通用能力的正当用法。

| 事件 | 载荷 |
|---|---|
| `prodoc.bundle` | `{ team_id, root, files, skipped, stats }` |
| `prodoc.error` | `{ team_id, root, error }` |

命令只回执统计（`{root, documents, bytes, truncated}`），内容走事件：一份快照可能几百 KB，塞进命令回执会和面板的轮询/重放逻辑缠在一起。

## 命令域

| 命令 | 语义 | 只读 |
|---|---|---|
| `RequestProDocBundle` | 扫描文档根并推快照 | 是 |
| `BrowseProDocDirs` | 目录选择器逐层浏览（只列子目录） | 是 |
| `ProDocRoots` | **发现的**文档群列表（+ 生效上限） | 是 |
| `ReadProDocFile` | 读单文件原文（冲突对照 / 合并基准） | 是 |
| `SaveProDocFile` | 保存单文件（带 `base` 冲突检测，原子写） | 否 |
| `DeleteProDocFile` | 删除单文件（`base` 不匹配则取消） | 否 |
| `ProDocCheck` | 文档图检查（断链 / 自连 / 重复 id / 环 / 孤立…） | 是 |

`ReadProDocFile` / `ProDocCheck` 在 `PANEL_READONLY_COMMANDS` 里，`Save`/`Delete` **不在**——只读面板能看不能改。

## 文档群怎么被识别（2026-11）

判据是**参数区里的 `prodoc: true`**，不是"目录里有 `.md`"：

```yaml
---
prodoc: true
id: project
title: 项目总览
---
```

不用"含 `.md`"的原因很直接：任何仓库根都有 `README.md`，用它判会把每个仓库都画成一张散点图。也不用复用 `package`——那个字段在 `SKILL.md` 里已被占用（"这个 skill 属于哪个模块"），prodoc 自己的 skills 目录里就有一篇 `package: echo-agent.prodoc`，以它为判据会误判。

标记与检查器的 `no-frame` 判定共用 `check::parse_frame`，两侧不会出现"一个认为有参数区、另一个认为没有"的错位。值只认 `true`（含引号、大小写不敏感），`false` / 空值 / 其它字符串都不算。

## 配置

```toml
[module.config]
# 发现范围（绝对路径）。模块在这些树下递归找带 `prodoc: true` 的目录。
roots = ["/home/me/docs", "/srv/wiki"]
# 是否要求标记才能打开（默认 true）。关掉即恢复"任何含 .md 的目录都能打开"。
require_marker = true
# 发现时的递归层数上限（默认 4）。
discover_depth = 4
max_file_bytes = 1048576
max_files = 2000
max_total_bytes = 33554432
```

`roots` 同时是**沙箱边界**：两者必须是同一份列表——范围比沙箱宽会列出点不开的项，沙箱比范围宽又能用别的路径绕开识别。`roots` 刻意不用"任意绝对路径"，那等于给面板开一个读全盘 `.md` 的口子。

### 发现的三条规则

- **命中即止**：一个目录自己带标记就不再下探。文档群是嵌套的（`<repo>/document/{core,modules,...}`），不剪枝会把同一个群报成十几个根。
- **realpath 去重 + 深度上限**：符号链接成环或两个 root 互相包含都不重复报；深挖只在大仓库上白跑。
- **探头只读前 8 KB、最多 50 篇**：参数区总在文件最前面，为一个布尔判断读完整篇没有意义。

### 未声明即拒绝

`RequestProDocBundle` 与 `ProDocCheck` 都过标记校验。只加在打开路径上不够——`ProDocCheck` 同样读整棵目录，不加它就是一个"读任意 `.md`"的旁路。`require_marker = false` 是迁移期的逃生口。

## 写盘：冲突合并为什么在前端

保存走的是与 CLI **逐条对齐**的语义（`write.rs`）：

- `base` 缺省 = 无条件覆盖（新建文件走这条）；带 `base` 时整篇**内容全等**比对，不引入版本号 / mtime / hash；
- 提交内容与磁盘已一致 → 幂等成功（网络重试不会变成冲突）；
- 磁盘变了 → 冲突，**不写盘**，回执带 `disk`（磁盘当前内容）；
- 带 `base` 但文件已被删 → 冲突且不重建（重建等于撤销别人的删除）；
- 删除同理：`base` 不匹配即取消删除，删除**不做合并**；
- 写盘用同目录临时文件 + `rename`（直接 `write` 在中断时会把参数区截断，下次扫描就会把它当成无参数区的文件、节点 id 从文件名推断，连线全断）。

冲突后的合并**留在前端**：CLI 用的是 `prodoc-core/merge.ts` 的 265 行 hunk 级 diff3，在 Rust 里复刻必然与它语义分叉，结果是"面板说合并成功、命令行说冲突"。所以前端拿到 `disk` 后跑 vendored 的同一份 `merge3`，干净就以 `base = disk` 重发一次；有重叠才报冲突块数交给用户。两次往返换来两端行为一致，是刻意的取舍。

## 文档图检查（`mcp__prodoc__prodoc_check` 工具 / `ProDocCheck` 命令）

检查在 Rust 里重新实现了一遍**图结构**那部分（`check.rs`），因为 agent 不能起一个
Node 进程去跑 CLI。复刻就有分叉风险，所以：

1. **边界是刻意划的**——本模块覆盖断链 / 自连 / 重复 id / 环 / 孤立 / 空正文 /
   超长 / 缺参数区 / 单轴坐标；group 相关两项（多 group 声明 / 显式几何冲突）不
   覆盖，那是纯布局外观问题。需要那两项请跑 CLI。
2. **对照过 CLI**：`tests/cli_parity.rs` 留了一个手动跑的对照入口（`#[ignore]`，
   需要 `PRODOC_FIXTURE`），文件头记录了 2026-11 的实测结果——10 篇文档 / 6 条
   连线 / 3 个错误 / 7 条警告，两边逐项一致。

模型侧入口是 **MCP 工具 `mcp__prodoc__prodoc_check`**：Core 的 `echo-agent.mcp` 客户端模块
按 `modules.toml` 里 `name = "prodoc"` 的 server 拉起 `agent-module-prodoc --mcp`（`--config`
指向同一份 `modules.toml`，白名单复用本模块的 `roots`），工具名是 `mcp__<server>__<tool>`。
server 内直接调模块的 `ProDocCheck` 命令（参数声明与命令侧校验共用 `tool_schema`）。面板侧
是画布工具栏的「检查」按钮，报告按错误 / 警告 / 提示分组展示。
（此前那份宿主转发壳 `agent-module-loop` 的 `agent/prodoc_tool.rs` 已删除。）

## 在对话里指路：定位链接（`mcp__prodoc__prodoc_docs` 工具 / `ProDocDocs` 命令）

agent 想让用户"去看某一篇文档"时，不必只报路径——`mcp__prodoc__prodoc_docs` 取一条链接，用户点一下
就从聊天跳到面板的「文档」视图，那篇的框在画布上居中高亮。

```text
#prodoc/<percent-encoded 根>/<相对路径>.md      带根
#prodoc/<相对路径>.md                          不带根（用当前打开的根）
```

形状由两个约束夹出来：**以 `.md` 结尾**（否则渲染器不拦，走了浏览器默认行为）、
**以 `#` 开头**（DOMPurify 的 URI 白名单只放行 `http(s)` / `mailto` / 相对 / `#`，自定义协议
的 href 会被整条删掉——元素还在、点了没反应、日志里一片安静）。两者交集只有一种写法。

工具的职责只有两条：**替模型拼 href**（拼错的表现是用户点了没反应，且没有痕迹），
**生成前校验那篇真的存在**（同样的判断留给浏览器时，用户已经点过了；找不到给相近候选）。

规则在模块 `links.rs`（生成）与面板扩展 `link-intent.ts`（解析）各写了一遍，两侧用同一批
用例对照——漂移的症状是"链接生成了，点进来定位不到"。

链路的另两段在别处：点击由 Panel 的 `linkAction` 钩子接住（壳的通用问句，见 Panel 仓
`docs/ui-extensions.md`），画布定位靠模块仓的渲染器补丁 `2026-12-focus-node`。模块仓那侧
有完整一篇：
[定位链接与跳转](https://github.com/EchoLab-Auto/agent-module-prodoc/blob/main/document/links.md)。

## 尚未实现

- **热更新推送**：CLI 用 Vite watcher 把整份 `files` 推给页面，本模块没有文件监听——面板靠手动「刷新」重拉快照。加监听要引 `notify` 依赖并处理去抖/单飞，属后续。
- **组件侧的磁盘对照**：`DocGraphViewer` 的冲突面板硬编码 `fetch('/__prodoc_api/raw')` 读磁盘原文，面板里没有这个端点，所以"磁盘一侧"是空的（不影响保存与合并；"采用我的版本"仍按强制覆盖走）。补齐要给组件加 `readHandler` prop，属上游改动。

<!-- 自动生成：服务与命令 开始（刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`） -->

## 服务与命令

本节由测试从真实模块目录生成（`Module::manifest()` + `Module::handled_commands()`），手改会被覆盖。

| 模块 | 提供 | 硬依赖 | 软依赖 | 认领的管理面命令 |
| --- | --- | --- | --- | --- |
| `echo-agent.prodoc` | — | — | `echo-agent.host.skill_registrar` | `BrowseProDocDirs`、`DeleteProDocFile`、`ProDocCheck`、`ProDocDocs`、`ProDocRoots`、`ReadProDocFile`、`RequestProDocBundle`、`SaveProDocFile` |

> 空（`—`）= 这一栏没有内容。**服务键**是 `Ctx` 服务表的字符串键（不是模块 id）：硬依赖缺失 = 拒绝挂载，软依赖缺失 = 照常挂载但那一半能力不接线。**命令**是管理面 WebSocket 的 `BackendCommand` 变体名。

`RequestModulesList` / `RestartModule` 是**宿主自管**命令（`HOST_RESERVED_COMMANDS`）：查询与重启模块的能力不能交给被管理的一方，所以它们不出现在任何模块的行里。两者由 `agent-module-loop` 的 `ModuleAdminHost`（`process_commands`）在**命令泵最前面**处理——没有 `team_id`、不读人格状态，也不经过任何 `Agent::apply_command` 分支；数据来源是 `agent-module-host` 的 `ModuleHost::modules_list()` / `restart_module()`。

<!-- 自动生成：服务与命令 结束 -->

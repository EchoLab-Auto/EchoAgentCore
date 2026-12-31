---
prodoc: true
id: module-authoring
title: "模块开发指南"
x: 948
y: 4200
link: ["module-inprocess | 进程内模块"]
---

# 模块开发指南（进程外）

> **定位**：本指南面向**模块作者**，讲**进程外模块**（独立进程 + 帧协议）的开发——`modules.toml` 装载、协议约定、能力贡献、实例模块与本地验证。**进程内模块**（一个 crate 编进 Core）另见 [进程内模块](./module-inprocess.md)（先看那一篇的判据表再选路）。读者：模块作者与 Core 宿主侧维护者。内置模块清单与能力开关见 [模块化设计](./modules.md)。

> **状态**：协议冻结、宿主（inproc/stdio）、模块 SDK、`modules.toml` 装载**全部可用**，工具与实例贡献端到端跑通，安全限额已落地（`[module.limits]` + 入站频率限额 + 可逆停止），**热替换仍在推进**。
>
> **能力（工具 / 技能）**：进程外模块在 `Register` 帧里上报 `echo-agent.capability`（宿主拉取）；进程内模块在自己的 `mount` 里交工具集与技能正文（见[进程内模块](./module-inprocess.md)「交能力」）。两条路共用一份声明（`echo_defs::capability`）。

> **框架在哪**：`echo-module` / `echo-module-api` / `echo-module-host` / `echo-module-loader` /
> `echo-module-sdk` / `echo-context` 六件套住在**独立仓库**
> [echo-fabric-arch](https://github.com/EchoLab-Auto/echo-fabric-arch)，**不在本仓**。
> Core 使用 git tag 固定框架版本。请以根 `Cargo.toml` 的 `[workspace.dependencies]` 中各框架依赖的 `git` 与 `tag` 为准，
> 所以在本仓搜不到 `echo_module_sdk` 的源码——要读实现或改框架去那个仓。
> 本仓 `source/modules/` 下是 Core 组合根、领域库与模块实现。

## 五分钟上手

新建独立示例 crate `echo-module-demo`（依赖 `echo-module-sdk`、`serde_json` 和启用 `macros`、`rt-multi-thread` 的 `tokio`），实现 `ModuleHandler` 并交给 `serve_stdio`：

```rust
use echo_module_sdk::{
    async_trait, serve_stdio, InvokeOutcome, InvokeRequest, ModuleHandler,
};
use echo_module_sdk::echo_module_api::Contribution;
use serde_json::json;

struct MyModule;

#[async_trait]
impl ModuleHandler for MyModule {
    fn contributions(&self) -> Vec<Contribution> {
        vec![Contribution::Custom {
            kind: "echo-agent.capability".into(),
            name: "hello".into(),
            payload: json!({"capabilities": [{
                "capability": "tool",
                "name": "hello",
                "description": "示例工具：回显问候",
                "parameters": {
                    "type": "object",
                    "properties": { "name": {"type": "string"} },
                    "required": ["name"]
                },
                "category": "module",
                "package": "my-module",
                "visible_reply": false
            }]}),
        }]
    }

    async fn invoke(&self, req: InvokeRequest) -> InvokeOutcome {
        match req.contribution.as_str() {
            "hello" => InvokeOutcome::Ok {
                text: format!("你好，{}", req.payload["name"].as_str().unwrap_or("世界")),
                images: vec![],
                // 结构化返回（工具面消费者可忽略）；`text` 是模型可见文本
                result: json!(null),
            },
            other => InvokeOutcome::Error {
                code: "unknown_contribution".into(),
                message: format!("未知工具: {other}"),
            },
        }
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = serve_stdio(MyModule).await {
        eprintln!("module exited: {e}");
        std::process::exit(1);
    }
}
```

要点：

- **帧只走 stdout**；模块自身的日志请走 stderr（宿主会逐行转发到自己的日志，带模块前缀）。
- 模块 id 用环境变量 `ECHO_MODULE_ID` 覆盖（缺省 `stdio-module`）；与 `modules.toml` 的条目 id 一致最省事。
- `contributions()` 在握手时**全量上报**（`Register` 为整体替换语义）。

## 装载：`modules.toml`

Core 在 `core.toml` 同目录读取 `modules.toml`。文件缺失时没有来自该文件的挂载配置；这不等于关闭所有外部仓模块（见下文「同一个文件也管内置模块」）。
配置分三层组合，按 id 定位、整行替换：

```toml
# modules.toml —— 入口（profile）
[profile]
name = "default"
bundles = ["bundles/base"]   # 相对本文件目录，按序叠加
patches = ["local.patch"]    # 之后按序叠加

# 行内条目（最后应用；等价于末端 patch 的 insert）
[[module]]
id = "example"                        # 唯一 id（= 模块实例 id，握手比对）
kind = "stdio"                        # builtin | stdio | dylib | wasm
                                      # 当前可用：stdio 子进程 + builtin 内置行；dylib / wasm 未实现
name = "echo-module-demo"            # 说明性名称（stdio 下 command 才是真实路径）
command = "/home/me/.local/libexec/echo-agent-core/modules/echo-module-demo/echo-module-demo"
args = ["--stdio"]                    # 可选
env = { MY_MODE = "prod" }            # 可选（宿主环境默认不继承，仅透传 PATH）
enabled = true                        # 可选，缺省 true
requires = []                         # 可选：依赖的其它条目 id（拓扑排序）
[module.config]                       # 可选：原样进 Hello.config
mode = "fast"
```

组合语义：先按序应用每个 bundle，再按序应用每个 patch，最后应用行内条目；
已存在 id 的行会被**整体替换**（不做字段级合并）——patch 里只需重述要保留的字段。

校验：`kind=stdio` 必须有 `command`；`requires` 必须可解析；环依赖报可读错误。

**安装目录约定**（install.sh 建目录并安装，update.sh 同步刷新 + 回滚）：

```text
~/.local/libexec/echo-agent-core/modules/<包名>/<二进制>
```

- 目录名 = **Cargo 包名**（不是运行期模块 id——id 写在二进制里的 manifest 中，安装器静态读不到）；二进制名与包名一致。
- 随框架一同安装的模块集合由 `scripts/install.sh` 的 `MODULE_BINARIES` 决定（例如 `agent-module-mcp`），`update.sh` 用同一张表同步升级——**两者必须一致**，由 `source/modules/core/tests/install_script_flag.rs` 守护（同时比对「仓库里 `[[bin]] path = "src/main.rs"` 的模块 crate」）。
- 自更新的模块替换是**版本化**的：旧二进制留成 `<二进制>.rollback`，任何后续步骤失败（含健康检查）都会把全部模块还原回上一版，不留"Core 新 / 模块旧"的半新组合。
- 自己的模块可以放在同一目录下（`modules/<你>/<二进制>`），`modules.toml` 的 `command` 指过去即可；自更新不会碰清单外的目录。

改完 `modules.toml` 后在面板模块页点「重载模块配置」（`ReloadModules`）生效，不必重启 Core。

### 模块包：打包与从面板安装（2026-12）

外部进程模块可以打成**模块包**，由面板「设置 → 模块 → 添加模块」安装、详情页「卸载」移除——不必手改 `modules.toml`，也不必重启 Core。

包就是一个目录（`module.toml` 是清单）：

```text
<包根>/
  module.toml                      # 包清单：身份 + version + [[target]] + [panel_ui]
  bin/linux-x86_64/<二进制>         # 每平台入口（[[target]].entry，带 sha256）
  panel-ui/index.js                # 可选：面板扩展入口
  panel-ui/...                     # 分块、样式和其他运行资源
```

`module.toml` 的包字段（在源码清单的身份字段之上补充）：

```toml
schema = 1
id = "echo-agent.checklist"
name = "任务清单"
version = "0.1.0"                  # 取自 Cargo.toml
kind = "tool"
description = "…"
tag = "outside"

[[target]]
os = "linux"
arch = "x86_64"
entry = "bin/linux-x86_64/agent-module-checklist"
sha256 = "…"                       # 入口文件 sha256（小写十六进制）

[panel_ui]                         # 可选
bundle = "panel-ui/index.js"
sdk_version = "1"
```

有 UI 的包还需由打包器生成 `[panel_assets]`（相对入口目录的文件路径和摘要）。旧 UI 包需重新打包，无界面的旧包不受影响。打包器会构建 Rust，存在 `panel-ui/package.json` 时还会执行 `npm ci` 和 `npm run build`。`--no-build` 复用已有产物，收集整个 `dist` 的运行文件，不带源码映射。

面板只允许管理员安装与卸载。Git 及源码目录构建默认关闭；仅限管理员确认可信、无特权的 Linux Core 以 `ECHO_ALLOW_TRUSTED_MODULE_BUILDS=1` 显式开启。root 或无法确认权限时不可开启。构建开关不是隔离沙箱；优先在独立低权限环境打包后上传。只安装可信发布者的包，摘要不能证明发布者身份。Git 地址不得携带凭证。

打包示例：

```bash
# MODULE_DIR 指向同时含 module.toml 和 Cargo.toml 的模块目录
MODULE_DIR=/path/to/my-module
echo-agent-core module-pack --crate "$MODULE_DIR" --out dist
# 或在 Core 仓库根目录运行同一实现：
cargo run --manifest-path source/modules/echo-module-package/Cargo.toml --bin echo-module-pack -- --crate "$MODULE_DIR" --out dist
```

产物：`dist/<id>-<version>-<os>-<arch>.tar.gz` 与同名包目录。

面板「添加模块」支持三种来源：

| 来源 | 说明 |
| --- | --- |
| 本地文件夹 | 已打包目录（`module.toml` 带 `[[target]]`）直接安装；模块源码仓先构建、打包再安装 |
| Git 仓库 | 浅克隆后按源码构建安装（可选分支 / 标签） |
| 二进制包 | 上传 `.tar.gz`（≤20 MB，base64 内嵌在命令帧里）或填 Core 所在机器上的包路径 |

安装落点与语义：

- Fabric `echo-module-package` 校验通用清单、平台入口和摘要，安全解包，发布到不可变的 `.pkg-sha256-<目录摘要>/`。同版本重装只有完整内容一致才复用。旧版 `<version>/` 仍可读。摘要保证一致性，不证明来源可信。
- Core 内同名适配库保留打包 CLI、`panel_ui`、`modules.toml` 编辑和归属策略。程序放在 `<data>/echo-agent-core/module-store/<id>/`，配置和凭证保留在独立的 `modules/<id>/`。安装时保留配置与启用状态。
- `install.json` 表示落盘而非运行成功。安装后按目标模块核对入口、修订、握手和所需服务，确认后才复制面板扩展并清理旧代次。其它模块失败会出现在摘要中，不让已成功的目标陷入待恢复。停用时只登记并部署资源，不拉起、不清理旧代次。声明 UI 的包必须有可用扩展目录，已启用模块的运行声明还必须与包一致。发现冲突、缺件或发布失败时不会报告安装成功。后端已切换但 UI 发布失败时保留待恢复标记和旧包，须核对后人工恢复。若目标失败，核查待恢复标记和日志，不自动覆盖用户改动。
- 仅面板管理且记录匹配的模块可以独立更新/卸载。卸载先删登记行，再重载，确认目标移除后才清理程序和界面。内置、随框架管理和未知来源不会被接管。
- Fabric 按配置依赖顺序执行、反序停止；同路径普通文件以入口摘要判断变化，握手失败保留原实例。入口路径变化属于停旧起新；动态库与宿主共用进程，请切换不可变路径，不要原位改写。仅连接已有 Unix socket 时没有本地程序摘要。
- 进程内 `Module` 类型须来自同一 Fabric 提交；外置程序按帧协议兼容。可用 v0.21.1 的 `echo-module-test-peer` 作为 `FABRIC_LEGACY_PEER`，运行 `cargo test -p echo-agent-core --bin echo-agent-core legacy_peer_same_version -- --ignored`（临时目录须可执行）。

### 同一个文件也管内置模块

先区分两种 `kind`：`modules.toml` 的 `kind = "builtin"` 表示配置编进 Core 的模块；模块 manifest 的 `kind` 描述业务类别。**按人格挂载与按人格门控是两件事**：

- `agent-module-host` 的 `PERSONA_SCOPED_KINDS` 决定哪些模块在每个人格的子作用域另行挂载：`tool`、`skill`、`provider`。
- `source/modules/agent-module-host/src/scope.rs` 的 `KIND_SCOPE` 决定人格白名单适用范围：`tool`、`skill`、`instance`。`provider` 的门控是进程级的。

**未配置某个模块时是否挂载**，看 `source/modules/core/src/builtin_modules.rs` 的 `needs_explicit_enable` 和 `startup_order`，不能只看源码是否在本仓：

- `BUILTIN_MODULE_IDS` 中的模块默认挂载（见 [模块化设计](./modules.md)「内置模块清单」）。工作区 `echo-agent.workspace` 虽来自独立仓库，也默认启用。
- `echo-agent.instance.<平台>` 由 `core.toml` 的 `[instances.<平台>]` 派生，无须再写一条 `builtin` 行。模块挂载不等于启动具体实例。
- 其余可选进程内模块（如内嵌 Panel）须显式启用。已启用的进程外模块由宿主为其注册挂载条目，不需要另加同名 `builtin` 行。

`enabled = false` 会阻止可关闭模块挂载，已禁用项只进入管理清单，不进入运行集；要恢复，请修改配置。禁用 `kernel` 模块会导致启动失败。行序只决定初始顺序，宿主还会按服务依赖调整。

### 资源限额（可选）

子进程模块可以加 `[module.limits]`——**缺省不限制**，因为限额是部署策略，没有普适默认值（Node / 浏览器自动化那类模块需要很大的地址空间，随手设 256 MiB 会直接起不来）：

```toml
[[module]]
id = "example"
kind = "stdio"
name = "echo-module-demo"
command = "/opt/echo/modules/echo-module-demo"

[module.limits]
cpu_seconds = 3600     # CPU 时间（秒）；用尽 → SIGXCPU
memory_mb = 2048       # 地址空间（MiB）；用尽 → malloc/mmap 失败
file_size_mb = 256     # 单文件写入（MiB）；超限 → 写返回 EFBIG
open_files = 1024      # fd 数（含 socket）；用尽 → EMFILE
processes = 64         # 子进程数；超限 → fork 失败（按 uid 计，见下）
```

语义要点：

- **硬限额**（软=硬），不做"先警告再收紧"——模块没有义务处理信号，两段式只会让人误以为限额没生效；
- 在 `exec` **之前**由子进程自己 `setrlimit`，限额**继承给它的后代**；
- `processes` 用的是 `RLIMIT_NPROC`，它按 **uid** 统计而不是进程树：同 uid 的多个模块共享这个配额，所以值要给得够宽（或者干脆不给）；
- **`0` 会被加载器拒绝**：`setrlimit` 里 0 表示"完全禁止"而不是"不限制"，写 0 的人几乎一定是想要后者——报错里会提示删掉该行；
- 空 `[module.limits]` 表等价于不限制（归一成 `None`）；
- `dump-config` 会把生效的限额原样渲染出来。

### 写完怎么确认它在跑

外部条目（`kind = "stdio"`）会出现在面板「设置 → 模块 → 外部模块」组里，带运行形态 `独立进程`；没起来的话行卡有红色「失败」徽标，详情里给启动失败原因（命令不存在 / 握手失败）。改 `modules.toml`（含换 `command` / 换二进制）后在面板点「重载模块配置」（`ReloadModules`）即可生效，不必重启 Core；「重启」= stop + start，立即生效。

`echo-agent-core dump-config` 能看到分层合成后的最终样子（含每行来自哪一层）；两者同源，排查顺序建议：`dump-config` 看配置 → 面板看状态 → 日志看 `module start failed`。

### 先看一眼合成结果：`dump-config`

多层叠加后"最终这一行到底长什么样、来自哪一层"靠人推演容易出错，用子命令直接看：

```bash
echo-agent-core dump-config -c ~/.config/echo-agent-core/core.toml
```

输出是**合成后**的 TOML，每个条目上方带来源注释（`layer` 从 0 起：bundle 先、
patch 其次、本文件行内条目最后）：

```text
# --- example (layer 1: local.patch.toml) ---
[[module]]
command = "/opt/echo/modules/echo-module-demo"   # patch 整行替换后的值
enabled = true
id = "example"
kind = "stdio"
name = "echo-module-demo"
```

要点：

- **只合成不启动**——不拉起模块、不监听端口，可随时安全执行；
- 用的是**与启动完全同一个** `load()`，所以这里合成出来的树就是运行期装载的树，
  校验失败 / 环 / 未知 `requires` 在这里报**同一个**错（`dump-config` 非零退出）；
- `modules.toml` 不存在 → 打印一行说明并**退出码 0**（特性休眠不是错误）；
- stdout 只有 TOML 正文（`>` 落盘、`diff` 两份合成结果都干净）。
- `--config` 可写在子命令**前或后**（`dump-config -c x` 与 `-c x dump-config` 等价）。


> 进程内模块（一个 crate 直接编进 Core）的判据、最小形状、贡献面与验证见 [进程内模块](./module-inprocess.md)。

## 框架贡献与 Core 自定义分类

框架 `echo-module-api` 的 `Contribution` 提供领域中立的
`Service` / `Events` / `Command` / `Text` / `Custom` 五种形状。Core 的工具与聊天实例
都是业务词汇，使用 `Custom` 承载；DTO 与分类名定义在宿主适配层
`agent_module_loop::adapter::contract`，通用能力声明见 `echo_defs::capability`。

| 分类 / 变体 | Core 消费方式 |
| --- | --- |
| `Custom { kind: "echo-agent.capability", name, payload }` | 解码 `payload.capabilities` 中的工具或技能声明；工具适配为 `RemoteTool`，按声明名寻址 |
| `Custom { kind: "echo-agent.instance", name, payload }` | 解码实例声明，注册 `RemoteInstance`；操作按 `name:<op>` 寻址 |
| `Contribution::Command` | 仅进程内：按命令名分发给声明它的模块 |
| `Contribution::Text` | 仅进程内：按 order 收集文本块 |
| `Contribution::Service` / `Events` | 框架提供通用形状；Core 的外部进程消费方按业务需要另行接线 |

`Custom.payload` 的 schema 由 Core 与模块共同约定，框架不解释。工具声明使用 `capability = "tool"`，并提供
`name` / `description` / `parameters`，实例声明包含 `name` / `platform` /
`display_name` / `capabilities`。实例的 `Custom.name` 必须与 `payload.name` 一致，
否则宿主拒绝认领，避免把调用路由到另一个实例。

## 协议约定（宿主 ↔ 模块）

同一组消息覆盖全部运输层；模块作者只需理解这些语义（类型定义见 `echo-module-api`）：

| 阶段 | 宿主 → 模块 | 模块 → 宿主 | 说明 |
|---|---|---|---|
| 握手 | `Hello{protocol, version, module_id, config}` | `Welcome{...}` + `Register{contributions}` + `Ready` | 5s 超时；协议名/主版本/module_id 校验，不匹配拒绝 |
| 调用 | `Invoke{call_id, contribution, ctx, payload}` | `InvokeResult{call_id, outcome}` | 并发处理；`ctx` 带 `session_id`/`team_id`/`deadline_ms` |
| 取消 | `Cancel{call_id}` | （结果仍以 `InvokeResult` 为准） | 尽力送达；建议快回 `Error{code:"cancelled"}` |
| 排空 | `Drain{deadline_ms}` | （进程退出） | 停止收新调用，等在途完成，超时被强杀 |
| 终止 | `Dispose` | （进程退出） | 立即退出 |
| 主动上报 | — | `Emit{event, payload}` / `Log{level, message}` | 事件订阅（后续——宿主侧缓冲封顶 1024，超限丢新并计数告警）/ 日志 |
| 服务回呼 | `HostCallResult{call_id, outcome}` | `HostCall{call_id, service, method, payload}` | 模块回呼宿主注册服务（如 `"sanitizer"`）；未知服务/超时以 `Error` 收尾 |

帧编码（stdio）：**4 字节小端 u32 长度前缀 + JSON 帧体**；单帧上限 16 MiB。
崩溃语义：模块进程退出（panic/segfault/exit）→ 宿主视为崩溃，按 backoff（200ms×2、上限 2s、最多 5 次）自动重启；
在途调用以 `Error{code:"module_crashed"}` 收尾。

## 实例模块

实例模块不是「模块的一个变体」，而是**用同一套协议承载平台接入**：注册一个
`Custom { kind: "echo-agent.instance", .. }`，此后生命周期、收发、目录查询、管理动作、以及对模型
暴露的工具，全部经 `Invoke("<实例名>:<op>")` 路由到你实现的 `InstanceModule::invoke_op`。

SDK 侧实现 `InstanceModule`（`echo-module-sdk`）：`configure`（收配置，`Err` 即
拒绝启动）→ `instance()`（返回贡献）→ `invoke_op(op, payload)`（路由）→
`on_ready(host)`（拿 `HostClient` 回呼）→ `on_drain`。

### 贡献（`InstanceContribution`）

| 字段 | 作用 |
| --- | --- |
| `name` / `platform` / `display_name` | 实例名（= Invoke 前缀，全局唯一）/ 平台标识（会话作用域）/ 展示名 |
| `capabilities` | 能力位（`send_text` / `send_media` / `groups` / `friends` / `gating` / `login`）——**fail-closed**：未声明的调用宿主直接拒绝，不发起 Invoke |
| `capabilities.method_capabilities` | **方法 → 能力位名**（如 `{"set_gate_mode": "gating"}`）：模块自己说哪个方法归哪个能力位管；宿主只查表，不认识任何方法名。未声明的方法不受能力位门控 |
| `config_schema` | 配置 JSON Schema（校验 / 面板表单） |
| `ui` | 管理界面描述符（Panel 通用渲染器按 `ui.version` 呈现，宿主零平台逻辑） |
| `session_labels` | 会话分组标签（如 `{"dm":"私聊","group":"群"}`） |
| **`tools`** | **对模型暴露的工具声明**（见下） |
| `shared_write_methods` | **跨实例共享写入的方法名**：这些方法写的是同平台共享配置，宿主在写成功后对同平台其它实例对齐一次。空 = 每实例独立 |
| `outbound_file_keys` | 工具参数里承载本机文件路径的**键名**：出站闸门按它检查是否落在受保护目录。空 = 不检查文件参数 |

### 工具声明（`tools`）

每个 `ToolContribution` 声明一个工具：`name`（同时是 `invoke_op` 的 op 名）、
`description`、`parameters`（JSON Schema）、`category`、`timeout_hint_secs`、
`package`、**`visible_reply`**。

宿主侧（`core/instance_tools.rs`）对声明做三件事，**不认识任何具体工具名**：

1. 跨实例合并（同名只注册一次）；
2. 多实例时给 schema 注入可选 `account`，执行时按它选实例——
   `account` 是宿主侧寻址参数，**不会出现在你的 payload 里**；
   多实例未指定时宿主直接报错列出可选项，不会替你猜；
3. 统一过 `OutboundGate`（文本命中脱敏器按策略阻断/替换；文件参数落在配置/
   凭据目录直接拒发）——**所以工具名不必也不该以 `send` 开头**。

执行时宿主回传 `invoke_custom(<工具名>, <原始参数>)`；返回值带
`success: false` 会被转成模型可见的工具错误（`error` 字段给原因），否则原样
交回模型。

**`visible_reply`**：成功调用是否即产生**平台可见输出**（真正把内容送到用户
眼前）。宿主的「临时等待回复」逻辑据此决定抑制与否——不声明就不抑制。

一般规律：**真正把内容送到用户眼前的发送类工具**（发文本 / 图片 / 文件 / 语音）
声明 `visible_reply: true`；**只读查询类**（列群、列好友、查成员、查历史）为
`false`。完整声明示例见各实例模块仓（如
[`agent-module-adapter-qq`](https://github.com/EchoLab-Auto/agent-module-adapter-qq)
的 `crates/agent-module-adapter-qq/src/tools.rs`）——宿主不持任何工具清单。

### 能力位 ≠ 工具声明

`capabilities` 是**宿主栅栏**（未声明 → 对应 Invoke 一律拒绝），`tools` 是
**模型可见面**。两者独立：可以声明工具而关闭某个能力位（该工具的调用会被
宿主拦下），但通常应保持一致。


## 面板界面（`panel-ui`）

模块要不要界面由**模块自己**决定：在仓里放一个 `panel-ui/` 目录，Panel 壳只提供
插槽（入口按钮 / 覆盖层 / 边栏卡片 / 通用钩子），不写任何模块的业务 UI。

```text
panel-ui/
├── index.ts                 # definePanelExtension + registerPanelExtension
├── vite.config.ts           # externalize 共享模块 + 内联 CSS
├── package.json             # npm run build → dist/index.js
└── components/...
```

`index.ts` 只能引用 Panel 的**公开 SDK**（`@echo-agent/panel` /
`@echo-agent/panel/components/*`）。这是**约定，不是构建期强制**——扩展是独立
vite 构建，没有任何插件能看见 Panel 的源码树，穿透私有路径会一路构建成功，到
用户浏览器里才失败。完整的 API 面（`entries` / `overlays` / `mainViews` /
`railCards` / `hooks`）与插件写法见 Panel 仓的 `docs/ui-extensions.md`——**本节
只讲 Panel 文档看不到、又最容易踩的那几条**（Core 侧校验、运行期装配、import map
的封闭性）。

> 早先的 `panel-extension.json`（`{ id, entry }`）已无读者：它是构建期注入时代
> 给 vite 插件看的清单，改成运行期装配之后没有任何代码读它。写过它的模块可以
> 直接删掉那个文件。

### 1. 装配在**运行期**：模块自己构建，向 Core 登记

（2026-11 改。此前是构建期注入——`PANEL_UI_EXTENSIONS` 列模块源码目录，vite
把它们编进面板产物。那个方案让"改一行 UI"变成"重建整个面板"，而且忘了配环境
变量就静默变纯壳：模块在 Core 里挂着、界面上一个入口都没有，构建与启动都不
报错。新方案把方向反过来。）

```text
模块 panel-ui/                      Core（注册表）                Panel（运行期）
  npm run build ──► dist/index.js
  mount 时 register ──────────────► PanelUiContribution
                                     { id, name, bundle, sdk_version }
                                           │
  部署脚本复制 dist → <static_dir>/panel-extensions/<id>/
                                           │
                         面板服务 echo-agent.panel-ui.list ──► 清单
                                                                │
                                              import() <base>/panel-extensions/<id>/index.js
```

三条约束（前两条 Core 校验，第三条是构建约定）：

| 约束 | 校验方 | 为什么 |
|---|---|---|
| `bundle` 必须是**站点相对路径**（无协议、无前导 `/`、无 `..`） | Core 登记时拒绝 | 否则一个被投毒的模块描述就能让面板加载任意远程脚本 |
| `sdk_version` 必填，加载前逐字比对 | Core 登记时查非空；Panel 加载前逐字比 | UI 在运行期加载，API 用错不会在构建期报错，只会在用户浏览器里崩 |
| 产物文件名**固定**，不带 hash | 模块自己的 vite 配置（Core 不查） | 面板按固定路径 `import()`；名字一变所有已构建的扩展失联 |

**进程外模块**（部署配置里 `kind = "stdio"` / `"dylib"`，如 checklist）拿不到
`Ctx`，所以走协议 `Register` 的 `Contribution::Custom`：

```json
{ "custom_kind": "panel_ui",
  "name": "echo-agent.checklist",
  "payload": { "name": "任务清单",
               "bundle": "panel-extensions/echo-agent.checklist/index.js",
               "sdk_version": "1" } }
```

> 两个 `kind` 不是同一个字段，别混：模块自己 `module.toml` 里的 `kind = "tool"`
> 是**模块类型**（决定它提供什么能力）；`kind = "stdio"` 写在宿主部署侧的
> `modules.toml` 里，是**装载方式**（进程外子进程）。checklist 的 `module.toml`
> 写的是 `tool`，它的 `modules.toml` 行才是 `stdio`。

`custom_kind = "panel_ui"` 是本宿主的词汇（框架只搬运、不解释）——所以框架仓
不需要为面板 UI 加变体。宿主在 `core/src/panel_ui.rs` 里解释它。

**剩下的静默失效模式**（仍有，但判断入口清楚了）：模块挂载成功、清单里也有它，
但 bundle 没部署到 `<static_dir>/panel-extensions/<id>/` → 面板 `import()` 404。
判断方法：面板设置页「面板 UI 扩展」小节会列出加载失败的那条与 URL；不再需要
去翻构建日志。

### 1b. 裸标识符只有 import map 覆盖的那几个

扩展产物保留 `import ... from 'vue'` 是**正确**的——浏览器会拿裸标识符去
`index.html` 的 import map 里查。但那张表是**封闭的**：表里没有的名字，浏览器
直接报 "Failed to resolve module specifier"，而构建不会报任何错。

当前 12 条（真值在 Panel 仓 `web/panel-shared.entries.json`，vite 由它生成 import
map，改它必须同步改 `PANEL_UI_SDK_VERSION`）：

| 裸标识符 | 说明 |
|---|---|
| `vue` | 唯一实例，两份 vue = 两套响应式系统 |
| `@echo-agent/panel` | 单例（`state` / `dispatch` / 注册表） |
| `@echo-agent/panel/components/{LoadHint,PanelIcon,PanelSidebar,SessionSwitcher}` | 壳的 4 个公开组件 |
| `@echolab-auto/ui-frame` / `/doc` | ui-frame 根入口 |
| `@echolab-auto/ui-frame/components/{NeumorphismButton,NeumorphismSelect,NeumorphismSpinner,NeumorphismTag}` | 4 个公开组件 |

壳里有 42 个 `.vue`，**只有上表这 8 个组件能被扩展引用**。用其余组件（或壳里
任何一个非导出模块）时：vite 构建成功，浏览器运行到那条 import 才失败。要加新
共享模块，得改 Panel 仓的 `panel-shared.entries.json` 并重建面板——不是加一行
externalize 就行。

其余一切都必须打进扩展自己的产物（`npm run build` 里能看到它被 inline）。CSS
不能走 import：浏览器原生 ES 模块不支持 `import "x.css"`，样式要内联进 JS（各
模块 `vite.config.ts` 里的 `inlineCss` 插件就是干这个）。

### 2. 两条数据通路，别混用

| 通路 | 方向 | 用途 | 发起方 |
| --- | --- | --- | --- |
| `ModuleEvent` | 模块 → 宿主 → Panel 广播 | 状态变化、增量投影 | 模块主动 `Emit`，无请求方 |
| `InvokeModuleOp` | Panel → 宿主 → 模块 | 取权威快照、按需查询 | **必回** `ModuleInvokeResult` |

`InvokeModuleOp` 由宿主的通用通道分发（`module` + `method` + 自由 JSON
`payload`，约定 `team_id` / `session_id` 两个键），宿主不认识具体 method，只按
`module` 找到模块送进它的命令分发表；**无论成功失败都会回一条
`ModuleInvokeResult`**（未挂载 / 未声明 method 也回 `ok:false` 加原因）。

反过来，模块对普通命令返回的 `Ok(value)` 会被宿主**丢弃**——`apply_command` 只
把 `Err` 转成错误事件，成功值没有下行通道。所以：

- 面板要看到的内容 → 走 `Emit`（`ModuleEvent`）
- 面板要主动问的内容 → 走 `InvokeModuleOp`（`ModuleInvokeResult`）
- 别指望"处理命令时 return Ok(数据)"能把数据送到界面

### 3. 门控三问：显隐判据不要写错

扩展的 `when` 决定入口显隐，Panel 提供三个**语义不同**的判据：

| 判据 | 回答的问题 | 数据来源 | 踩坑 |
| --- | --- | --- | --- |
| `moduleMounted(state, id)` | 这台部署**有**这个模块吗 | Core 的 `ModulesList` | 只反映挂载，不反映 bundle 是否部署到静态目录 |
| `teamModuleEnabled(team, id)` | 这个**人格**允许用吗 | 人格配置白名单 | 空名单 = 不限制 |
| `teamToolAvailable(team, tool)` | 这个具体**工具**可用吗 | 人格配置 | 空名单同样 = 不限制，**没有模块时也可能返回 true** |

最后一行是唯一的真坑：只判 `teamToolAvailable` 会在未装模块的部署上显示一个点不
动的死入口。判据应是「`moduleMounted` **且** `teamModuleEnabled`」，工具级白名单
再叠在上面。

### 4. 排查清单

扩展界面在运行期加载，所以"界面没出来"的现场**都不在构建日志里**：

- 界面上没有入口 → 面板设置页「面板 UI 扩展」小节：加载了几个、哪个失败、为什么
  （含完整 URL）。清单为空 = 模块没登记（Core 日志有登记/登记失败的记录）；
  清单有但失败 = bundle 没部署到 `<static_dir>/panel-extensions/<id>/`，或
  `sdk_version` 不符。
- 入口在但数据永远加载中 → `ModuleInvokeResult` 有没有回来？宿主版本是否认识该
  method？Core 日志里应有分发记录。
- 入口在但点了没反应 → 判据是否只用了 `teamToolAvailable`？
- 设置页显示加载成功、但界面上某处渲染时崩 → 十有八九用了 import map 没覆盖的
  裸标识符或壳的私有组件（见 1b 那张表），浏览器控制台会有 "Failed to resolve
  module specifier" 或组件未定义。

## 实践与验证

- **最小报错即修正**：`InvokeOutcome::Error{code, message}` 的 `message` 是模型可见文本——写清"发生了什么、应该怎么做"（与内置工具的错误口径一致）。
- **超时自声明**：`ToolContribution.timeout_hint_secs` 与内置工具 `timeout_hint` 同义——宿主守卫取 `max(配置 base, hint + 宽限)`。
- **多模态**：`InvokeOutcome::Ok.images`（图片 URL / data URI）与内置工具 `execute_rich` 同口径。
- **零全局态纪律**：模块进程内不要持有进程级可变单例（`static OnceLock` 等）——用实例字段（见试点模块的 `WebSearch` 持 client 的做法）。
- **宿主服务回呼（HostCall）**：模块可回呼宿主注册的命名服务（当前默认提供 `"sanitizer"`：`redact` / `scan` / `register_secret`——处理敏感文本前先脱敏、登记模块自己的凭证）。SDK 侧在 `ModuleHandler::on_ready` 收到 `HostClient`（`call_with_timeout` 可调超时，默认 30s）；服务不可用时返回 `Service{code, message}` 错误而非挂死。
- **参考实现**：协议全消息测试对端 `echo-module-test-peer`（在**框架仓** `echo-fabric-arch` 的 `crates/echo-module-host/src/bin/echo-module-test-peer.rs`，不在本仓）；真实外部模块可参考 `echo-hpc-platform`。

### 本地验证

```bash
# 1) 在示例模块自己的仓库根目录构建（不是 Core workspace 成员）
cargo build --release -p echo-module-demo

# 2) 安装到约定目录
install -Dm755 target/release/echo-module-demo \
  ~/.local/libexec/echo-agent-core/modules/echo-module-demo/echo-module-demo

# 3) 写 modules.toml（core.toml 同目录，格式见「装载」节）
# 4) 重启 Core：systemctl --user restart echo-agent-core.service
# 5) 在 Panel 里检查工具列表（分类"模块"）并调用
```

调试：模块 stderr 会进 Core 的 journal（`journalctl --user -u echo-agent-core.service`），带 `module = <id>` 字段。

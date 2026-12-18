---
prodoc: true
id: module-authoring
title: "模块开发指南"
x: 948
y: 4032
---

# 模块开发指南（进程外 / 进程内）

> **定位**：本指南面向**模块作者**，两条路各讲一半：**进程外模块**（独立进程 + 帧协议）与**进程内模块**（一个 crate 编进 Core）。两者共用 `modules.toml` 装载，但技术栈、生命周期与能力完全不同——先看「进程内模块」一节的判据表再选。读者：模块作者与 Core 宿主侧维护者。内置模块清单与能力开关见 [模块化设计](./modules.md)。

> **状态**：进程外——协议冻结、宿主（inproc/stdio）、模块 SDK、`modules.toml` 装载**全部可用**，工具与实例贡献端到端跑通，安全限额已落地（`[module.limits]` + 入站频率限额 + 可逆停止），**热替换仍在推进**。进程内——注册（`provide` / `require`）、命令域、文本块、事件订阅、**技能注册**（`SkillRegistrar`）均可用；停/再启对多数模块有真实运行效果。
>
> **能力（工具 / 技能）的两条路**：进程外模块在 `Register` 帧里上报 `echo-agent.capability`（宿主拉取）；进程内模块在自己的 `mount` 里交工具集与技能正文（见「交能力」）。两条路共用一份声明（`echo-defs::capability`）。

> **框架在哪**：`echo-module` / `echo-module-api` / `echo-module-host` / `echo-module-loader` /
> `echo-module-sdk` / `echo-context` 六件套住在**独立仓库**
> [echo-fabric-arch](https://github.com/EchoLab-Auto/echo-fabric-arch)，**不在本仓**。
> Core 通过 workspace 的 git 依赖按 tag 钉版本（`Cargo.toml` 的 `echo-module-* = { git = …, tag = "v0.19.4" }`），
> 所以在本仓搜不到 `echo_module_sdk` 的源码——要读实现或改框架去那个仓。
> 本仓内 `source/modules/*` 是**用框架写的业务模块**，不是框架本身。

## 五分钟上手

新建一个 crate（依赖 `echo-module-sdk`），实现 `ModuleHandler` 并交给 `serve_stdio`：

```rust
use echo_module_sdk::{
    async_trait, serve_stdio, Contribution, InvokeOutcome, InvokeRequest, ModuleHandler,
};
use echo_module_sdk::serde_json::json;

struct MyModule;

#[async_trait]
impl ModuleHandler for MyModule {
    fn contributions(&self) -> Vec<Contribution> {
        vec![Contribution::Custom {
            kind: "echo-agent.tool".into(),
            name: "hello".into(),
            payload: json!({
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
            }),
        }]
    }

    async fn invoke(&self, req: InvokeRequest) -> InvokeOutcome {
        match req.contribution.as_str() {
            "hello" => InvokeOutcome::Ok {
                text: format!("你好，{}", req.payload["name"].as_str().unwrap_or("世界")),
                images: vec![],
                // 结构化返回（工具面消费者可忽略）；`text` 是模型可见文本
                result: serde_json::Value::Null,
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

Core 启动时读取 **core.toml 同目录**的 `modules.toml`；**文件不存在 = 特性休眠**（零行为变化）。
格式（三层组合，dsh 式"按 id 定位、整行替换"）：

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
- 随框架一同安装的模块集合由 `scripts/install.sh` 的 `MODULE_BINARIES` 决定（当前为空：仓库里只有 `echo-module-adapter` 这类**不装机**的进程内模块 crate，外部模块按需自建），`update.sh` 用同一张表同步升级——**两者必须一致**，由 `source/modules/core/tests/install_script_flag.rs` 守护（同时比对「仓库里 `[[bin]] path = "src/main.rs"` 的模块 crate」）。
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
  panel-ui/index.js                # 可选：面板扩展 bundle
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

打包（会跑 `cargo build --release`；`panel-ui/dist/index.js` 存在时一并打进包）：

```bash
echo-agent-core module-pack --crate crates/<crate> --out dist
# 或独立小工具（同一个实现）：
cargo run -p echo-module-pack -- --crate crates/<crate> --out dist
```

产物：`dist/<id>-<version>-<os>-<arch>.tar.gz` 与同名包目录。

面板「添加模块」支持三种来源：

| 来源 | 说明 |
| --- | --- |
| 本地文件夹 | 已打包目录（`module.toml` 带 `[[target]]`）直接安装；模块源码仓先构建、打包再安装 |
| Git 仓库 | 浅克隆后按源码构建安装（可选分支 / 标签） |
| 二进制包 | 上传 `.tar.gz`（≤20 MB，base64 内嵌在命令帧里）或填 Core 所在机器上的包路径 |

安装落点与语义：

- 包存储区：`<data>/echo-agent-core/module-store/<id>/<version>/`（与模块**数据目录**
  `<data>/echo-agent-core/modules/<id>/` 分开——卸载只删程序，配置 / 凭证保留）；
- `modules.toml` 里按 id 登记 / 更新 `[[module]]` 行（只改 `command` 与空 `name`，
  用户注释与 `[module.config]` 原样保留）；
- 带 `panel_ui` 的包把 bundle 拷到 Panel 的 `panel-extensions/<id>/index.js`；
- 装完自动走 `ReloadModules` 的对账重载（起新模块，不重启 Core）。构建可能数分钟，
  进度用 `ModuleInstallProgress` 事件上报；同一时刻只允许一个安装 / 卸载任务；
- **卸载**（面板模块详情「卸载」= `UninstallModule`）：删登记行、包存储区与面板扩展，
  再重载。内置模块（`kind = "builtin"`）拒绝卸载；只在 `modules.toml` 登记而未经
  面板安装的条目只删行（不动磁盘其它文件）。
- 面板模块详情会显示**安装方式**（本地文件夹 / Git 仓库 / 二进制包 / 上传的二进制包 +
  来源详情 + 安装时间），数据来自存储区的 `install.json`（协议字段 `ModuleInfo.install`）；
  不是经面板安装的模块（内置 / 手写 `modules.toml`）没有这条记录。

### 同一个文件也管内置模块

内置模块的 manifest 还带一个宿主词汇 `kind`（`tool` / `skill` / `provider` /
`loop` / `federation` / `management` / `orchestration` / `instance` /
`interaction` / `session`）。它是**开放字符串**（框架不校验取值），宿主只用它
决定**这模块挂在一层还是一份**：

- `kind ∈ {tool, skill, provider}` → 每人格一份**独立实例**，挂在该人格的
  子作用域里（`Ctx` 是宿主服务表的 `child`，适配器绑该人格自己的工具表 /
  技能表 / 模型配置）。新增"按人格才说得通"的模块请归入这三类。
- 其余 → 进程级单例，挂在根作用域（管理面的监听端口、联邦链路表、updater
  单元都属于这一档；挂 N 份会真的开 N 个监听）。

`modules.toml` 不只登记子进程模块：写 `kind = "builtin"` 的行可以**重排 / 关闭**编译进 Core 的内置模块（工具集、技能目录、工作区、subagent、循环模式、管理面、provider、实例门控壳）。行序即挂载顺序；`enabled = false` = 注册但不挂载（Panel 清单仍可见、可就地启用）。

**没写进文件的内置模块一律照旧挂载**——这条缺省是为了让"只加一个外部模块"的现有部署行为零变化。内置模块 id 清单见 [模块化设计](./modules.md)「内置模块清单」。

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

## 进程内模块（编进 Core）

前七节讲的是**进程外**模块（独立 PID、帧协议、可崩溃重启）。另一种是**进程内**模块：一个 crate 直接编进 Core 二进制，`mount` 就是它的构造函数。

### 先选路：进程内还是进程外

| 判据 | 进程内 | 进程外 |
| --- | --- | --- |
| 要动宿主内部（服务表、会话、事件出口、工具注册表） | ✅ 唯一选择 | ❌ 只能经有限回呼 |
| 要与宿主共享类型（`Tool` trait、`BackendEvent` 等） | ✅ 同一份类型 | ❌ 只能过 JSON 帧 |
| 要故障隔离 / 独立重启 / 独立资源限额 | ❌ 崩了 Core 一起崩 | ✅ 独立 PID |
| 要独立发布、不随 Core 发版 | ❌ 跟着 Core 的构建 | ✅ 自带二进制 |
| 要给提示词加文本块、注册技能、声明命令 | ✅ 直接可用 | 部分（命令/文本块仅进程内） |

一句话：**功能深度优先选进程内，隔离与独立发版优先选进程外**。

### 最小形状

一个目录、两个文件：

```text
source/modules/agent-module-example/
├── Cargo.toml
├── module.toml          # 身份（单一真值）
└── src/lib.rs           # manifest() + module()
```

`module.toml`——身份、依赖、提供全在这里，`lib.rs` 用 `include_str!` 读它：

```toml
id = "echo-agent.example"
name = "示例模块"
kind = "tool"            # 决定挂一层还是一份，见下表
description = "……"
builtin = true
tag = "inner"            # 随 Core 发布

requires = ["echo-agent.host.prompt_store"]        # 硬依赖：缺了不许挂
optional_requires = ["echo-agent.host.skill_registrar"]  # 软依赖：有则用
provides = ["echo-agent.example.tools"]            # 我能给别人的服务键
```

`lib.rs`：

```rust
pub const MANIFEST_TOML: &str = include_str!("../module.toml");
pub const MODULE_ID: &str = "echo-agent.example";

pub fn manifest(version: &str) -> echo_module::ModuleManifest {
    echo_module::ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("module.toml 解析失败")
}

pub fn module(version: &str) -> std::sync::Arc<dyn echo_module::Module> {
    std::sync::Arc::new(
        echo_module::BuiltinModule::new(manifest(version), |mctx| {
            // ① 解析宿主给的能力（按稳定键，不靠构造参数）
            let store = mctx.require(&agent_module_skills::host_keys::PROMPT_STORE)?;
            // ② 把自己的服务登记出去（返回 disposer，卸载时自动撤）
            let ctx = mctx.context().ok_or_else(|| {
                echo_module::ModuleMountError::Mount("缺少 Ctx".into())
            })?;
            // `MY_SERVICE_KEY` 是你自己声明的 ServiceKey，与 module.toml 的
            // `provides` 同一个字符串。
            let keep = ctx
                .provide(&MY_SERVICE_KEY, std::sync::Arc::new(MyService::new(store)))
                .map_err(|e| echo_module::ModuleMountError::Mount(e.to_string()))?;
            // ③ 返回 disposer 列表 = 这个模块的可逆副作用
            Ok(vec![keep])
        })
    )
}
```

三个约定：

1. **`module(version)` 是唯一构造入口**，目录里只写这一句（组合根不认识你的内部结构）；
2. **`mount` 返回值是 `Vec<Disposer>`**——凡是"注册/占用/提供"，都返回对应的 disposer，卸载时框架逐个执行。不返回 disposer 的运行期状态会在热停用后残留；
3. **`mount` 里不要拿运行期句柄当构造参数**，按 `ServiceKey` 解析（`mctx.require` / `ctx.service`）。这是"目录零参数"的前提。

### `MountContext` 能拿到什么

| 方法 | 用途 | 缺席时 |
| --- | --- | --- |
| `mctx.require(&KEY)` | 硬依赖：解析宿主或其他模块提供的服务 | 返回 `MissingService`（含可用键清单），挂载失败 |
| `ctx.service(&KEY)` | 软依赖：有则用、无则降级 | `None` |
| `mctx.context()` | 拿到 `Arc<Ctx>`，用于 `provide` / 订阅变更 / fork 子作用域 | `None`（裸注册表测试） |
| `mctx.config()` / `config_str(k)` | `modules.toml` 的 `[module.config]`，未配置是 `Null` | `Null` |
| `mctx.events` | 宿主事件出口；`emit(name, payload)` 即发即走 | 丢弃不算错 |
| `mctx.module_id()` | 本模块 id（日志与事件来源标注） | 空串 |
| `mctx.nest()` | 挂子模块的子作用域，卸载时级联 | `None` |

### 贡献面：模块能对外给什么

| 构造器 | 给出什么 | 消费者 |
| --- | --- | --- |
| `with_commands([...])` + `with_command_handler_async(...)` | 命令域（`BackendCommand` 的名字） | 命令泵按名分发 |
| `with_text_blocks([ModuleTextBlock::new(key, label, order)])` + `with_text_block_content(...)` | 系统提示词文本块 | 提示词组装（按 `order` 排序） |
| `with_subscriptions(["some.event"])` | 声明订阅的事件名 | 事件总线只投递订阅过的 |
| `ctx.provide(&KEY, value)`（在 `mount` 里） | 服务键 → 能力 | 其他模块的 `require` |
| `provide_tool_set::<Ctx, T>(ctx, key)` + `impl ToolSet<Ctx>`（在 `mount` 里） | 工具集（可调用工具） | 宿主的 persona 工具表 |
| `registrar.register_markdown(owner, &[(正文, 兜底名)])`（在 `mount` 里） | 技能正文 | 提示词组装 |

**文本块**注意两点：`key` 要带模块前缀（去重与覆盖按它算）；`order` 只影响块在提示词里的先后，小的在前。

这张表上的四样东西（命令域 / 提供与依赖的服务键）最终都会印在**你自己那篇模块文档末尾的「服务与命令」一节**——那节由测试从真实目录生成，**你声明了什么，别人就在那里查得到**。反过来说——新增命令却忘了 `with_commands`，文档里查不到、命令泵也不会分发给你（模块开发最常见的一次"我明明写了却没生效"）。

### 依赖语义：`requires` vs `optional_requires`

| 声明 | 缺失后果 | 参与拓扑排序 | 参与启动就绪判定 |
| --- | --- | --- | --- |
| `requires` | 挂载失败（启动失败并点名） | ✅ | ✅ |
| `optional_requires` | 降级（模块照常挂载） | ✅ | ❌ |

软依赖**照样参与排序**是刻意设计：它表达"有则先于我"。只按硬依赖排会漏掉一大类真实顺序——例如业务模块要把技能交给 `skills.dir`，但"关掉技能目录"不该让业务模块起不来，于是它只能是软依赖；如果软依赖不参与排序，技能模块可能后挂，`mount` 时接缝还没就位，**技能静默丢失**。

### 交能力：工具与技能（`echo-defs::capability`）

模块能给模型两样东西——**工具**（可以调用）和**技能**（可以读的正文）。2026-12
之前它们是两套写法，现在共用一份声明与同一套生命周期。

| 你要给模型 | 交什么 | 谁立刻收下 |
| --- | --- | --- |
| 工具（可调用） | 工具声明 + 执行体 | 进程内：宿主在 persona 装配期调你的 `registry(&cx)`；进程外：宿主按名字 `invoke` |
| 技能（可读正文） | `SkillDecl`（正文 + 兜底名） | 技能模块立刻解析进提示词 |

#### 进程内模块

两件事各一处，都在 `mount` 里：

```rust
// 1) 工具：实现定义层的契约（端口进、工具箱出）
#[derive(Default)]
struct MyTools;

impl echo_defs::capability::ToolSet<MyHostCtx> for MyTools {
    fn registry(&self, cx: &MyHostCtx) -> echo_defs::registry::ToolRegistry {
        let mut registry = echo_defs::registry::ToolRegistry::new();
        registry.register(std::sync::Arc::new(MyTool::new(cx.workspace.clone())));
        // 包标签必须自己打：哪些工具属于这个包是模块的知识
        for name in registry.names() {
            registry.set_package(&name, MODULE_ID);
        }
        registry
    }
}

// 2) 技能：交出正文
fn mount(mctx: &echo_module::MountContext) -> echo_module::ModuleMountResult {
    let Some(ctx) = mctx.context() else { return Ok(Vec::new()) };
    let mut disposers = Vec::new();

    // 工具集：键名约定 `echo-agent.toolset.<短名>`
    disposers.push(echo_defs::capability::provide_tool_set::<MyHostCtx, MyTools>(
        ctx, "echo-agent.toolset.my-module",
    ).map_err(echo_module::ModuleMountError::Mount)?);

    // 技能：软依赖（没挂 skills.dir 时只少一段提示词）
    if let Some(registrar) = ctx.service(&echo_defs::skill::SKILL_REGISTRAR) {
        registrar
            .register_markdown(MODULE_ID, &[(SKILL_MARKDOWN, "my-skill")])
            .map_err(echo_module::ModuleMountError::Mount)?;
    }
    Ok(disposers)
}
```

`MyHostCtx` 是**你自己**定义端口结构体（`workspace` / `config_store` / 会话查询…
宿主按需递）。定义层不认识它——这正是不把 `ToolSet` 做成"一个全局 ctx"的原因：
每个模块需要的端口不一样，硬统一只会逼所有模块依赖最大的那个。

#### 进程外模块

一条 `Contribution::Custom` 装**全部**能力，分类名 `echo-agent.capability`：

```rust
use echo_defs::capability::{CapabilityDecl, SkillDecl, ToolDecl};

let contribution = Contribution::Custom {
    kind: "echo-agent.capability".into(),   // echo_defs::capability::CAPABILITY_KIND
    name: "my_first_tool".into(),
    payload: echo_defs::capability::encode(&[
        CapabilityDecl::Tool(
            ToolDecl::new("my_first_tool", "示例工具")
                .with_parameters(serde_json::json!({"type": "object"}))
                .with_package("my-package")
                .with_timeout_hint(30),
        ),
        CapabilityDecl::Skill(SkillDecl::new(SKILL_MARKDOWN, "my-skill")),
    ]),
};
```

执行按名字寻址：宿主调你的 `invoke("my_first_tool", args, ctx)`。**别自己定义
一份 DTO**——DTO 与分类名都在定义层（`echo-defs`），模块只要依赖它就行。

#### 兼容窗口（旧分类仍有效）

| 分类 | 状态 |
| --- | --- |
| `echo-agent.capability` | 新代码用它（一个贡献装全部能力） |
| `echo-agent.tool` | 过渡期保留：一条工具声明 |
| `echo-agent.skill` | 过渡期保留：一条技能声明 |

宿主侧只有一个解码入口（`decls_from_custom`），三种分类都认——所以已有模块
不改也能继续工作。**坏载荷不会静默消失**：解析失败会带模块 id 记 warn 并跳过
那一条贡献，其余能力照常生效。

#### 实例模块

实例能交工具，也能交技能（2026-12 起）：

```rust
InstanceContribution {
    // …
    tools: vec![/* ToolContribution */],
    skills: vec![SkillDecl::new(QQ_SKILL_MARKDOWN, "qq-transport")],
}
```

同一模块的多个实例是各自独立的进程，会各报一份同样的技能——宿主按**技能名
去重**，归属仍按 package 聚合，所以实例重启不会让技能表抖动。

#### 三条纪律

- **只统一声明，不统一执行**：进程内是 `Arc<dyn Tool>`、进程外按名字 `invoke`、
  实例按 `invoke_custom` 路由。三种寻址本来就不同，压成一个"通用 invoker"只会
  让每个调用点多一层判断。
- **`owner` 是生存期的单位**：技能按 `owner` 整体替换、工具集的键随卸载撤销。
  模块被禁用，工具和技能一起消失——这正是这两条接缝存在的理由。
- **降级而非失败**：技能接缝缺席只 warn（配 `optional_requires`）；工具集登记
  失败才让挂载失败（那是模块的主功能，缺了它模块没有意义）。

同一份规则对**文本块**同样适用：`with_text_block_content` 的回调在模块未挂载时
自然不产出内容，因此不需要额外的撤销逻辑。

### 依赖方向纪律

进程内模块**不许 import 业务 crate `echo-agent`**（只有组合根 `modules/core` 可以），只允许依赖定义层与机制层。逐 crate 白名单在 `scripts/deps-policy.txt`，由 `modules/core/tests/module_dependency_direction.rs` 与 `scripts/check-deps.sh` 共读同一张表——新增 crate 要同时登记，否则门禁形同虚设。

### 怎么让它被挂上

三步，缺一不可：

1. **进目录**：组合根 `source/modules/core/src/builtin_modules.rs` 里 `push_module(&mut catalog, your_crate::module(version))?`；
2. **进 `BUILTIN_MODULE_IDS`**（`agent-module-host/src/lib.rs`）：更新器校验、文档门禁与"内置还是外部"的判定都读它，漏登记会让三处校验静默变弱；
3. **进文档**：`document/modules/modules.md` 的内置模块表要有一行（`doc_catalog` 门禁会比对数量与 id）。

挂载层级由 `module.toml` 的 `kind` 决定（见「同一个文件也管内置模块」）：`tool` / `skill` / `provider` 每人格一份，其余进程级单例。**选错这一栏的典型症状是"监听端口被开了 N 次"或"第一个人格的适配器被第二个人格顶掉"**。

`modules.toml` 里写 `[[module]] id = "..." kind = "builtin" enabled = false` 可以关掉它（注册但不挂载）；**没写进文件的内置模块一律照旧挂载**。

### 验证清单

- `cargo test -p <你的 crate>`：`mount` 的服务缺席分支、disposer 撤销、命令/文本块内容；
- `cargo test -p echo-agent-core`：目录构造、`BUILTIN_MODULE_IDS` 双向相等、文档门禁；
- 起真进程看启动日志：`modules mounted mounted=[...]` 里有你的 id；`contributed_owners` 里有你的技能（如果登记了）；
- 关掉它再起一次：技能、命令、文本块都应当一起消失——这是"归属跟着生存期走"的反向验证。

## 框架贡献与 Core 自定义分类

`echo-fabric-arch` v0.14 的 `Contribution` 只保留领域中立的
`Service` / `Events` / `Command` / `Text` / `Custom` 五种形状。Core 的工具与聊天实例
都是业务词汇，使用 `Custom` 承载；DTO 与分类名定义在宿主适配层
`echo-module-adapter::contract`，而不是框架仓。

| 分类 / 变体 | Core 消费方式 |
| --- | --- |
| `Custom { kind: "echo-agent.tool", name, payload }` | 解码工具声明，适配为 `RemoteTool`；按 `name` 寻址 |
| `Custom { kind: "echo-agent.instance", name, payload }` | 解码实例声明，注册 `RemoteInstance`；操作按 `name:<op>` 寻址 |
| `Contribution::Command` | 仅进程内：按命令名分发给声明它的模块 |
| `Contribution::Text` | 仅进程内：按 order 收集文本块 |
| `Contribution::Service` / `Events` | 框架提供通用形状；Core 的外部进程消费方按业务需要另行接线 |

`Custom.payload` 的 schema 由 Core 与模块共同约定，框架不解释。工具声明至少包含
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
# 1) 构建模块
cargo build --release -p echo-module-demo

# 2) 安装到约定目录
install -Dm755 target/release/echo-module-demo \
  ~/.local/libexec/echo-agent-core/modules/echo-module-demo/echo-module-demo

# 3) 写 modules.toml（core.toml 同目录，格式见「装载」节）
# 4) 重启 Core：systemctl --user restart echo-agent-core.service
# 5) 在 Panel 里检查工具列表（分类"模块"）并调用
```

调试：模块 stderr 会进 Core 的 journal（`journalctl --user -u echo-agent-core.service`），带 `module = <id>` 字段。

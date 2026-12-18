---
prodoc: true
id: module-inprocess
title: "进程内模块（编进 Core）"
x: 1248
y: 4200
---

# 进程内模块（编进 Core）

> **定位**：把**一个 crate 直接编进 Core 二进制**当模块——选型判据、最小形状、`MountContext`、贡献面、依赖语义、挂载与验证。读者：写进程内模块的模块作者；进程外模块（独立进程 + 帧协议）见 [模块开发指南](./module-authoring.md)。模块体系入口与内置清单见 [模块化设计](./modules.md)。
>
> **状态**：注册（`provide` / `require`）、命令域、文本块、事件订阅、**技能注册**（`SkillRegistrar`）均可用；停 / 再启对多数模块有真实运行效果。进程外与进程内两条路共用一份能力声明（`echo-defs::capability`）。
>
> **框架在哪**：`echo-module` / `echo-module-api` / `echo-module-host` / `echo-module-loader` / `echo-module-sdk` / `echo-context` 六件套住在**独立仓库** [echo-fabric-arch](https://github.com/EchoLab-Auto/echo-fabric-arch)，**不在本仓**；本仓 `source/modules/*` 是**用框架写的业务模块**，不是框架本身。

## 先选路：进程内还是进程外

| 判据 | 进程内 | 进程外 |
| --- | --- | --- |
| 要动宿主内部（服务表、会话、事件出口、工具注册表） | ✅ 唯一选择 | ❌ 只能经有限回呼 |
| 要与宿主共享类型（`Tool` trait、`BackendEvent` 等） | ✅ 同一份类型 | ❌ 只能过 JSON 帧 |
| 要故障隔离 / 独立重启 / 独立资源限额 | ❌ 崩了 Core 一起崩 | ✅ 独立 PID |
| 要独立发布、不随 Core 发版 | ❌ 跟着 Core 的构建 | ✅ 自带二进制 |
| 要给提示词加文本块、注册技能、声明命令 | ✅ 直接可用 | 部分（命令/文本块仅进程内） |

一句话：**功能深度优先选进程内，隔离与独立发版优先选进程外**。

## 最小形状与 `MountContext`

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

## 贡献面与依赖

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

## 挂载与验证

### 怎么让它被挂上

三步，缺一不可：

1. **进目录**：组合根 `source/modules/core/src/builtin_modules.rs` 里 `push_module(&mut catalog, your_crate::module(version))?`；
2. **进 `BUILTIN_MODULE_IDS`**（`agent-module-host/src/lib.rs`）：更新器校验、文档门禁与"内置还是外部"的判定都读它，漏登记会让三处校验静默变弱；
3. **进文档**：`document/modules/modules.md` 的内置模块表要有一行（`doc_catalog` 门禁会比对数量与 id）。

挂载层级由 `module.toml` 的 `kind` 决定（见 [模块开发指南](./module-authoring.md)「同一个文件也管内置模块」）：`tool` / `skill` / `provider` 每人格一份，其余进程级单例。**选错这一栏的典型症状是"监听端口被开了 N 次"或"第一个人格的适配器被第二个人格顶掉"**。

`modules.toml` 里写 `[[module]] id = "..." kind = "builtin" enabled = false` 可以关掉它（注册但不挂载）；**没写进文件的内置模块一律照旧挂载**。

### 验证清单

- `cargo test -p <你的 crate>`：`mount` 的服务缺席分支、disposer 撤销、命令/文本块内容；
- `cargo test -p echo-agent-core`：目录构造、`BUILTIN_MODULE_IDS` 双向相等、文档门禁；
- 起真进程看启动日志：`modules mounted mounted=[...]` 里有你的 id；`contributed_owners` 里有你的技能（如果登记了）；
- 关掉它再起一次：技能、命令、文本块都应当一起消失——这是"归属跟着生存期走"的反向验证。

---
prodoc: true
id: guide
title: "开发指南"
x: 348
y: 8568
link: ["frontend-boundary | 前后端职责边界", "testing | 测试策略", "documentation-guide | 文档规范"]
---

# 开发指南

> **定位**：EchoAgentCore 开发速查——仓库结构、关键抽象、关键流程、构建与测试；深入主题见各模块文档。读者：本仓库的开发者（含 Agent）。
> 相关文档：[架构总览](../overview/architecture.md)、[协议与数据流](../protocol/protocol.md)、[测试策略](./testing.md)、[文档规范](../documentation-guide.md)。

## 文档地图

全量分层导航见 [文档总览](../index.md)（每篇一句话定位）；开发者常用直达：

| 文档 | 内容 |
|---|---|
| [架构总览](../overview/architecture.md) | 架构脊柱：组合、crate、接缝、事件、会话、扩展点 |
| [框架（内核）](../core/frame.md) | 内核机制：组合与装配、服务定位、事件总线、模块宿主、进程结构 |
| [协议与数据流](../protocol/protocol.md) | 前后端线协议（management WS 契约） |
| [模块化设计](../modules/modules.md) | 模块模型、内置清单、能力开关与扩展方式 |
| [前后端职责边界](./frontend-boundary.md) | **开发准则**：能力归 Core、Panel 只渲染（判据 / 落地形态 / 降级 / 守护） |
| [测试策略](./testing.md) | 测试分层、Mock 夹具、质量门禁 |
| [文档规范](../documentation-guide.md) | 目录分层、单篇体例与模板 |
| [部署与自更新](../ops/deploy.md) | 安装、容器化、受控自更新 |
> 架构/Agent/Instance/Config 的通用细节通过源码注释（`//! module doc`）和 README 维护，避免文档与代码分叉。

## 仓库结构

```text
EchoAgentCore/
├── config/                    # echo-agent-core.toml 与 modules.example.toml
├── skills/                    # SKILL.md 技能定义（运行时热重载）
├── source/
│   ├── test/utils/            # echo-test-utils（开发依赖）
│   └── modules/
│       ├── echo-defs/                 # 领域词汇、trait 与 ToolRegistry，依赖 echo-context
│       ├── echo-config/               # TOML 原子读改写
│       ├── echo-protocol/             # BackendCommand / BackendEvent
│       ├── echo-session/              # 事件溯源会话机制
│       ├── echo-module-package/       # 模块包与 echo-module-pack 打包工具
│       ├── agent-module-host/         # 注册表、挂载计划、人格作用域与命令分发
│       ├── agent-module-loop/         # Agent 编排、TurnRunner、工具管道与 adapter
│       ├── agent-module-management/   # 管理面 WS、协议再导出与事件桥
│       ├── agent-module-tools/        # 注册表再导出、工具执行与内置工具集
│       ├── agent-module-shell/        # 持久 Shell 会话、工具与命令域
│       ├── agent-module-skills/       # 技能目录
│       ├── agent-module-provider-llm/ # provider 工厂与计量、脱敏装饰器
│       ├── agent-module-session/      # 会话持久化、工作窗口与归档
│       ├── agent-module-transcript/   # 时间线投影
│       ├── agent-module-federation/   # 联邦链路、工具路由与命令域
│       ├── agent-module-proxy/        # 出口代理
│       ├── agent-module-sanitize/     # 脱敏
│       ├── agent-module-self-update/  # 自更新
│       ├── agent-module-mcp/          # MCP 桥接子进程
│       └── core/                      # echo-agent-core 组合根与治理门禁测试
├── document/                  # ProDoc 文档群
├── npm/echo-agent/            # 容器化部署 CLI（Docker 编排；node:test 测试）
├── docker/entrypoint.sh       # Core 容器入口
├── packaging/systemd/         # 用户服务模板
├── scripts/                   # 安装器与受控更新器 + deps-policy.txt（依赖白名单单一真值）
├── Dockerfile                 # Core 容器镜像
└── Cargo.toml                 # Workspace 清单
```

包名与成员目录见根 `Cargo.toml` 的 `[workspace]` 和各成员清单。框架仓 `echo-fabric-arch` 提供 `echo-context`、`echo-module`、`echo-module-api`、`echo-module-loader`、`echo-module-sdk` 和 `echo-module-host`。Subagent、工作区、Panel 与 ProDoc 也来自独立仓库；各依赖的来源和版本以 `[workspace.dependencies]` 为准。

## 关键抽象与 Trait

**接缝 trait（定义层）**：

- `LlmProvider`（echo-defs）— LLM 后端接缝；providers：OpenAI/Anthropic/Ollama
- `Tool`（echo-defs）— LLM 可调用函数；`timeout_hint` 自声明执行超时
- `Skill` / `SkillMetadata`（echo-defs）— 技能词汇；`SkillRegistry` 在 `agent-module-skills`
- `ModuleInstance`（echo_defs::module_instance）— **平台接缝的唯一实现路径**：生命周期/收发/状态面；进程外实例由 `agent_module_loop::adapter::RemoteInstance` 实现该 trait。`InstanceRegistry` 同在 `echo_defs::module_instance`；`ConfigStore` 在独立的 `echo-config`（不认识任何配置段的语义）。平台专属管理动作不走能力扩展 trait，而是经 **`InvokeInstanceOp{instance, method, payload}`** 透传（模块侧 `custom` op 自行解释）——门控模式、名单、登录等取值因此是**参数字符串**而非共享枚举
- `ToolSpec`（echo_defs::module_instance，`ModuleInstance::tool_specs` 的返回类型）— 模块实例**向模型暴露的工具声明**（name / description / parameters / package / `visible_reply`）。远程模块实例 = 模块 `InstanceContribution.tools` 原样；组合根的通用桥（`source/modules/core/src/instance_tools.rs`）只做跨实例合并、`account` 寻址、出站闸门与 `invoke_custom` 透传，**不认识任何具体工具名**
- `Tool::produces_visible_output`（echo-defs）— 工具自声明「成功调用即产生平台可见输出」；循环据此置 `visible_reply` 信号，而不是按工具名清单判断
- `ChannelType` / `IncomingMessage` / `MessageTarget`（echo_defs::chat）— 跨模块实例边界的**消息词汇**（平台中立）；入站过滤在实例模块进程内做，宿主不持有过滤管道

**机制与运行时抽象**：

- `Ctx` / `EventBus` / `Disposer` / `ScopedRegistry`（echo-context）— 服务定位、类型化事件（Observe/Waterfall/Parallel/Serial）、可逆注册、作用域 shadowing
- `TurnRunner` / `ToolPipeline`（agent-module-loop）— turn/step 状态机与工具执行管道
- `EventLog` / `SessionEvent` / `derive_messages`（echo-session）— 事件溯源存储、日志投影
- `ConfigStore`（`echo-config` crate）— TOML 原子读改写（Agent 与模块实例共享，杜绝并发写覆盖）
- `InstanceHostConfig`（core::config）— **单平台的宿主配置视图**：`platform` / `shared`（透传表）/ `enabled` / `instances` / `launch`。`CoreConfig.instances: BTreeMap<String, InstanceHostConfig>`，`load()` 遍历 `[instances.<name>]` 全部平台
- `instance_deploy`（`source/modules/core/src/instance_deploy.rs`）— **只剩实例解析**：读 `[instances.<p>]` 实例表、按 persona 门控自动建档、推导默认 persona、把 persona 写回配置。**端口分配 / 容器名 / compose / 端口持久化已移交模块**（模块 `deploy` 模块）——它们是 NapCat 的部署形状，框架不持有（原 `mod.rs` + `napcat.rs` 两个文件已合并瘦身）
- `ModuleManifest` / `ModuleRegistry`（echo-module）— 模块清单与注册表；`echo-module-host` 提供 Transport（inproc/stdio）、监督、子进程限额与频率限额（**领域中立**），`RemoteInstance` / `RemoteTool` 的领域适配在 `agent_module_loop::adapter`
- `AgentMessageHook`（`agent-module-loop`）— 入站消息进入 agent 的落点（`on_incoming_message` 固有方法，**不是 trait 实现**）：组合根把模块 `submit_input` 队列接到它；平台输出必须走工具
- **平台回复指引**：由平台中立的边界块（`BoundaryKind::PlatformHook`，只说「走该平台的发送工具」）+ 该平台的 transport 技能（如 `qq-transport`，说明具体工具名与参数）承担；循环层不做代码校验/纠偏。框架文案里不出现平台名与平台技能名
- `FanoutHandle`（agent_module_management::bridge）— 多订阅者事件扇出（自动清理失效订阅者）；进程内 mpsc 路径不带扇出序号，生产 WS 路径带

## 编码约定

- **错误处理**：库 crate 用 `thiserror` 定义具体错误类型（如 `agent_module_federation::FederationError`）；`anyhow` 只用于应用层（`agent-module-loop` 的 harness 与 `echo-agent-core` 组合根）。库错误经 `?` 自动转为 `anyhow::Error`
- **锁**：持锁期间不 `.await` 的同步锁优先用 `parking_lot`（无中毒、`lock()` 直接返回 guard）；必须用 `std::sync` 锁的 crate 一律 `.lock().unwrap_or_else(std::sync::PoisonError::into_inner)`，生产代码不 `unwrap()` / `expect()` 锁（测试代码不限）
- **异步路径不阻塞**：async 函数及其同步调用链里不 `std::thread::sleep` / 自旋重试；阻塞 IO（git、子进程）经 `tokio::task::spawn_blocking`
- **文件规模**：单个源文件超过 ~1500 行（测试文件除外）即按职责拆子模块（`impl` 可分布在多个文件）
- **职责边界（准则）**：能力与事实归 Core，Panel 只渲染——「有哪些通道 / 字段生效吗 / 能不能查余额 / 限值多少」一律由 Core 经事件下发；前端不得保留第二份判断。判据、落地形态、降级契约与例外登记见 [前后端职责边界](./frontend-boundary.md)；机械守护是 Panel 的 `panel-renders-only.test.ts` 与 Core 的能力表一致性测试

## 关键流程

1. **平台入站**：实例模块（进程外）`submit_input` → 宿主有界队列 → per-instance worker → `AgentMessageHook::on_incoming_message` → 结构化 `<X_message_hook>` 输入（先过命令域）
2. **平台出站**：Agent 工具调用 → **实例模块声明的工具**（wire 侧 `echo_defs::capability::ToolDecl`，宿主侧落到 `ToolSpec`）→ 宿主通用桥 → `invoke_custom(<工具名>)` → 模块自行投递（框架不认识任何工具名）
3. **前端输入**：WS 命令帧 → `BackendCommand::SendMessage` → agent.process_message → `BackendEvent::AgentOutput`
4. **API 配置**：Panel /api → `UpdateApiConfig` → 应用 + ConfigStore 持久化 → `ApiConfigUpdated` 广播
5. **模块实例生命周期**：组合根按 `[instances.<platform>.module]` 拉起模块进程 → `InstanceContribution` 注册（含工具/UI/能力位）→ `StartInstance` → 模块自己连平台
6. **技能重载**：按需触发（`ReloadSkills` 命令 / 保存·删除技能后）→ 发现 SKILL.md → 保留启用状态 → 替换注册表（**覆盖全部运行人格**）→ 清提示词缓存（周期扫描已移除）
7. **自更新**：agent 经 bash 运行受管更新器（`update.sh` → echo-agent-core-update.service）→ 构建 → 原子替换 → Core 重启（排空优先）
8. **异步子任务**（`spawn_subagent`）：受理即返回子任务 id → 子 agent 隔离上下文执行 → 完成后经 `<subagent_event>` 钩子以新 turn 回报主 agent（见 [Subagent 模块](../modules/subagent.md)；旧「后台任务/并行分支」体系已删除）

## 构建、测试与门禁

```bash
# Core（Agent + 模块宿主 + management 服务）
cargo run --release -p echo-agent-core -- --config config/echo-agent-core.toml

# 全量测试（各 crate 单元 + proptest + 集成）
cargo test --workspace

# 质量门禁（本地三项；CI 另跑 deps-lint 与 npm-cli）
cargo clippy --workspace --all-targets
cargo fmt --all --check

# 指定 crate
cargo test -p agent-module-loop
```

### 治理门禁（CI）

- **依赖方向门禁**（单一真值 `scripts/deps-policy.txt`，双门禁共读）：`scripts/check-deps.sh`（CI `deps-lint` job）+ `source/modules/core/tests/module_dependency_direction.rs`（随 `cargo test` 跑）。每个 crate 一行**完整白名单**（不是增量），新增 crate 未登记即 fail-closed。新增依赖时按实际包名核对，`source/modules/core/` 对应 `echo-agent-core`。
- **平台无关门禁**（`source/modules/core/tests/platform_agnostic.rs`）：扫描 `source/modules/` 下的 Rust 代码，检查是否硬编码平台名；范围和例外以测试实现为准。
- **无全局态门禁**（`source/modules/core/tests/no_global_state.rs`）：全 source 扫 `static` + `OnceLock`/`LazyLock`，当前文件白名单为空。
- **文档门禁**：`source/modules/core/tests/doc_catalog.rs` 管工具目录新鲜度（`UPDATE_DOCS=1` 重新生成）+ 内置模块 id 不许漏 + `document/` 全树死链检查；`source/modules/core/src/doc_module_catalog.rs` 管各模块文档「服务与命令」节的新鲜度（`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`）
- **config 模板测试**（`source/modules/core/tests/config_template.rs`）：`config/echo-agent-core.toml` 必须是合法 TOML 且含运行时依赖的 section，防模板漂移；并入 `cargo test`
- **前端职责边界门禁**（`web/src/__tests__/panel-renders-only.test.ts`，Panel 仓）：非测试源码里出现 `provider === '…'`、`.includes('…​.com')` 或 `api-providers.ts` 里的具名通道条目即失败——拦「把能力知识抄回前端」，判据见 [前后端职责边界](./frontend-boundary.md)
- **跨仓库清单同步**（人工核对 + 测试守护）：新增/移除模块时——Core `BUILTIN_MODULE_IDS`（与 catalog 双向相等，测试守着）、更新器 `expected_ids`、Panel `PACKAGE_DISPLAY_NAMES`（**门控清单已删除**：按 `kind` 派生后由 Core 下发，见 `source/modules/agent-module-host/src/scope.rs`）；新增**模块类型**（`ModuleKind`）时 Core `as_str` wire 名与 Panel `MODULE_KIND_LABELS` 同改；协议新增命令/事件时 `echo-protocol` ⇄ `web/src/protocol.ts` 同改。守护测试：`capabilities.test.ts`（Panel 清单对齐）、`instance_manifests.rs` 的单测（Core `BUILTIN_MODULE_IDS` + 实例前缀 ⇄ 更新器 `expected_ids`；曾因 `orchestration` 移除后清单残留、每次更新误报缺 manifest 而补齐）、`update.sh` 模块感知校验（安装后核对二进制）、`protocol-sync.test.ts`（Panel 协议镜像：事件 reduce⊆union、联邦命令存在性快照、unit 命令字符串形态、禁止 `as unknown as` 双重断言绕过——补齐联邦 4 命令后归零）。详见 [模块化设计](../modules/modules.md)「新增包维度门控模块时的同步清单」

命令与 CI 作业矩阵见 [测试策略](./testing.md)「质量门禁（CI）」。

# EchoAgentCore

可独立部署的 **Agent 核心服务**：LLM agent 循环 + 工具/技能系统 + 会话记忆 + 模块体系，
通过 management WebSocket 向前端提供统一的命令/事件协议。

本仓库是 **Core（后端）**；Web 面板在独立仓库
[EchoAgentPanel](https://github.com/EchoLab-Auto/EchoAgentPanel)。平台接入（QQ / OneBot v11）
由**独立进程模块**提供——模块崩溃不影响内核。

```
 NapCat (QQ)                 EchoAgentCore                 EchoAgentPanel (Web)
 ┌──────────┐  reverse WS   ┌──────────────────────┐   WS/JSON   ┌─────────────┐
 │ OneBot11 │ ◄──────────►  │ echo-agent-core :3131 │ ◄─────────► │ :3132 连接方 │
 └──────────┘   :3131       │  Agent · Tools ·      │   :3132     └─────────────┘
                            │  Skills · Memory      │
                            └──────────────────────┘
```

**能力一览**：多 agent 人格与会话隔离 · 工具/技能热插拔 · 事件溯源记忆与压缩 ·
进程外模块（崩溃隔离 + 跨语言）· Core↔Core 联邦（多机去中心化）· 脱敏与 token 治理。

---

## 快速开始

```bash
curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh | bash
```

一条命令装完，浏览器开 `http://127.0.0.1:8080` 就是面板——前端产物随安装落盘，模块代码
编译在 Core 二进制里，无需额外配置（`--no-panel` 可跳过面板）。下面各节是这同一条路的
细节与变体（要跟代码走、要自更新，用[源码模式](#源码安装)）。

## 安装

### 两种模式

| 模式 | 需要什么 | 适合 |
|---|---|---|
| `--mode binary`（默认） | 只要 `curl tar sha256sum systemd` | 新机器、不想装编译链、临时验证 |
| `--mode source` | rust / cargo / git / cc（脚本会自动装）+ systemd | 想跟代码走、要自更新 |

两条路的**安装布局完全一致**（同一套路径、同一个 launcher、同一份 unit 与 `core.toml`
模板），所以 `uninstall.sh` 对两者通用，装过一种再装另一种是原地换装。

### 二进制安装

脚本从 GitHub release 取预构建产物（按 `uname -m` 选 x86_64 / aarch64），校验 `.sha256`、
核对 `manifest.json` 的架构与 glibc 基线后落盘，全程约 1 分钟。

**系统要求**：x86_64 需 glibc ≥ 2.34，aarch64 需 ≥ 2.39。基线读自产物 `manifest.json`，
不匹配直接拒绝（比启动时报 `GLIBC_2.xx not found` 清楚）；`--allow-glibc-mismatch` 可强行尝试。

**与源码安装的差异**：没有源码检出，所以不装 updater 单元、`modules.toml` 里
`echo-agent.selfupdate` 关掉，更新方式是重跑本脚本（幂等，配置保留）。

```bash
# 指定版本 / 本地 tarball / 先看它要做什么
curl -fsSL .../scripts/install.sh | bash -s -- --version v0.2.0
./scripts/install.sh --artifact ./echo-agent-core-0.2.0-linux-x86_64.tar.gz
./scripts/install.sh --dry-run
```

### 源码安装

无需先 clone：引导脚本会浅克隆仓库到临时目录、接力完整流程（前置依赖自动安装 → 受管
检出 → 构建 → systemd 服务）。

```bash
curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh \
    | bash -s -- --mode source
```

已 clone 时直接跑：

```bash
./scripts/install.sh --mode source [--no-start] [--no-deps]
./scripts/install.sh --dry-run          # 先看它要做什么
```

依赖走 apt / dnf / pacman / zypper；Rust 工具链缺失时走官方 rustup 用户级安装，无需 root。
`--no-deps` 只检查不安装。

源码模式装 updater 单元（自更新可用），并**从不创建或改写 `modules.toml`**——内嵌 Panel
与外部模块都不启用，要开哪一项自己在那份文件里写。

### 国内网络

GitHub / rustup / crates.io / release 产物在部分网络下缓慢或不可达，`--cn-mirror` 一键启用
镜像（默认 gh-proxy.com + rsproxy.cn，`=tuna` / `=ustc` 换站），二进制模式顺带把产物下载
也走同一个代理：

```bash
# 一键安装
curl -fsSL https://gh-proxy.com/https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh \
    | ECHO_CN_MIRROR=1 bash

# 已 clone
./scripts/install.sh --cn-mirror
# 关闭：--no-cn-mirror；只覆盖单环节：ECHO_GITHUB_PROXY / ECHO_CRATES_MIRROR / ECHO_DOWNLOAD_MIRROR / …
# 只加速产物下载（含纯代理域写法）：--mirror https://ghfast.top/https://github.com
```

默认全直连，每个环节失败自动回退官方端点。

### 装完之后

| 路径 | 用途 |
|---|---|
| `~/.local/bin/echo-agent-core` | Core 启动器（`--scope system` 时在 `/usr/local/bin`） |
| `~/.local/libexec/echo-agent-core/` | 运行二进制；**二进制安装**额外含 `web/`（内嵌面板前端） |
| `~/.config/echo-agent-core/core.toml` | 持久化配置 |
| `~/.local/share/echo-agent-core/source` | 受管 Git 检出（自更新源，**仅源码安装**） |
| `~/.local/state/echo-agent-core/` | 更新锁、版本与状态 |
| `echo-agent-core.service` | 常驻 Core 服务 |
| `echo-agent-core-update.service` | 一次性更新器（**仅源码安装**） |

配置、数据、状态无论哪种作用域都在 `~/.config` / `~/.local` 下；只有**可执行文件**
随作用域走。默认（user）落在 `~/.local`，`--scope system` 落在 `/usr/local`——因为
system 作用域下敲命令的人是 root 的登录 shell 或 `sudo`，而 `sudo` 会把 PATH 重置成
sudoers 里的 `secure_path`（不含用户家目录），装到 `~/.local/bin` 就等于装了个敲不出
来的命令。存量安装（旧版本 system 作用域也装 `~/.local`）重跑安装器会自动迁到
`/usr/local` 并清掉旧的那份，`--dry-run` 会先告诉你。

首装自动生成 `management_access_token`（32 字节随机 hex）——把 management WS 暴露到
局域网开箱即有认证。服务单元设 `NoNewPrivileges=true`，agent 无提权能力。

**要连 Core（喂给 Panel）**，一条命令给全 URL、令牌和可粘贴的配置片段：

```bash
echo-agent-core connect          # system 作用域加 sudo（配置归 root）
```

日常命令：

```bash
systemctl --user status echo-agent-core     # 看状态（system 作用域去掉 --user）
journalctl --user -u echo-agent-core -f     # 看日志
echo-agent-core port                        # 查看/修改监听端口
echo-agent-core token [--rotate]            # 只要裸令牌 / 轮换
echo-agent-core connect --json              # 机器读（脚本消费）
echo-agent-core --version                   # 版本（与 release tag 一致）
```

### 卸载与重装

```bash
./scripts/uninstall.sh                  # 保留配置与会话历史；--purge 连配置删；--dry-run 预览
./scripts/uninstall-remote.sh | bash    # 免 clone 版本
```

**重装就是先卸再装**——`uninstall` 默认保留 `core.toml`、会话历史、媒体库与用户技能层，
装回来配置还在：

```bash
./scripts/uninstall.sh && ./scripts/install.sh                  # 二进制
./scripts/uninstall.sh && ./scripts/install.sh --mode source
```

日常升级不需要重装：源码装用自更新（`echo-agent-core-update.service` 或面板按钮），二进制装
重跑 `install.sh`（幂等，配置保留）。以最新模板重置配置用 `--overwrite-config`（旧 `core.toml`
备份为 `.bak-<epoch>`，token 沿用）。

## 容器部署

两种用法，按"谁来管服务"选：

| 方式 | 服务由谁管 | 适合 |
|---|---|---|
| [官方镜像](#官方镜像推荐) | 容器进程本身，**不依赖 systemd** | 一条命令起 core + panel + napcat |
| [容器内 systemd 安装](#容器内-systemd-安装) | 容器里的系统 init，脚本与物理机安装同一套 | 复刻完整安装布局、自己管服务 |

### 官方镜像（推荐）

```bash
npx @echolab-auto/echo-agent up      # core + panel + napcat 三容器，面板在 :8080
```

包源码见 [`npm/echo-agent/`](npm/echo-agent/)，镜像发布见 `.github/workflows/docker.yml`；也可
手动构建运行：

```bash
docker build -t echo-agent-core .
docker run -v ./config:/config -v ./data:/data -p 3131:3131 -p 3132:3132 echo-agent-core
```

镜像内置 docker CLI（可选挂 `/var/run/docker.sock`：QR 取图 / 文件桥 / NapCat 管理），并
**自带 QQ 适配器模块**（`echo-adapter-qq`，独立仓
[`agent-module-adapter-qq`](https://github.com/EchoLab-Auto/agent-module-adapter-qq)）：适配器
自 2026-10 起是进程外模块，Core 按平台名派生去 PATH 里找它，装成派生名后容器模板不需要写
`module.command`。

### 外置模块的版本口径

外置模块（QQ 适配器 + 任务清单）默认跟上游 `main`，那是**本地开发入口**——`--locked` 失败会
退化为无锁构建，同一份源码重跑可能拿到不同模块。正式构建（版本 tag 的镜像）从唯一锁定表
[`packaging/external-modules.lock`](packaging/external-modules.lock) 取**完整提交 SHA**，
`--locked` 且无兜底，实际 SHA 写进 OCI 标签与镜像内文件：

```bash
# 本地想复现正式镜像
docker build \
  --build-arg MODULE_SOURCE=official \
  --build-arg EXTERNAL_MODULES_SUMMARY="$(bash scripts/release/external-modules.sh oci-summary)" \
  -t echo-agent-core:local .
```

口径与追溯方式（含"镜像身份是 digest 不是 tag"）见
[部署文档](document/ops/deploy.md#外置模块来源packagingexternal-moduleslock唯一真值)。

### 容器内 systemd 安装

要点只有一条：**容器必须跑 systemd**。`docker run ubuntu:24.04` 没有 init，脚本会在
`systemctl` 检查处拒绝（服务管不起来，装了也用不了）。

```bash
docker run -d --name echo-agent \
  --privileged --cgroupns=host \
  -v /sys/fs/cgroup:/sys/fs/cgroup:rw \
  --tmpfs /run --tmpfs /run/lock \
  -p 8080:8080 \
  ubuntu:24.04 /sbin/init
```

容器里没有 user manager，用 `--scope system` 安装（国内网络末尾再加 `--cn-mirror`）：

```bash
docker exec echo-agent bash -c '
  apt-get update -qq && apt-get install -y -qq curl ca-certificates &&
  curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh \
  | bash -s -- --mode binary --scope system'
```

**要从容器外访问面板，必须改配置**：内嵌 Panel 默认只监听 `127.0.0.1:8080`，而 docker 的
端口映射往容器 IP 转发、不会落到容器的回环上。非回环地址必须**显式放行并配令牌**，否则
模块拒绝启动（安全边界，不会静默裸奔）：

```bash
docker exec echo-agent sh -c '
  openssl rand -hex 32 > /root/.config/echo-agent-core/panel-token
  chmod 600 /root/.config/echo-agent-core/panel-token
  cat >> /root/.config/echo-agent-core/modules.toml <<EOF

[module.config]
bind = "0.0.0.0:8080"
allow_remote = true
access_token_secret_file = "/root/.config/echo-agent-core/panel-token"
EOF
  systemctl restart echo-agent-core'
```

令牌文件内容即浏览器要输入的访问令牌（至少 16 位，短于此会被拒绝）。

漏配 `allow_remote` 时 Core 起不来，且因为 `Restart=always` 会一直重启（`systemctl is-active`
显示 `activating`）——原因在日志里：

```bash
journalctl -u echo-agent-core -n 20 | grep "内嵌 Panel"
# 内嵌 Panel 的 bind "0.0.0.0:8080" 不是回环地址；要对外暴露请同时配置
# access_token_secret_file 与 allow_remote=true
```

验证（默认回环、未配令牌时；配了令牌后同一路径要带 `Authorization: Bearer`，否则 401）：

```bash
docker exec echo-agent curl -s http://127.0.0.1:8080/api/panel-identity
# {"panel_key_set":false,"discover":false,"embedded":true}
```

---

## 配置

模板与内联注释：[`config/echo-agent-core.toml`](config/echo-agent-core.toml)。最常改的几项：

| 段 | 用途 |
|---|---|
| `[agent]` | provider / model / base_url / api_key（env 覆盖：`OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `DEEPSEEK_API_KEY`）、记忆预算、技能目录、多 API profile |
| `[core]` | `management_address`（默认 `0.0.0.0:3132`）、`management_access_token` |
| `[instances.<platform>]` | 平台实例——Core 只读 `enabled` 与启动段，**其余键原样透传模块**（旧名 `[adapters.<platform>]` 仍认，别同时写） |
| `[federation]` | Core↔Core 联邦；**零配置默认开启**，缺省合并至管理端口 |

前端设置视图发起的修改由 Core 经 `ConfigStore` 原子写回该文件。
完整配置语义见 [部署与自更新](document/ops/deploy.md) 与 [配置持久化](document/core/config-persistence.md)。

**开发运行**（改本仓库代码时）：

```bash
cp config/echo-agent-core.toml config/echo-agent-core.local.toml   # 填 api_key
cargo run -- --config config/echo-agent-core.local.toml
cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings
```

## 文档索引

文档群按 [ProDoc](https://github.com/EchoLab-Auto/DocRenderer) 组织，入口
**[document/index.md](document/index.md)**（`echo-prodoc view document/` 可视化浏览）。

**架构与实现**

| 文档 | 内容 |
|---|---|
| [overview/architecture.md](document/overview/architecture.md) | 架构总览：crate 布局、能力接缝、扩展点 |
| [core/frame.md](document/core/frame.md) | 框架内核：装配、服务定位、事件总线、模块宿主、进程结构 |
| [core/core.md](document/core/core.md) | Core 后端入口：组成与运行速览 |
| [core/agents.md](document/core/agents.md) | 多 Agent 与会话：persona、能力隔离 |
| [core/agent-loop.md](document/core/agent-loop.md) | Agent 循环：turn/step 状态机 |
| [core/memory.md](document/core/memory.md) | 会话记忆：事件溯源、投影、压缩 |
| [core/multimodal.md](document/core/multimodal.md) | 多模态输入 |
| [core/config-persistence.md](document/core/config-persistence.md) | 配置原子持久化 |
| [core/security-redaction.md](document/core/security-redaction.md) | 脱敏出口卡口与保证边界 |
| [core/logging.md](document/core/logging.md) | 日志与可观测性：通道分工、打点约定、轮转 |

**扩展系统（模块 / 工具 / 技能）**

| 文档 | 内容 |
|---|---|
| [modules/modules.md](document/modules/modules.md) | 模块化设计：模型、内置清单、进程外模块 |
| [modules/module-authoring.md](document/modules/module-authoring.md) | **模块开发指南**（外部作者入口） |
| [modules/tools.md](document/modules/tools.md) | 工具系统：注册分发、路径约定、调用治理 |
| [modules/skills.md](document/modules/skills.md) | 技能系统：分层、SKILL.md、热重载、Git 安装 |
| [modules/subagent.md](document/modules/subagent.md) | Subagent 模块 |
| [agent-module-adapter-qq](https://github.com/EchoLab-Auto/agent-module-adapter-qq) | QQ 实例模块（独立仓：实现 + 门控文档） |

**协议与联邦**

| 文档 | 内容 |
|---|---|
| [protocol/protocol.md](document/protocol/protocol.md) | 前端 ⇄ Core 线协议契约（`ws://<management_address>` JSON 文本帧） |
| [federation/federation.md](document/federation/federation.md) | 多机去中心化联邦：链路 / 远程工具 / 委派 / 安全模型 |

**运维与开发**

| 文档 | 内容 |
|---|---|
| [ops/deploy.md](document/ops/deploy.md) | 一键安装、systemd、受控自更新、回滚 |
| [dev/guide.md](document/dev/guide.md) | 开发指南：仓库结构、关键抽象、编码约定、门禁 |
| [dev/testing.md](document/dev/testing.md) | 测试策略 |

**仓库结构**：`source/` 按层分目录（`defs → context / session / loop / tool / shell →
protocol / federation → module → backend → core`），逐 crate 职责见
[架构总览的 crate 表](document/overview/architecture.md)。

## 从 EchoAgentPanel 单体仓库迁移

旧部署（`echo-agent-panel-core.service`）迁到本仓库，Panel 端无需改动（协议兼容）：

```bash
systemctl --user disable --now echo-agent-panel-core.service
mkdir -p ~/.config/echo-agent-core
cp ~/.config/echo-agent-panel/core.toml ~/.config/echo-agent-core/core.toml
```

## 许可

MIT，见 [LICENSE](LICENSE)。

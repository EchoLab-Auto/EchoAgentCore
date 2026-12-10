---
prodoc: true
id: deploy
title: "部署与自更新"
x: 348
y: 7896
---

# 部署与自更新

> **定位**：本文是部署与运维手册——安装（`scripts/install.sh` 的 `--mode binary`／`--mode source` 两种模式、curl | bash 一键）、容器化部署（npm + Docker）、systemd 服务布局、受控自更新与回滚、日常体检。读者：部署与运维 EchoAgent 的操作者。
> 相关文档：[协议与数据流](../protocol/protocol.md)、[框架（内核机制）](../core/frame.md)（进程结构）、[开发指南](../dev/guide.md)。

EchoAgent 以 systemd **用户服务**运行（Core + Panel 各自独立）。安装器是同一个 `scripts/install.sh`，由 `--mode` 选择形态（**默认 `binary`**）：

- `--mode source`：源码托管于受管 git 仓库，更新走 oneshot 更新单元（构建 → 原子替换 → 重启）；
- `--mode binary`：下载预构建产物落盘，没有源码检出，更新方式是重跑安装器，自更新模块在 `modules.toml` 里显式关闭（见「二进制安装」一节）。

合并成一个入口（2026-11）的原因是两条路共享同一套布局与同一份 unit/core.toml 模板——共享的东西写两遍必然漂移。

## 服务与文件布局

下表按**默认（user 作用域）**写。`--scope system` 安装时，`<prefix>` 从 `~/.local`
换成 `/usr/local`（可执行文件：launcher、`libexec/`、`modules/`、内嵌前端），而
配置 / 数据 / 状态仍在 `~/.config` / `~/.local` 下——见下文「system 作用域的落点」。

| 组件 | 服务单元 | 二进制/静态目录 | 管理仓库 |
| --- | --- | --- | --- |
| Core | `echo-agent-core.service` | `<prefix>/libexec/echo-agent-core/echo-agent-core-bin` | 源码安装：`~/.local/share/echo-agent-core/source`；二进制安装：无 |
| Panel | `echo-agent-panel.service`（独立形态）/ 无单元（内嵌形态） | `~/.local/libexec/echo-agent-panel/{echo-agent-panel-bin,web}` / 内嵌前端 `<prefix>/libexec/echo-agent-core/web` | 同上 |
| 更新 | `echo-agent-core-update.service` / `echo-agent-panel-update.service` | — | 仅源码安装 |

- Core 工作目录：源码安装是 `~/.local/share/echo-agent-core/source`，二进制安装是 `~/.local/share/echo-agent-core`；配置：`~/.config/echo-agent-core/core.toml`
- Panel 配置：`~/.config/echo-agent-panel/panel.toml`（`[server].bind_address`、`[core].connect_url` 指向 Core management WS）；内嵌形态没有独立配置文件，端口改在 `modules.toml` 的 `[module.config] bind`
- 更新状态：`~/.local/state/echo-agent-{core,panel}/update-status`；安装回滚快照在 `~/.local/state/echo-agent-core/install-rollback/`（事务期间存放 binary/updater/launcher/服务单元/core.toml/revision/status，安装成功后清空；安装失败时保留现场）

## 安装（install.sh）

`scripts/install.sh` 是唯一安装入口（默认 Linux + systemd user，无需 root、不动系统目录；`--scope system` 时写 `/etc/systemd/system` 与 `/usr/local`，需要 root）。`--dry-run` 可预演全部路径。`--mode binary|source` 选形态，`--binary` / `--source` 是别名，**缺省 `binary`**；模式专属参数用错只告警不拒绝（外部编排脚本常把一整组开关一起传进来，硬拒绝会让无害组合直接失败）：

- 尊重 `ECHO_PREFIX` / `XDG_CONFIG_HOME` / `XDG_DATA_HOME` / `XDG_STATE_HOME`
- 已存在的配置文件保留；重复执行 = 刷新二进制、updater 与服务单元；`--overwrite-config` 以最新模板重写 core.toml（旧文件备份为 `core.toml.bak-<epoch>`；`management_access_token` 沿用旧值，Panel/对端无需换令牌）
- 安装是事务性的：release 构建完成后快照现有文件，健康检查失败自动恢复并重启旧 Core
- 服务默认挂在 `default.target`；开机免登录自启需 `sudo loginctl enable-linger "$USER"`
- **CLI 入口（launcher）**：user 作用域 `~/.local/bin/echo-agent-core`，system 作用域 `/usr/local/bin/echo-agent-core`（包装脚本自动注入 `--config`，即上方「管理子命令」的入口）。user 作用域的该目录必须在 PATH 中——安装脚本结束时会检测、缺失即打印修复命令；首装后**同一会话**里若提示 `command not found`：`export PATH="$HOME/.local/bin:$PATH"` 或重开终端/重新登录即可（登录 shell 经 `~/.profile` 自动加入；注意 `~/.profile` 的 PATH 片段只在登录时加载，且要求目录当时已存在）。若重新登录后仍找不到，把该 export 一行加进 `~/.profile`；也始终可用绝对路径
- 卸载：`./scripts/uninstall.sh`（保留配置与用户数据——媒体库 `media/`、用户技能层 `skills/`）/ `--purge`（连配置目录与数据一起删）
- 重装 = 先卸再装：`./scripts/uninstall.sh && ./scripts/install.sh [--mode source]`。`uninstall` 默认保留 `core.toml`、会话历史、媒体库与用户技能层，所以装回来配置还在；二进制与服务单元全部换新。没有单独的 `reinstall.sh`——它原来的三步（卸载→重装→刷新）就是这两条命令，写出来比藏一层转发更清楚（此前它还会在源码安装里先删掉自己的检出目录，见下）

### system 作用域的落点

`--scope system` 把 `<prefix>` 定成 `/usr/local`（可用 `--prefix` / `ECHO_PREFIX` 覆盖），
而不是 `$HOME/.local`。理由不是审美：system 作用域下敲命令的人是 root 的登录 shell
或 `sudo`，而 **sudo 按 sudoers 的 `secure_path` 重置 PATH**
（Debian/Ubuntu 默认 `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`），
root 登录 shell 的默认 PATH 同样不含 `/root` 下任何目录。装到 `/root/.local/bin` 的
结果是：服务跑得好好的，`sudo echo-agent-core token` 却连命令都找不到（安装器结尾那句
PATH 提示只对当前 shell 有效，对 sudo 无效）。

配置 / 数据 / 状态仍按**运行用户的家目录**推导，所以换落点只影响可执行文件：

| 内容 | user 作用域 | system 作用域 |
| --- | --- | --- |
| launcher | `~/.local/bin/echo-agent-core` | `/usr/local/bin/echo-agent-core` |
| 运行二进制 | `~/.local/libexec/echo-agent-core/` | `/usr/local/libexec/echo-agent-core/` |
| 模块 | `~/.local/libexec/echo-agent-core/modules/` | `/usr/local/libexec/echo-agent-core/modules/` |
| 配置 | `~/.config/echo-agent-core/core.toml` | 同左 |
| 数据 / 状态 | `~/.local/share/echo-agent-core/`、`~/.local/state/echo-agent-core/` | 同左 |

**存量迁移**：本版本之前的 system 安装也落在 `$HOME/.local`。安装器按单元里的
`ExecStart=` 认出它（只认那一行指向旧路径的单元，其他情况一概不碰），把新落点装好
之后删掉旧的 launcher 与 `libexec/`；`--dry-run` 的 `migrate:` 行会先列出将删除的
落点。`uninstall.sh` 与 `update.sh` 用同一套规则，否则会出现"装到 `/usr/local`、
卸载却去删 `$HOME/.local`"的假成功。

### curl | bash 一键安装/卸载（免 clone）

```bash
# 安装（Core）
curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh | bash

# 卸载（保留配置与会话历史）
curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/uninstall-remote.sh | bash
# 连配置一起删
curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/uninstall-remote.sh | bash -s -- --purge
```

机制与要点：

- **bootstrap 接力（仅源码模式）**：源码模式需要仓库里的资产（受管检出源头、`update.sh`、config 与 unit 模板），因此非 git 检出环境（curl 管道）运行时脚本先把仓库浅克隆到临时目录、exec 其中的 install/uninstall 脚本接力。**二进制模式不 clone、也不要求 git**——它的全部输入都在 release 产物里
- **前置依赖自动装（仅源码模式）**：git/cc/pkg-config 等系统命令经发行版包管理器（apt/dnf/pacman/zypper）自动补齐；cargo 缺失时走官方 rustup 用户级安装（无需 root）；`--no-deps` 只检查不安装。二进制模式只检查 `tar`/`install`/`sha256sum`/`curl`，缺了就报错让人装（不自动装包）
- **首装自动生成 `management_access_token`**（32 字节随机 hex）——暴露 management WS 到局域网开箱即有认证；token 在 `core.toml` 可查，重装/卸载（不带 `--purge`）不丢
- **私有仓库**：`ECHO_REPOSITORY_URL` 指定 SSH 或镜像地址（`ECHO_REPOSITORY_URL=git@github.com:... curl ... | bash`）；公开仓库匿名可直接跑
- 耗时：二进制模式约 1 分钟（只下载 15MB 产物 + 落盘）；源码模式约 10-20 分钟（rustup + release 构建），构建期不影响现有服务

### 国内网络（镜像加速）

GitHub 克隆 / rustup / crates.io 在部分网络（典型：国内直连）下缓慢或不可达；
`--cn-mirror` 一键启用镜像（默认组合：GitHub 克隆走 `gh-proxy.com`、Rust
生态走 `rsproxy.cn`；`--cn-mirror=tuna` / `=ustc` 可换镜像站）：

```bash
# 一键安装：镜像拉取脚本本身 + 镜像克隆/构建（raw.githubusercontent.com 直连不可达时）
curl -fsSL https://gh-proxy.com/https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh \
    | ECHO_CN_MIRROR=1 bash

# 本地（已 clone 仓库）
./scripts/install.sh --cn-mirror
# 关闭：--no-cn-mirror / ECHO_CN_MIRROR=0；先核对配置：加 --dry-run
```

- 单环节覆盖（不必开总开关，只加速需要的环节）：`ECHO_GITHUB_PROXY`
  （GitHub 克隆代理前缀）、`ECHO_RUSTUP_INIT_URL`、`ECHO_RUSTUP_DIST_SERVER`、
  `ECHO_RUSTUP_UPDATE_ROOT`、`ECHO_CRATES_MIRROR`（`sparse+https://…`）
- 语义：默认全直连（不改变既有行为）；每个环节失败自动回退官方端点；
  crates 镜像在构建前做可达性预检
- 与依赖自动安装的配合：curl|bash 引导阶段缺 git 时同样自动安装
  （root/sudo + 可识别包管理器），无需预先手装 git

### 服务加固

长驻 `echo-agent-core.service` 与 oneshot 更新单元均设 `NoNewPrivileges=true`——agent 不再提供 setuid 提权（`run_sudo` 已废弃移除），两个单元都限制被攻破进程/构建脚本的提权面。

## 二进制安装（`--mode binary`，默认）

**不装编译链**的投放路径：下载预构建产物解包落盘，不需要 rust / cargo / git / cc。
既然是默认值，`install.sh` 不带参数就是这条路径；`--binary` 与 `--mode binary` 等价，纯为可读性写的。
适用场景是新机器（干净的服务器、临时验证环境）与"不想为了跑服务装一整套 Rust 工具链"的部署。

```bash
# 一键（自动取 latest release，按 uname -m 选 x86_64 / aarch64）
curl -fsSL https://raw.githubusercontent.com/EchoLab-Auto/EchoAgentCore/main/scripts/install.sh | bash

# 指定版本
curl -fsSL .../install.sh | bash -s -- --version v0.2.0

# 本地 tarball / 直链
./scripts/install.sh --artifact ./echo-agent-core-0.2.0-linux-x86_64.tar.gz
./scripts/install.sh --artifact https://example.com/artifact.tar.gz
./scripts/install.sh --dry-run          # 只打印计划，不联网不落盘
```

预构建产物由 `.github/workflows/release.yml` 在 tag `v*` 上生成，每个架构一个
tarball（`echo-agent-core-<ver>-linux-<arch>.tar.gz`）加 `.sha256` 侧车。产物内容
（去向按默认 user 作用域写；`--scope system` 把 `~/.local` 换成 `/usr/local`）：

| 路径 | 去向 |
| --- | --- |
| `bin/echo-agent-core-bin` | `~/.local/libexec/echo-agent-core/echo-agent-core-bin` |
| `web/` | `~/.local/libexec/echo-agent-core/web`（内嵌 Panel 前端） |
| `skills/` | `~/.local/share/echo-agent-core/skills-builtin/` |
| `config/echo-agent-core.toml` | 配置模板（仅首装或 `--overwrite-config` 时写入） |
| `systemd/echo-agent-core.service.in` | unit 模板（与源码安装**同一份**） |
| `manifest.json` | 版本 / 架构 / commit / glibc 基线 |

### 与源码安装的关系

两者**布局完全一致**（同一套路径推导 `derive_paths`、同一个 launcher、同一份 unit
模板、同一份 core.toml 模板），受 `source/modules/core/tests/install_binary_mode.rs`
守护（该测试数 `derive_paths` 的定义次数：出现第二份 = 两种模式开始漂移）：

- `scripts/uninstall.sh` 对两种安装通用；
- 装过一种再装另一种 = **原地换装**，不会并存两套；
- 二进制装法会清理残留的 `echo-agent-core-update.service`（源码装的遗留）。

差异只有三处，都是"没有源码检出"的必然后果：

| 项 | 源码安装 | 二进制安装 |
| --- | --- | --- |
| 工作目录（unit `WorkingDirectory`） | `~/.local/share/echo-agent-core/source` | `~/.local/share/echo-agent-core` |
| 更新方式 | `echo-agent-core-update.service` 跑 `cargo build` | 重跑 `install.sh --mode binary`（幂等） |
| 自更新模块 | 启用 | 在 `modules.toml` 里 `enabled = false` |

### 内嵌 Panel（零配置）

Panel 的**模块代码编译在 Core 二进制里**（`agent-module-panel`，id
`echo-agent.panel.web`），二进制安装不装第二个二进制；缺的只有前端产物。
安装器把它放到 Core 二进制同级的 `web/`——这是内嵌模块 `static_dir_candidates`
的第一个可判定命中项，因此**不需要写 `static_dir`**。

安装器在首装的 `modules.toml` 里显式启用它（模块默认不挂载、不监听）：

```toml
[[module]]
id = "echo-agent.panel.web"
kind = "builtin"
enabled = true

[module.config]
bind = "127.0.0.1:18081"     # 可选；默认 127.0.0.1:8080
```

装完浏览器开 `http://127.0.0.1:8080` 即是面板；`GET /api/panel-identity` 的
`embedded` 为 `true` 可以确认形态。`--no-panel` 跳过启用（只装 Core）。

> 若想复用**独立 Panel** 的前端产物，把 `static_dir` 指过去即可；两条形态共用
> 同一条中继代码路径，功能一致，差别只在生命周期（内嵌时面板与 Core 同生共死）。

### 校验与拒绝

安装器默认**只接受带 `.sha256` 侧车的产物**（`--skip-checksum` 才放行），并在落盘前
拒绝三类不可能工作的组合：

| 检查 | 行为 |
| --- | --- |
| SHA256 不符 / 缺侧车 | 直接失败，列出期望值与实际值 |
| `manifest.arch` 与本机 `uname -m` 不符 | 直接失败（拿错了架构的包） |
| 本机 glibc < `manifest.glibc_min` | 直接失败并给出两侧版本（否则启动时报 `GLIBC_2.xx not found`，没有指向性）；`--allow-glibc-mismatch` 可强行尝试 |

安装本身仍是事务性的：落盘前快照现有二进制 / 前端 / launcher / unit / 配置，
任一步失败（含启动后健康检查不通过）整体还原并重启旧 Core，状态写入
`~/.local/state/echo-agent-core/update-status`（`state=rolled_back`）。

### 产物矩阵与可复现性

- **版本号单一真值**：`Cargo.toml` 的 `[workspace.package] version`（17 个成员
  crate 全部 `version.workspace = true` 继承）。发版流程 = `scripts/bump-version.sh
  <ver>` → 提交 → 打 tag `v<ver>`。`release.yml` 在两处 fail-closed：构建前核对
  tag 与 `Cargo.toml` 相等，构建后再让二进制 `--version` 自报一次。
  为什么需要：v0.2.0 曾出现"产物装上去 `--version` 打印 0.1.0"——`--version`、
  联邦 Hello 的 version 字段、面板模块清单读的都是 `CARGO_PKG_VERSION`，与 tag
  毫无关系，两者不一致的产物不该存在。
- 架构：`x86_64`（**`ubuntu-22.04`**）与 `aarch64`（`ubuntu-24.04-arm` 原生 runner）。
  aarch64 用原生机器而不是交叉编译：`ring` 含 C 代码，交叉编译要额外准备
  aarch64 的 `cc` 与 sysroot，维护成本高于直接换 runner。
- **glibc 基线 = 构建机的 glibc**（符号版本向上绑定），所以 x86_64 刻意用 22.04：
  实测在 24.04 上构建的 Core 需要 `pidfd_spawnp`/`pidfd_getpid`（GLIBC_2.39）与
  `__isoc23_sscanf`（2.38），在 Ubuntu 22.04（2.35）上直接跑不起来。aarch64 没有
  22.04 的托管 runner，那两个产物下限确实是 2.39。
- 下限不靠"构建机版本"抄：`manifest.json` 的 `glibc_min` 用 `objdump -T` 从**产物
  符号表**取最高 `GLIBC_x.y`，读不到才退回构建机版本。安装器据此在装之前拦截。
- 面板前端从 `Cargo.lock` 里 pin 住的 panel commit 构建，不用 `branch = main`
  现取——同一个 tag 必须构建出相同内容。

### 国内网络

```bash
# `--cn-mirror` 在二进制模式下顺带把产物下载指向同一个 GitHub 代理
# （两种模式只记一个开关，不必分别记 --mirror）
curl -fsSL .../install.sh | bash -s -- --cn-mirror

# 只加速产物下载：--mirror 支持两种写法
curl -fsSL .../install.sh | bash -s -- --mirror https://ghfast.top/https://github.com
curl -fsSL .../install.sh | bash -s -- --mirror https://proxy.example
# 或环境变量
ECHO_DOWNLOAD_MIRROR=https://ghfast.top/https://github.com ./scripts/install.sh
```

## 容器化部署

除宿主 systemd 安装外的第二条投放路径：**npm 编排 + 官方镜像**——
`npx @echolab-auto/echo-agent up`（包源码在仓库 `npm/echo-agent/`）。

- 形态：本包只生成 `docker-compose.yml` + 配置模板并代理 `docker compose`
  （`init / up / down / restart / update / logs / status / doctor`）；
  运行全部在容器里（core + panel + napcat 三容器，专用网络 `echo-agent`）
- 互访：容器间一律 compose 服务名——Panel `ws://core:3132`；
  NapCat 反向 WS `ws://core:3131`、OneBot HTTP `http://napcat:3000`
  （与宿主安装的 `localhost` / `host.docker.internal` 寻址不同，模板已写好）
- 数据：`~/.echo-agent/{config,data}` 绑定挂载——config 放 core.toml/panel.toml
  与会话 JSON，data 放媒体库（`ECHO_MEDIA_DIR=/data/media`，与 Panel 的
  `[server] media_dir` 必须一致）与文件下载
- docker socket：compose 默认挂 `/var/run/docker.sock` 进 core 容器，供
  QR 取图（`docker exec`）与发送文件桥接（`docker cp`）；不挂时自动降级
  （QR 走 WebUI、文件走 HTTP 桥），NapCat 容器本身由 compose 管理
  （`core.toml` 里 `napcat_auto_start=false`）
- 镜像：`ghcr.io/echolab-auto/echo-agent-{core,panel}:latest`（两个仓库根目录
  各有 `Dockerfile`，`.github/workflows/docker.yml` 在版本 tag 上发布）；
  无预发布镜像时按仓库 Dockerfile 本地构建，改 `.env` 指向 `:local`
- 与宿主安装**不要同时跑**：容器名（`napcat`）与端口（8080/6099）冲突，
  `echo-agent doctor` 会检测并提示

### 外置模块来源：`packaging/external-modules.lock`（唯一真值）

QQ 适配器与任务清单是**外部仓**（各自独立 workspace + Cargo.lock），Core 的
`Cargo.lock` 管不到它们。两个正式产物——原生 tarball（`release.yml`）与版本
tag 的容器镜像（`docker.yml` → Dockerfile 的 `modules-official` 阶段）——**共用
同一张锁定表**，表里只写完整 40 位提交 SHA：

```
module checklist  https://github.com/EchoLab-Auto/agent-module-checklist  9ec7aad…  agent-module-checklist  image,tarball
module adapter-qq https://github.com/EchoLab-Auto/agent-module-adapter-qq bf7733f…  agent-module-adapter-qq image
```

- **为什么不能写 tag / 分支名**：两者都会移动。`main` 的 HEAD 每天都在变，
  tag 也能被强推；写它们等于"同一个 v0.3.0 重跑会得到不同产物"，而"v0.3.0
  的产物"必须是一个确定的东西。`scripts/release/external-modules.sh validate`
  会直接拒绝非 40 位 SHA 的条目。
- **为什么必须是公开可取且可锁定构建的提交**：正式路径按匿名 https 浅拉取
  该 SHA、就地 `cargo build --locked`。本地未推送的提交 CI 拉不到；该提交
  缺 `Cargo.lock` 或 lock 已过期，构建会失败。
  `scripts/release/test-external-modules.sh --remote` 验证提交可匿名获取且包含锁文件；
  锁文件是否有效由正式路径的 `cargo build --locked` 验证。
- **改一个模块版本**：改表里的 SHA → 提交 → 跑一次上面那条命令。正式入口
  在动手前都会 `validate`，Dockerfile 还会把传入的摘要与表逐字比对（不一致
  直接构建失败，避免标签与镜像内容对不上）。

### 可追溯：记 SHA / 记 digest，不记 tag

| 产物 | 记录位置 | 内容 |
| --- | --- | --- |
| 原生 tarball | `manifest.json` 的 `external_modules` | 每个模块的 `repo` + 完整 `commit` |
| 容器镜像 | OCI 标签 `io.echo.external-modules.revisions` | `key@<40 位 SHA>,…` |
| 容器镜像（可离线查） | 镜像内 `/usr/local/share/echo-agent-core/external-modules.txt` | 同上（registry 标签进不去时仍可核对） |
| 容器镜像身份 | `docker.yml` 的 `image-digest` artifact | `ghcr.io/…@sha256:…` + 模块 SHA + 源 revision |

镜像的**身份是 digest，不是 tag**：`latest` / `v0.3.0` 都是会移动的别名，
同一个 tag 可以被重新推送指向完全不同的内容。要 pin 一个镜像，用
`ghcr.io/echolab-auto/echo-agent-core@sha256:…`（见 `image-digest.json`）。
`npm` 的 compose 模板当前仍默认 `:latest`——改用 digest 需要"已发布且验证过的
真实 digest"，是独立的一步，不在本表的能力范围内。

### 开发入口（本地 `docker build .`）与正式入口的隔离

本地直接 `docker build .` 仍是旧行为：`ADAPTER_REF` / `CHECKLIST_REF` 默认
`main`，`--locked` 失败退化为无锁构建——方便跟上上游主线联调，但同一份源码
重跑可能得到不同模块。这条路径**不是发布路径**：它写不出模块摘要标签（标签
值是 `unlocked-dev`），CI 也从不使用它。正式构建必须显式：

```bash
docker build \
  --build-arg MODULE_SOURCE=official \
  --build-arg EXTERNAL_MODULES_SUMMARY="$(bash scripts/release/external-modules.sh oci-summary image)" \
  -t echo-agent-core:local .
```

结构上两者是**不同的构建阶段**（`modules-dev` / `modules-official`）：未选中的
阶段根本不会执行，开发路径的"退回 main / 退回无锁"在正式构建里连跑的机会
都没有。

## 更新流程（update.sh）

- `--local`（默认）：构建当前源码树（含未提交改动，记为 `+dirty`）；`--remote`：先 fetch + fast-forward 再构建（工作树有改动/游离 HEAD/非快进则拒绝）
- **变更分流（auto，默认）**：以上次安装 revision 为基线，只有 `MODULE_BINARIES` 对应的受管外部模块 crate 发生变化时，走模块热更新；Core、内置模块、共享定义、锁文件、技能或配置有任何变化，自动回退完整更新。`--full` 强制完整更新；`--modules-only` 要求纯模块变更，无法证明时直接失败，不偷偷扩大更新范围。
- **模块热更新**：只构建变更模块，事务备份并原子替换其二进制，然后调用 `echo-agent-core module-upgrade --binary <path>`。该命令按 `modules.toml` 分层合成结果把二进制路径反查为运行时模块 id（crate 名与 id 可不同），经认证 management WS 发送 `RestartModule`。Core 使用 supervisor 先启动 replacement、完成协议握手并校验贡献集合不变，再原子切换流量、排空旧进程；**Core 不重启**。握手、协议或贡献兼容性失败时旧实例继续服务，updater 恢复旧二进制，并热回滚已经切换的模块。
- 热更新只覆盖**已装载的静态外部模块**。新增/删除模块、修改装载配置或工具/schema/实例等贡献集合仍需完整 Core 更新与重装配；QQ 动态实例不在静态 `SubprocessControl` 内，不能借这条命令热更新。
- **原子替换**：先备份现有二进制/静态目录到 rollback 文件，替换后重启服务并健康检查（15s 内 3 次活跃确认）；替换完成即按保留策略修剪历史副本（见下「备份留存」）
- 失败自动回滚（恢复备份 + 重启）；状态写入 `~/.local/state/echo-agent-*/update-status`
- 更新器非阻塞文件锁拒绝并发运行；拉取/构建失败时旧二进制不动、不重启
- Panel 更新包含 `npm run build`（前端产物从 `web/dist` 拷贝到静态目录，需 PATH 中有 npm——nvm 路径）
- **NapCat 恢复门控**：Core 重启后仅当 `[instances.qq]`（或等价的 `[adapters.qq]`——`update.sh` 的 awk 两个段名都认）`enabled = true` 且存在 `napcat` / `echo-napcat-*` 容器时，才等待反向 WS（默认实例 3131；多实例由模块在 3140-3190 内分配、持久化在实例 state 的 `[deploy.ports]`——Core 不感知具体端口，故按「全部 NapCat 容器」而非端口清单判定）自动重连（40s 窗口），超时才 `docker restart` 兜底（遍历所有 NapCat 容器）；QQ 未启用时整段跳过——不再无谓重启容器
- **Core 模块感知校验**（`verifying_modules` 阶段）：安装后对二进制核对内置模块 manifest id——框架 **18 项**（= `BUILTIN_MODULE_IDS` 长度：`echo-agent.tools.builtin` / `echo-agent.checklist` / `echo-agent.shell` / `echo-agent.skills.dir` / `echo-agent.subagent` / `echo-agent.federation` / `echo-agent.provider.llm` / `echo-agent.selfupdate` / `echo-agent.loop.single` / `echo-agent.management.panel` / `echo-agent.session` / `echo-agent.transcript` / `echo-agent.security.sanitize` / `echo-agent.prodoc` + 四项 `echo-agent.kernel.*` 运行地基：`defs` / `config` / `protocol` / `session`；`workspace` 随外部仓编译，不在本行）**加上实例模块前缀** `echo-agent.instance.`（`strings` 里能搜到前缀即视为齐备，不逐个枚举平台）。清单是 `scripts/update.sh` 的 `expected_ids` 一行，必须与 `echo_agent::modules::BUILTIN_MODULE_IDS` + `core::instance_manifests::MODULE_ID_PREFIX` 一致，由 `source/modules/core/src/instance_manifests.rs` 的单测守护（修复背景：`echo-agent.orchestration` 在编排模块删除后残留于清单，每次更新都误报「缺少内置模块 manifest」）；`echo-agent.menu`/旧驱动 `echo-agent.loop.runner` 等 id 已移除（present_menu 已废弃移除）；`echo-agent.checklist` 2026-11 重新成为独立模块 id（清单从内置工具集拆出，实现见 `agent-module-checklist`）。实现先 `strings > 临时文件` 再 `grep -q`——管道直连 `strings | grep -q` 在 pipefail 下会因 grep 提前退出触发 SIGPIPE（141）误报全部 missing

### 出厂技能同步

自更新只滚**出厂技能层**（`~/.local/share/echo-agent-core/skills-builtin/`）；用户技能层（数据目录 `skills/`，Save/DeleteSkill 与 Git 安装技能的落点）不归更新管，同名技能由用户层覆盖出厂版本。`scripts/update.sh` 按技能目录逐个同步：

- 只同步**含 `SKILL.md`** 的目录——`.sources.json` 之类来源记录不进只读层
- 目标先清后写：有 `rsync` 时 `rsync -a --delete --exclude='/.git/'`，否则 `rm -rf` + `cp -a`，最后再 `rm -rf <目标>/.git`
- **绝不带 `.git`**：Git 安装的技能带 `0400` 只读的 `.git/objects/pack/*`，原先整体 `cp -a` 在同路径覆盖时打不开写 → `Permission denied` → 更新在 `installing` 阶段整体失败（二进制已构建却没装上，服务仍跑旧版），且首次能过、此后每次必败。运行期只用 `SKILL.md`，git 历史归用户层管理
- 目标目录不存在（旧部署未迁移过）时整段跳过，由下次 install 补齐
- **仅 `update.sh` 走这套规则**：`install.sh` 仍是整体 `cp -a "$SOURCE_DIR/skills/."`，不逐技能、不排除 `.git`（清空与补齐语义不同——它负责首次铺设出厂层，重复执行前需先 `uninstall`；重装走的就是 `uninstall` + `install`，那一层会被清掉，故正常重装路径不受影响）

### 进程外模块二进制同步

`modules/<包名>/<二进制>` 下的模块二进制与 Core **同版本**部署（协议与 `Hello.config` 语义在同一份仓库里演进，不允许 Core 新 / 模块旧）：

- `install.sh` 按 `MODULE_BINARIES` 与 Core 在同一次 `cargo build --release --locked` 里构建，装到 `~/.local/libexec/echo-agent-core/modules/<包名>/<二进制>`；旧文件纳入安装事务快照，失败回滚时一并还原
- `update.sh` 用**同一张表**（两脚本一致性由 `source/modules/core/tests/install_script_flag.rs` 守护，同时比对仓库里 `[[bin]] path = "src/main.rs"` 的模块 crate）做版本化替换：旧二进制先落 `<二进制>.rollback`，任一步失败（含重启后健康检查）→ `finalize_failure` 把所有模块还原回上一版
- 构建产物缺失（例如清单里写了但 crate 被删）只 `warning` 并触发回滚，不会静默留下半套模块
- 目录不存在（旧部署未跑过新版 `install.sh`）时静默创建——自更新不会因为多了个目录就失败；清单外的目录（用户自装模块）不会被触碰
- 布局与命名理由见 [模块开发指南](../modules/module-authoring.md)「安装目录约定」

### 备份留存

二进制与静态目录的上一版副本按保留数回收，安装目录不再无限堆积（未修剪时单目录可堆到数百 MiB）：

| 项 | Core | Panel |
| --- | --- | --- |
| 安装目录 | `~/.local/libexec/echo-agent-core/` | `~/.local/libexec/echo-agent-panel/` |
| 参与修剪的副本 | `<binary>.bak-*`、`<binary>.rollback*`、`<binary>.old` | 同左，另加静态目录 `<static-dir>.bak-*`、`<static-dir>.rollback*` |
| 保留数 | `ECHO_KEEP_BACKUPS`，默认 `4` | 同左 |
| 本次事务受保护 | `ROLLBACK_BINARY` | `ROLLBACK_BINARY` + `ROLLBACK_STATIC` |
| 永不修剪 | 二进制本体、`update.sh`、`installed-revision` | 二进制本体、静态目录本体、`update.sh`、`installed-revision` |

- 保留数语义：所有候选**合并计数**（不是每类各 N 个）；`0` = 只留本次事务正在用的回滚副本（其余全清）；非数字取值回落默认 4
- 排序为 mtime 新→旧（同秒靠时间戳后缀的名字兜底），保留的是**最新的 N 个**，与文件名字典序无关
- 两个调用点：替换完成后立即修剪（及时回收）+ 成功收尾删掉本次 `.rollback` 后再修剪一次（名额回滚给更早的备份）
- 修剪只影响磁盘占用，不影响回滚：失败回滚消费的正是本次受保护的 `.rollback`

### 构建产物与诊断口径

release 产物设 `strip = "symbols"`（根 `Cargo.toml` 的 `[profile.release]`）：约 **17.5 MiB**，未剥离时约 23.8 MiB（-26%）。updater 每次更新都要构建并复制 + 备份该二进制，差额每次都要付。

| 保留 | 丢失 |
| --- | --- |
| panic 的**消息与源码位置**（`file:line` 是 `.rodata` 里的字符串） | backtrace 的函数名（只剩地址） |
| 内置模块校验依赖的 manifest id 字符串（`strings` 可扫到） | `nm` / `addr2line` 一类的符号级定位（已安装二进制无符号表） |

- 需要函数名排障时**临时重建带符号版本**，不要指望线上二进制：`cargo build --release -p echo-agent-core --config 'profile.release.strip="none"'`
- 不启用 LTO / `codegen-units=1`：updater 每次更新都跑 `cargo build --release`，编译时间翻倍不划算

### 状态机与轮询契约

```text
完整更新：state=running → state=restarting → state=updated
模块热更新：state=running（phase=upgrading_modules）→ state=updated
（失败时均停在 failed / rolled_back）
```

- `state=restarting` 在 **systemctl restart 之前**写入（"构建完成、即将重启"）；`updated` 在重启 + QQ 恢复之后才写入（恢复段仅 QQ 启用时执行：自动重连窗口 40s + 兜底重启窗口 90s，最长约 2 分钟；未启用则直接跳过）
- **self-update 轮询契约**：agent 轮询到 `restarting` 就应立即收尾结束当前 turn（不要等 `updated`——等它的 turn 会被自己的重启杀死，时间线留下僵尸 running 工具条目）；重连后的新 turn 再验证 `updated`

### 自更新注意事项

- **绝不** `systemctl --user stop echo-agent-core.service`：agent 本身运行在 core 进程内，stop 会杀死当前会话，后续 start 永远执行不到（已实际发生）
- 安全替代：`systemctl --user restart echo-agent-core.service`（原子操作）；确需先停后启时用 `systemd-run --user` 脱离会话执行
- **用瞬态单元启动 updater**：`update.sh` 自己会 `systemctl --user restart echo-agent-core.service`。若 updater 由 agent 在自己 shell 里直接 `bash update.sh` 起，它与 Core 同处 `echo-agent-core.service` 的 cgroup，restart 清理 cgroup 时被连带杀死（`setsid`/`nohup` 同 cgroup，救不了）——被杀的 updater 只剩「二进制替换 + 重启」，QQ 恢复、revision 写入、模块校验、收尾写 `state=updated` 全部跳过，需人工补写。改用瞬态单元（独立 cgroup，与主服务平级）：`systemd-run --user --collect --unit=echo-agent-update bash ~/.local/libexec/echo-agent-core/update.sh`，进度看 `journalctl --user -u echo-agent-update`；面板/命令触发的自更新（`RequestSelfUpdate` → `handle_self_update`）启动的是独立 oneshot 单元 `echo-agent-core-update.service`，本就不受 restart 牵连
- **优雅排空（drain-then-exit）**：Core 收到 SIGTERM 后先进入排空模式——拒绝新消息（Panel 主动发送会收到"Core 正在重启"错误提示，重试即可）、等待进行中的回复完成（最多 `SHUTDOWN_DRAIN_SECS = 120s`，期间回复继续实时 emit 到 Panel）再退出；超时仍未完成才强制取消该 turn；`TimeoutStopSec=180s` 兜底保证 drain 窗口内不被 SIGKILL。停机顺序：`pump.abort()`（停命令泵）→ 首个模块实例句柄 `stop()`（停收；模块进程随后由 supervisor 排空）→ `agent.shutdown()`（drain）。异步子任务（`spawn_subagent`）不在 `active_inbound_turns` 计数内，drain 不等待它们；其注册表在内存中、完成回报以新 turn 注入——进程退出即终止，未完成子任务的结果不会补投递（重启后需重新委派）
- Core 重启后恢复时间线时，进程被杀导致的悬空 running 工具条目会被标注为"已中断"，不再永远显示"运行中"

## 运维命令与体检

`echo-agent-core`（包装脚本自动注入 `--config`，缺省 `core.toml`）内置管理子命令，**直接操作 TOML 文本**（保留注释与其他段）——免手工编辑配置文件：

```bash
# 端口：查看 / 修改（写回后重启生效）
echo-agent-core port                          # 列出全部端口（键 = 可直接复制给 set）
echo-agent-core port set management 4000      # 改端口（沿用现有 host → 127.0.0.1:4000）
echo-agent-core port set management 0.0.0.0:4000   # 改完整监听地址
echo-agent-core port set federation 4001      # 联邦监听端口
echo-agent-core port set federation none      # 仅连出（listen = ""）
echo-agent-core port set federation-advertise 10.0.0.5:4001   # 邀请串对外宣告

# 连 Core 要的东西：URL + 令牌 + 可粘贴的 Panel 配置片段（一条命令给全）
echo-agent-core connect                       # 人读：URL / 令牌 / 监听 / [core] 片段
echo-agent-core connect --json                # 机器读：单行 JSON（脚本消费）
echo-agent-core connect --rotate              # 先生成令牌再打印（写完重启生效）

# management_access_token：只要裸值
echo-agent-core token                         # 打印当前 token（空 = 无认证；提示走 stderr，stdout 只放值）
echo-agent-core token --rotate                # 重新生成并写回（32 字节 hex）

# 外部模块组合：查看分层合成结果（profile → bundles → patches → 行内条目）
echo-agent-core dump-config                   # 每行带「来自哪一层」来源注释
```

`dump-config` **只合成不启动**（不拉起模块、不监听端口），用的是与启动路径同一个
`load()`——合成失败 / 环依赖 / 未知 `requires` 在这里报同一个错并**非零退出**，
可直接放进部署前自检；`modules.toml` 不存在时打印一行说明并退出码 0（特性休眠）。
详见 [模块开发指南](../modules/module-authoring.md)「先看一眼合成结果」。

要点：

- **`connect` 是"我要连上去"的唯一入口**：它把三件事一次给全——拨号用的 `ws://` 地址、令牌、可直接粘进 Panel `[core]` 段的片段。监听在通配地址（`0.0.0.0` / `[::]`）时 URL 用回环并另给一句"远端把 host 换成什么"，因为 `ws://0.0.0.0:3132` 多数客户端不接受；`--json` 给脚本（字段 `config` / `listen` / `url` / `token` / `remote_hint`）；`--rotate` 省掉"先 token --rotate 再 connect"两步。令牌为空时片段里带一行说明与生成命令，不会留下一个看起来能用的空值
- `token` 只给裸值（`TOKEN=$(echo-agent-core token)` 可直取），提示走 stderr
- `port` 目标键与配置键一一对应，**只有三个**：`management`→`[core].management_address`、`federation`→`[federation].listen`、`federation-advertise`→`[federation].advertise`
- **QQ / NapCat 端口不在 CLI 管理范围内**（已移交模块）：`qq` 与 `qq-instance:<id>:<字段>` 两个目标已删除。实例的三端口（反向 WS / OneBot HTTP / WebUI）由模块分配并持久化到实例 state 文件 `[deploy.ports]`；改端口请改配置里的显式值（`[instances.qq.server].bind_address` 或 `[...instances.<id>]` 的对应键），模块会沿用配置值而非重新探测
- 缺省值与显式值语义区分（如 `listen` 缺省 = 跟随管理地址合并、显式空串 = 仅连出）
- 编辑后做 TOML 合法性与**目标值类型复读**自检；`tmp + rename` 原子写
- **端口合并（缺省）**：联邦监听**缺省合并至管理端口**——NAT 场景**一条映射同时服务面板与联邦**（见 [联邦](../federation/federation.md#配置与管理面)）；管理地址回环 / 空令牌且非回环 / 令牌与 peer 冲突时自动回退独立监听（启动警告）；**显式**同址合并 + 空令牌 + 非回环仍 fail-closed **拒绝启动**
- 端口变更重启 Core 生效；`port set` 的提示按**编辑后**的合并状态自适应——合并态下改 `management` 会同时提醒 Panel `[[cores]].url`、对端 `[federation.peers.*]` 的 url 与端口映射/`advertise` 三处同步（独立监听只提醒 Panel）
- 相应配置解析与编辑逻辑见 [配置持久化](../core/config-persistence.md)；实例端口分配由实例模块自己负责（QQ 的例子见 [QQ 门控](https://github.com/EchoLab-Auto/agent-module-adapter-qq/blob/main/document/qq-gating.md)）

### 日常体检

```bash
systemctl --user status echo-agent-{core,panel}.service
systemctl --user is-active echo-agent-{core,panel}.service
cat ~/.local/state/echo-agent-{core,panel}/update-status
journalctl --user -u echo-agent-core-update.service
```

### 回滚

更新失败时 update.sh **自动回滚**（无需人工介入）：本次事务的 `.rollback` 在成功收尾后删除、失败即被回滚消费，不参与长期留存。**被中断**的更新（进程被杀、机器断电）会留下 `<binary>.rollback*` / `.bak-*` / `.old` 一类残片，由下次运行的 `prune_backups` 按保留数回收（见「备份留存」）。需要人工回到更早版本时，从 git 仓库检出旧提交后先 `uninstall` 再 install 重装。

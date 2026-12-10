//! Core 侧 TOML 配置加载（含环境变量覆盖）。
//!
//! [`CoreConfig`] — `config/echo-agent-core.toml`，Core 启动时加载
//! （`[logging]` / `[agent]` / `[instances.<平台名>]` / `[core]` 中的
//! management 监听地址）。支持旧的 `[server]`/`[bot]` 格式自动迁移。
//! Panel 侧配置由 EchoAgentPanel 仓库自行定义。

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Deserialize;

// ── 配置文件读取（CLI 与服务共用）─────────────────────────────────────────

/// 装好的实例里配置文件通常在哪。
///
/// 只用于**出错时指路**，不参与"自动找到配置"的行为——路径推导留在安装器与
/// 启动器那边（它们知道作用域、XDG 覆盖、以及用户显式给的 `--prefix`）。
pub fn installed_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("echo-agent-core/core.toml"))
}

/// 给用户看的路径：相对路径显示成绝对（cwd 不同就是另一个文件，相对路径看不出指哪个）。
pub fn display_path(path: &Path) -> String {
    if path.is_absolute() {
        return path.display().to_string();
    }
    std::path::absolute(path)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

/// 把 `io::Error` 翻成一句人话。
///
/// 只翻有明确中文说法的几种；其余保留原文——`NotFound` 之外的信息量往往在
/// 原始 message 里（如 "Too many open files"），硬翻反而丢细节。
fn describe_io_error(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "文件不存在".to_string(),
        ErrorKind::PermissionDenied => "没有读权限".to_string(),
        ErrorKind::IsADirectory => "这是目录，不是文件".to_string(),
        _ => error.to_string(),
    }
}

/// 读配置文件，失败时把"该去哪找"一并说出来。
///
/// 缺省路径 `config/echo-agent-core.toml` 是**相对当前目录**的（开发仓布局）。
/// 装好的实例配置在 `~/.config/echo-agent-core/core.toml`，裸跑二进制时相对
/// 路径基本找不到；只回一句 `No such file or directory`，用户无从下手。
/// 反过来，在仓库目录里跑会静默读到模板配置，也需要一句提示指向本机真正在用的那份。
pub fn read_config_text(config_path: &Path) -> Result<String> {
    match std::fs::read_to_string(config_path) {
        Ok(text) => Ok(text),
        Err(error) => {
            let shown = display_path(config_path);
            let mut message = format!("读取配置 {shown} 失败：{}", describe_io_error(&error));
            match error.kind() {
                // 装好的实例配置归 root（`install -m 600`）。普通用户裸跑二进制
                // 时看到"没有读权限"的第一反应是 chmod，而正确做法是用 sudo
                // 或指向自己的配置——这句提示省掉一次权限被改坏的机会。
                std::io::ErrorKind::PermissionDenied => message.push_str(
                    "\n该文件通常属于 root（600）：用 sudo 重跑，或用 `-c` 指向你有权读的配置",
                ),
                // 只有"压根没这个文件"才需要指路。路径是目录、TOML 语法错误
                // 都已指向具体文件，再补一句"别处有配置"只会让人以为要换文件。
                std::io::ErrorKind::NotFound => match installed_config_path() {
                    Some(installed) if installed.exists() => message.push_str(&format!(
                        "\n本机已装有配置 {}；要用它：`-c {}`",
                        installed.display(),
                        installed.display()
                    )),
                    _ => message.push_str(
                        "\n缺省路径相对当前目录；装好的实例通常在 \
                         ~/.config/echo-agent-core/core.toml（启动器会自动注入）",
                    ),
                },
                _ => {}
            }
            Err(anyhow::anyhow!(message))
        }
    }
}

// ── 共享 section ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LoggingSection {
    pub level: String,
    pub format: String,
    pub log_file: String,
    pub max_file_size_mb: u64,
    pub max_files: usize,
    /// 跨天首条日志自动开新文件（本地时间零点切分；`false` = 只按大小轮转）。
    pub rotate_by_day: bool,
    /// 归档文件 gzip 压缩（压缩失败时降级保留明文，不影响写入）。
    pub compress: bool,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            format: "text".to_string(),
            log_file: String::new(),
            max_file_size_mb: 20,
            max_files: 5,
            rotate_by_day: true,
            compress: true,
        }
    }
}

// ── Modules ────────────────────────────────────────────────────────────────

/// Core 模块配置。系统提示词是第一个模块化注入项。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ModulesSection {
    pub system_prompt: SystemPromptModule,
}

/// 系统提示词模块：`text` 为空时不做基础系统提示词注入。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SystemPromptModule {
    pub text: String,
}

impl Default for SystemPromptModule {
    fn default() -> Self {
        Self {
            text: "请你使用中文".to_string(),
        }
    }
}

// ── Core 配置 ──────────────────────────────────────────────────────────────

/// Core 侧配置：Agent、模块实例与 management 服务。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CoreConfig {
    pub logging: LoggingSection,
    pub agent: agent_module_loop::AgentConfig,
    pub modules: ModulesSection,
    pub core: CoreSection,
    /// Core↔Core 联邦链路（零配置缺省开启：缺省监听 `0.0.0.0:3133`，详见 [`FederationSection`]）。
    pub federation: FederationSection,
    /// 平台实例配置段（`[instances.<platform>]`；`[adapters.<platform>]` 仍接受）。
    #[serde(alias = "adapters", alias = "instances")]
    pub instances_section: Option<InstancesSection>,
    /// 各平台的宿主视图（`load()` 从 `[instances.<name>]` 逐个解析）。
    ///
    /// **平台中立**：新增平台只需在 TOML 里写 `[instances.<name>]`，无需改本
    /// 结构体；宿主只读 `enabled` / `command_prefix` / `access_token` /
    /// `instances` / `launch`，其余键原样透传给模块。
    #[serde(skip)]
    pub instances: std::collections::BTreeMap<String, InstanceHostConfig>,
    /// `[security]`：敏感信息防护（脱敏服务，2026-10）。
    pub security: SecuritySection,
}

/// `[security]`：敏感信息防护总节。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SecuritySection {
    pub sanitize: SanitizeSection,
}

/// `[security.sanitize]`：脱敏服务（默认开启）。
///
/// 三层出口卡口（工具结果 / LLM 请求 / 平台外发）+ 入站与事件落盘脱敏，
/// 详见 `document/core/security-redaction.md`。`enabled=false` 需要重启
/// 生效，且**不再提供运行期一键开关**（安全不变量：脱敏器不可被模型或
/// 误操作禁用）。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SanitizeSection {
    /// 是否启用脱敏（缺省 true）。
    pub enabled: bool,
    /// 平台出站命中策略：`"block"`（缺省，拒绝发送 + 报错）或
    /// `"redact"`（替换为占位符后照发）。
    pub outbound: String,
    /// 追加登记的精确值（label 自动编号 `extra:<序号>`）。
    pub extra_secrets: Vec<String>,
    /// 追加检测正则：名字 → regex（命中替换为 `【已隐藏:pattern:<名字>】`）。
    pub extra_patterns: std::collections::BTreeMap<String, String>,
}

impl Default for SanitizeSection {
    fn default() -> Self {
        Self {
            enabled: true,
            outbound: "block".to_string(),
            extra_secrets: Vec::new(),
            extra_patterns: std::collections::BTreeMap::new(),
        }
    }
}

/// Container for the `[instances]` TOML section.
///
/// **平台中立**：`[instances.<name>]` 里的任意平台名都原样收进
/// [`platforms`](Self::platforms)——新增平台不需要改本结构体，宿主也不认识
/// 具体平台（平台专属键透传给模块）。此前是硬编码的 `qq: Option<PlatformSection>`，
/// 配 `[instances.telegram]` 会被 serde 静默丢弃。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct InstancesSection {
    /// 平台名 → 该平台的模块实例段（`shared` 透传 / `module` 启停 / `instances` 表）。
    #[serde(flatten)]
    pub platforms: std::collections::BTreeMap<String, PlatformSection>,
}

impl InstancesSection {
    /// 取某个平台的段（`None` = 该平台未配置）。
    ///
    /// 生产路径已改为遍历 [`platforms`](Self::platforms)（宿主不再点名平台），
    /// 本访问器留给调用方按名查询（含测试）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn platform(&self, name: &str) -> Option<&PlatformSection> {
        self.platforms.get(name)
    }

    /// 已配置的平台名（按字典序）。
    ///
    /// 目前只被解析回归测试消费（bin 构建下会报 dead_code）；B 阶段泛化
    /// 多平台装配时进入生产路径。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn names(&self) -> Vec<&String> {
        self.platforms.keys().collect()
    }
}

/// `[instances.<平台名>]`：共享默认 + 多实例表。
///
/// - 顶层字段是**共享默认值**（镜像、auto_start、路径模板…）；
/// - `instances.<id>` 覆盖单实例差异（persona 归属、端口、owner…）。
/// - 未配置 `instances` 时按「默认值 → 唯一实例 = 平台名」解析（legacy 行为）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PlatformSection {
    /// 共享默认层（透传：原样进 `Hello.config.config`；宿主只读 `enabled` /
    /// `command_prefix` / `server.access_token` 等少量字段）。
    #[serde(flatten)]
    pub shared: toml::Table,
    /// 模块实例宿主模式（历史字段，2026-10 实例模块化；builtin 模式已移除，
    /// 见 `load()` 的归一化告警）。
    pub mode: String,
    /// 模块进程启动配置（`[instances.<平台名>.module]`）。
    ///
    /// **`alias = "plugin"`** 是给旧配置的救生圈：`36c22f9`（2026-11-06
    /// 统一模块体系命名）把这一节从 `[instances.<平台>.plugin]` 改名为
    /// `module`，但**没有留别名**。而本结构有 `#[serde(flatten)] shared`，
    /// 于是旧配置里的 `plugin` 表被**静默吞进共享层**——`command` 退回空值，
    /// 组合根按平台名派生出 `echo-adapter-<platform>`，PATH 里没有它，表现为
    /// `failed to spawn module process "echo-adapter-<platform>": No such file or
    /// directory`，而配置里明明写着绝对路径。这种失败最难查：配置文件看着
    /// 完全正确，日志说的却是另一个路径。
    ///
    /// 别名保留下来是有意的：改名是**我们**做的，不该让部署方为此排查一遍。
    /// 命中别名时 `load()` 会打一条 warn 提示改成 `module`（见那里的注释）。
    #[serde(alias = "plugin")]
    pub module: ModuleLaunchSection,
    /// 实例表：实例 id → 覆盖项。
    pub instances: std::collections::BTreeMap<String, PlatformInstanceSection>,
}

/// 单平台的宿主配置视图：透传为主、宿主只读少量字段。
///
/// `[instances.<platform>]` 的完整内容（共享层 + 实例覆盖）以 **TOML 表**
/// 原样下发给实例模块（`Hello.config.config`）——宿主不重复模块配置
/// schema，新字段自动透传。本视图仅承载宿主自身需要的读点：
/// - [`enabled`](Self::enabled)：实例解析 / 自启停门控；
/// - [`instances`](Self::instances) / [`launch`](Self::launch)：实例表与模块进程启动。
///
/// 凭据等平台自有字段**不在这里读**：脱敏器按键名形态从
/// [`shared`](Self::shared) 里递归收集（见 `security::collect_credential_values`），
/// 因此新增平台的任何凭据字段都自动生效，宿主无需知道它叫什么。
#[derive(Debug, Clone, Default)]
pub struct InstanceHostConfig {
    /// 平台名（= `[instances.<name>]` 的 `<name>`）。
    pub platform: String,
    /// 实例表（`[instances.<platform>.instances.<id>]`；缺省空 = 单实例）。
    pub instances: std::collections::BTreeMap<String, PlatformInstanceSection>,
    /// 模块进程启动配置（`[instances.<platform>.module]`）。
    pub launch: ModuleLaunchSection,
    /// `[instances.<platform>] mode`（历史字段；`"builtin"` 已移除）。
    pub mode: String,
    /// 共享层配置表（归一化后：`command_prefix` 空 → `/`、
    /// `ECHO_ACCESS_TOKEN` 覆盖已应用）。
    pub shared: toml::Table,
    /// `[instances.<platform>].enabled`（缺省 false）。
    pub enabled: bool,
}

impl InstanceHostConfig {
    /// 从平台段构造（读取宿主读点；`load()` 归一化后调用）。
    ///
    /// 共享层先归一化（`command_prefix` 空 → `/`、`ECHO_ACCESS_TOKEN`
    /// 覆盖已应用），再从中读宿主所需的四个点。
    pub fn from_section(platform: &str, section: &PlatformSection, shared: toml::Table) -> Self {
        let enabled = shared
            .get("enabled")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        Self {
            platform: platform.to_string(),
            instances: section.instances.clone(),
            launch: section.module.clone(),
            mode: section.mode.trim().to_string(),
            shared,
            enabled,
        }
    }

    /// 该平台的唯一实例名（无实例表时 = 平台名）。
    ///
    /// 供「多平台实例编排」使用（容器编排由实例模块自己负责，宿主不持 schema）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn default_instance_id(&self) -> String {
        self.instances
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| self.platform.clone())
    }
}

/// `[instances.<平台名>.module]`：实例模块进程（stdio）启动配置。
///
/// 全部字段缺省为空（`derive(Default)`）——**`command` 必须留空**：空值让
/// 组合根按平台名派生 `echo-adapter-<platform>`（见 `main.rs`）。此前这里
/// 硬编码某个具体模块包名，配置 `[instances.<平台名>]` 而没写
/// `[instances.<平台名>.module].command` 时会因"默认值非空"跳过派生，直接
/// 拉起错误的二进制——多平台部署默认拉错模块，且没有任何报错。改配置时
/// 不要给 `command` 补默认值。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ModuleLaunchSection {
    /// 模块可执行文件（绝对路径 / PATH 名）。留空 = 按平台名派生。
    pub command: String,
    /// 追加命令行参数。
    pub args: Vec<String>,
    /// 注入子进程的环境变量（宿主环境不继承，仅透传 PATH）。
    pub env: std::collections::BTreeMap<String, String>,
    /// 子进程资源限额（`[instances.<platform>.module.limits]`；缺省不限制）。
    ///
    /// 实例模块通常比工具模块重（Node / 浏览器自动化那类需要大地址空间），
    /// 所以这里**不设默认值**——限额交给部署自己决定，见
    /// [`echo_module_loader::ModuleLimits`]。
    #[serde(default)]
    pub limits: Option<echo_module_loader::ModuleLimits>,
}

/// 单个平台实例的配置覆盖项（缺省继承 `[instances.<平台名>]` 共享默认）。
///
/// - `persona` / `enabled` = 宿主字段（实例归属 / 启停）；
/// - 其余键（`server` / 模块自定义键…）经
///   [`overrides`](Self::overrides) 收下，与共享层深合并后原样下发模块
///   （宿主不重复模块 schema，新增字段自动透传）。
///
/// 注：旧文档里还列着 `ports`——该字段早已不存在（端口分配改由模块自己在
/// `overrides` 里读），文档漂移现已修正。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PlatformInstanceSection {
    /// 归属人格 id（缺省 = 迁移期的旧单实例语义：第一个已启用人格）。
    pub persona: Option<String>,
    /// 该实例是否启用（缺省跟随共享默认的 `enabled`）。
    pub enabled: Option<bool>,
    /// 实例级配置覆盖片段（宿主不解释；与共享层深合并后原样下发模块）。
    #[serde(flatten)]
    pub overrides: toml::Table,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CoreSection {
    /// WebSocket address for Panel connections (default: 0.0.0.0:3132——
    /// 开箱即可被局域网 panel 连接；token 认证（首装自动生成）兜底安全。
    pub management_address: String,
    /// Optional bearer token for the management WebSocket. Empty preserves
    /// localhost-only legacy behavior; set this when exposing Core remotely.
    pub management_access_token: String,
    /// 运行区域的人类可读名（agent 的「运行区域」属性）。留空 = 回退
    /// `[federation].node_name` → 主机名 → `NodeId` 短码。区域 id 恒为 NodeId。
    pub region_name: String,
}

impl Default for CoreSection {
    fn default() -> Self {
        Self {
            management_address: "0.0.0.0:3132".into(),
            management_access_token: String::new(),
            region_name: String::new(),
        }
    }
}

/// `[federation]` 段（federation Phase 1）：Core↔Core 对等链路。
///
/// **零配置默认开启**（2026-10）：缺省监听——**与管理面合并**（单端口按
/// 令牌命名空间分流，见 federation.md 端口合并；2026-10 缺省合并语义）。
/// 任何 Core 开箱即可连出也可被连入（邀请串配对开箱可用）；未配 peer 时
/// 不接受任何已知链路（accept 侧靠 per-peer token 认证）。显式
/// `listen = ""` 退回纯连出。一旦配置 `[federation.peers.*]`，互信边界即
/// 生效（≈ SSH 免密），务必用 per-peer token 并限制
/// `allow_tools`/`allow_queries`。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FederationSection {
    /// 联邦监听地址（**缺省 = 跟随管理地址合并**，显式地址 = 独立监听，
    /// 显式 `""` = 不监听纯连出；`listen_explicit` 区分缺省与显式）。
    pub listen: String,
    /// `listen` 是否为配置文件中**显式书写**（serde 缺省填充后二者无法
    /// 区分，而「缺省合并」与「显式独立」语义不同；`load()` 从原始 TOML
    /// 探测填充，直接构造的结构体为 `false` = 按缺省处理）。
    #[serde(skip)]
    pub listen_explicit: bool,
    /// 邀请串**对外宣告**的地址（`host:port`；缺省 `""`）。
    ///
    /// 多网卡 / VPN 场景（如内网网卡 + tun0/WireGuard 叠加）下，`listen`
    /// 为 `0.0.0.0` 时无法推导"对端该连哪个地址"——缺省会取 `hostname -I`
    /// 首个非回环 IPv4，可能正是对端不可达的那个网卡。此处显式指定对端
    /// 可达地址（可省略端口 → 采用 `listen` 端口；IPv6 用 `[addr]:port`）。
    /// 纯对外连出（`listen = ""`）时忽略（无监听则邀请无意义）。
    pub advertise: String,
    /// 人类可读节点别名（Hello 中携带；缺省仅 node_id）。
    pub node_name: Option<String>,
    /// **联邦级 Panel 身份密钥表**（P1，2026-11）：持有其中之一的前端可以
    /// 以「Panel 身份」接入本节点（走管理 WS，权限由 `panel_access` 决定）。
    ///
    /// 设计意图：Panel 只配一份密钥即可接入全网任一节点（各节点配同一把），
    /// 从而"连哪台都看到同一个联邦"；**权限是否一致仍由各节点自己决定**
    /// （运维约定，不由协议强制）。
    ///
    /// 允许多条以便轮换（新旧并存 → 全部 Panel 换完 → 删旧）。
    /// 与 `management_access_token` / 任一 peer `token` **必须不同**（启动期
    /// fail-closed：`management::validate_panel_identity`）。
    pub panel_keys: Vec<String>,
    /// 授予 Panel 身份的级别：`"off"`（缺省）/ `"readonly"` / `"operate"` /
    /// `"admin"`。非 `off` 时 `panel_keys` 必须非空，反之亦然（两侧都
    /// fail-closed，避免"以为开了其实没开"）。
    pub panel_access: String,
    /// 静态对等节点表。
    pub peers: std::collections::BTreeMap<String, FederationPeerSection>,
    /// 链路 TLS（2026-11 安全审计 C1）。**给了就只用 TLS**：入站拒绝明文、
    /// 出站 peer 必须 `wss://`——不做降级。
    ///
    /// 不给 = 明文链路（启动时会有 warn 提醒"同网络可嗅探令牌"）。
    pub tls: Option<FederationTlsSection>,
}

/// `[federation.tls]` —— 本节点的链路身份与信任根（mTLS）。
///
/// 三件事一起成立才有意义：
///
/// | 项 | 作用 | 缺了会怎样 |
/// |---|---|---|
/// | `cert` + `key` | 本端身份（对端据此验我们） | 无法出示身份，握手必失败 |
/// | `ca` | 信任根（我们据此验对端） | 谁都能连/我们连谁都算成功 |
///
/// **两端对称**：同一份 CA 既签服务端也签客户端证书。这是有意的——联邦是
/// 对等网络，没有"服务器/客户端"之分。
#[derive(Debug, Clone, Deserialize)]
pub struct FederationTlsSection {
    /// 本端证书链（PEM；叶证书在前）。
    pub cert: String,
    /// 本端私钥（PEM，PKCS#8/PKCS#1/SEC1）。
    pub key: String,
    /// 信任根（PEM，可含多张）。对端证书必须由它签。
    pub ca: String,
}

impl Default for FederationSection {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:3133".into(),
            listen_explicit: false,
            advertise: String::new(),
            node_name: None,
            panel_keys: Vec::new(),
            panel_access: "off".into(),
            peers: std::collections::BTreeMap::new(),
            tls: None,
        }
    }
}

/// `[federation.peers.<name>]` 条目。
///
/// `allow_tools`/`require_confirm`/`allow_queries`/`allow_subagent` 均已在
/// 执行端消费（Phase 2/3/5 落地）：Invoke 按 allow_tools/require_confirm
/// 裁决（InvokeRouter::verdict_for）、Query 按 allow_queries 授权、
/// SubagentSpawn 按 allow_subagent 门控（未授予即拒并回 Failed 终态）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FederationPeerSection {
    /// `ws://host:3133`；空 = 仅接受该 peer 连入（纯被动）。
    pub url: String,
    /// per-peer 共享密钥（Bearer；双向相同）。
    pub token: String,
    /// 允许对端调用的本机工具白名单（`*` = 全部；Invoke 执行端裁决消费）。
    #[serde(default)]
    pub allow_tools: Vec<String>,
    /// 是否接受对端的 subagent 委派（SubagentSpawn 执行端门控消费，
    /// false 即拒并回 `SubagentEvent(Failed)`）。
    #[serde(default)]
    pub allow_subagent: bool,
    /// 命中列表的调用需人工/门控确认（v1 简化为直接拒绝；确认通道
    /// （Panel 弹层）留待后续迭代）。
    #[serde(default)]
    pub require_confirm: Vec<String>,
    /// 允许对端的只读查询种类（Phase 5）：node_status 默认允许；
    /// session_snapshot / workspace_files 需显式开启（会话内容敏感）。
    #[serde(default)]
    pub allow_queries: Vec<String>,
    /// 对端证书的 SHA-256 指纹（2026-11 安全审计 H3，可选）。
    ///
    /// 接受 `openssl x509 -fingerprint -sha256` 的原样输出（大写 + 冒号，
    /// 内部会规范化）。配了它之后：握手完成即比对对端**实际出示**的证书，
    /// 不一致直接断链。
    ///
    /// 为什么在 mTLS 之外还要这一层：mTLS 验的是"这张证书由我们的 CA 签发"，
    /// 而"我能签发"与"这张就是那一张"不是一回事——私有 CA 的签发面一旦被
    /// 滥用（或换了证书没通知），链验证会通过而 pin 会拦住。它同时给出
    /// "对端换了证书"这个**可观测**的事实。
    #[serde(default)]
    pub pin: Option<String>,
}

impl CoreConfig {
    /// Load the Core config file and apply environment-variable overrides.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = read_config_text(path)?;
        let mut config: CoreConfig = toml::from_str(&raw)
            .with_context(|| format!("解析配置 {} 失败（TOML 语法错误）", path.display()))?;

        // 原始表留着做「键是否存在」判定（serde 填充后分不清缺省与显式同值，
        // 别名生效后也看不出配的是新键还是旧键）。raw 已成功解析，这里不会失败。
        let raw_table: Option<toml::Table> = raw.parse::<toml::Table>().ok();
        // `[instances.<name>]` / 旧名 `[adapters.<name>]` 两种写法都认（顶层
        // 结构有 `alias = "adapters"`，这里保持一致）。
        let raw_platforms: toml::Table = raw_table
            .as_ref()
            .and_then(|t| t.get("instances").or_else(|| t.get("adapters")))
            .and_then(toml::Value::as_table)
            .cloned()
            .unwrap_or_default();

        // 端口合并「缺省 vs 显式」判定：原始 TOML 里是否写有
        // [federation].listen 键（serde 填充后无法区分「缺省」与「显式
        // 同值」；两者语义不同——缺省=自动合并管理端口、显式=按值独立/
        // 合并）。raw 已成功解析为 CoreConfig，此处的二次解析不会失败。
        if let Some(table) = &raw_table {
            config.federation.listen_explicit = table
                .get("federation")
                .and_then(|section| section.get("listen"))
                .is_some();
        }

        validate_logging_level(&config.logging)?;

        // Deduplicate api_profiles by name (self-healing for a historical persistence bug).
        {
            let mut seen = std::collections::HashSet::new();
            config
                .agent
                .api_profiles
                .retain(|p| seen.insert(p.name.clone()));
        }

        // ---- Build per-platform instance host configs（平台中立）----
        //
        // 任何 `[instances.<name>]` 段都会被解析进来（不是只认 `qq`）。宿主只
        // 读四个点（enabled / command_prefix / access_token / instances+launch），
        // 其余键原样透传给模块。
        let mut platforms: Vec<(String, PlatformSection)> = Vec::new();
        if let Some(ref instances) = config.instances_section {
            for (name, section) in &instances.platforms {
                platforms.push((name.clone(), section.clone()));
            }
        }
        // **不预置任何平台视图**：只有配置里写了的 `[instances.<name>]` 才
        // 有视图（2026-10 去适配器化）。此前无条件塞一个 `"qq"` 视图——那等于
        // 让 Core 认识「有一个平台叫 QQ」。该视图的 `enabled` 本就默认 false，
        // 因此删除它没有行为变化；真正启用平台仍要显式配置。
        for (name, section) in platforms {
            let mut shared = section.shared.clone();

            // 空命令前缀会让裸词意外触发命令处理器。
            let prefix_empty = shared
                .get("command_prefix")
                .and_then(toml::Value::as_str)
                .map(|prefix| prefix.is_empty())
                .unwrap_or(true);
            if prefix_empty {
                if shared.contains_key("command_prefix") {
                    eprintln!(
                        "warning: [adapters.{name}] command_prefix is empty, falling back to \"/\""
                    );
                }
                shared.insert("command_prefix".into(), toml::Value::String("/".into()));
            }

            // ECHO_ACCESS_TOKEN：部署级令牌覆盖所有**已启用**平台
            // （单平台部署下与原「只覆盖 qq」行为一致）。
            if let Ok(token) = std::env::var("ECHO_ACCESS_TOKEN") {
                let enabled = shared
                    .get("enabled")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                if enabled {
                    let server = shared
                        .entry("server")
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let Some(server) = server.as_table_mut() {
                        server.insert("access_token".into(), toml::Value::String(token.clone()));
                    }
                }
            }

            // 旧键 `plugin` 已由 `#[serde(alias)]` 接住，但要在日志里点名，
            // 否则它会永远留在配置里（别名掩盖了"该改名"这件事）。
            let used_legacy_plugin = raw_platforms
                .get(&name)
                .and_then(toml::Value::as_table)
                .map(|t| t.contains_key("plugin"))
                .unwrap_or(false);
            if used_legacy_plugin {
                eprintln!(
                    "warning: [instances.{name}.plugin] 是旧键（`36c22f9` 起改名 `module`）；\
                     本次仍按它启动，请把段落改成 [instances.{name}.module]"
                );
            }

            let mut host = InstanceHostConfig::from_section(&name, &section, shared);

            // builtin 模式已移除（实例模块化收尾）：只按 module 模式运行。
            if host.mode == "builtin" {
                eprintln!(
                    "warning: [adapters.{name}] mode = \"builtin\" 已移除（实例模块化收尾）；\
                     按 module 模式运行，请在 [instances.{name}.module] 配置 command"
                );
                host.mode.clear();
            }

            config.instances.insert(name, host);
        }

        // Agent API key overrides: explicit config wins, otherwise env var.
        if config.agent.api_key.is_empty() {
            let env_var = match config.agent.provider.as_str() {
                "anthropic" | "claude" => "ANTHROPIC_API_KEY",
                _ => "OPENAI_API_KEY",
            };
            if let Ok(key) = std::env::var(env_var) {
                config.agent.api_key = key;
            }
        }

        Ok(config)
    }
}

fn validate_logging_level(logging: &LoggingSection) -> Result<()> {
    const LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];
    if !LOG_LEVELS.contains(&logging.level.as_str()) {
        anyhow::bail!(
            "[logging] level invalid: \"{}\" (options: {})",
            logging.level,
            LOG_LEVELS.join("/")
        );
    }
    if logging.max_file_size_mb == 0 {
        anyhow::bail!("[logging] max_file_size_mb must be greater than zero");
    }
    if logging.max_files == 0 {
        anyhow::bail!("[logging] max_files must be greater than zero");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[instances.<name>]` 是平台中立的映射：任意平台名都能解析进来。
    ///
    /// 回归背景：此前 `InstancesSection` 只有硬编码的 `qq` 字段，
    /// `[instances.telegram]` 会被 serde 静默丢弃（既不报错也不生效）。
    #[test]
    fn instances_section_accepts_any_platform_name() {
        let path = std::env::temp_dir().join("echo-agent-adapters-platforms-test.toml");
        std::fs::write(
            &path,
            r#"
[agent]
provider = "openai"
model = "gpt-4o"

[instances.qq]
enabled = true
command_prefix = "!"

[instances.qq.module]
command = "agent-module-adapter-qq"

[instances.telegram]
enabled = true

[instances.telegram.module]
command = "echo-adapter-telegram"
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        let section = config
            .instances_section
            .as_ref()
            .expect("adapters 段应存在");
        assert_eq!(
            section.names(),
            vec!["qq", "telegram"],
            "两个平台都应被收录"
        );
        assert_eq!(
            section.platform("telegram").unwrap().module.command,
            "echo-adapter-telegram",
            "未知平台段原样解析，不依赖宿主认识它"
        );
        // 宿主读点仍只取 qq（B 阶段才会泛化到多平台）
        assert!(config.instances["qq"].enabled);
        // 无实例表时「唯一实例名 = 平台名」（新增平台的默认实例同理）
        assert_eq!(
            config.instances["telegram"].default_instance_id(),
            "telegram"
        );
        // 平台自有键不再有宿主读点：原样留在透传表里，由模块自己解释。
        assert_eq!(
            config.instances["qq"].shared["command_prefix"].as_str(),
            Some("!")
        );
        std::fs::remove_file(&path).ok();
    }

    /// 旧键 `[instances.<平台>.plugin]` 仍被接受（`36c22f9` 起改名 `module`）。
    ///
    /// 回归背景（真实现场）：改名没留别名，而本结构有 `#[serde(flatten)] shared`，
    /// 于是 `plugin` 表被**静默吞进共享层**，`command` 退回空值 → 组合根按
    /// 平台名派生 `echo-adapter-qq` → PATH 里没有 → spawn 失败。配置文件看着
    /// 完全正确（绝对路径就写在那儿），日志报的却是另一个路径名。
    ///
    /// 这条测试锁住两件事：别名接得住，且**接住之后不再进共享层**（否则模块
    /// 会在 `Hello.config.config` 里收到一份它不认识的 `plugin` 表）。
    #[test]
    fn legacy_plugin_launch_section_still_parses() {
        let path = std::env::temp_dir().join("echo-agent-legacy-plugin-launch-test.toml");
        std::fs::write(
            &path,
            r#"
[agent]
provider = "openai"
model = "gpt-4o"

[adapters.qq]
enabled = true

[adapters.qq.plugin]
command = "/opt/echo/plugins/echo-adapter-qq/echo-adapter-qq"
args = ["--verbose"]

[adapters.qq.instances.qq]
persona = "alix"
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();

        // ① 别名接住在 module 上：command 不是空（空 = 派生出裸名 → spawn 失败）
        assert_eq!(
            config.instances["qq"].launch.command,
            "/opt/echo/plugins/echo-adapter-qq/echo-adapter-qq",
            "旧键 plugin 的 command 必须被接住，否则会派生裸名导致 spawn 失败"
        );
        assert_eq!(config.instances["qq"].launch.args, vec!["--verbose"]);

        // ② 别名生效后，`plugin` 不该再落在共享层里（模块会收到不明字段）
        assert!(
            !config.instances["qq"].shared.contains_key("plugin"),
            "别名命中后 plugin 表仍留在 shared 里：模块会收到它不该见的键"
        );
        std::fs::remove_file(&path).ok();
    }

    /// 旧配置段名 `[adapters.*]` 仍被接受（2026-10 去适配器化的兼容垫片）。
    ///
    /// 用户 core.toml 里写的是 `[adapters.qq]`；改名后若不再接受，升级即
    /// 「配置读不到 → QQ 静默不启动」。本测试锁住这条迁移通道。
    #[test]
    fn legacy_adapters_section_still_parses() {
        let path = std::env::temp_dir().join("echo-agent-legacy-adapters-test.toml");
        std::fs::write(
            &path,
            r#"
[agent]
provider = "openai"
model = "gpt-4o"

[adapters.qq]
enabled = true
napcat_container = "napcat-qq"

[adapters.qq.instances.qq]
persona = "alix"

[adapters.qq.module]
command = "/opt/echo/agent-module-adapter-qq"
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        assert!(config.instances["qq"].enabled, "旧段名应被接受");
        assert_eq!(
            config.instances["qq"].instances["qq"].persona.as_deref(),
            Some("alix")
        );
        assert_eq!(
            config.instances["qq"].launch.command,
            "/opt/echo/agent-module-adapter-qq"
        );
        // 平台自有键原样留在透传表里（宿主不解释）。
        assert_eq!(
            config.instances["qq"].shared["napcat_container"].as_str(),
            Some("napcat-qq")
        );
        std::fs::remove_file(&path).ok();
    }

    /// listen 字段的**缺省值**（回退地址）——零配置实际生效地址由
    /// `management::plan_federation_listen` 决定（缺省合并至管理地址；
    /// 保守场景才回退为这里的 0.0.0.0:3133）。
    #[test]
    fn federation_defaults_to_listen_3133_without_config() {
        let path = std::env::temp_dir().join("echo-agent-federation-default-test.toml");
        std::fs::write(
            &path,
            "[agent]\nprovider = \"openai\"\nmodel = \"gpt-4o\"\n",
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        assert_eq!(
            config.federation.listen, "0.0.0.0:3133",
            "listen 字段缺省 = 回退地址 0.0.0.0:3133（缺省合并由 plan_federation_listen 决定）"
        );
        std::fs::remove_file(&path).ok();
    }
    #[test]
    fn load_dedupes_duplicate_profiles() {
        let dir = std::env::temp_dir();
        let path = dir.join("echo-agent-dedupe-test.toml");
        std::fs::write(
            &path,
            r#"
[server]
bind_address = "0.0.0.0:3131"

[agent]
provider = "deepseek"
model = "deepseek-v4-flash"

[[agent.api_profiles]]
name = "deepseek"
provider = "deepseek"
model = "deepseek-v4-flash"
base_url = ""
api_key = ""

[[agent.api_profiles]]
name = "deepseek"
provider = "deepseek"
model = "deepseek-v4-flash"
base_url = ""
api_key = ""

[[agent.api_profiles]]
name = "deepseek"
provider = "deepseek"
model = "deepseek-v4-flash"
base_url = ""
api_key = ""
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        assert_eq!(
            config.agent.api_profiles.len(),
            1,
            "duplicate profiles should be deduped"
        );
        assert_eq!(config.agent.api_profiles[0].name, "deepseek");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn instance_config_parses_and_overrides_defaults() {
        let dir = std::env::temp_dir();
        let path = dir.join("echo-new-adapter-test.toml");
        std::fs::write(
            &path,
            r#"
[agent]
provider = "openai"
model = "gpt-4o"

[instances.qq]
enabled = true

[instances.qq.server]
bind_address = "0.0.0.0:9999"
access_token = "new_token"
heartbeat_interval = 60

[instances.qq.trigger]
dm_auto_reply = false
group_at_reply = true
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        assert!(config.instances["qq"].enabled);
        // P1.9 透传视图：完整配置在 TOML 表内（原样下发模块），宿主只读视图字段。
        assert_eq!(
            config.instances["qq"].shared["server"]["bind_address"].as_str(),
            Some("0.0.0.0:9999")
        );
        assert_eq!(
            config.instances["qq"].shared["server"]["access_token"].as_str(),
            Some("new_token")
        );
        assert_eq!(
            config.instances["qq"].shared["trigger"]["dm_auto_reply"].as_bool(),
            Some(false)
        );
        std::fs::remove_file(&path).ok();
    }

    /// `[instances.qq] mode` / `[instances.qq.module]` 解析（P1.8）：
    /// flatten 共享默认与 mode/module 字段共存；缺省 = builtin（空串）。
    #[test]
    fn module_mode_parses_alongside_shared_defaults() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "echo-qq-module-mode-test-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"
[instances.qq]
mode = "module"
enabled = true

[instances.qq.module]
command = "/opt/echo/agent-module-adapter-qq"
args = ["--verbose"]

[instances.qq.instances.alix-two]
persona = "alix"

[instances.qq.server]
bind_address = "0.0.0.0:9999"
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        assert_eq!(config.instances["qq"].mode, "module");
        assert_eq!(
            config.instances["qq"].launch.command,
            "/opt/echo/agent-module-adapter-qq"
        );
        assert_eq!(config.instances["qq"].launch.args, vec!["--verbose"]);
        // flatten 共享层仍生效（mode/module 不吞掉模块实例配置字段）。
        assert!(config.instances["qq"].enabled);
        assert_eq!(
            config.instances["qq"].shared["server"]["bind_address"].as_str(),
            Some("0.0.0.0:9999")
        );
        assert!(config.instances["qq"].instances.contains_key("alix-two"));
        std::fs::remove_file(&path).ok();
    }

    /// 缺省 = builtin：mode 空串、module.command 为缺省二进制名。
    #[test]
    fn module_mode_defaults_to_builtin() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "echo-qq-module-default-test-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"
[instances.qq]
enabled = true
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        assert_eq!(config.instances["qq"].mode, "");
        // 缺省 command 必须留空——留给组合根按平台名派生。若这里回退成硬编码
        // `agent-module-adapter-qq`，`[instances.telegram]` 之类的配置会静默拉起 QQ 二进制。
        assert_eq!(config.instances["qq"].launch.command, "");
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn instance_less_config_has_no_platform_view() {
        let dir = std::env::temp_dir();
        let path = dir.join("echo-instanceless-test.toml");
        std::fs::write(
            &path,
            r#"
[agent]
provider = "openai"
model = "gpt-4o"
"#,
        )
        .unwrap();
        let config = CoreConfig::load(&path).unwrap();
        // 没有任何 `[instances.*]` → 没有平台视图（Core 不再预置 QQ）。
        assert!(
            config.instances.is_empty(),
            "未配置平台时不应凭空出现平台视图：{:?}",
            config.instances.keys().collect::<Vec<_>>()
        );
        std::fs::remove_file(&path).ok();
    }
}

//! EchoAgentCore — agent core service.
//!
//! 运行 Agent 核心：LLM agent 循环、平台模块（独立进程模块）、
//! 以及供 Panel 等前端连接的 management WebSocket（默认 :3132）。
//! 前端（TUI）在独立的 EchoAgentPanel 仓库中，通过 `agent-module-management` 定义的
//! WS/JSON 协议与本服务通信。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

mod agent_supervisor;
mod builtin_modules;
mod config;
mod connect_cmd;
mod credential_store;
mod deployment;
/// 模块能力目录的生成与门禁（各模块文档末尾的「服务与命令」节）。
///
/// 住在 crate 内而不是 `tests/`：它要读 `builtin_modules::catalog_with`，
/// 那是组合根内部知识（`pub(crate)`），且本 crate 是 bin-only（无 `lib.rs`），
/// 集成测试链接不到。理由详见该文件文档。
#[cfg(test)]
mod doc_module_catalog;
mod federation_admin_host;
mod federation_import;
mod federation_rt;
mod host_services;
mod instance_deploy;
mod instance_manifests;
mod instance_tools;
mod logging;
mod module_config;
mod module_package;
mod module_tag;
mod module_upgrade_cmd;
mod modules_runtime;
mod node;
mod panel_services;
mod panel_ui;
mod port_cmd;
mod token_cmd;

/// 管理面模块（Phase 3 ⑧：已外迁为独立 crate，组合根只负责启动它）。
use agent_module_management as management;
mod security;

use agent_module_loop::{Agent, AgentProfile};
use config::CoreConfig;
use echo_defs::module_instance::ModuleInstance;
#[allow(unused_imports)]
use federation_rt::*;
use logging::init_tracing;

/// EchoAgentCore — agent core service (agent + instances + management WS).
//
// `name` 必须显式给：clap 缺省从 argv[0] 推导，而安装器生成的启动器是
// `exec …/echo-agent-core-bin "$@"`——于是 `echo-agent-core --help` 打印的是
// `Usage: echo-agent-core-bin`，用户会以为装错了程序（2026-12 实测被问到）。
// 靠 shell 的 `exec -a` 改 argv[0] 不行：启动器用 `#!/usr/bin/env sh`，
// POSIX sh 的 exec 没有 `-a`。
//
// 注意这段用 `//` 而不是 `///`：`about` 取的是 doc comment 全文，写进 `///`
// 会让帮助摘要变成这段实现说明（改错过一次）。
#[derive(Debug, Parser)]
#[command(name = "echo-agent-core", bin_name = "echo-agent-core", version, about)]
struct Args {
    /// 配置文件路径（Core 与各子命令共用；写在子命令前后都可以）。
    ///
    /// 缺省 `config/echo-agent-core.toml`（相对当前目录）。装好的实例配置通常在 `~/.config/echo-agent-core/core.toml`——安装器生成的启动器会自动注入这个路径，直接调用二进制时才需要手动指定。
    #[arg(short, long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// 管理子命令（缺省 = 启动服务）。
    #[command(subcommand)]
    command: Option<SubCommand>,
}

#[derive(Debug, clap::Subcommand)]
enum SubCommand {
    /// 打印当前 management_access_token（Panel 连接 Core 的 Bearer
    /// token；--rotate 重新生成并写回，下次重启生效）。
    Token {
        /// 重新生成随机 token（32 字节 hex）并写回配置文件。
        #[arg(long)]
        rotate: bool,
    },
    /// 打印连接本机 Core 所需的全部信息：URL、令牌、可直接粘进 Panel 的配置片段。
    ///
    /// 只读配置文件，不连 Core。令牌未设置时给出生成命令。
    Connect {
        /// 输出单行 JSON（字段：config / listen / url / token / remote_hint），便于脚本消费。
        #[arg(long)]
        json: bool,
        /// 先把令牌重新生成并写回，再打印（写完需重启 echo-agent-core 生效）。
        #[arg(long)]
        rotate: bool,
    },
    /// 查看 / 修改各监听端口（不带子命令 = 列出全部端口；修改后重启生效）。
    Port {
        #[command(subcommand)]
        action: Option<port_cmd::PortSubCommand>,
    },
    /// 导出管理面协议的 TypeScript 绑定（Panel 仓的 `protocol.generated.ts`）。
    ///
    /// 只在 `--features ts-bindings` 构建里存在：默认构建不含 ts-rs。
    /// 输出是单文件、纯类型声明，没有运行时值——Panel 直接 `export *`。
    #[cfg(feature = "ts-bindings")]
    DumpProtocolTs {
        /// 输出路径（缺省 stdout）。写文件时用「临时文件 + 原子 rename」，避免 Panel 的 `tsc` 读到半截内容。
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 打印 modules.toml 的分层合成结果（每行上方注释标出来自哪一层）。
    ///
    /// 合成的是 modules.toml，不是 core.toml。只合成不启动：不拉起模块、不监听端口——用来排查"这行配置被哪一层覆盖成了现在这样"。modules.toml 不存在时说明特性休眠（退出码 0，不算错误）。
    DumpConfig,
    /// 登录 ChatGPT 订阅（Plus / Pro），把 OAuth 令牌写进 Core 数据根。
    ///
    /// 登录后即可在 API 配置里用 `provider = "openai-chatgpt"` 的 profile
    /// 走订阅额度（不需要 API key）。详见 `agent-module-provider-llm::chatgpt`。
    ///
    /// 非官方用法：复刻的是官方 Codex CLI 的 OAuth 流程（端点与 client_id 均取自官方二进制），OpenAI 未承诺支持第三方程序，随时可能失效。
    #[command(name = "login-chatgpt")]
    LoginChatgpt {
        /// 只打印授权 URL 就退出，不等待回调。
        ///
        /// 用于「Core 在远端机器上」的场景：本地浏览器打开打印出来的 URL，回调仍会打到 Core 那台的 1455 端口（需要该端口可达）。
        #[arg(long)]
        print_url: bool,
    },
    /// 热替换一个已装载的外部进程模块，不重启 Core；新实例握手失败时旧实例继续服务。
    #[command(name = "module-upgrade")]
    ModuleUpgrade {
        /// modules.toml 中的外部模块 id；也可改用 --binary 按装载路径解析。
        #[arg(required_unless_present = "binary")]
        id: Option<String>,
        /// 已安装模块二进制路径；按 modules.toml 分层合成结果反查运行时 id。
        #[arg(long, conflicts_with = "id", required_unless_present = "id")]
        binary: Option<PathBuf>,
        /// 旧实例优雅排空期限（秒）。
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// 把模块源码 crate 打成可安装的模块包（`module.toml` 包清单 + 平台入口 + tar.gz）。
    ///
    /// 产物交给面板「设置 → 模块 → 添加模块 → 二进制包」（路径填 Core 所在机器上的文件路径），或把 `.tar.gz` 上传。打包只搬运已构建好的 `panel-ui/dist/index.js`（若存在）。
    #[command(name = "module-pack")]
    ModulePack {
        /// 模块 crate 目录（含 `module.toml` 与 `Cargo.toml` 的那一层）。
        #[arg(long = "crate", value_name = "DIR")]
        crate_dir: PathBuf,
        /// 输出目录（缺省 `dist`）。
        #[arg(long, default_value = "dist", value_name = "DIR")]
        out: PathBuf,
        /// 目标平台（形如 `linux-x86_64`；缺省 = 当前主机）。
        #[arg(long)]
        target: Option<String>,
        /// 跳过 `cargo build --release`（复用已有 release 产物）。
        #[arg(long)]
        no_build: bool,
    },
}

impl Args {
    fn config_path(&self) -> PathBuf {
        self.config
            .clone()
            .unwrap_or_else(|| PathBuf::from("config/echo-agent-core.toml"))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = Args::parse();
    if let Some(command) = args.command.take() {
        match command {
            SubCommand::Token { rotate } => return token_cmd::run(&args.config_path(), rotate),
            SubCommand::Connect { json, rotate } => {
                return connect_cmd::run(&args.config_path(), json, rotate)
            }
            SubCommand::Port { action } => return port_cmd::run(&args.config_path(), action),
            SubCommand::DumpConfig => return dump_config_command(&args.config_path()),
            #[cfg(feature = "ts-bindings")]
            SubCommand::DumpProtocolTs { out } => return dump_protocol_ts_command(out.as_deref()),
            SubCommand::LoginChatgpt { print_url } => {
                return login_chatgpt_command(print_url).await
            }
            SubCommand::ModuleUpgrade {
                id,
                binary,
                timeout,
            } => {
                return module_upgrade_cmd::run(
                    &args.config_path(),
                    id.as_deref(),
                    binary.as_deref(),
                    timeout,
                )
                .await
            }
            SubCommand::ModulePack {
                crate_dir,
                out,
                target,
                no_build,
            } => return module_pack_command(crate_dir, out, target.as_deref(), no_build),
        }
    }
    let path = args.config_path();
    let cfg = CoreConfig::load(&path)?;
    run_core(args, cfg).await
}

/// `echo-agent-core module-pack`：调用 `echo-module-package` 的打包实现。
fn module_pack_command(
    crate_dir: PathBuf,
    out: PathBuf,
    target: Option<&str>,
    no_build: bool,
) -> Result<()> {
    use echo_module_package::manifest::{host_arch, host_os};
    use echo_module_package::pack::{pack_crate, PackOptions};
    let (os, arch) = match target {
        Some(target) => match target.split_once('-') {
            Some((os, arch)) if !os.is_empty() && !arch.is_empty() => {
                (os.to_string(), arch.to_string())
            }
            _ => anyhow::bail!("--target 需要形如 linux-x86_64 的值，收到：{target}"),
        },
        None => (host_os().to_string(), host_arch().to_string()),
    };
    let output = pack_crate(&PackOptions {
        crate_dir,
        out_dir: out,
        os,
        arch,
        build: !no_build,
    })
    .map_err(|error| anyhow::anyhow!(error))?;
    println!(
        "module : {} v{}",
        output.manifest.id, output.manifest.version
    );
    println!("package: {}", output.package_dir.display());
    println!("archive: {}", output.archive_path.display());
    Ok(())
}

/// `echo-agent-core login-chatgpt`：走一遍 OAuth + PKCE 登录并落盘令牌。
///
/// 循环：起回调服务器 → 打印 URL（让用户在自己浏览器打开）→ 等回调 →
/// 换令牌 → 落盘。**不自动打开浏览器**：Core 经常跑在无桌面的机器/容器里，
/// `webbrowser` 在那只会静默失败；把 URL 打出来交给用户是最可靠的形态。
/// CLI 登录时该用哪个代理：**问代理模块当前是否在跑**，而不是只看环境变量。
///
/// ## 为什么 CLI 也要这么做
///
/// 面板里的登录走命令域，能经宿主拿到运行期代理地址；CLI 没有 `Ctx`，此前
/// 只认 `ECHO_CHATGPT_PROXY` / `HTTPS_PROXY`。于是同一个部署出现两种结果：
/// 面板登录成功，而手工跑 `login-chatgpt` 报 403 地区拒绝——明明代理就在跑。
///
/// 读的是模块自己的设置文件（`agent_module_proxy::settings`），并用
/// `supervisor::state` 确认单元真的在跑：**只配了订阅不代表代理起来了**，
/// 拿一个没在监听的端口去连只会得到 "connection refused"。
fn cli_proxy_url() -> Option<String> {
    use agent_module_proxy::{settings as proxy_settings, supervisor};
    let dir = proxy_settings::default_data_dir();
    let settings = proxy_settings::load(&dir).ok()?;
    if !settings.has_subscription() {
        return None;
    }
    if !supervisor::state(&settings).is_running() {
        return None;
    }
    Some(settings.proxy_url())
}

async fn login_chatgpt_command(print_url: bool) -> Result<()> {
    use agent_module_provider_llm::chatgpt::auth;

    let proxy = cli_proxy_url();
    match proxy.as_deref() {
        Some(url) => println!("使用代理模块运行中的出口：{url}"),
        None => println!("代理模块未运行；按环境变量 / 直连尝试"),
    }

    // 先预检再绑端口：地区被拒时没必要让用户走到浏览器授权才发现。
    // 顺序也重要——预检失败时不会占住 1455（那是 codex CLI 也要用的端口）。
    auth::preflight_with(proxy.as_deref())
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    println!("网络预检通过（地区未被拒）。");

    let pending = auth::begin_login_with(proxy.as_deref())
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    println!("在浏览器里打开这个地址完成授权：\n\n{}\n", pending.url);
    println!("回调地址：{}", auth::redirect_uri());
    println!("（该地址由 OAuth 客户端注册决定，端口不能改；本机 codex CLI 登录时会占同一端口。）");
    if print_url {
        println!("\n--print-url：已打印，不等待回调。");
        return Ok(());
    }
    println!("\n等待授权回调（最多 5 分钟）…");
    let auth = pending
        .wait()
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    println!("登录成功。");
    if !auth.email.is_empty() {
        println!("账户：{}", auth.email);
    }
    println!("令牌已写入：{}", auth::auth_path().display());
    println!("\n下一步：在 API 配置里加一个 provider = \"openai-chatgpt\" 的 profile");
    println!("（model 填 Codex 可用模型，如 gpt-5-codex；api_key 留空）。");
    Ok(())
}

/// `echo-agent-core dump-config`：打印 modules.toml 的分层合成结果。
///
/// 输出到 stdout（可直接 `>` 成文件、或 `diff` 两份合成结果）；诊断信息
/// 走 stderr，保证管道里拿到的只有 TOML 正文。
/// `dump-protocol-ts` 子命令：把管理面协议的 TypeScript 绑定写到指定路径。
///
/// 与 `dump-config` 同一族：纯函数式、不启动任何东西（不拉模块、不监听端口、
/// 不碰配置）。
#[cfg(feature = "ts-bindings")]
fn dump_protocol_ts_command(out: Option<&std::path::Path>) -> Result<()> {
    let body = agent_module_management::protocol::ts_bindings::declarations();
    match out {
        None => {
            print!("{body}");
            Ok(())
        }
        Some(path) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败：{}", parent.display()))?;
            }
            // 原子替换：Panel 的 `tsc` / `vitest` 可能并发读这个文件，
            // 直接覆写会让它们读到半截内容并报出莫名其妙的语法错误。
            let tmp = path.with_extension("ts.tmp");
            std::fs::write(&tmp, body).with_context(|| format!("写入失败：{}", tmp.display()))?;
            std::fs::rename(&tmp, path).with_context(|| format!("替换失败：{}", path.display()))?;
            eprintln!("wrote {}", path.display());
            Ok(())
        }
    }
}

fn dump_config_command(config_path: &std::path::Path) -> Result<()> {
    let modules_path = config_path.with_file_name("modules.toml");
    match modules_runtime::dump_config(config_path) {
        Ok(Some(text)) => {
            print!("{text}");
            Ok(())
        }
        Ok(None) => {
            println!(
                "# {} 不存在——外部模块特性休眠（启动等同未启用）",
                config::display_path(&modules_path)
            );
            Ok(())
        }
        Err(error) => Err(anyhow::anyhow!(error)).with_context(|| {
            format!(
                "合成 {} 失败（修好它，启动路径会报同一个错）",
                config::display_path(&modules_path)
            )
        }),
    }
}

// ── Core：Agent + 模块实例 + management WS 服务 ──────────────────────────────

/// 当前 Unix 毫秒（模块事件的时间戳；面板排序用）。
fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 服务变更的一行描述（日志用；`module tree reconciled` 的 `service` 字段）。
///
/// 不直接 `{:?}` 整个 `Change`：日志里要一眼看出"哪个键、哪一层"，
/// 结构体调试格式会把这两条埋在花括号里。
fn describe_change(change: &echo_context::Change) -> String {
    match change {
        echo_context::Change::Provided { key, depth } => format!("+{key}@d{depth}"),
        echo_context::Change::Disposed { key, depth } => format!("-{key}@d{depth}"),
    }
}

async fn run_core(args: Args, cfg: CoreConfig) -> Result<()> {
    // kill_on_drop 只是运输层兜底，不能替代协议 Drain。正常关机仍在内层
    // 人格收尾后、宿主服务释放前执行 shutdown，不在这里重复关停。
    let mut rollback = None;
    let result = run_core_inner(args, cfg, &mut rollback).await;
    if result.is_err() {
        if let Some(runtime) = rollback {
            runtime.shutdown().await;
        }
    }
    result
}

async fn run_core_inner(
    args: Args,
    cfg: CoreConfig,
    rollback: &mut Option<Arc<modules_runtime::ModuleRuntime>>,
) -> Result<()> {
    let log_reload = init_tracing(&cfg.logging)?;
    // 级别热更新（2026-10 日志治理）：`SIGHUP` 重读 `[logging].level`，
    // 免去为开 debug 而重启进程（重启要等在途回复 drain，最长 180s）。
    logging::spawn_reload_on_sighup(args.config_path(), log_reload);

    // 节点身份（federation Phase 0）：加载或生成持久化 NodeId。
    // 与配置 TOML 同目录（echo-node.json）；Phase 1 联邦链路消费。
    let node_doc = node::load_or_create(
        &args
            .config_path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from(".")),
    )?;
    // 「运行区域」名：显式 [core].region_name → [federation].node_name →
    // 主机名 → NodeId 短码。区域 id 恒为 NodeId（稳定）；名字仅用于展示与
    // Panel 的 agent 分组/放置。
    let region_name = {
        let configured = cfg.core.region_name.trim();
        if !configured.is_empty() {
            configured.to_string()
        } else if let Some(name) = cfg
            .federation
            .node_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            name.to_string()
        } else {
            std::env::var("HOSTNAME")
                .ok()
                .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| node_doc.node_id.chars().take(14).collect())
        }
    };
    info!(node_id = %node_doc.node_id, region = %region_name, "node identity ready");
    // 构造本节点身份（SessionInfo/TeamInfo 等线格式携带它——agent 的
    // 「运行区域」属性，供多节点聚合客户端区分同名会话/人格）。
    // P3 终态：**按值构造、显式下发**给 AgentManager 与每个 Agent
    // （`make_agent` 闭包），不再写进程级 kernel cell。
    let node_identity =
        agent_module_loop::NodeIdentity::new(node_doc.node_id.clone(), region_name.clone());

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    // ── 端口合并判定（2026-10；「缺省合并」——联邦默认不再有独立端口）──
    // 缺省（未显式配置 [federation].listen）：联邦监听自动跟随管理地址
    // （单监听按令牌命名空间分流；见 federation-port-merge.md）。保守回退
    // 独立监听：管理地址回环 / 空令牌且非回环 / 令牌与 peer 冲突（供回退
    // 判定的 peer 闭包用配置表——启动期与 fed 运行时表同源）。显式配置
    // listen = 按显式值（同址 = 合并；空串 = 纯连出）。
    let (merged, fed_listen_effective, merged_fallback) = management::plan_federation_listen(
        &cfg.core.management_address,
        &cfg.core.management_access_token,
        &cfg.federation.listen,
        cfg.federation.listen_explicit,
        |t| cfg.federation.peers.values().any(|p| p.token == t),
    );
    if let Some(reason) = merged_fallback {
        warn!("联邦缺省合并已回退为独立监听：{reason}");
    }

    // ── 联邦链路的启动期可见性（2026-11 安全审计 C1；2026-12 对齐 TLS 现状）──
    //
    // 配了 `[federation.tls]` → mTLS 链路（`connection/tls.rs`）：入站只接受
    // TLS、出站必须 wss://，没有明文面。
    // 没配 → 联邦链路是**明文 WS**：peer 令牌与全部工具调用内容在网络上可被
    // 被动嗅探。这条必须让运维看见——此前它只在一条模块内部注释里写着。
    //
    // 两条告警分治（只在没有 TLS 时）：
    //   ① 联邦监听在非回环地址 —— 明文面暴露在网络；
    //   ② 配了 wss:// 的 peer —— 本节点没有身份证书可出示，链路连不上
    //      （保存时已拒绝，这里兜住手改配置文件的老数据）。
    let fed_tls = cfg.federation.tls.is_some();
    if !fed_tls {
        if let Some(listen) = fed_listen_effective.as_deref() {
            let listen = listen.trim();
            let loopback = listen.starts_with("127.")
                || listen.starts_with("[::1]")
                || listen.starts_with("localhost");
            if !listen.is_empty() && !loopback {
                warn!(
                    target: "federation",
                    %listen,
                    "联邦链路是明文 WS（未配置 [federation.tls]）：同网络内可嗅探 peer 令牌与工具调用内容。\
                     配 [federation.tls] 启用 mTLS，或置于 WireGuard / SSH 隧道之后；仅本机使用则显式 `listen = \"127.0.0.1:3133\"`"
                );
            }
        }
    }
    // M5（2026-11 安全审计）：`allow_queries = ["*"]` 的字面是"允许全部只读
    // 查询"，实际还会**豁免文件系统沙箱**（对端可读本机任意路径）。这个耦合
    // 藏在 `ExecutorPolicy::is_full_access` 里，光看配置根本看不出来——所以在
    // 生效的那一刻点名。
    for (name, peer) in &cfg.federation.peers {
        if peer.allow_queries.iter().any(|q| q.trim() == "*") {
            warn!(
                target: "federation",
                peer = %name,
                "该 peer 的 allow_queries 含 \"*\"：除放行全部查询外，还会豁免文件系统沙箱\
                 （对端可读本机任意可读路径）。只需查询能力时请显式列出种类名\
                 （session_snapshot / workspace_files / workspace_git_status / browse_directories）"
            );
        }
    }
    if !fed_tls {
        for (name, peer) in &cfg.federation.peers {
            if peer.url.trim().starts_with("wss://") {
                warn!(
                    target: "federation",
                    peer = %name, url = %peer.url,
                    "该 peer 配置为 wss:// 但本节点未配置 [federation.tls]（没有身份证书可出示）——链路连不上。\
                     配置 [federation.tls] 启用 mTLS，或改用 ws://（隧道/反向代理内）"
                );
            }
        }
    }

    // ---- federation link（工具路由 / 远程委派 / 只读查询均已接线）----
    // 联邦**无独立开关**：零配置**缺省合并至管理地址**（保守场景回退
    // `0.0.0.0:3133`，见 plan_federation_listen；显式 `listen = ""` 才
    // 退回纯连出）；无 peer 则不连出、且 accept 侧靠 per-peer token 认证
    // 不放行任何已知链路；联邦管理面永远可用。
    // 进程级事件出口的延迟槽位：联邦命令处理器在装配期就要绑好（端口集合
    // 是值，构造后不再改），而 bridge 与 `event_sink` 在更后面才建立。
    // 一次写、多次读。
    let federation_emit_slot: std::sync::Arc<std::sync::OnceLock<agent_module_loop::EventSink>> =
        std::sync::Arc::new(std::sync::OnceLock::new());
    // Shell 子系统句柄（技债清理：替代两个进程级锚点）。工具注册与 agent
    // 构造都早于 ShellManager 本体，所以先建空槽、就绪后再 bind。
    let shell_handle = agent_module_loop::shell::ShellHandle::new();
    // 人格管理端口（`manage_agents` 工具）：与 Shell 同款「先建空槽、就绪后
    // bind」——`make_agent` 要往工具表里塞端口时 `AgentManager` 还没建。
    let agent_admin_handle =
        std::sync::Arc::new(agent_module_loop::agent_admin::AgentAdminHandle::new());
    // manager 弱引用槽（技债清理：替代 `global_manager` 进程级锚点）。
    // rt 随后被解构进路由泵，而 manager 更晚就绪——外层留同一份 Arc，
    // 延迟写入即可；rt 内部读的是同一个槽。
    let agent_manager_slot: std::sync::Arc<
        std::sync::RwLock<std::sync::Weak<agent_module_loop::agent_manager::AgentManager>>,
    > = Default::default();
    let federation = {
        let peers = cfg
            .federation
            .peers
            .iter()
            .map(|(name, p)| agent_module_federation::PeerConfig {
                name: name.clone(),
                url: p.url.clone(),
                token: p.token.clone(),
            })
            .collect::<Vec<_>>();
        // 能力声明：本机可被远程调用的工具集合。
        //
        // 这里**不再有工具名清单**（2026-11 S8）：真源是每个工具自己的
        // `remote_capable()` 声明，supervisor 就绪后经
        // `Federation::set_tool_reporter` 注入注册表查询，握手时现取。
        // 此前这里写死 6 个名字、联邦模块里再写同样的 6 个名字取交集——
        // 模块新加的工具永远进不了远程面，而任一工具改名会静默掉出去
        // （对端照旧宣告、本机照旧忽略，两边都没有任何报错）。
        // ── Panel 身份（P1，2026-11）──
        // `[federation] panel_keys` + `panel_access`：一个 Panel 用同一把密钥
        // 接入全网任一节点，权限由**本节点**决定。解析与校验都在这里做
        // （fail-closed：配置写错宁可起不来，也不要"以为开了其实没开"）。
        let panel_access = agent_module_federation::PanelAccess::parse(&cfg.federation.panel_access)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "[federation] panel_access = {:?} 不是合法级别（可选 off / readonly / operate / admin）",
                    cfg.federation.panel_access
                )
            })?;
        management::validate_panel_identity(
            &cfg.federation.panel_keys,
            panel_access,
            &cfg.core.management_access_token,
            |t| cfg.federation.peers.values().any(|p| p.token == t),
        )?;
        let caps = agent_module_federation::NodeCaps {
            tools: Vec::new(),
            // 工具定义与 `tools` 同源上报（`set_tool_reporter` 注入；此处只是
            // 注册表就绪前的空快照）——2026-11 起 schema 随握手过线。
            tool_definitions: Vec::new(),
            subagent: true,
            workspaces: Vec::new(),
            // 启动时无活跃 turn；调度器应经 Query(NodeStatus) 拉实时值。
            active_turns: 0,
            // 握手能力位：本节点是否接受 Panel 身份（旧版对端读不到 = false，
            // 不影响协议版本——见 `NodeCaps::panel_ready` 注释）。
            panel_ready: panel_access.is_open() && !cfg.federation.panel_keys.is_empty(),
        };
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(64);
        let router = agent_module_loop::federation::InvokeRouter::new(node_doc.node_id.clone());
        // 策略表共享可变——SaveFederationPeer 运行时更新即生效（此前
        // 启动期冻结的 HashMap 会让 Panel 配的白名单静默失效到重启）。
        let peer_policies: std::sync::Arc<
            tokio::sync::RwLock<
                std::collections::HashMap<String, agent_module_loop::federation::ExecutorPolicy>,
            >,
        > = std::sync::Arc::new(tokio::sync::RwLock::new(
            cfg.federation
                .peers
                .iter()
                .map(|(name, p)| {
                    (
                        name.clone(),
                        agent_module_loop::federation::ExecutorPolicy {
                            allow_tools: p.allow_tools.clone(),
                            require_confirm: p.require_confirm.clone(),
                            allow_queries: p.allow_queries.clone(),
                            allow_subagent: p.allow_subagent,
                        },
                    )
                })
                .collect(),
        ));
        // ── 链路 TLS（2026-11 安全审计 C1）─────────────────────────────
        //
        // 配了 `[federation.tls]` 就是 mTLS：本端出示 cert/key，对端证书必须由
        // ca 签发（双向都验）。加载/自检失败 **fail-closed**——宁可不启动，也
        // 不要"以为加密了其实没有"。
        let federation_tls = match cfg.federation.tls.as_ref() {
            Some(tls) => {
                let material = agent_module_federation::TlsMaterial::load(
                    tls.cert.trim(),
                    tls.key.trim(),
                    tls.ca.trim(),
                )
                .with_context(|| {
                    format!(
                        "[federation.tls] 加载失败（cert={}, key={}, ca={}）",
                        tls.cert, tls.key, tls.ca
                    )
                })?;
                info!(
                    target: "federation",
                    fingerprint = material.fingerprint(),
                    ca = %tls.ca,
                    "联邦链路 TLS 已启用（mTLS：双向证书校验，入站不接受明文）"
                );
                Some(std::sync::Arc::new(
                    agent_module_federation::FederationTls::new(material)
                        .context("构建联邦 TLS 运行时失败")?,
                ))
            }
            None => None,
        };
        // 本机对外可拨地址（ws://host:port）：与邀请串同源推导
        // （listen/advertise）。握手 Hello 携带——对端学习后双方都能
        // 主动重连（配对无方向性，2026-10）。
        // 合并时监听地址即管理地址（advertise 推导与邀请串同源）。
        let listen_for_advertise = fed_listen_effective.as_deref().unwrap_or("");
        // 启动期还没有任何入站连接（= 没有观测地址），这里先按配置推导；
        // 真正的对外地址在首个 Panel/对端连入后由 `Federation::hello`
        // 用观测到的 `Host` 主机名替换（2026-11）。
        let local_advertise = agent_module_federation::admin::invite_host(
            listen_for_advertise,
            &cfg.federation.advertise,
            None,
        )
        .map(|host_port| {
            // scheme 随 TLS（2026-11 C1）：启用 TLS 时必须宣告 `wss://`，
            // 否则对端学习到的是一个它自己会拒绝的明文地址。
            if federation_tls.is_some() {
                format!("wss://{host_port}")
            } else {
                format!("ws://{host_port}")
            }
        });
        let fed = agent_module_federation::Federation::new_with_tls(
            node_doc.node_id.clone(),
            cfg.federation
                .node_name
                .clone()
                .or(node_doc.node_name.clone()),
            caps,
            peers,
            local_advertise,
            event_tx,
            shutdown_tx.clone(),
            federation_tls.clone(),
        );
        // 证书 pinning（2026-11 H3）：配置里给了就钉住对端证书指纹。
        for (name, peer) in &cfg.federation.peers {
            if let Some(pin) = peer.pin.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
                fed.set_peer_pin(name, pin).await;
                info!(target: "federation", peer = %name, "peer 证书指纹已 pin（不匹配即断链）");
            }
        }
        // Panel 身份注入（P1）：握手 `caps.panel_ready` 与合并端口/独立监听
        // 的令牌分流都从这里取（`Federation::panel_gate_sync`）。
        fed.set_panel_identity(agent_module_federation::PanelIdentity::new(
            cfg.federation.panel_keys.clone(),
            panel_access,
        ));
        if fed.panel_ready_sync() {
            info!(
                level = fed.panel_access_sync().as_str(),
                keys = cfg.federation.panel_keys.len(),
                "Panel 身份已开放（[federation] panel_keys）：任一持有该密钥的 \
                 Panel 可以此节点身份接入，权限按 panel_access 收敛"
            );
        }
        // ── 端口合并安全校验（判定在块外；fail-closed，非法拒绝启动）──
        if merged {
            management::validate_merged(
                cfg.core.management_address.trim(),
                &cfg.core.management_access_token,
                |t| fed.has_peer_token_sync(t),
            )?;
        }
        // 合并模式下联邦不自行监听（入站挂在管理面监听端）；独立模式按
        // 规划值监听；纯连出（显式空串）为 None。
        let listen = if merged {
            None
        } else {
            fed_listen_effective.clone()
        };
        // **延后**起监听/连出（2026-11 S8）：握手里的 `caps.tools` 来自
        // 各 persona 的工具注册表，而注册表要等模块挂载 + supervisor 就绪
        // （本函数后半段）。此前在这里就 `run()`，于是"对端在我们启动过程中
        // 连入"会拿到空工具集，对端侧**不会**再重问——远程工具一直缺失到
        // 下次断线重连（实测：两节点同时重启时稳定复现）。
        // 监听晚起几百毫秒的代价远小于静默少一半远程面。
        let fed_runner = fed.clone();
        let listen_for_run = listen.clone();
        let rt = Arc::new(FederationRuntime {
            federation: fed.clone(),
            router,
            tls_active: federation_tls.is_some(),
            peer_names: std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashMap::new(),
            )),
            node_to_peer: std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashMap::new(),
            )),
            config_store: echo_config::ConfigStore::new(args.config_path()),
            listen: fed_listen_effective.clone().unwrap_or_default(),
            advertise: cfg.federation.advertise.clone(),
            node_name: cfg
                .federation
                .node_name
                .clone()
                .or(node_doc.node_name.clone())
                // 已有部署常只配 [core].region_name；握手也宣告它，避免
                // 对端把持久 node_id 的短码误当成人类可读节点名。
                .or_else(|| Some(region_name.clone())),
            peer_policies: peer_policies.clone(),
            remote_tool_keepers: std::sync::Mutex::new(std::collections::HashMap::new()),
            merged_management_token: if merged {
                Some(cfg.core.management_access_token.clone())
            } else {
                None
            },
            invite_placeholders: std::sync::Mutex::new(std::collections::HashMap::new()),
            session_import_acks: std::sync::Mutex::new(std::collections::HashMap::new()),
            // 人格登记表（2026-11 S14）：由每个人格构造时自己写入（弱引用），
            // 于是联邦侧不再需要 `AgentSupervisor` / `AgentManager` 句柄。
            personas: tokio::sync::RwLock::new(Vec::new()),
            event_fallback: std::sync::RwLock::new(None),
        });
        // 远程 subagent 观测出口（Phase 3）：大脑侧 spawn_subagent
        // node=... 受理/完成时经 Federation 通知对端（帧：
        // SubagentSpawn 受理 / SubagentEvent 终态）。peer 名 → node_id
        // 反查走 rt.peer_names（链路 Up 时登记）。
        // 聚合摘要投递需要 supervisor 句柄，而 supervisor 在联邦装配之后才
        // 建立——用一次性槽位延后绑定（联邦泵启动晚于 supervisor，任何摘要
        // 都不可能在槽位就绪前产生）。
        // ── 联邦出口集合（P3 终态：构造一份、显式下发；不再经 kernel cell）──
        // 三个出口都持有本节点的 Federation / InvokeRouter 句柄，只能在
        // 组合根这里造；造好后经 `AgentBuilder::federation` 下发给每个
        // persona，并经同一份 `ports` 供联邦泵销账。
        let mut ports = agent_module_loop::federation::FederationPorts::unlinked();
        // 联邦 / 自更新命令处理器（联邦始终开启，无需条件注册）：需要
        // Federation 句柄与 ConfigStore，只能在组合根实现。
        // 出口在**装配期**固定成进程级汇聚点：`command_handler` 的类型已不再
        // 引用 `Agent`（全模块化 S3），所以不必等某个 persona 出现再取它的
        // emit——此前每个 persona 都会往同一个进程级 ports 里塞"自己的 emit"，
        // 谁的装配最后跑谁生效。
        // 管理面的**状态迁移**出口（2026-11 S11）：命令的判定与文案已经搬进
        // `agent-module-federation::admin`，这里只提供"改内存与磁盘"的原子动作。
        // 事件出口由模块侧从服务表取（进程级汇聚点），所以这里不需要再传 emit。
        ports.admin = Some(std::sync::Arc::new(
            crate::federation_admin_host::RuntimeAdminHost::new(Arc::clone(&rt)),
        ));
        ports.deliver = Some(std::sync::Arc::new({
            let rt_deliver = rt.clone();
            move |summary| {
                // 投递目标直接从人格登记表里找（"哪个 agent 有这个会话"），
                // 不再需要 supervisor 句柄（2026-11 S14）。
                let rt = rt_deliver.clone();
                tokio::spawn(async move {
                    federation_import::deliver_aggregate_summary(&rt, summary).await;
                });
            }
        }));
        {
            let rt_notify = rt.clone();
            ports.notifier = Some(std::sync::Arc::new(
                move |peer, call_id, task, timeout_secs, status, result| {
                    let rt = rt_notify.clone();
                    let peer = peer.to_string();
                    let call_id = call_id.to_string();
                    let task = task.to_string();
                    tokio::spawn(async move {
                        let node_id = rt.resolve_peer_node(&peer).await;
                        let Some(node_id) = node_id else {
                            tracing::warn!(
                                target: "federation",
                                peer = %peer, "remote subagent notify: peer offline"
                            );
                            return;
                        };
                        let frame =
                            if matches!(status, agent_module_federation::SubagentStatus::Running) {
                                agent_module_federation::FedFrame::SubagentSpawn(
                                    agent_module_federation::SubagentSpawnRequest {
                                        call_id,
                                        task,
                                        timeout_secs,
                                    },
                                )
                            } else {
                                agent_module_federation::FedFrame::SubagentEvent(
                                    agent_module_federation::SubagentEventFrame {
                                        call_id,
                                        status,
                                        result,
                                    },
                                )
                            };
                        let _ = rt.federation.send_to(&node_id, frame).await;
                    });
                },
            ));
        }
        // 远程文件调用出口（P3-1 node:// 分流）：peer 名 → node_id 反查
        // → InvokeRouter::invoke + Federation::send_to → 等终态。
        {
            let rt_invoke = rt.clone();
            // 远程只读查询出口（跨机工作区 git/文件浏览用）：与
            // remote_invoker 同生命周期（peer 离线即失败，fail-closed）。
            {
                let rt_query = rt.clone();
                ports.querier = Some(std::sync::Arc::new(move |peer, kind, subject| {
                    let rt = rt_query.clone();
                    Box::pin(async move {
                        let Some(node_id) = rt.resolve_peer_node(&peer).await else {
                            return Err(format!(
                                "远程节点「{peer}」不在线或不存在（跨机工作区查询）"
                            ));
                        };
                        let (request, pending) =
                            rt.router
                                .query(&node_id, kind, subject, String::new(), 0, 0);
                        let call_id = pending.call_id.clone();
                        if rt
                            .federation
                            .send_to(&node_id, agent_module_federation::FedFrame::Query(request))
                            .await
                            .is_err()
                        {
                            // 显式终结等待条目（2026-10 审计 P1-5）：
                            // 此前仅返回错误，pending 滞留至 sweep/超时。
                            rt.router.fail_pending(&call_id, "联邦链路发送失败");
                            return Err(format!("远程节点「{peer}」链路发送失败"));
                        }
                        let result = tokio::time::timeout(
                            std::time::Duration::from_secs(30),
                            pending.wait(),
                        )
                        .await
                        .map_err(|_| format!("远程节点「{peer}」查询超时"))??;
                        if !result.success {
                            return Err(result.output);
                        }
                        serde_json::from_str(&result.output)
                            .map_err(|e| format!("远程查询结果解析失败: {e}"))
                    })
                }));
            }
            ports.invoker = Some(std::sync::Arc::new(move |peer, tool, args| {
                let rt = rt_invoke.clone();
                Box::pin(async move {
                    let Some(node_id) = rt.resolve_peer_node(&peer).await else {
                        return Err(format!("远程节点「{peer}」不在线或不存在（node:// 分流）"));
                    };
                    let (request, pending) = rt.router.invoke(
                        &node_id,
                        &tool,
                        args,
                        Some(std::time::Duration::from_secs(120)),
                    );
                    let call_id = pending.call_id.clone();
                    if rt
                        .federation
                        .send_to(&node_id, agent_module_federation::FedFrame::Invoke(request))
                        .await
                        .is_err()
                    {
                        // 显式终结等待条目（2026-10 审计 P1-5；与
                        // remote_tool.rs 的同类处理对齐）。
                        rt.router.fail_pending(&call_id, "联邦链路发送失败");
                        return Err(format!("远程节点「{peer}」链路不可用"));
                    }
                    match tokio::time::timeout(std::time::Duration::from_secs(180), pending.wait())
                        .await
                    {
                        Ok(Ok(result)) if result.success => Ok(result.output),
                        Ok(Ok(result)) => Err(result.output),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(format!("远程节点「{peer}」响应超时")),
                    }
                })
            }));
        }
        (
            rt,
            event_rx,
            peer_policies,
            std::sync::Arc::new(ports),
            fed_runner,
            listen_for_run,
        )
    };
    info!("federation link configured (no switch; zero peers = passive listen)");
    // 端口合并用联邦句柄（rt 随后被路由泵消费；此处预克隆——仅合并
    // 模式下由管理面模块消费）。
    let merge_fed = federation.0.federation.clone();
    // 联邦出口集合（含 agent 侧需要的 invoker/querier/notifier/deliver/
    // aggregator）：所有 persona 共用同一份。
    let federation_ports = federation.3.clone();
    // 联邦 / 自更新命令处理器（联邦始终开启，无需条件注册）。

    // Keep one sender alive for the whole `run_core` scope. The admin handler
    // Keep one sender alive for the whole `run_core` scope. The admin handler
    // (the only other sender) is stored inside the instance module's handler
    // registry; if that registry is dropped during an instance restart,
    // `shutdown_rx.changed()` would otherwise complete with a `RecvError` and
    // the select below would misinterpret it as an admin shutdown.
    let _shutdown_tx_guard = shutdown_tx.clone();

    // ---- agent framework ----
    // 技能分层（2026-10）：出厂层（skills_dirs，只读）在前、用户层
    // （skills_dir，读写）在后——同名技能用户层覆盖出厂版本。
    let mut skill_dirs = cfg.agent.skills_dirs.clone();
    skill_dirs.push(cfg.agent.skills_dir.clone());
    let mut skills = agent_module_loop::SkillRegistry::discover_many(&skill_dirs)
        .map_err(|e| anyhow::anyhow!("failed to load skills: {e}"))?;
    // Apply persisted runtime disable state (survives restarts).
    for name in &cfg.agent.disabled_skills {
        if !skills.set_enabled(name, false) {
            warn!(skill = %name, "disabled_skills entry not found, skipping");
        }
    }
    info!(skills = ?skills.names(), "skills discovered");

    let mut provider_cfg = cfg.agent.clone();
    provider_cfg.apply_active_profile();
    // 指标归属：base provider 对应生效配置名（与 QueryApiBalance /
    // QueryApiMetrics 的命名空间一致；fallback 分支 = 首个 profile 名）。
    let mut base_profile_key = provider_cfg.active_api.clone();
    // Fallback: if top-level provider is still empty but profiles exist, use the first one.
    if provider_cfg.provider.is_empty() {
        if let Some(first) = provider_cfg.api_profiles.first() {
            provider_cfg.provider = first.provider.clone();
            provider_cfg.model = first.model.clone();
            // 清单也一起抄：顶层默认与这条 profile 从此是同一份配置的两种
            // 视角，设置页在"默认配置"一档也要看得到模型下拉。
            provider_cfg.models = first.models.clone();
            provider_cfg.base_url = first.base_url.clone();
            provider_cfg.api_key = first.api_key.clone();
            base_profile_key = first.name.clone();
            info!(name = %first.name, "auto-applied first API profile");
        }
    }
    provider_cfg.api_key = provider_cfg.effective_api_key();
    provider_cfg.base_url = provider_cfg.effective_base_url();

    if provider_cfg.api_key.is_empty() {
        let env_var = match provider_cfg.provider.as_str() {
            "deepseek" => "DEEPSEEK_API_KEY",
            "anthropic" | "claude" => "ANTHROPIC_API_KEY",
            _ => "OPENAI_API_KEY",
        };
        warn!("API key not set — use /api key <key> in Panel or set {env_var} env var");
    } else {
        info!(
            "API key is configured (length={})",
            provider_cfg.api_key.len()
        );
    }

    // ---- 敏感信息脱敏（sanitize 服务，2026-10）----
    // 先于 provider 构建：provider 以脱敏装饰器包装后分发给全部下游
    //（LLM 请求出口卡口）；同时把脱敏器注册进服务定位器（"sanitizer"），
    // 供进程内模块与消费者解析。关闭需编辑 core.toml + 重启（无运行期开关）。
    // 构造在 `agent-module-sanitize`（实现归模块，宿主只提供秘密表）。
    // 时机必须在挂载之前：脱敏是 **LLM 出口的装饰器**，`llm` 服务要以
    // 「已脱敏」的形态进 `Ctx`，而 `agent-module-loop` 把它当硬依赖。
    // 见该 crate 的模块文档「为什么构造不能在 mount 里做」。
    let redactor: Option<Arc<dyn echo_defs::sanitize::Redactor>> = if cfg.security.sanitize.enabled
    {
        let spec = crate::security::redactor_spec(&cfg);
        let redactor = agent_module_sanitize::build(&spec);
        tracing::info!(
            secrets = spec.secrets.len(),
            patterns = spec.patterns.len(),
            "sanitize: redactor ready (builtin patterns + config secrets)"
        );
        Some(redactor)
    } else {
        warn!(
                "security.sanitize.enabled=false — 敏感信息脱敏已关闭（不推荐；编辑 core.toml 后重启生效）"
            );
        None
    };
    // ---- 凭证库（2026-12）----
    //
    // 用户自己的登录态（cookie 等）落在 `credentials.json`，`0600`；提交时
    // 立刻登记进脱敏器，于是它出现在工具结果 / LLM 请求 / 平台外发里都会被
    // 替换掉。构造时机必须**晚于** `redactor`：`Vault::new` 会把磁盘上已有的
    // 值补登记一次——不补的话，重启后存下来的 cookie 会重新对模型可见。
    //
    // 与 `core.toml` 同目录，理由同 metrics_store：一次备份带走整套运行态。
    let credential_vault: Arc<crate::credential_store::Vault> = crate::credential_store::Vault::new(
        Some(
            args.config_path()
                .parent()
                .map(|dir| dir.join("credentials.json"))
                .unwrap_or_else(|| std::path::PathBuf::from("credentials.json")),
        ),
        redactor.clone(),
    );
    // 敏感目录（模块实例外发文件闸门用；core.toml / 会话 / 凭据目录）。
    let sensitive_dirs = crate::security::sensitive_dirs(&args.config_path());

    // ---- API 指标存储（余额快照 / token 用量；面板图表数据源）----
    // 文件与 core.toml 同目录：echo-balances.jsonl / echo-usage.jsonl。
    let metrics_store = std::sync::Arc::new(agent_module_loop::metrics::MetricsStore::new(
        args.config_path()
            .parent()
            .map(|path| path.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from(".")),
    ));

    // ---- Service context (dsh-style service locator) ----
    // Core services are registered under stable keys; extension modules and
    // consumers resolve by key instead of importing concrete providers.
    //
    // 它在 provider 之前建：provider 要一个**实时代理来源**闭包（见下），
    // 而 `Ctx::default()` 本身无依赖。
    let ctx: Arc<echo_context::Ctx> = Arc::new(echo_context::Ctx::default());

    // 出口代理地址来源：**闭包**而不是当前值。
    //
    // 建 provider 早于模块挂载（`modules mounted` 在那之后），此刻查服务表
    // 必然是空的——而代理地址正是 `echo-agent.proxy` 在 mount 时登记的。
    // 传闭包，provider 每次请求自己去问，冷启动那个空窗期就不再影响结果。
    let proxy_lookup = agent_module_loop::agent::provider_host::proxy_lookup_from_ctx(&ctx);

    let provider = agent_module_loop::llm::create_provider_with_lookup(
        &provider_cfg,
        Some(proxy_lookup.clone()),
    )?;
    info!(provider = %provider_cfg.provider, model = %provider_cfg.model, "llm provider ready");
    // LLM 出口装饰：先包计量（token 用量记录），再包脱敏（请求出口卡口），
    // 之后才分发给一切下游（runner / agent / subagent）。
    let base_provider: Arc<dyn agent_module_loop::LlmProvider> = Arc::from(provider);
    let base_provider = agent_module_loop::llm::wrap_metering(
        base_provider,
        metrics_store.clone(),
        base_profile_key,
    );
    let provider_arc: Arc<dyn agent_module_loop::LlmProvider> = match &redactor {
        Some(redactor) => agent_module_loop::llm::wrap_redacting(base_provider, redactor.clone()),
        None => base_provider,
    };
    let _ctx_keep = ctx.register::<Arc<dyn agent_module_loop::LlmProvider>>(
        echo_defs::llm::LLM_PROVIDER_SERVICE_KEY,
        provider_arc.clone(),
    );
    // 脱敏服务（键由 `agent-module-sanitize` 声明；进程内模块经
    // `MountContext.ctx` 解析，子进程模块经 HostCall 同名服务走同一实例）。
    let _sanitizer_keep: Option<echo_context::Disposer> = redactor.as_ref().map(|redactor| {
        ctx.register::<Arc<dyn echo_defs::sanitize::Redactor>>(
            agent_module_sanitize::SERVICE_KEY,
            redactor.clone(),
        )
    });

    // 回合驱动（`loop` 服务）：**由 `agent-module-loop` 模块在 mount 里构造并
    // provide**，组合根不再自己建一个再借模块的名义登记（2026-11 S2）。
    //
    // 它需要的前置都在上下文里：`llm`（上面已注册）+ `modules.toml` 的
    // `[module.config]`（可覆盖 max_tool_iterations / max_tokens）。装配顺序由
    // 声明式 inject 保证——模块声明了 `llm` 为硬依赖，缺失即拒绝挂载。
    //
    // 注意：**每个 agent 仍然自己建 runner 跑 turn**（`agent/turn.rs`），
    // 因为 `TurnRunner` 绑定了 provider / bus / pipeline 三件 per-persona 的
    // 东西。进程级 `loop` 服务是"驱动可由模块提供"这条契约的落脚点，也是
    // 面板/诊断里"循环服务由谁提供"的答案。

    // ModuleInstance registry.
    let instance_registry = echo_defs::module_instance::InstanceRegistry::new();

    // ---- 模块实例（多实例；实例 = 模块实例名 = 会话 account 维度）----
    // 本组合根当前只**接线一个平台**：取配置里第一个 `enabled = true` 的
    // `[instances.<name>]`（都没有则取第一个配置段，再无则空串）。
    //
    // **不写死平台名**：Core 二进制不认识任何具体平台——平台名完全来自用户配置。
    // 多平台同时接线是后续工作（下面整段接线按单平台推导：一个 manifest、
    // 一组 specs）；今天只有一个平台被编排时行为与从前一致。
    let platform = cfg
        .instances
        .iter()
        .find(|(_, host)| host.enabled)
        .or_else(|| cfg.instances.iter().next())
        .map(|(name, _)| name.clone())
        .unwrap_or_default();
    // persona 门控：启用了 `echo-agent.instance.<platform>` 的人格各自获得实例
    // （未配置实例时自动建档），legacy 单实例部署行为不变。
    let platform_enabled_personas: Vec<String> = cfg
        .agent
        .teams
        .iter()
        .filter(|(_, m)| {
            m.enabled
                && agent_module_host::profile_allows_module(
                    &m.enabled_modules,
                    &crate::instance_manifests::module_id_for(&platform),
                )
        })
        .map(|(id, _)| id.clone())
        .collect();
    let platform_default_persona = platform_enabled_personas
        .first()
        .cloned()
        .unwrap_or_else(|| cfg.agent.teams.keys().next().cloned().unwrap_or_default());
    // 数据目录：实例 compose / 卷命名都从这里派生（配置同目录）。
    // 配置存储（实例端口持久化、Agent 配置写回等都依赖它）。
    let config_store = echo_config::ConfigStore::new(args.config_path());
    let platform_data_dir = args
        .config_path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let platform_host = cfg.instances.get(&platform).cloned().unwrap_or_default();
    let platform_instances = instance_deploy::resolve_instances(
        &platform,
        &platform_host,
        &platform_host.instances,
        &platform_enabled_personas,
        &platform_default_persona,
    );
    // 模块实例仅以独立进程模块运行（P1.9，2026-10 实例模块化收尾——
    // 内置路径已移除；`builtin` 模式配置在加载期告警并按 module 处理）。
    let mut platform_handles: Vec<(
        String,
        String,
        Arc<dyn echo_defs::module_instance::ModuleInstance>,
    )> = Vec::new();
    info!(
        instances = platform_instances.len(),
        "adapter instances launch as modules"
    );
    // 模块实例 specs：每实例一条 `LaunchSpec`——`Hello.config` 携带实例身份 /
    // 归属人格 / 运行期状态文件（门控 / 名单 / owner 落盘回灌）与完整模块实例
    // 配置（共享层 ⊕ 实例覆盖 + 端口分配结果；TOML 表透传）。
    let platform_module_specs: Vec<echo_module_host::bootstrap::LaunchSpec> = {
        let launch = &platform_host.launch;
        let command = if launch.command.trim().is_empty() {
            // 约定：模块可执行文件名为 `echo-adapter-<platform>`（与模块仓库同名）
            format!("echo-adapter-{platform}")
        } else {
            launch.command.trim().to_string()
        };
        platform_instances
            .iter()
            .map(|instance| {
                let state_file = platform_data_dir.join(format!("{platform}-{}.toml", instance.id));
                echo_module_host::bootstrap::LaunchSpec {
                    module_id: format!("instance-{platform}-{}", instance.id),
                    kind: echo_module_host::bootstrap::LaunchKind::Stdio,
                    command: command.clone(),
                    args: launch.args.clone(),
                    env: launch.env.clone(),
                    // 实例模块的限额：与 `[adapters.<platform>.module]` 同源
                    // （`launch.limits`），不设 = 不限制。
                    limits: launch.limits,
                    // 三个字段各有读者，**都不再由 Core 派生**：
                    // - `shared` / `overrides`：新模块自己深合并 + 分配端口 +
                    //   派生容器名 / compose（容器部署形状归模块）；
                    // - `config`：合并结果，只给**已部署的旧模块**读（过渡窗口）。
                    config: serde_json::json!({
                        "name": instance.id,
                        "persona": instance.persona,
                        "state_file": state_file.to_string_lossy(),
                        "data_dir": platform_data_dir.to_string_lossy(),
                        "shared": platform_host.shared,
                        "overrides": instance.overrides,
                        "config": instance_deploy::legacy_merged_config(
                            &platform_host,
                            &instance.overrides,
                        ),
                    }),
                    // 实例模块不走 socket 形态，也不覆盖握手超时：两者都取默认。
                    socket: None,
                    handshake_timeout: None,
                }
            })
            .collect()
    };
    // 实例持久化：自动建档实例的**归属人格**写回
    // `[instances.<平台名>.instances.<id>]`，保证跨重启稳定（否则重启后 persona
    // 缺失会被重新分配给默认人格，实例归属漂移）。
    //
    // 端口不再写回——端口由模块自行分配并持久化到它自己的 state_file。
    {
        let mut patches: Vec<(String, String)> = Vec::new();
        for instance in &platform_instances {
            if instance.id == platform {
                continue; // legacy 实例沿用默认归属，不写配置
            }
            let has_persona = platform_host
                .instances
                .get(&instance.id)
                .and_then(|s| s.persona.clone())
                .is_some();
            if !has_persona {
                patches.push((instance.id.clone(), instance.persona.clone()));
            }
        }
        if !patches.is_empty() {
            if let Err(error) = config_store.patch(|root| {
                let section = instance_deploy::instance_section_key(root, &platform);
                let instances = echo_config::ensure_table(root, section);
                let platform_section = echo_config::ensure_table(instances, &platform);
                let instances = echo_config::ensure_table(platform_section, "instances");
                for (id, persona) in &patches {
                    let entry = echo_config::ensure_table(instances, id);
                    entry.insert("persona".into(), toml::Value::String(persona.clone()));
                }
                Ok(())
            }) {
                warn!(%error, "instance persona persist failed");
            } else {
                let ids: Vec<&str> = patches.iter().map(|(id, _)| id.as_str()).collect();
                info!(instances = ?ids, "instance persona assigned and persisted");
            }
        }
    }

    let instances = Arc::new(instance_registry);

    let mut agent_config = cfg.agent.clone();
    // System prompt is owned by the Core module, not the API config.
    agent_config.system_prompt = cfg.modules.system_prompt.text.clone();
    info!(
        memory_limit_tokens = agent_config.effective_memory_limit_tokens(),
        "agent context policy: single global trunk (token-budget trimmed)"
    );

    // ---- Frontend bridge (management WS) ----
    //（提前到人格装配之前：每个 persona 建好即接入进程级事件汇聚点，
    //  不再依赖"默认人格"转接事件）
    let (bridge, handle) = agent_module_loop::create_bridge();
    let bridge = Arc::new(bridge);
    let handle = Arc::new(handle);
    // 进程级事件汇聚点：所有 persona 的 emit 都投递到它（即 bridge 的事件端），
    // Panel 单连接即可看到全部人格活动。
    let event_sink: agent_module_loop::EventSink = {
        let tx = handle.event_tx.clone();
        Arc::new(move |event| {
            let _ = tx.send(event);
        })
    };
    // 联邦命令处理器的出口（装配期已绑好槽位，这里交付实体）。
    let _ = federation_emit_slot.set(event_sink.clone());

    // 进程级模块宿主（去主 P1）：所有人格共享同一实例，模块注册/挂载/卸载
    // 与「谁挂到 Panel」同样不再寄居在某个"默认人格"上。
    let module_host: std::sync::Arc<agent_module_host::ModuleHost> =
        std::sync::Arc::new(agent_module_host::ModuleHost::new());
    // 全局禁用策略（工具/技能启停）：全局开关不属于任何人格。构造**一份**，
    // 注入每个 persona（不再走进程级锚点——2026-10 技术债清理）。
    let global_policy = std::sync::Arc::new(agent_module_loop::agent::GlobalPolicy::new(
        agent_config.disabled_tools.clone(),
        agent_config.disabled_skills.clone(),
    ));

    // ── 子进程模块（解耦计划 P3/P4）：modules.toml 缺省休眠 ──
    // P2：模块启动前注册宿主服务——子进程模块经 HostCall 回呼
    // `"sanitizer"`（redact / scan / register_secret），与进程内模块
    // 共用同一脱敏器实例。
    let module_runtime: Option<std::sync::Arc<modules_runtime::ModuleRuntime>> =
        modules_runtime::start_with_specs_and_secrets(
            &args.config_path(),
            |services| {
                if let Some(redactor) = &redactor {
                    services.register(
                        agent_module_sanitize::SERVICE_KEY,
                        std::sync::Arc::new(crate::security::SanitizerHostService::new(
                            redactor.clone(),
                        )),
                    );
                }
            },
            platform_module_specs,
            // 同一台脱敏器：模块经 `secrets.set` 收下的凭证，从那一刻起在工具结果 /
            // LLM 请求 / 平台外发里都会被替换成占位符。
            redactor.clone(),
        )
        .await
        .map(std::sync::Arc::new);
    // 后续任意 `?` / `return Err` 都必须排空本次启动的模块。
    *rollback = module_runtime.clone();
    // P1（2026-10 实例模块化）：把模块的模块实例贡献注册进
    // `InstanceRegistry`（与内置模块实例同册）。
    let module_instances: Vec<modules_runtime::RemoteInstanceHandle> = module_runtime
        .as_ref()
        .map(|r| r.instances())
        .unwrap_or_default();
    // module 模式的模块实例：远程模块实例融入统一实例表（工具注册 /
    // 自启停 / 默认句柄共用），入站队列（`inbound_rx`）留给 wiring 段的
    // 串行 worker（IncomingMessage → AgentMessageHook）。
    let mut platform_module_workers: Vec<(String, String, modules_runtime::RemoteInstanceHandle)> =
        Vec::new();
    for handle in module_instances {
        let name = handle.instance.name.clone();
        let platform = handle.instance.platform().to_string();
        tracing::info!(
            instance = %name,
            platform = %platform,
            "module adapter registered"
        );
        // 实例匹配放宽（泛化 S6 / 01b §D.4）：命中实例表 → 用其归属人格；
        // 未命中（其他平台的实例模块 / 未登记实例）→ 默认人格，仍注册
        // 入站 worker 与消息工具，不再跳过。
        let configured = platform_instances
            .iter()
            .find(|instance| instance.id == name);
        let persona = match configured {
            Some(instance) => instance.persona.clone(),
            // 实例贡献自报的归属人格（`InstanceContribution.persona`）：模块
            // 实例没在 `[instances.<platform>.instances]` 里登记时按它归属；
            // 没写才落到平台默认人格（「启用了该平台模块的人格里的第一个」）。
            None => match handle.instance.persona_hint() {
                Some(hint) => {
                    tracing::info!(
                        instance = %name,
                        persona = %hint,
                        "module adapter declares its persona"
                    );
                    hint
                }
                None => {
                    tracing::info!(
                        instance = %name,
                        persona = %platform_default_persona,
                        "module adapter has no instance entry; wired to the default persona"
                    );
                    platform_default_persona.clone()
                }
            },
        };
        instances.register_for(handle.instance.clone(), Some(persona.clone()));
        platform_handles.push((
            name.clone(),
            persona.clone(),
            handle.instance.clone() as Arc<dyn echo_defs::module_instance::ModuleInstance>,
        ));
        platform_module_workers.push((name, persona, handle));
    }
    // 进程级默认句柄：第一个平台实例（自动启动/停机与登录兜底用）；
    // 无实例时 `None`（不再有内置空壳）。
    let platform_instance: Option<Arc<dyn echo_defs::module_instance::ModuleInstance>> =
        platform_handles
            .first()
            .map(|(_, _, instance)| instance.clone());
    // persona → 该人格的模块实例集合（工具注册按人格隔离；实例统一表）。
    let instances_by_persona: std::collections::HashMap<
        String,
        Vec<Arc<dyn echo_defs::module_instance::ModuleInstance>>,
    > = {
        let mut map: std::collections::HashMap<
            String,
            Vec<Arc<dyn echo_defs::module_instance::ModuleInstance>>,
        > = std::collections::HashMap::new();
        for (_, persona, instance) in &platform_handles {
            map.entry(persona.clone())
                .or_default()
                .push(instance.clone());
        }
        map
    };
    let module_tools: std::sync::Arc<Vec<std::sync::Arc<agent_module_loop::adapter::RemoteTool>>> =
        std::sync::Arc::new(
            module_runtime
                .as_ref()
                .map(|r| r.tools())
                .unwrap_or_default(),
        );
    // 工作区状态镜像（每个 persona 一份）：模块 emit `workspace.changed` 时
    // 由事件桥写入，宿主读它渲染会话通道 / 广播列表。
    let workspace_mirrors: std::sync::Arc<
        std::sync::Mutex<
            std::collections::HashMap<
                String,
                std::sync::Arc<agent_module_loop::agent::workspace_mirror::WorkspaceMirror>,
            >,
        >,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let factory_workspace_mirrors = workspace_mirrors.clone();
    let factory_module_tools = module_tools.clone();

    // 多人格装配闭包：persona id + profile -> 独立 Agent 实例。
    // 用 Arc 包一层：supervisor 与"进程级核心服务代理"共用同一装配逻辑；
    // 装配所需的共享件预先 clone 好，闭包按需再 clone（Fn 语义）。
    let factory_provider = provider_arc.clone();
    let factory_skills = skills.clone();
    // 技能目录清单：`read_skill` 按需从磁盘读长技能正文（见该工具文档）。
    let factory_skill_dirs = skill_dirs.clone();
    let factory_instances = instances.clone();
    let factory_default_instances: Vec<Arc<dyn echo_defs::module_instance::ModuleInstance>> =
        platform_instance.iter().cloned().collect();
    let factory_instances_by_persona = instances_by_persona.clone();
    let factory_base_cfg = agent_config.clone();
    let factory_event_sink = event_sink.clone();
    let factory_module_host = module_host.clone();
    let factory_config_store = config_store.clone();
    let factory_redactor = redactor.clone();
    let factory_metrics = metrics_store.clone();
    let factory_sensitive_dirs = sensitive_dirs.clone();
    let factory_outbound_policy =
        crate::security::OutboundPolicy::from_config(&cfg.security.sanitize.outbound);
    // 出口代理来源（闭包，可克隆）：每个 persona 的 builder 与"persona 级
    // provider"都要一份——它们建 provider 的时刻同样早于模块挂载。
    let factory_proxy_lookup = proxy_lookup.clone();
    let factory_config_path = args.config_path();
    // 节点身份（NodeId + 区域名）：所有 persona 共用一份，装配期下发。
    let factory_node_identity = node_identity.clone();
    // 联邦出口集合：同上（全部 persona 看同一个聚合器与同一组链路出口）。
    let factory_federation = federation_ports.clone();
    // 联邦运行时（2026-11 S13）：新建人格要补装**已经在线的**远程代理工具。
    // 克隆在这里（`federation` 元组稍后会被解构进路由泵）。
    let factory_federation_runtime = federation.0.clone();
    let factory_shell_handle = shell_handle.clone();
    let factory_agent_admin = agent_admin_handle.clone();
    // 全局禁用策略：所有 persona 共用一份（开关变化只需改这份）。
    let factory_global_policy = global_policy.clone();
    // 工具集模块（`echo-agent.tools.builtin`）的服务表：agent factory 在
    // "模块是否已挂载"上只问一次——挂上了就解析 provider，没挂上直接构造
    // 同一实现（见 `tools_builtin` 模块文档）。
    let tool_ctx = ctx.clone();
    // 会话只读查询的共享注册表：工具在 `build_registry` 里就要拿到端口，而
    // 每个 persona 的 trunk 在 `AgentBuilder::build()` 之后才存在——所以先建
    // 注册表、建好 agent 再回填（`register` 拿的是 trunk 的克隆句柄）。
    // 端口只读；工具侧不碰持久化文件，读的是内存里的活 trunk。
    let session_queries =
        std::sync::Arc::new(agent_module_loop::agent::session_query::SessionQueryRegistry::new());
    let factory_session_queries = session_queries.clone();
    let make_agent: Arc<dyn Fn(String, AgentProfile) -> Arc<Agent> + Send + Sync> = Arc::new(
        move |id: String, profile: AgentProfile| -> Arc<Agent> {
            let provider_arc2 = factory_provider.clone();
            let skills2 = factory_skills.clone();
            let instances2 = factory_instances.clone();
            let default_instances = factory_default_instances.clone();
            let mut base_cfg = factory_base_cfg.clone();
            // 出口代理：从 `echo-agent.host.proxy` 现读（2026-11 模块化）。
            //
            // 每次装配人格都读一次，而不是启动时快照一次：面板里换端口 /
            // 重启代理之后，新建的 agent 立刻拿到新地址；已在跑的 agent 在
            // 下一次 provider 重建（切 profile / 会话覆盖）时也会走到这里。
            //
            // 取不到（未挂载 / 未运行）→ `None`，provider 侧回落环境变量，
            // 行为与加这个字段之前完全一致。
            base_cfg.proxy_url = factory_module_host
                .root_scope()
                .and_then(|scope| {
                    use echo_context::ServiceKey;
                    scope.ctx().service(&ServiceKey::<
                        std::sync::Arc<dyn echo_defs::proxy::ProxyUrlSource>,
                    >::new(
                        echo_defs::proxy::PROXY_URL_SERVICE_KEY
                    ))
                })
                .and_then(|source| source.url());
            let event_sink = factory_event_sink.clone();
            let shared_module_host = factory_module_host.clone();
            let redactor2 = factory_redactor.clone();
            let metrics2 = factory_metrics.clone();
            let sensitive_dirs2 = factory_sensitive_dirs.clone();
            let outbound_policy = factory_outbound_policy;
            let config_store_path = factory_config_path.clone();
            let agents_config_store = factory_config_store.clone();
            let pt = factory_module_tools.clone();
            let workspace_mirrors = factory_workspace_mirrors.clone();
            let tool_ctx = tool_ctx.clone();
            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            {
                let mut cfg = base_cfg.clone();
                // 人格系统提示词覆盖全局默认。
                if !profile.system_prompt.is_empty() {
                    cfg.system_prompt = profile.system_prompt;
                }
                // 人格级记忆预算/上下文窗口覆盖全局（None = 继承全局）。
                if profile.memory_limit_tokens.is_some() {
                    cfg.memory_limit_tokens = profile.memory_limit_tokens;
                }
                if profile.context_window_tokens.is_some() {
                    cfg.context_window_tokens = profile.context_window_tokens;
                }
                // 每个 persona 独立的工具注册表（启动期一次性组装）。
                //
                // 工具表：**实现全在模块里**（`agent-module-tools` 的
                // `ToolSet<ToolsHostCtx>`）。服务表里有它就解析出来用它（模块已
                // 挂载），否则直接构造同一实现（`core_agent` 早于模块挂载——
                // 唯一无服务表路径，见 `tools_builtin` 模块文档）。
                //
                // 清单工具**不在这里**（2026-11-21）：它已彻底外置，按
                // `modules.toml` 配置由外部模块经协议注册。没配置 = 没有
                // 这个工具，宿主不再有"内置回退"那一条路。
                let persona_instances = factory_instances_by_persona
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| default_instances.clone());
                let mut t = agent_module_loop::tool::builtin::build_registry(
                    instances2.clone(),
                    workspace.clone(),
                    agents_config_store.clone(),
                    factory_federation.invoker.clone(),
                    factory_shell_handle.clone(),
                    Some(factory_session_queries.clone()),
                    // 人格管理端口（`manage_agents`）：与 Shell 同款空槽句柄，
                    // `AgentSupervisor` 建好后由下面 bind。
                    Some(
                        factory_agent_admin.clone()
                            as std::sync::Arc<dyn echo_defs::agent_admin::AgentAdmin>,
                    ),
                    // 两处解析走同一套键（2026-12 能力统一）：定义层的
                    // `ToolSet<Ctx>` 契约 + `echo-agent.toolset.<短名>` 键。
                    // 未挂载 = 这个 persona 没有对应工具，正是想要的效果。
                    echo_defs::capability::resolve_tool_set::<agent_module_tools::ToolsHostCtx>(
                        &tool_ctx,
                        agent_module_tools::SERVICE_KEY,
                    ),
                    echo_defs::capability::resolve_tool_set::<agent_module_shell::ShellHostCtx>(
                        &tool_ctx,
                        agent_module_shell::SERVICE_KEY,
                    ),
                    // 外发文件闸门（`share_file`）：与模块实例的 `send_file`
                    // 同一份名单——配置目录与常见凭据目录禁止整文件外发。
                    sensitive_dirs2.clone(),
                );
                // 工具结果出口卡口（2026-10 安全）：本 persona 注册表注入
                // 脱敏器——所有工具（内置 / 模块 / 远程 / 子代理直呼）的
                // 结果与错误消息统一脱敏后再交给任何消费者。
                t.set_redactor(redactor2.clone());
                // 模块实例工具（消息发送/查询）必须注册到每个 persona：缺少
                // send_private_msg / send_group_msg 等工具时，persona 收到
                // 模块实例入站 hook 后无法完成声明目标的投递。
                // 每人格注册**自己实例集合**的模块实例工具（多实例经 account
                // 寻址）；按能力（send_text）过滤在注册函数内完成——无出站
                // 能力的模块实例不注册任何工具（泛化 S6 / 01b §D.4）。
                // 模块实例出站闸门（2026-10 安全）：send_* 的文本命中密钥按策略
                // 阻断/替换；文件参数落在敏感目录（配置 / 凭据目录）直接拒发。
                let outbound_gate = redactor2.as_ref().map(|redactor| {
                    std::sync::Arc::new(crate::instance_tools::OutboundGate {
                        redactor: redactor.clone(),
                        protected_paths: sensitive_dirs2.clone(),
                        policy: outbound_policy,
                    })
                });
                let instance_tool_names = crate::instance_tools::register_instance_tools_multi(
                    &mut t,
                    persona_instances,
                    outbound_gate,
                );
                // 包元数据：**按注册返回值**精确打标（不按 `send_`/`get_`
                // 前缀猜——前缀猜测等于假设「工具名遵循某平台命名习惯」，
                // 换平台换命名就漏标）。包 id 取实例模块 id：模块实例工具与
                // 对应技能同包，面板按包批量勾选时是一组。
                // 包 id 由模块在工具声明里给（`ToolSpec.package`）——
                // Core 不猜平台名。
                for (name, package) in &instance_tool_names {
                    if let Some(package) = package {
                        t.set_package(name, package);
                    }
                }
                // 工作区会话（workspace 模块）：每 persona 独立存储 + 工具。
                // 存储文件与配置 TOML 解耦（独立 JSON，绝不同路径互写）；
                // 模块未列入该 persona 白名单时工具会被门控禁用（判据是模块 kind，见 `modules::scope`）。
                // 工作区模块已迁出为独立仓库（`agent-module-workspace`）：store
                // 归模块所有（文档名/路径不变，旧数据可直接读），宿主这边只剩
                // 两样东西——
                //   1. 状态镜像（模块 emit `workspace.changed` 时刷新）；
                //   2. 工具代理（`WorkspaceTool`：把调用转发给模块的
                //      `WorkspaceToolCall` 入口，描述/参数 schema 取自模块）。
                let workspace_mirror = std::sync::Arc::new(
                    agent_module_loop::agent::workspace_mirror::WorkspaceMirror::new(),
                );
                workspace_mirrors
                    .lock()
                    .expect("workspace mirror registry")
                    .insert(id.clone(), workspace_mirror.clone());
                t.register(std::sync::Arc::new(
                    agent_module_loop::agent::workspace_tool::WorkspaceTool::new(
                        shared_module_host.clone(),
                    ),
                ));
                t.set_package("workspace", agent_module_host::WORKSPACE_MODULE_ID);
                // ProDoc 的两个工具（prodoc_check / prodoc_docs）**不在这里注册**：
                // 它们经 `echo-agent.mcp` 的 `prodoc` server 接入（modules.toml 的
                // [[module.config.servers]]），模型看到的名字是
                // mcp__prodoc__prodoc_check / mcp__prodoc__prodoc_docs。
                // 技能正文按需读取（2026-11 用量修复）：长技能不再全文内联进
                // 系统提示（那会被每一步重发），提示里只留索引 + 开头预览，
                // 完整正文由 `read_skill` 在此按需取。
                t.register(std::sync::Arc::new(
                    agent_module_skills::read_skill::ReadSkillTool::new(factory_skill_dirs.clone()),
                ));
                t.set_package(
                    agent_module_skills::read_skill::TOOL_NAME,
                    agent_module_skills::MODULE_ID,
                );
                // Subagent 委派（subagent 模块）：**注册归模块接线**（2026-11 S7）。
                //
                // 此前这里手工注册占位工具 + 打包标签，而真正的执行闭包由
                // `attach_subagent_runtime` 在 agent 创建后才接线——于是"工具
                // 存在"与"能力可用"是两件事，宿主只能靠工具名特判把它们对上。
                // 现在 `attach_subagent_runtime_with` 一次做完：注册工具、打
                // 包标签、接执行闭包。这里只把 store 交给 builder。
                let subagent_store = agent_module_loop::subagent::SubagentStore::new();
                // 子进程模块工具（modules.toml；RemoteTool 已实现 Tool trait）。
                //
                // 语义在 `ToolRegistry::register_module_tools`（可单测的纯逻辑）：
                // **已注册的名字是宿主保留名**，同名模块项被跳过并逐条回报，
                // 内置实现保持不变——否则 `register` 的覆盖语义会让模块悄悄
                // 顶掉内置实现（内置工具外迁为模块后 `calculator` /
                // `web_search` 曾经如此，线上只能看到"功能还在但行为变了"）。
                let registration = t.register_module_tools(pt.iter().map(|tool| {
                    agent_module_loop::ModuleTool::new(
                        tool.clone() as std::sync::Arc<dyn agent_module_loop::Tool>,
                        tool.package().map(str::to_string),
                    )
                    // 归属模块（模块附带接入的 MCP）：随模块人格勾选生效。
                    .with_module(tool.module().map(str::to_string))
                }));
                for (name, package) in &registration.skipped {
                    tracing::warn!(
                        persona = %id,
                        tool = %name,
                        package = package.as_deref().unwrap_or("<unlabeled>"),
                        "外部模块工具与已注册工具重名，已跳过该模块工具"
                    );
                }
                // 装配完成即检查工具重名：`insert` 是覆盖语义，撞名会让后
                // 注册的实现无声顶掉前者（典型：启用某个外部模块
                // 后它的 `calculator` / `web_search` 与内置工具同名）。
                // 这里升级为 error 并点名，避免「功能悄悄换了个实现」。
                let conflicts = t.name_conflicts();
                if !conflicts.is_empty() {
                    let detail = conflicts
                        .iter()
                        .map(|(name, via)| format!("{name}（via {via}）"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    tracing::error!(
                        persona = %id,
                        conflicts = %detail,
                        "工具重名：同名工具被后者覆盖——请改名其一（内置工具与模块工具不应同名）"
                    );
                }
                // Persona 级 API：配置了 api_profile 的 persona 在启动时构建
                // 自己的 provider（从全局池解析，不共享默认 provider）。
                let mut api_cfg_override: Option<agent_module_loop::AgentConfig> = None;
                let persona_provider: Option<Arc<dyn agent_module_loop::LlmProvider>> =
                    if let Some(ref name) = profile.api_profile {
                        let mut resolved = cfg.clone();
                        if resolved.apply_named_profile(name) {
                            resolved.api_key = resolved.effective_api_key();
                            resolved.base_url = resolved.effective_base_url();
                            match agent_module_loop::llm::create_provider_with_lookup(
                                &resolved,
                                Some(factory_proxy_lookup.clone()),
                            ) {
                                Ok(p) => {
                                    api_cfg_override = Some(resolved.clone());
                                    let provider: Arc<dyn agent_module_loop::LlmProvider> =
                                        Arc::from(p);
                                    let provider = agent_module_loop::llm::wrap_metering(
                                        provider,
                                        metrics2.clone(),
                                        name.clone(),
                                    );
                                    let provider = match &redactor2 {
                                        Some(redactor) => agent_module_loop::llm::wrap_redacting(
                                            provider,
                                            redactor.clone(),
                                        ),
                                        None => provider,
                                    };
                                    Some(provider)
                                }
                                Err(e) => {
                                    tracing::warn!(agent = %id, profile = %name, error = %e,
                                    "persona API profile provider build failed; falling back to default provider");
                                    None
                                }
                            }
                        } else {
                            tracing::warn!(agent = %id, profile = %name,
                            "persona API profile not found in pool; falling back to default provider");
                            None
                        }
                    } else {
                        None
                    };
                // 声明式装配（AgentBuilder，框架优化议题 2）：必填槽
                // （module_host/event_sink）缺失即装配 bug 直接 panic；
                // 工作区会话存储（命令处理 + 系统提示注入共用同一实例）、
                // 进程级事件汇聚点与共享模块宿主（运行期新建人格同样走这里）、
                // Persona 级 API 引用（None = 跟随全局默认；运行期重建走
                // apply_persona_api）一次声明完成。
                let mut builder = agent_module_loop::agent::builder::AgentBuilder::new(
                    persona_provider.unwrap_or_else(|| Arc::clone(&provider_arc2)),
                    cfg.clone(),
                    skills2.clone(),
                    t,
                    instances2.clone(),
                )
                .module_host(shared_module_host.clone())
                // 进程级 Shell 句柄（2026-11）：面板的 `*Shell*` 命令域经
                // `Agent::shell()` 读它。不注入时那个槽是**另一个**空句柄，
                // 面板每条 shell 命令都回「shell manager unavailable」。
                .shell(factory_shell_handle.clone())
                .event_sink(event_sink.clone())
                .team_id(Some(id.clone()))
                .workspace_mirror(workspace_mirror)
                .persona_api(profile.api_profile.clone())
                .config_store(agents_config_store.clone())
                .subagent_store(subagent_store.clone())
                // 远程委派聚合：模块不认识联邦，聚合登记经这个接缝交出去。
                .subagent_remote_sink(std::sync::Arc::new(
                    agent_module_loop::federation::aggregator::AggregatorDelegationSink::from_ports(
                        &factory_federation,
                    ),
                ))
                .metrics(metrics2.clone())
                // 出口代理来源：每次建 provider 现查（模块挂载晚于 agent
                // 构造，快照在冷启动必然为空——见 `create_provider_with_lookup`）。
                .proxy_resolver(factory_proxy_lookup.clone())
                .node_identity(factory_node_identity.clone())
                .global_policy(factory_global_policy.clone())
                .federation(factory_federation.clone());
                // 敏感信息脱敏器（2026-10 安全）：Agent 侧入站 / 事件 /
                // 结果出口统一脱敏。
                if let Some(redactor) = &redactor2 {
                    builder = builder.redactor(redactor.clone());
                }
                if let Some(api_cfg) = api_cfg_override {
                    // 启动期已按 persona profile 解析好：把生效 model 同步给
                    // active_model（provider 已独立构建，无需重建）。
                    builder = builder.active_model(api_cfg.model);
                }
                // 能力配置在 make_agent 之后的启动阶段应用（见 start loop）。
                //
                // 配置持久化（TOML）与会话持久化（JSON）解耦：
                // - config store：共享 core.toml 的 ConfigStore（[agent] section）
                // - 会话路径：独立 JSON 文件 echo-sessions-{id}.json（统一命名；
                //   旧的 default 专用 echo-sessions.json 首次启动自动改名迁移）
                // 两者文件格式不同，绝不可共用同一路径（JSON 会让 TOML parse 失败）。
                let file = config_store_path.with_file_name(format!("echo-sessions-{id}.json"));
                // 会话级 API 覆盖：独立小文件（与会话日志同目录）。那份是
                // append-only 事件溯源格式，覆盖是"少量、可变、与历史无关"的
                // 键值对——塞进去要么破格式要么写迁移。
                let session_api_file =
                    config_store_path.with_file_name(format!("echo-session-api-{id}.json"));
                if id == "default" {
                    let legacy = config_store_path.with_file_name("echo-sessions.json");
                    if !file.exists() && legacy.exists() {
                        match std::fs::rename(&legacy, &file) {
                            Ok(()) => tracing::info!(
                                from = %legacy.display(),
                                to = %file.display(),
                                "migrated legacy session file"
                            ),
                            Err(error) => tracing::warn!(
                                %error,
                                "legacy session file migration failed; starting fresh"
                            ),
                        }
                    }
                }
                let built = builder
                    .session_persist_path(file)
                    .session_api_path(session_api_file)
                    .build();
                factory_session_queries.register(id.clone(), &built.trunk);
                // **新建人格补装远程工具**（2026-11 S13）。
                //
                // 此前 `register_remote_tools` 只在链路 Up 时跑一次：链路已通
                // 之后新建的人格拿不到任何 `peer__*` 工具，面板看得见它、模型
                // 看不见，且没有任何报错——要等下次断线重连才补上。
                //
                // factory 是**同步**闭包，所以这里 spawn：注册本身是异步的
                // （要读 PeerInfo），而"人格刚建好"到"它开始跑第一个 turn"
                // 之间隔着面板操作，几十毫秒的窗口不会造成可感知的缺失。
                {
                    let rt = factory_federation_runtime.clone();
                    let agent = built.clone();
                    let persona_id = id.clone();
                    tokio::spawn(async move {
                        // ① 登记进联邦侧的人格表（**人格自己报**，2026-11 S14）：
                        //    联邦不再持有 supervisor / manager 句柄。
                        rt.register_persona(&persona_id, &agent).await;
                        // ② 核心服务代理的接线**不在这里**：`core_agent` 由
                        //    `make_agent` 直接构造（id 固定 `__core`），不经本
                        //    factory，`persona_id == "__core"` 永远不会命中。
                        //    改为组合根在拿到 `rt` 后一次注入（见
                        //    `rt.set_core_agent(&core_agent)`）——那里同时
                        //    覆盖"零人格执行宿主"与"事件兜底"两个用途。
                        // ③ 补装已在线的远程代理工具（2026-11 S13）。
                        crate::federation_rt::adopt_active_links(&rt, &agent, &persona_id).await;
                    });
                }
                built
            }
        },
    );
    // 默认人格（管理面/模块实例入口）挂在原变量 `agent` 上，后续代码不变。
    // 进程级核心服务代理（不是人格）：承接全局/管理类命令（API 配置、技能/
    // 工具/模块清单与启停、模块实例启停、Shell、Teams 管理…）。它不出现在
    // `[agent.teams]` 与 TeamsList 中，team_id 为空，也不接收聊天消息。
    let core_agent: Arc<agent_module_loop::Agent> = make_agent(
        "__core".into(),
        agent_module_loop::AgentProfile {
            name: "Core".into(),
            description: "进程级核心服务（非人格）：管理面命令宿主".into(),
            enabled: true,
            ..Default::default()
        },
    );
    core_agent.set_team_id(None);

    let supervisor =
        std::sync::Arc::new(agent_supervisor::AgentSupervisor::build(&agent_config, {
            let f = make_agent.clone();
            move |id: String, profile: AgentProfile| f(id, profile)
        }));
    // 节点身份注入注册表：`AgentsList` 的每条 TeamInfo 都带它（多节点聚合
    // 客户端据此区分同名人格/区域）。
    supervisor
        .manager()
        .set_node_identity(node_identity.clone());
    // 人格管理端口（`manage_agents` 工具）此刻可以绑定了：manager 已就绪，
    // 事件出口复用进程级核心服务代理。
    agent_admin_handle.bind(supervisor.manager(), core_agent.clone());
    // 去"主智能体"：不存在默认人格。全局/管理用途一律走进程级核心服务代理
    // （`core_agent`，team_id 为空、不在 TeamsList 中）；聊天与会话按 team_id
    // 显式路由到具体人格。
    let agent: Arc<agent_module_loop::Agent> = core_agent.clone();
    info!(agents = ?supervisor.ids(), "agent supervisor ready");

    // 联邦路由泵（Phase 2）：supervisor 就绪后启动（代理工具注册需要全部
    // persona 的注册表）。
    {
        let (rt, event_rx, peer_policies, _ports, fed_runner, listen_for_run) = federation;
        // 核心服务代理接线（**必须在这里**）：`core_agent` 由 `make_agent`
        // 直接构造、不经 `AgentManager` 的 factory（它不在 `[agent.teams]`
        // 里，factory 永远轮不到它）。零人格节点（纯执行节点）的两个能力
        // 都依赖这一行：
        //   ① 联邦链路状态事件有出口（否则静默丢弃）；
        //   ② 远程调用有执行宿主（否则一律 Forbidden）。
        rt.set_core_agent(&core_agent);
        // 负载上报注入（P2 调度器）：握手 hello 时实时取全部 persona
        // 的活跃 turn 总数——对端调度器拿到实时负载而非启动快照。
        let load_supervisor = supervisor.clone();
        rt.federation
            .set_load_reporter(std::sync::Arc::new(move || {
                load_supervisor
                    .personas()
                    .iter()
                    .map(|p| p.agent.active_turn_session_ids().len() as u32)
                    .sum()
            }))
            .await;
        // 远程可调用工具的真源（S8）：工具自己的 `remote_capable()` 声明。
        //
        // 宣告必须与**执行端的宿主选择同口径**，否则对端会注册一批"看着有、
        // 一调就失败"的代理工具（2026-10 ai_station：宣告 6 个、执行全
        // Forbidden）。
        //
        // 2026-11 复审 F：执行端只取 `executor_hosts().first()`（人格优先、
        // 零人格回退 `__core`），所以上报也必须**只报那一个注册表**——此前
        // 汇总全部 persona 的并集，第二个人格独有的工具会被宣告、执行端却
        // 返回 UnknownCall。最小一致性方案：同一份 `rt.personas`、同一条
        // “第一个活着的”规则（`FederationRuntime::primary_executor_host`）。
        //
        // 2026-11：上报从"工具名"升级为"工具定义"（名 + 描述 + 参数
        // schema）。`NodeCaps.tools` 由定义派生，两者不会漂移；大脑侧据此
        // 注册代理工具，不再复制本机同名 schema 猜对端参数。
        let rt_weak = std::sync::Arc::downgrade(&rt);
        rt.federation
            .set_tool_reporter(std::sync::Arc::new(move || {
                rt_weak
                    .upgrade()
                    .map(|rt| rt.advertised_tool_definitions())
                    .unwrap_or_default()
            }))
            .await;
        // 工具上报就绪后才起联邦监听/连出（顺序即协议契约：见上面延后说明）。
        tokio::spawn(async move {
            if let Err(e) = fed_runner.run(listen_for_run).await {
                // 独立监听退出（bind 失败如端口占用、或运行期错误）＝入站
                // 静默失效；此前仅 warn（2026-10 审计 P1-5b），升级为
                // error 并给出排查线索。
                tracing::error!(
                    error = %e,
                    "federation listener exited — inbound links will NOT be accepted; check the listen port is free (ss -tlnp) and not used by another Core"
                );
            }
        });
        tokio::spawn(federation_router_pump(
            event_rx,
            rt,
            peer_policies,
            federation_ports.clone(),
        ));
    }

    // 能力应用（`core_agent.apply_capabilities`）**挪到模块挂载之后**——见下方
    // 「模块挂载完成」处。它在这里跑的话，门控集合只看得到工具/技能包标签，
    // 看不到任何 descriptor（注册表还空着）。

    // ---- Module host: mount built-in modules as modules ----
    // 模块化组合根：每个内置模块（工具集/技能/模块实例/编排/管理面/LLM/Loop）
    // 以 ModuleManifest + mount 闭包挂入 ModuleHost。实化模块
    //（tools.builtin / skills.dir / instance.<平台名> / management.panel /
    // loop.runner）的 mount 闭包执行真实副作用（禁用即卸载效果）；
    // provider.llm 仍为名义挂载（重启生效）。
    //
    // 模块实例的接线（hook/handler/config store）在模块挂载之后才完成；
    // platform_wired 标志保证启动期 mount 不抢跑启动模块实例（启动期由接线后的
    // 门控启动负责），运行期由重启（stop + start）换实现。
    let platform_wired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let platform_running = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // 回合驱动：**由 `agent-module-loop` 在挂载时 provide**，本块结束时解析出来。
    // 声明在这里（块外）是为了后面每个人格接线（`set_loop_runner`）用同一实例。
    let loop_runner: Arc<agent_module_loop::TurnRunner>;
    // 宿主能力的注册句柄：**必须活到进程结束**。
    //
    // 服务是 RAII 的（`Disposer` 落下即注销），而模块在 `mount` 里按服务键
    // 解析宿主能力、注册表在服务变化时会 `reconcile`——把这个 Vec 放在内层
    // block 里，block 一结束服务就全被注销，**模块会被级联卸载**（真实踩到：
    // 管理面 WS 起监听后立刻被卸掉，面板连不上）。与 `loop_runner` 同一模式：
    // 声明在外层、赋值在内层。
    let _host_service_keep: Vec<echo_context::Disposer>;
    // 面板服务注册表（2026-11）：声明在**块外**，因为两处要用同一个实例——
    // 块内的 `HostWiring`（据此 provide 两个键，模块在上面登记）与块外的
    // 命令泵（`ProcessCommandHost::panel_services`，据此分发）。分开放会得到
    // "模块登记进 A、命令泵去 B 里查"的空表，而那不是报错，是静默查不到。
    let panel_services: std::sync::Arc<crate::panel_services::PanelServiceTable>;
    // 面板 UI 贡献注册表（2026-11）：模块 `mount` 时登记自己的前端 bundle，
    // 面板启动时经面板服务 `echo-agent.panel-ui.list` 拿到清单再 import()。
    // 与 `panel_services` 同样是"必须在任何 mount 之前 provide"。
    let panel_ui: std::sync::Arc<crate::panel_ui::PanelUiTable>;
    // 面板 UI 注册面的句柄（外部模块登记用；与 provide 进 `Ctx` 的是同一张表）。
    let panel_ui_registrar: std::sync::Arc<dyn echo_defs::panel_ui::PanelUiRegistrar>;
    // 外部模块 UI 贡献的撤销句柄（RAII：活着 = 登记有效）。`ReloadModules`
    // 会换一批贡献 —— 所以它是共享槽（清空 = 撤销上一批，再登记新的）。
    let external_panel_ui_keep: std::sync::Arc<std::sync::Mutex<Vec<echo_context::Disposer>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    // 外部模块的**门控壳** id（`modules.toml` 里启用的进程外条目）：运行期
    // 对账按条目增删壳体（新条目补壳、删掉的摘壳）。
    let module_shell_ids: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(
            module_runtime
                .as_ref()
                .map(|runtime| {
                    runtime
                        .entries()
                        .into_iter()
                        .filter(|entry| entry.kind != "builtin" && entry.enabled)
                        .map(|entry| entry.id)
                        .collect()
                })
                .unwrap_or_default(),
        ));
    {
        use echo_module::MountContext;

        let module_host = module_host.clone();
        // persona 管理器：门控（挂载/卸载事件的反应）与宿主能力注册都要它。
        let gating_manager = supervisor.manager();
        // 挂载上下文只带服务定位器（框架层零领域依赖；`tools`/`skills` 两个
        // sink 是死代码，2026-10 M2 删除——见 agent_module_host 的 crate 文档）。
        module_host.set_mount_ctx(MountContext::new().with_ctx(ctx.clone()));
        // 模块事件出口（echo-fabric-arch v0.7）：模块 `emit` 的东西（含注册表
        // 自己发的 `module.mounted` / `module.unmounted`）转成
        // `BackendEvent::ModuleEvent` 走进程级汇聚点到面板。
        //
        // **必须在任何 mount 之前**：挂载本身就会 emit，晚接线会漏掉"启动时
        // 谁挂上了"这一段（那正是排查装配问题时最想看的部分）。
        {
            let sink = event_sink.clone();
            // 门控接在这里（全模块化 S6）：`module.mounted` / `module.unmounted`
            // → 逐 persona 重算可用性。此前是 6 个模块各收一个 `gate` 闭包，
            // 于是"新增模块"要记得写第 7 份；现在一处逻辑覆盖全部模块——包括
            // 组合根根本不认识的外部模块。
            //
            // 安全前提：`reapply_module_gating` 内部会再算一次
            // `persona_allows_module`，所以"挂上 = 全局可用"不会突破白名单。
            let gating_manager = gating_manager.clone();
            // 工作区模块的事件桥（2026-11 模块迁出 Core）：三类 `workspace.*`
            // 事件在宿主侧翻译成会话子系统动作（镜像刷新 / 通道注册 /
            // 广播 / 清历史），消费掉就不再作为 `ModuleEvent` 透传——它们是
            // 宿主内部协议，不是给面板看的模块事件。
            //
            // 例外（2026-11「目录选择器永远转圈」修复）：模块拼好的原生事件
            // 若**没有归属人格**（`BrowseDirectories` 这类全局只读查询），宿主
            // 消化不了也找不到出口，必须原样送到汇聚点。面板只把 `ModuleEvent`
            // 当展示日志，包一层照样到不了业务 reducer——所以这里发的是
            // **原生 `BackendEvent`**，不是 `ModuleEvent`。
            let workspace_manager = gating_manager.clone();
            module_host.set_event_sink(std::sync::Arc::new(
                move |event: echo_module::ModuleEvent| {
                    crate::host_services::gating_from_module_event(&gating_manager, &event);
                    match crate::host_services::workspace_from_module_event(
                        &workspace_manager,
                        &event,
                    ) {
                        crate::host_services::WorkspaceEventOutcome::Handled => return,
                        crate::host_services::WorkspaceEventOutcome::Passthrough(backend_event) => {
                            sink(backend_event);
                            return;
                        }
                        crate::host_services::WorkspaceEventOutcome::NotMine => {}
                    }
                    sink(
                        agent_module_management::protocol::BackendEvent::ModuleEvent {
                            module: event.module,
                            name: event.name,
                            payload: event.payload,
                            at_ms: epoch_millis(),
                        },
                    );
                },
            ));
        }

        let version = env!("CARGO_PKG_VERSION");
        // 配置化组合（P4）：内置模块的**构造**留在代码里（mount 闭包要
        // 捕获运行期句柄：端口 / token / 实例句柄 / broker…），但**集合、
        // 顺序、启用状态**交给 modules.toml——构造结果先进"内置目录"，
        // 循环结束后由一次 mount_plan 按计划挂载。
        // ── 内置模块目录（构造在 `builtin_modules`，装载计划在 `modules.toml`）──
        //
        // 这一段此前是八个「实化 N」段（378 行）。搬走的理由不是"main 太长"，
        // 而是**归属**：`modules.toml` 决定"装哪些、什么顺序"，代码决定"目录
        // 里有什么、各自 mount 做什么"。两者放在一起时，"新增一个内置模块要
        // 改哪里"没有答案。
        // ── 宿主能力 → 服务表（全模块化 S6）──
        //
        // 模块构造不再带参数：每个模块在自己的 `mount` 里按**它声明的键**
        // 解析宿主能力（`MountContext::require`）。组合根因此只剩一件事——
        // 把手里这些"配置表达不了、只有装配期知道"的句柄按同一批键注册。
        //
        // 顺序要求：**必须在任何 mount 之前**。注册晚了的表现为模块
        // `MissingService{available}` 挂不上（错误里带着当时已有的键，好查）。
        //
        // 面板服务注册表也走这条顺序：模块在自己的 `mount` 里登记服务，登记表
        // 必须先存在（实例在块外创建，见 `panel_services` 的声明处）。
        panel_services = crate::panel_services::PanelServiceTable::new();
        panel_ui = crate::panel_ui::PanelUiTable::new();
        panel_ui_registrar = panel_ui.registrar();
        _host_service_keep = crate::host_services::register(
            &ctx,
            crate::host_services::HostWiring {
                agent: agent.clone(),
                event_sink: event_sink.clone(),
                federation: federation_ports.clone(),
                instance: platform_instance.clone(),
                instance_wired: platform_wired.clone(),
                instance_running: platform_running.clone(),
                bridge: bridge.clone(),
                management_address: cfg.core.management_address.clone(),
                management_token: cfg.core.management_access_token.clone(),
                merged_federation: if merged {
                    Some(merge_fed.clone())
                } else {
                    None
                },
                // 观测出处：合并与否都给——独立监听时 Panel 连的端口正是
                // 管理端口，邀请串要宣告「它用的那个地址」（2026-11）。
                federation_observer: Some(merge_fed.clone()),
                // 技能贡献来源：只剩**进程外**模块（`Register` 帧）这一路。
                // 内置模块（subagent / prodoc …）2026-11 起在自己的 `mount`
                // 里经 `echo_defs::skill::SKILL_REGISTRAR` 登记，不再经过宿主
                // 清单——归属跟着挂载状态走，模块被禁用时技能一起消失。
                skill_contributions: Some(std::sync::Arc::new(
                    crate::modules_runtime::ModuleSkillContributions::new(module_runtime.clone()),
                )
                    as std::sync::Arc<dyn agent_module_skills::host_keys::SkillContributionSource>),
                panel_services: panel_services.clone(),
                panel_ui: panel_ui.clone(),
            },
        );

        // ── 作用域树（2026-11 S10：对齐 dsh/Cordis 的 `ctx.fork()`）──
        //
        // 根作用域 = 进程级：上面注册的那张服务表就是它的 `Ctx`。人格作用域
        // 从它 `child()` 派生（父链继承、同名键遮蔽），各自挂"按人格才说得通"
        // 的模块（`kind ∈ {tool, skill, provider}`）。
        //
        // 目录**工厂**而不是目录：模块实例内部持有 `ServiceSlot`（mount 时绑定
        // 宿主适配器）。同一个实例挂进两层会让两层的槽互相覆盖——第一个人格的
        // 适配器被第二个人格顶掉，且无任何报错。所以每层重新构造一批。
        module_host.attach_root_ctx(ctx.clone());
        // 被 `modules.toml` 的外部条目**顶替**的内置模块 id（根目录与人格
        // 目录都要摘掉，否则同一份能力会注册两次）。
        //
        // 判据：`kind != "builtin"`（内置行是"配置它"）**且** `enabled`
        // （`enabled = false` 是"关掉"，内置那份仍该留在目录里，面板随时能开）。
        //
        // 实测的两条硬错误就是这个缺口的症状（2026-11 清单模块外置时）：
        //     module id already registered: echo-agent.checklist
        //     service key `echo-agent.checklist.tools` is already provided
        let replaced_by_external: std::collections::HashSet<String> = module_runtime
            .as_ref()
            .map(|runtime| modules_runtime::external_replaced_ids(&runtime.entries()))
            .unwrap_or_default();
        {
            let version = version.to_string();
            // 人格目录的工厂闭包要 `'static`：把宿主默认值先取出来（`cfg`
            // 本身活不到那儿，且 `CoreSection` 只有两个 String）。
            let core_section = cfg.core.clone();
            let replaced = replaced_by_external.clone();
            module_host.set_persona_catalog(std::sync::Arc::new(move || {
                match crate::builtin_modules::catalog_with(
                    &version,
                    external_builtin_modules(&version, &core_section),
                )
                .map(|mut catalog| {
                    // 与根目录同一条判据：人格作用域也重新构造目录，漏了这一
                    // 步就会让"被顶替"的内置模块在人格层复活。
                    catalog.retain(|module| !replaced.contains(&module.manifest().id));
                    catalog
                }) {
                    Ok(catalog) => catalog,
                    Err(error) => {
                        // 目录构造失败（命令域重名 / 抢了保留命令）= 装配 bug，
                        // 启动期已经因此失败过；走到这里只可能是运行期重建，
                        // 记 error 并返回空目录（该人格没有模块作用域，命令
                        // 回落进程级，不会静默用错适配器）。
                        tracing::error!(%error, "persona 模块目录构造失败");
                        Vec::new()
                    }
                }
            }));
        }

        // ── 内置模块目录：零参数（纯静态：这个二进制里有什么）──
        let mut catalog = crate::builtin_modules::catalog_with(
            version,
            external_builtin_modules(version, &cfg.core),
        )?;
        if !replaced_by_external.is_empty() {
            let before = catalog.len();
            catalog.retain(|module| {
                let id = module.manifest().id.clone();
                !replaced_by_external.contains(&id)
            });
            let dropped = before - catalog.len();
            if dropped > 0 {
                tracing::info!(
                    dropped,
                    replaced = ?replaced_by_external,
                    "builtin modules replaced by external entries in modules.toml"
                );
            }
        }
        // 配置驱动的两项在目录之后追加：平台实例（id 由 `[instances.<平台>]`
        // 派生）与外部条目（`modules.toml` 的非 builtin 行）——它们的"存在"
        // 取决于这份部署的配置，不该混进静态目录的签名。
        if let Some(platform) = (!platform.is_empty()).then_some(platform.as_str()) {
            catalog.push(crate::builtin_modules::instance_module(version, platform));
        }
        for entry in module_runtime
            .as_ref()
            .map(|runtime| {
                runtime
                    .entries()
                    .into_iter()
                    .filter(|entry| entry.kind != "builtin")
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        {
            // `enabled = false` 的条目直接不进目录：不注册、不出现在清单。
            // 清单的语义是「当前挂载的模块」，配置关掉的条目连"存在"都不该
            // 上报（否则用户看到一条永远点不亮的死条目）。
            if !entry.enabled {
                continue;
            }
            let entry = crate::builtin_modules::ExternalEntry {
                id: entry.id.clone(),
                name: entry.name.clone(),
                kind: entry.kind.clone(),
            };
            catalog.push(crate::builtin_modules::external_module(version, &entry));
        }

        // ── 内置模块基线（`modules-base.toml`）──
        //
        // 缺失时按**当前目录**生成：内置模块的集合与顺序此前是隐式的
        // （配置不提也照样挂载），结果是"这份部署到底装了什么、什么顺序"
        // 只能去面板里翻，而顺序在面板里调不了。写进文件就变成可读可改。
        //
        // 只收 `BUILTIN_MODULE_IDS`（编译进 Core 的这批）：外部仓模块与
        // 子进程模块归 `modules.toml` 追加——那是"部署方装了什么"，与
        // "宿主带了什么"不是一回事。实例模块（由 `[instances.<平台>]`
        // 派生）同属部署配置，也不进基线。
        {
            let baseline: Vec<(String, String)> = catalog
                .iter()
                .filter(|module| {
                    agent_module_host::BUILTIN_MODULE_IDS.contains(&module.manifest().id.as_str())
                })
                .map(|module| (module.manifest().id.clone(), module.manifest().name.clone()))
                .collect();
            modules_runtime::ensure_modules_base(&args.config_path(), &baseline);
        }

        // 模块清单的来源层（面板展示「这行配置来自 modules.toml 的哪一层」）：
        // 配置未提及的模块保持空串 = 编译内置的缺省行为。
        //
        // 这两处登记**必须在任何 mount 之前**（`mount` 取的是当时登记的值），
        // 也必须排在基线生成之后——否则第一次启动读到的是还没有基线文件的
        // 那一版树，`config_origins` 会少一层来源，要到重启才对上。
        module_host.set_config_origins(modules_runtime::config_origins(&args.config_path()));
        // 面板安装信息（2026-12）：模块包存储区的 `install.json` → `ModuleInfo.install`。
        // 面板「安装方式」那一行读它；没有记录的模块（内置 / 手写 modules.toml）= None。
        module_host.set_install_info(crate::module_package::install_infos());
        // 配置下发（2026-11）：`modules.toml` 里 `kind = "builtin"` 行的
        // `[module.config]` 按 id 送进注册表，`mount` 时注入
        // `MountContext.config`——内置模块因此能"改配置不改代码"，且各拿
        // 各的那一份（不必自己去解析分层合成结果）。
        module_host.set_configs(modules_runtime::builtin_configs(&args.config_path()));

        // ── 按计划挂载（配置化组合 P4 的落点）──
        // 计划来自 modules.toml 里 kind = "builtin" 的行：出现的按行序挂载、
        // 可 `enabled = false` 关掉；**没提到的一律照旧挂载**（现网
        // modules.toml 大多只登记子进程模块，绝不能因此关掉内置功能）。
        // 无 modules.toml / 无 builtin 行 → 计划为空 = 目录顺序全启用，
        // 与改造前逐字一致。
        let plan = modules_runtime::builtin_mount_plan(&args.config_path());
        let catalog_ids: Vec<String> = catalog
            .iter()
            .map(|module| module.manifest().id.clone())
            .collect();
        // ── kernel 模块不可禁用（fail-closed）──────────────────────────
        //
        // `kind = "kernel"` 的模块是其它模块的运行地基（词汇 / 线契约 /
        // 工具注册表 / 事件日志 / 配置存储 / 循环驱动）。`modules.toml` 里给
        // 它们写 `enabled = false` 时**启动失败并点名**——而不是像能力模块
        // 那样"注册但不挂载"。
        //
        // 为什么必须失败而不是静默跳过：静默跳过等于给了运维一个**假动作**
        // （"我关掉了它，系统还在跑"），而实际后果要么是启动到一半才发现
        // 缺东西，要么是运行期某个能力静默失效。假动作比不给开关更糟。
        if let Some(off) = agent_module_host::disabled_kernel_modules(&catalog_ids, &plan) {
            return Err(anyhow::anyhow!(
                "modules.toml 试图禁用 kernel 模块 {off:?}——它们是其它模块的运行地基\
                 （kind = \"kernel\"），禁用后系统无法启动。\n\
                 请删掉那一行的 `enabled = false`，或在 `[security.sanitize]` 这类\
                 专属开关里关闭对应能力（脱敏）而不是禁用模块。"
            )
            .context("kernel module cannot be disabled"));
        }
        // 外部仓的可选进程内模块：**显式启用才挂载**。
        //
        // Panel 与工作区都归外部仓。只给 Panel 特判会让 workspace 在写了
        // modules.toml 时被漏掉默认禁用，出现「只想加载 Core 内置模块，
        // workspace 却仍被挂载」的部署偏差。按 catalog 是否位于
        // BUILTIN_MODULE_IDS 判定，新增外部仓可选模块自动获得同一语义。
        //
        // 例外见 [`DEFAULT_ENABLED_EXTERNAL_IDS`]（工作区默认启用）。
        let optional_ids = catalog
            .iter()
            .map(|module| module.manifest().id.clone())
            .filter(|id| needs_explicit_enable(id))
            .collect::<Vec<_>>();
        // 「显式提到」= 内置行计划里有它 **或** `modules.toml` 里有任何一行
        // 是它（`kind = "stdio"` / `"dylib"` 的外部模块行走的是第二条）。
        //
        // 只看内置行计划会漏掉外部行：那种行不进 `builtin_mount_plan`，于是
        // 这里的默认禁用规则把它当成"部署方没提到"，注册表标记 `enabled =
        // false`，persona 门控再把它的工具包一并关掉。症状极具误导性——模块
        // 握手成功、贡献注册成功、面板可见，但模型就是没有那个工具。
        let configured = modules_runtime::configured_entry_ids(&args.config_path());
        let plan = optional_ids
            .iter()
            .filter(|id| !configured.contains(*id) && !plan.iter().any(|step| step.id == **id))
            .map(|id| agent_module_host::MountStep::new(id.clone(), false))
            .chain(plan.iter().cloned())
            .collect::<Vec<_>>();
        let (order, diagnostics) = agent_module_host::resolve_mount_order(&catalog_ids, &plan);
        for diagnostic in &diagnostics {
            warn!(%diagnostic, "builtin mount plan");
        }
        // 再按**模块自己声明的** provides / requires 排一次：配置的行序不知道
        // "shell 要用工具集注册表"这类事实（它写在各自的 `module.toml` 里）。
        // 无约束的模块保持上面的顺序，所以人工行序仍然有效。
        let provides_of = |id: &str| -> Vec<String> {
            catalog
                .iter()
                .find(|module| module.manifest().id == id)
                .map(|module| module.provides())
                .unwrap_or_default()
        };
        // 排序用 **硬 + 软** 依赖（2026-11）：软依赖只表达"有则先于我"，
        // 不参与 `mount_when_ready` 的缺失判定（那里只看 `required`）。
        // 只按硬依赖排会漏掉一大类真实顺序——例如 subagent 的
        // `optional_requires = ["echo-agent.host.skill_registrar"]`：它不是
        // 硬依赖（关掉技能目录不该让 subagent 起不来），但技能模块确实必须
        // 先挂上，否则 mount 时接缝还没就位、技能静默丢失。
        let requires_of = |id: &str| -> Vec<String> {
            catalog
                .iter()
                .find(|module| module.manifest().id == id)
                .map(|module| {
                    let inject = module.inject();
                    let mut keys = inject.required;
                    keys.extend(inject.optional);
                    keys
                })
                .unwrap_or_default()
        };
        let (order, dependency_diagnostics) =
            agent_module_host::order_by_service_dependencies(order, provides_of, requires_of);
        for diagnostic in &dependency_diagnostics {
            warn!(%diagnostic, "module service dependency");
        }
        // 就绪等待（echo-fabric-arch v0.6）：每个模块挂载前先等它的
        // `inject` 就绪，最多 2s。现网正常启动时依赖早已注册，第一次检查
        // 就命中（开销 = 一次 contains）；只有在组合根装配顺序将来被打乱、
        // 或依赖由异步任务稍后注册时，这 2s 才是真的等待而不是立刻报错。
        // 等不到的不算失败——进 pending，依赖到了由变更订阅（见下）追平。
        let (registered, mounted, waiting, mount_errors) = module_host
            .mount_plan_when_ready(catalog, &order, std::time::Duration::from_secs(2))
            .await;
        // 等满超时仍然缺依赖 = 装配 bug（服务键改名、注册被挪到挂载之后、
        // 或压根忘了注册）。**启动照样失败**——与 v0.5 的"缺失即启动失败"
        // 同款守卫；区别只是先给 2s 让"稍后才注册"这种情况自愈。
        // 运行期的短暂缺失不在这里判：那个由 `reconcile` 事后追平。
        let mut mount_errors = mount_errors;
        for (id, keys) in &waiting {
            mount_errors.push(format!(
                "module {id} still waiting for injected services {keys:?} after {:?}",
                std::time::Duration::from_secs(2)
            ));
        }
        if !mount_errors.is_empty() {
            // 与改造前逐模块 `?` 同语义：装配失败就启动失败——带着缺失的
            // 管理面/工具集继续跑只会让人以为"服务起来了但一片空白"。
            return Err(anyhow::anyhow!(mount_errors.join("; ")).context("mount builtin modules"));
        }
        // 声明式注入的**响应端**（echo-fabric-arch v0.6）：服务表的增删
        // 会沿父链广播 `Change`，这里把变化交给 `reconcile`——依赖到位的
        // pending 模块自动挂上、依赖消失的自动卸下。没有这条订阅，`inject`
        // 就只是"启动期检查一次"，而不是声明式。
        //
        // 重入由 `ModuleHost::reconcile` 内部的重入位挡住（挂载会再注册服务）；
        // 订阅本身常驻进程生命周期，故意不保存 disposer（= 不撤销）。
        {
            let host = module_host.clone();
            let sub = ctx.on_change(move |change| {
                let report = host.reconcile();
                if !report.is_noop() {
                    info!(
                        service = %describe_change(&change),
                        mounted = ?report.mounted,
                        unmounted = ?report.unmounted,
                        "module tree reconciled after service change"
                    );
                }
            });
            std::mem::forget(sub);
        }

        // **`loop` 服务的唯一消费者**：驱动由模块 provide（见上方注释），宿主
        // 在挂载完成后才解析它。解析失败 = 模块没装/挂载失败——**启动失败**
        // （没有驱动的 agent 只会收消息不干活，静默比崩溃难查）。
        loop_runner = ctx
            .resolve::<Arc<agent_module_loop::TurnRunner>>("loop")
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "`loop` 服务未提供：agent-module-loop 未挂载或挂载失败（驱动由该模块 provide）"
                )
            })?;

        if let Some(runtime) = &module_runtime {
            module_host.set_subprocess_control(std::sync::Arc::new(
                modules_runtime::SubprocessControl::new(std::sync::Arc::clone(runtime)),
            ));

            // ── 外部模块（独立产物）的三个消费面 ──────────────────────────
            //
            // 外部模块是 `modules.toml` 里 `kind = "stdio"` / `"dylib"` 的条目：
            // 真正的独立产物，只能经协议 `Invoke` 调用，而进程内模块是同步
            // trait 方法。两者并列挂在宿主上（不是把后者包装成前者），命令 /
            // 文本块 / 事件三个消费面因此都能同时问到两种承载。
            module_host.set_external_modules(runtime.handles());

            // 外部模块的面板 UI 贡献（2026-11）：进程外模块拿不到 `Ctx`，只能
            // 经协议 `Register` 上报 `Contribution::Custom { kind: "panel_ui" }`。
            // 各模块的 bundle 由部署脚本复制到面板静态目录，这里只登记清单。
            //
            // 撤销句柄必须活到进程结束（与 `_host_service_keep` 同理：drop 即
            // 注销，面板上的入口会跟着消失）。
            *external_panel_ui_keep
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                crate::panel_ui::register_external_contributions(
                    &panel_ui,
                    &panel_ui_registrar,
                    &runtime.handles(),
                );

            // 事件消费：框架侧的 `ModuleHandle::take_events` 队列此前**零消费
            // 方**（封顶 1024 就是为防无人读时堆积）。这里接上出口——转成
            // `BackendEvent::ModuleEvent` 走与内置模块同一个进程级汇聚点。
            //
            // 轮询而不是推送：`Emit` 是"投递即忘"的模块活动日志（面板当活动
            // 流看），500ms 的可见延迟对它是无感的；为此在 supervisor 里加一条
            // 回调通道会把关闭语义（backpressure / 重入）一并引进来，收益不抵。
            {
                let module_host = module_host.clone();
                let sink = event_sink.clone();
                let mut shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    const POLL_INTERVAL: std::time::Duration =
                        std::time::Duration::from_millis(500);
                    let mut ticker = tokio::time::interval(POLL_INTERVAL);
                    // 第一次 tick 立即发生；`skip` 掉它，避免启动瞬间空转一轮。
                    ticker.tick().await;
                    loop {
                        tokio::select! {
                            _ = ticker.tick() => {}
                            _ = shutdown.changed() => break,
                        }
                        for (module, name, payload) in module_host.take_module_events() {
                            sink(
                                agent_module_management::protocol::BackendEvent::ModuleEvent {
                                    module,
                                    name,
                                    payload,
                                    at_ms: epoch_millis(),
                                },
                            );
                        }
                    }
                });
            }
        }
        // 定义来源（面板技术信息）：外部条目报「modules.toml 路径 + 启动命令 +
        // 环境变量键名」——排查「为什么不起来」不必翻配置文件。
        if let Some(runtime) = &module_runtime {
            let modules_toml = args
                .config_path()
                .with_file_name("modules.toml")
                .display()
                .to_string();
            module_host.set_definitions(
                runtime
                    .entries()
                    .into_iter()
                    .filter(|e| e.kind != "builtin")
                    .map(|entry| {
                        (
                            entry.id.clone(),
                            echo_module::ModuleDefinition {
                                source_path: modules_toml.clone(),
                                command: entry.command.clone(),
                                args: entry.args.clone(),
                                env_keys: entry.env_keys.clone(),
                            },
                        )
                    }),
            );
        }
        // 外部条目的启动失败原因 + 配置来源层（面板据此区分「配置关了」
        // 与「起不来」，并指出该去改哪一层）。
        if let Some(runtime) = &module_runtime {
            module_host.set_module_errors(
                runtime
                    .entries()
                    .into_iter()
                    .filter_map(|entry| entry.error.clone().map(|error| (entry.id.clone(), error))),
            );
        }
        info!(
            registered,
            mounted = ?mounted,
            modules = ?module_host.descriptors().iter().map(|d| d.id.clone()).collect::<Vec<_>>(),
            "modules mounted"
        );
    }

    // ---- 能力应用（必须在模块挂载之后）----
    //
    // 顺序理由：`apply_capabilities` 的门控集合是 `gated_module_ids()`，它的
    // 主要来源是注册表 descriptor。挂载之前那个集合是空的——虽然工具/技能的
    // **包标签**能兜住（注册早于挂载，见 `gating_works_before_any_module_is_mounted`），
    // 但"兜住"是巧合级别的保障：一个不注册工具的能力型模块就漏了。
    //
    // 所以：**先挂载，再应用能力**。persona 的门控本来就在下面的启动循环里应用
    // （那里也在挂载之后），这里补的是 `core_agent`——它在挂载前就被构造好了，
    // 此前的能力应用因此跑在空注册表上。
    core_agent
        .apply_capabilities(&agent_module_loop::AgentProfile {
            enabled: true,
            ..Default::default()
        })
        .await;
    // 门控集合的可观测性：排查"这个 persona 为什么看不见某模块"时，
    // 先看这行日志，不必去读代码猜来源（descriptor / 包标签 / 实例）。
    tracing::debug!(
        gated = ?core_agent.gated_module_ids_snapshot(),
        "core agent gating derived after module mount"
    );

    // ---- Background shell sessions（进程级，面板 + 工具共用）----
    {
        use agent_module_loop::shell::{ShellEvent, ShellManager};
        let mgr = std::sync::Arc::new(ShellManager::new());
        // 事件广播：接到默认 agent 的 handle，Panel 单连接即可实时可视化。
        let shell_emitter = core_agent.clone();
        let emit = std::sync::Arc::new(move |event: ShellEvent| {
            shell_emitter.emit(agent_module_loop::shell::shell_event_to_backend(event));
        });
        // 绑定到共享句柄：工具侧与命令侧读同一份（不再是进程级锚点）。
        shell_handle.bind(std::sync::Arc::clone(&mgr), emit);
        info!("background shell manager ready");
    }

    // （模块门控判定读的是各 persona 注入的宿主，不再需要进程级锚点——
    //   2026-10 技术债清理：`module_host_global` 已删除。）
    // Turn 驱动注入：所有人格共享组合根的 TurnRunner（含计量/脱敏装饰的
    // provider 与配置预算）。运行期新建人格由 set_agent_factory 的包装覆盖。
    // 会话数据：**懒加载**（2026-11，`[agent].lazy_sessions`，默认开）。
    //
    // 旧行为对每个人格全量读盘：一份 `echo-sessions-<team>.json` 实测 20+ MB、
    // 上万条事件，全部钉在内存里（`Arc<Mutex<Vec<SessionEvent>>>`），闲置人格
    // 也照付。现在启动只读**元信息**（身份 + 头部；`IgnoredAny` 跳过 body，
    // 峰值内存常数级），事件日志等第一次聊天/看历史时再读（见
    // `TrunkStore::ensure_loaded` 的各个调用点）。
    //
    // 未加载的 trunk **不会被落盘**（`write_to_disk` 的硬约束）——否则那份
    // 空文档会把磁盘上的历史抹掉。
    let lazy_sessions = cfg.agent.lazy_sessions;
    for persona in supervisor.personas() {
        if lazy_sessions {
            persona.agent.trunk.ensure_metadata().await;
            let sessions = persona.agent.session_count();
            if sessions > 0 {
                info!(agent = %persona.id, sessions, "session metadata preloaded (lazy)");
            }
        } else {
            let restored = persona.agent.load_sessions().await;
            if restored > 0 {
                info!(agent = %persona.id, restored, "sessions restored from disk");
            }
        }
        if persona.agent.trunk.header().is_none() {
            persona
                .agent
                .trunk
                .set_header(echo_session::SessionHeader::top_level("trunk"));
        }
        // 启动期与运行期统一：apply_capabilities 同时承担
        // persona 白名单（工具/技能/门控模块；模块黑名单已移除）、全局
        // [agent].disabled_tools / disabled_skills、以及共享注册表里被
        // 已卸载的模块。
        persona.agent.apply_capabilities(&persona.profile).await;
        persona.agent.set_loop_runner(loop_runner.clone());
        // 后台任务（周期保存 + 模块热重载）在这里启动（2026-11 C 复审）：
        // `build` / `RunningAgent::bound` **只构造不启动**，启动的唯一时机是
        // "最终配置之后"——启动期就是这里（能力门控 + loop runner 刚应用完），
        // 运行期重建由 `process_commands` 在同样的位置调用。幂等；已退场的一代
        // 会被拒绝（停止状态不可重启）。
        persona.agent.start_background_tasks();
        // orchestration 已删除（2026-09-16）
    }

    // ---- 工作区状态镜像的冷启动恢复（C3c）----
    //
    // 镜像只消费 `workspace.changed`（**变更时才有**的事件）。进程重启后磁盘上
    // 存着激活工作区/对话，但没有任何变更发生 → 镜像空着 → 项目对话通道不注册、
    // `SessionUpdated` 不广播，面板的「本地当前对话」要等用户动手改一次才出现。
    //
    // 恢复办法是复用模块既有的读命令 `RequestWorkspaceSessions`（面板本来就用它
    // 刷新列表）：模块从**权威 store** 读快照并以 `workspace.backend_event` 回执，
    // 回执经同一条事件桥补种镜像再跑宿主的后半段。只读、不加命令、不改线格式、
    // 不写 Workspace 文件、不引入跨机状态。
    //
    // 位置：**模块挂载之后**（否则没有模块可问）**且人格能力应用之后**——恢复要
    // 按最终的白名单筛人格（`persona_allows_module`），提前跑会读到还没写进去的
    // 名单，等于绕开门控。异步，不阻塞启动。
    crate::host_services::restore_workspace_sessions(&supervisor.manager(), &module_host);

    // 进程级核心代理（`__core`）：不是人格、不在 supervisor 注册表里，但它
    // 也有自己的会话档。此前它既没有周期保存、也不在退出时的收尾名单里
    // （2026-11 C 统一生命周期时补上）——只有周期保存，模块热重载仍归人格
    // （它的模块宿主与人格共享，重复起监视没有意义）。
    core_agent.start_session_save_task();

    // 余额快照周期任务（全局管理代理，只此一份）：按
    // `[agent].balance_snapshot_secs`（默认 600s）采样每个可查询 profile，
    // 写入本地 echo-balances.jsonl（面板余额/用量图表的数据源）。
    if cfg.agent.balance_snapshot_secs > 0 {
        core_agent.start_balance_snapshot_task();
    }

    // ---- Wire agents into instance instances ----
    // 每个实例把入站消息投给**归属人格**（不再是"默认人格"）；实例间互相隔离。
    // 每实例一个串行 worker（入站队列 → AgentMessageHook）。队列由
    // `core_api` 的反压回执语义保序（模块侧退避重试）。
    for (instance_id, persona_id, handle) in platform_module_workers {
        // 启动期只校验人格存在，**不**把它的 Arc 钉死在这里（2026-11 C）：
        // 人格禁用后会重建出新一代实例，硬捕获的旧 Arc 会让入站消息永远
        // 投给已下线的那一代（新实例收不到，两代还同时写同一份会话档）。
        if supervisor.get_exact(&persona_id).is_none() {
            warn!(persona = %persona_id, "adapter module persona not found; skipping wire");
            continue;
        }
        // 每条消息按 team_id 解析**当前**实例；解析不到（人格被禁用/删除）
        // 就丢弃——"禁用不接新输入"。
        let manager_slot = Arc::clone(&agent_manager_slot);
        let hook_persona = persona_id.clone();
        let worker_instance = instance_id.clone();
        let mut inbound_rx = handle.inbound_rx;
        tokio::spawn(async move {
            while let Some(message) = inbound_rx.recv().await {
                let live = manager_slot
                    .read()
                    .ok()
                    .and_then(|slot| slot.upgrade())
                    .and_then(|manager| manager.resolve(Some(&hook_persona)));
                let Some(agent) = live else {
                    tracing::debug!(
                        instance = %worker_instance,
                        persona = %hook_persona,
                        "inbound message dropped: persona not running"
                    );
                    continue;
                };
                let hook = agent_module_loop::AgentMessageHook::new(agent);
                let incoming = agent_module_loop::adapter::message_to_incoming(message);
                if let Err(error) = hook.on_incoming_message(incoming).await {
                    tracing::warn!(
                        instance = %worker_instance,
                        %error,
                        "module inbound message hook failed"
                    );
                }
            }
            tracing::debug!(instance = %worker_instance, "module inbound worker stopped");
        });
        tracing::info!(instance = %instance_id, persona = %persona_id, "adapter module instance wired to persona");
    }
    // module 实例的连接态（`report_state`）→ `InstanceStateChanged` 事件
    //（Panel 连接状态卡的实时数据源；persona 按实例映射动态解析，容忍
    //  运行期人格重启——查不到时静默跳过）。
    if let Some(rt) = &module_runtime {
        let mut states = rt.core_api().subscribe_states();
        let supervisor_for_states = Arc::clone(&supervisor);
        let persona_by_instance: std::collections::HashMap<String, String> = platform_instances
            .iter()
            .map(|instance| (instance.id.clone(), instance.persona.clone()))
            .collect();
        tokio::spawn(async move {
            while let Some(change) = states.recv().await {
                let Some(persona) = persona_by_instance.get(&change.instance) else {
                    continue;
                };
                let Some(entry) = supervisor_for_states.get_exact(persona) else {
                    continue;
                };
                entry.agent.emit(
                    agent_module_management::protocol::BackendEvent::InstanceStateChanged {
                        instance_name: change.instance,
                        connected: change.connected,
                        self_id: change.self_id,
                    },
                );
            }
        });
    }
    // 模块 UI 状态（`report_ui_state`）→ `InstanceState` 事件（泛化 01a §1.2
    // S4：推送接线，与连接态通道分离）。
    if let Some(rt) = &module_runtime {
        let mut ui_states = rt.core_api().subscribe_ui_states();
        let supervisor_for_ui = Arc::clone(&supervisor);
        let ui_fallback_agent: Arc<agent_module_loop::Agent> = core_agent.clone();
        let ui_persona_by_instance: std::collections::HashMap<String, String> = platform_instances
            .iter()
            .map(|instance| (instance.id.clone(), instance.persona.clone()))
            .collect();
        let ui_default_persona = platform_default_persona.clone();
        tokio::spawn(async move {
            while let Some(change) = ui_states.recv().await {
                // persona 解析（01a §1.2-3）：优先状态文档自带
                // `instance.persona`（模块上报），否则按实例名查映射；查不到
                // 回退默认 persona——未登记实例的模块实例不能丢状态。
                let persona = change
                    .state
                    .pointer("/instance/persona")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
                    .or_else(|| ui_persona_by_instance.get(&change.instance).cloned())
                    .unwrap_or_else(|| ui_default_persona.clone());
                // 目标入口：人格 entry → 回落进程级核心代理（所有 agent 共享
                // 同一事件汇聚点，兜底不丢状态；不做 continue）。
                let entry = supervisor_for_ui
                    .get_exact(&persona)
                    .map(|entry| entry.agent)
                    .unwrap_or_else(|| ui_fallback_agent.clone());
                entry.emit(
                    agent_module_management::protocol::BackendEvent::InstanceState {
                        instance: change.instance,
                        state: change.state,
                    },
                );
            }
        });
    }
    // ---- Command pump（多 persona 路由）----
    // 命令从进程级通道读取（不再是"默认人格"的 mailbox）：
    // - 聊天/取消：按 team_id 路由到目标人格；
    // - 会话类（timeline/context/历史维护）：暂交默认人格处理，由处理侧按
    //   team_id 解析目标（P3 起 team_id 必填）；
    // - 其余（全局/管理类）：交给进程级核心服务代理（非人格）。
    //
    // 部署控制闸：未设置 `ECHO_DEPLOY_CONTROL_SOCKET` 时无人持有写锁，
    // `try_read_owned` 恒成功，旧行为不变；prepare 持写锁期间新管理命令
    // 一律回 Error，已在处理中的命令由写锁等待其完成。
    let deployment_gate = Arc::new(tokio::sync::RwLock::new(()));
    let pump_core = core_agent.clone();
    let pump_handle = handle.clone();
    // 进程级命令（团队 CRUD / API 改名）：**不属于任何人格**，在路由到 agent
    // 之前先问这里。
    //
    // 为什么在循环里惰性解析 manager 而不是进循环前拿一次：泵在装配早期就
    // spawn 了，而 manager 更晚才就绪（同一个 `agent_manager_slot` 弱引用）。
    // 惰性解析的代价是每条命令一次 `Weak::upgrade` —— 可忽略。
    let pump_slot = agent_manager_slot.clone();
    let pump_gate = deployment_gate.clone();
    // 面板服务分发面（2026-11）：与登记表同一个实例（见上面
    // `PanelServiceTable::new()` 那段注释）。`Some(...)` 表示本部署装了
    // 注册表——嵌入式用法没有组合根，那边是 `None`。
    let pump_panel_services = Some(panel_services.invoker());
    // 模块自我管理面（`RequestModulesList` / `RestartModule`）：只问宿主
    // "现在挂了什么 / 帮我重启这个"，**不需要人格管理器**。所以它比下面的
    // `pump_slot` 早一步判定——面板一连上管理面就会问清单，那一刻 manager
    // 可能还没就绪。
    // ── 运行期重载（`ReloadModules`）：重读 modules.toml → 对账 → 回填宿主 ──
    //
    // 对账本体在 `ModuleRuntime::reload`（`ModuleSet::reconcile`：起 / 停 /
    // 热替换 / 重启）；这里负责把「宿主各处读到的旧快照」换成本次对账后的
    // 事实——门控壳、外部 handles、definitions / errors / 配置来源、面板 UI
    // 贡献、技能表、每个人格的模块工具表与门控。
    let module_reloader: Option<agent_module_loop::process_commands::ModuleReloadFn> =
        module_runtime.as_ref().map(|runtime| {
            let runtime = std::sync::Arc::clone(runtime);
            let module_host = module_host.clone();
            let module_shell_ids = module_shell_ids.clone();
            let panel_ui = panel_ui.clone();
            let panel_ui_registrar = panel_ui_registrar.clone();
            let external_panel_ui_keep = external_panel_ui_keep.clone();
            let bridge = bridge.clone();
            let supervisor = supervisor.clone();
            let config_path = args.config_path();
            let reloader: agent_module_loop::process_commands::ModuleReloadFn =
                std::sync::Arc::new(move || {
                    let runtime = std::sync::Arc::clone(&runtime);
                    let module_host = module_host.clone();
                    let module_shell_ids = module_shell_ids.clone();
                    let panel_ui = panel_ui.clone();
                    let panel_ui_registrar = panel_ui_registrar.clone();
                    let external_panel_ui_keep = external_panel_ui_keep.clone();
                    let bridge = bridge.clone();
                    let supervisor = supervisor.clone();
                    let config_path = config_path.clone();
                    Box::pin(async move {
                        let outcome = runtime.reload().await?;
                        let entries = outcome.entries;
                        let handles = runtime.handles();
                        let version = env!("CARGO_PKG_VERSION");

                        // ① 门控壳随条目增删：删掉的摘壳（卸下 + 注销），新出现
                        //    的补壳（注册 + 挂载；挂载会 emit module.mounted，
                        //    门控事件桥随之重算人格可用性）。
                        let wanted: std::collections::HashSet<String> = entries
                            .iter()
                            .filter(|entry| entry.kind != "builtin" && entry.enabled)
                            .map(|entry| entry.id.clone())
                            .collect();
                        {
                            let mut known = module_shell_ids
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let removed: Vec<String> = known.difference(&wanted).cloned().collect();
                            for id in removed {
                                let _ = module_host.registry.unmount(&id);
                                module_host.registry.unregister(&id);
                                known.remove(&id);
                            }
                            for entry in entries
                                .iter()
                                .filter(|entry| entry.kind != "builtin" && entry.enabled)
                            {
                                if known.contains(&entry.id) {
                                    continue;
                                }
                                let shell = crate::builtin_modules::external_module(
                                    version,
                                    &crate::builtin_modules::ExternalEntry {
                                        id: entry.id.clone(),
                                        name: entry.name.clone(),
                                        kind: entry.kind.clone(),
                                    },
                                );
                                if let Err(error) = module_host.register_and_mount(shell) {
                                    tracing::warn!(
                                        module = %entry.id,
                                        %error,
                                        "ReloadModules：门控壳挂载失败"
                                    );
                                } else {
                                    known.insert(entry.id.clone());
                                }
                            }
                        }

                        // ② 外部模块的消费面换成本次对账后的句柄。
                        module_host.set_external_modules(handles.clone());
                        let modules_toml = config_path
                            .with_file_name("modules.toml")
                            .display()
                            .to_string();
                        module_host.set_definitions(
                            entries
                                .iter()
                                .filter(|entry| entry.kind != "builtin")
                                .map(|entry| {
                                    (
                                        entry.id.clone(),
                                        echo_module::ModuleDefinition {
                                            source_path: modules_toml.clone(),
                                            command: entry.command.clone(),
                                            args: entry.args.clone(),
                                            env_keys: entry.env_keys.clone(),
                                        },
                                    )
                                }),
                        );
                        module_host.set_module_errors(entries.iter().filter_map(|entry| {
                            entry.error.clone().map(|error| (entry.id.clone(), error))
                        }));
                        module_host.set_config_origins(crate::modules_runtime::config_origins(
                            &config_path,
                        ));
                        // 安装信息随存储区刷新：刚装上的出现、刚卸掉的消失。
                        module_host
                            .set_install_info(crate::module_package::install_infos());

                        // ③ 面板 UI 贡献重算（先撤旧一批 → 再登记新的）。
                        external_panel_ui_keep
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clear();
                        let keeps = crate::panel_ui::register_external_contributions(
                            &panel_ui,
                            &panel_ui_registrar,
                            &handles,
                        );
                        *external_panel_ui_keep
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = keeps;

                        // ④ 技能表 reload：模块贡献来源读的是实时句柄
                        //    （`ModuleSkillContributions`），重载后旧 owner 的
                        //    技能消失、新 owner 的出现。
                        let _ = bridge.send_command(
                            agent_module_management::protocol::BackendCommand::ReloadSkills,
                        );

                        // ⑤ 每个人格的「模块工具」表换新 + 门控重算。
                        let tools = runtime.tools();
                        let module_tools: Vec<agent_module_loop::ModuleTool> = tools
                            .iter()
                            .map(|tool| {
                                agent_module_loop::ModuleTool::new(
                                    tool.clone() as std::sync::Arc<dyn agent_module_loop::Tool>,
                                    tool.package().map(str::to_string),
                                )
                                .with_module(tool.module().map(str::to_string))
                            })
                            .collect();
                        for running in supervisor.manager().all() {
                            let registration = running
                                .agent
                                .tools
                                .replace_module_tools(module_tools.clone());
                            for (name, package) in &registration.skipped {
                                tracing::warn!(
                                    persona = %running.id,
                                    tool = %name,
                                    package = package.as_deref().unwrap_or("<unlabeled>"),
                                    "ReloadModules：模块工具与已注册工具重名，已跳过"
                                );
                            }
                            running.agent.apply_capabilities(&running.profile).await;
                        }

                        // ⑥ 汇总成一句回执（失败明细一并带上）。
                        let report = outcome.report;
                        let summary = format!(
                            "模块配置已重载：启动 {} · 停止 {} · 热替换 {} · 重启 {} · 未变 {}",
                            report.started.len(),
                            report.stopped.len(),
                            report.upgraded.len(),
                            report.restarted.len(),
                            report.unchanged.len(),
                        );
                        if report.failed.is_empty() {
                            Ok(summary)
                        } else {
                            let detail = report
                                .failed
                                .iter()
                                .map(|failure| {
                                    format!(
                                        "{}（{}）: {}",
                                        failure.module_id,
                                        failure.action.as_str(),
                                        failure.error
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("；");
                            Err(format!(
                                "{summary} · 失败 {}：{detail}",
                                report.failed.len()
                            ))
                        }
                    })
                });
            reloader
        });
    // ── 模块包安装 / 卸载（`InstallModule` / `UninstallModule`）：包管理面 ──
    //
    // 与 `ReloadModules` 同一条链路：安装 = 落存储区 + 写 modules.toml + 调同一个
    // 重载器；卸载 = 删行 / 删存储区 + 重载。两个操作都是后台任务（git clone +
    // cargo build 可能持续数分钟，不能占住串行的命令泵），进度经
    // `ModuleInstallProgress` 上报、结束时回 `Notice` 并重发 `ModulesList`。
    let (module_installer, module_uninstaller) = match module_reloader.as_ref() {
        Some(reloader) => {
            let emit_events: Arc<
                dyn Fn(agent_module_management::protocol::BackendEvent) + Send + Sync,
            > = {
                let emitter = pump_core.clone();
                Arc::new(move |event| emitter.emit(event))
            };
            let service = crate::module_package::ModulePackageService::new(
                args.config_path(),
                reloader.clone(),
                module_host.clone(),
                emit_events,
            );
            let installer: agent_module_loop::process_commands::ModuleInstallFn = {
                let service = service.clone();
                Arc::new(move |source| {
                    let service = service.clone();
                    Box::pin(async move { service.install(source).await })
                })
            };
            let uninstaller: agent_module_loop::process_commands::ModuleUninstallFn = {
                let service = service.clone();
                Arc::new(move |id| {
                    let service = service.clone();
                    Box::pin(async move { service.uninstall(id).await })
                })
            };
            (Some(installer), Some(uninstaller))
        }
        None => (None, None),
    };
    let pump_module_admin = agent_module_loop::process_commands::ModuleAdminHost {
        emitter: pump_core.clone(),
        modules: Some(module_host.clone()),
        reload: module_reloader,
        install: module_installer,
        uninstall: module_uninstaller,
    };
    // 凭证命令（2026-12）：与上面同一条理由——**不需要人格管理器**。用户的
    // 第一次配置往往发生在这个窗口里（装上就配），让它落到 agent 上会因为
    // manager 未就绪而彻底没人接。
    let pump_credentials = agent_module_loop::process_commands::CredentialHost {
        emitter: pump_core.clone(),
        admin: Some(credential_vault.clone()),
    };
    let pump = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            while let Some(cmd) = pump_handle.try_recv_command() {
                // 部署 prepare 持写锁时拒绝新管理写；guard 必须跨
                // process_commands 与 spawn 出去的 apply_command 完整存活。
                let command_guard = match pump_gate.clone().try_read_owned() {
                    Ok(guard) => guard,
                    Err(_) => {
                        pump_core.emit(agent_module_loop::BackendEvent::Error {
                            session_id: None,
                            message:
                                "deployment maintenance in progress; management command rejected"
                                    .into(),
                        });
                        continue;
                    }
                };
                // 模块自我管理面最优先：不依赖 manager，也不归属任何人格。
                // 模块**不得认领**这两条（`HOST_RESERVED_COMMANDS`，装配期
                // 会拒绝）：把查询与重启模块的能力交给被管理的一方，模块一出
                // 问题就没人能查、没人能重启它。
                if pump_module_admin.try_handle(&cmd).await {
                    continue;
                }
                // 凭证命令：紧跟管理面，同样不依赖 manager。
                if pump_credentials.try_handle(&cmd).await {
                    continue;
                }
                // 进程级命令：命中即 `continue`，不落到任何 agent 上。
                // `admin` / `registry` 是同一个 manager 的两个面向。
                if let Some(manager) = pump_slot.read().ok().and_then(|w| w.upgrade()) {
                    let host = agent_module_loop::process_commands::ProcessCommandHost {
                        admin: manager.clone(),
                        registry: manager,
                        emitter: pump_core.clone(),
                        panel_services: pump_panel_services.clone(),
                    };
                    if agent_module_loop::process_commands::try_handle(&cmd, &host).await {
                        continue;
                    }
                }
                // 所有命令统一交核心服务代理；聊天/取消类由它在
                // `apply_command` 内按 team_id 路由（缺失 → 明确报错，
                // 不再有"默认人格"兜底）。
                let target = Arc::clone(&pump_core);
                let branch_target = Arc::clone(&target);
                tokio::spawn(async move {
                    let _command_guard = command_guard;
                    branch_target.apply_command(cmd).await;
                });
            }
        }
    });
    // 进程级 AgentManager 锚点（RequestAgentsList / 命令路由 / 运行期启停）：
    // supervisor 的**同一个**注册表——单一真源，不再镜像第二份。
    // 此前 supervisor 与 manager 各持一份、对"全部人格被禁用时是否合成
    // default"处理不一致，导致 Panel 报「智能体 default 不存在」。
    {
        let mgr_arc = supervisor.manager();
        // 进程级 agent factory：运行时新增/重启人格时重建实例。与启动期
        // 使用同一装配闭包（make_agent），实例接线完全一致。
        {
            let f = make_agent.clone();
            let runner = loop_runner.clone();
            mgr_arc.set_factory(move |id: String, p: AgentProfile| {
                let agent = f(id, p);
                // 运行期新建人格：与启动期同一共享 runner。
                agent.set_loop_runner(runner.clone());
                agent
            });
        }
        // 配置写回：SaveAgent/DeleteAgent 持久化到 core.toml。
        {
            let store = config_store.clone();
            mgr_arc.set_config_writer(Box::new(
                move |teams: &std::collections::BTreeMap<String, agent_module_loop::TeamMember>| {
                    store
                        .patch(|root| {
                            let agent = echo_config::ensure_table(root, "agent");
                            let mut tbl = toml::map::Map::new();
                            for (id, p) in teams {
                                let mut v = toml::Value::try_from(p.clone())
                                    .map_err(|e| format!("serialize profile: {e}"))?;
                                if let Some(t) = v.as_table_mut() {
                                    // 持久化 enabled 状态（与运行期启用开关保持一致）。
                                    t.insert("enabled".into(), toml::Value::Boolean(p.enabled));
                                }
                                tbl.insert(id.clone(), v);
                            }
                            agent.insert("teams".into(), toml::Value::Table(tbl));
                            // 已废弃字段清理（2026-11）：人格启停单轨到
                            // `teams.<id>.enabled`，`disabled_teams` 只作旧
                            // 配置的读入兼容（`AgentManager::build` 把它折进
                            // `enabled`）。留着它反而危险——用户在面板里重新
                            // 启用后，下次启动会被这份旧名单再按回 false。
                            agent.remove("disabled_teams");
                            Ok(())
                        })
                        .map_err(|e| e.to_string())
                },
            ));
            // 每个 agent 绑定所属 manager（弱引用；技债清理：不再有进程级锚点）。
            // `bind_all` 覆盖注册表内的全部人格；`core_agent` 不是人格、
            // 不在注册表里，必须单独绑。
            mgr_arc.bind_all(&mgr_arc);
            // `core_agent` 是管理面/TeamsList 的命令宿主，但不是人格，
            // 不包含在 `mgr_arc.all()` 中；漏绑会让 Panel 收到空 TeamsList。
            //
            // S4b：绑的是**两个收窄后的面向**（查询 / 管理），不是 manager 本身。
            {
                let registry: std::sync::Arc<
                    dyn agent_module_loop::agent::registry::AgentRegistry,
                > = mgr_arc.clone();
                core_agent.set_registry(&registry);
            }
            // 联邦运行时也绑定同一 manager（迁移需要枚举 source persona）。
            if let Ok(mut slot) = agent_manager_slot.write() {
                *slot = std::sync::Arc::downgrade(&mgr_arc);
            }
        }
    }
    // 部署控制 socket：未设置 `ECHO_DEPLOY_CONTROL_SOCKET` 时返回 None，旧行为
    // 完全不变。设置后由独立 task 服务；Core 退出时 abort。
    let deployment_control =
        deployment::start_from_env(Arc::new(deployment::CoreDeploymentHandler::new(
            deployment_gate.clone(),
            core_agent.clone(),
            supervisor.manager(),
        )))
        .await;
    let deployment_control = match deployment_control {
        Ok(control) => control,
        Err(error) => {
            // 管理面已可提交模块操作。先停止收命令，再由外层排空模块。
            pump.abort();
            let _ = pump.await;
            return Err(error);
        }
    };

    // ---- Auto-start instance instances if enabled ----
    // 接线完成，标记 wired：此后实例模块的运行期 enable 才会真正
    // start 模块实例（启动期 mount 不抢跑）。启动受配置与模块状态双重门控。
    platform_wired.store(true, std::sync::atomic::Ordering::SeqCst);
    // 没有平台配置时**根本没有**实例模块条目（目录里不建幽灵模块），所以
    // 这里直接算作"未启用"，不去问一个不存在的 id。
    let platform_module_enabled = !platform.is_empty()
        && agent
            .module_host()
            .registry
            .is_enabled(&crate::instance_manifests::module_id_for(&platform));
    if platform_host.enabled && platform_module_enabled {
        // 多实例：逐个生成 compose（非 legacy）并启动；单个失败不影响其余。
        for (instance_id, persona_id, instance) in &platform_handles {
            match instance.start().await {
                Ok(()) => {
                    info!(instance = %instance_id, persona = %persona_id, "adapter instance started");
                }
                Err(error) => {
                    warn!(instance = %instance_id, %error, "adapter instance start failed");
                }
            }
        }
        platform_running.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    // ---- Main loop ----
    tokio::select! {
        _ = shutdown_signal() => info!("shutdown signal received, exiting"),
        _ = shutdown_rx.changed() => info!("shutdown requested by admin command, exiting"),
    }

    // Graceful shutdown: stop the command pump and instance handle, cancel
    // background tasks, and flush sessions to disk.
    pump.abort();
    if let Some(control) = &deployment_control {
        control.abort();
    }
    if let Some(instance) = &platform_instance {
        let _ = instance.stop().await;
    }
    // 所有人格都要优雅关闭（drain + save_now）。只保存 default 时，非默认
    // 人格（如 self-coding）的最近会话 flush 不到磁盘——叠加此前没有周期
    // 保存任务，一次重启就会丢光非默认 agent 的上下文。
    let shutdown_tasks: Vec<_> = supervisor
        .personas()
        .into_iter()
        .map(|p| {
            let agent = Arc::clone(&p.agent);
            tokio::spawn(async move { agent.shutdown().await })
        })
        .collect();
    for task in shutdown_tasks {
        let _ = task.await;
    }
    // **已下线**的人格不在 `personas()` 的在册名单里（运行期被禁用/删除的实例
    // 已从注册表摘掉），但它们的收尾——停后台任务 + 等 turn 排空 + 最终保存
    // ——可能还在跑。退出前必须一并等完：只遍历在册 persona 会漏掉这批人，
    // 进程一走就丢掉它们最后一份快照（2026-11 C 复审）。
    let retire_wait = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        supervisor.manager().await_all_retirements(),
    )
    .await;
    match retire_wait {
        Ok(failed) if failed.is_empty() => {}
        Ok(failed) => warn!(?failed, "persona retirements finished with errors"),
        Err(_) => warn!("waiting for off-register persona retirements timed out"),
    }
    // 进程级核心代理同样要收尾（停后台任务 + 最终保存）。用 `retire` 而不是
    // `shutdown`：后者会广播"Core 正在重启…"并等满 drain 窗口——那条事件
    // 已经由各人格发过了，核心代理没有在飞 turn 要等。
    core_agent.retire().await;
    // 子进程模块优雅关停（在人格 shutdown 之后、最终返回之前）。
    if let Some(rt) = &module_runtime {
        rt.shutdown().await;
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

/// 外部仓的**进程内**模块里，默认启用（不需要部署方在 `modules.toml` 提一句）。
///
/// 默认禁用的理由只对一类模块成立：**默认启用等于默认对外开一个面**。
/// Panel 就是那类（它监听端口）。工作区不是——它是纯客户端能力（面板多会话 /
/// 多目录 + 一个 `workspace` 工具），不监听任何端口、不引入新的信任边界。
///
/// 把它留在"可选"名单里的实际后果是**所有新部署都没有工作区入口**：
/// `emit_modules_list` 只发 `enabled` 的模块（禁用即卸载，"清单的语义是当前
/// 挂载的模块"），所以它在面板上既不可见、也无从就地启用。实测就是这个症状
/// ——一个全新二进制安装的部署，模块清单里根本没有 `echo-agent.workspace`。
///
/// 不想要它的部署照旧写 `enabled = false`（那比"想要却看不到开关"好查得多）。
pub(crate) const DEFAULT_ENABLED_EXTERNAL_IDS: [&str; 1] = [agent_module_workspace::MODULE_ID];

/// 该模块是否**必须**由部署方在 `modules.toml` 里显式启用才挂载。
///
/// 判据只有两条：不在 [`agent_module_host::BUILTIN_MODULE_IDS`]
/// （本仓声明的内置模块）里，且不在 [`DEFAULT_ENABLED_EXTERNAL_IDS`] 里。
///
/// 平台实例模块（`echo-agent.instance.<平台>`，由 `[instances.<平台>]` 派生）
/// **不算**外部可选模块：没有那段配置就没有这个条目，"在目录里"本身就等于
/// 部署方显式声明过。否则模块清单会缺失该平台，连带隐藏入口和工具。
fn needs_explicit_enable(module_id: &str) -> bool {
    !agent_module_host::BUILTIN_MODULE_IDS.contains(&module_id)
        && !DEFAULT_ENABLED_EXTERNAL_IDS.contains(&module_id)
        && !module_id.starts_with(crate::instance_manifests::MODULE_ID_PREFIX)
}

/// 来自其它仓库、编译进本二进制的进程内模块。
///
/// 这里只做「工厂 → 目录」的通用装配：模块的 ID、manifest、配置校验、
/// mount/unmount 和资源释放全部由所属 crate 提供；Core 不持有其实现。
/// 没有显式列出的外部模块不会被自动扫描/启动。
///
/// ## 为什么要传 `PanelDefaults`
///
/// 内嵌 Panel 连的是**本进程**的管理面，而那份地址与令牌本来就在组合根手里
/// （`core.toml` 的 `[core]`）。不注入的话，用户为了"连自己"得在模块配置里
/// 再抄一遍令牌——而模块配置会进诊断/清单面，凭证放那里等于主动泄漏（该
/// crate 的文档也明令禁止）。于是唯一干净的路径是：**宿主在装配期把这两个
/// 事实交出去**，模块配置面保持"可公开"。
///
/// 缺省部署（`modules.toml` 没有 panel 行）不受影响：外部仓的可选模块默认
/// 不挂载，注入的默认值只是躺在那里没人用。
fn external_builtin_modules(
    version: &str,
    core: &crate::config::CoreSection,
) -> Vec<Arc<dyn echo_module::Module>> {
    vec![agent_module_panel::module_with_defaults(
        version,
        Some(agent_module_panel::PanelDefaults {
            core_url: core.management_address.clone(),
            core_access_token: core.management_access_token.clone(),
        }),
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--config` 是 global：前置后置等价。
    ///
    /// 锁住的是**实际踩过的坑**——`global` 未设时 clap 只接受
    /// `-c x dump-config`，而人（与文档）自然写成 `dump-config -c x`，
    /// 得到 "unexpected argument '--config' found"。三个子命令共享同一
    /// 选项，任一处退化都会让它们全部复发。
    #[test]
    fn config_flag_is_accepted_before_and_after_subcommand() {
        let before = Args::try_parse_from(["echo-agent-core", "-c", "a.toml", "dump-config"])
            .expect("flag before subcommand");
        let after = Args::try_parse_from(["echo-agent-core", "dump-config", "-c", "a.toml"])
            .expect("flag after subcommand");
        assert!(matches!(before.command, Some(SubCommand::DumpConfig)));
        assert!(matches!(after.command, Some(SubCommand::DumpConfig)));
        // 两种写法必须落到同一个路径——否则"后置能解析但被忽略"会静默读错文件。
        let expected = PathBuf::from("a.toml");
        assert_eq!(before.config_path(), expected);
        assert_eq!(after.config_path(), expected);
    }

    /// 子命令缺省（无 command）= 启动服务；`dump-config` 不吞掉 `token` /
    /// `port`（clap 子命令互斥，这里锁住"新增子命令未打乱既有两条"）。
    #[test]
    fn existing_subcommands_keep_parsing() {
        let token =
            Args::try_parse_from(["echo-agent-core", "token", "--rotate"]).expect("token --rotate");
        assert!(matches!(
            token.command,
            Some(SubCommand::Token { rotate: true })
        ));
        let service = Args::try_parse_from(["echo-agent-core"]).expect("bare invocation");
        assert!(service.command.is_none(), "no subcommand = run the service");
    }

    /// 缺省配置路径仍是 `config/echo-agent-core.toml`（服务与子命令同源）。
    #[test]
    fn default_config_path_is_unchanged() {
        let args = Args::try_parse_from(["echo-agent-core"]).expect("bare invocation");
        assert_eq!(
            args.config_path(),
            PathBuf::from("config/echo-agent-core.toml")
        );
    }

    /// help 文本是给终端看的，不是 Markdown 文档。
    ///
    /// 2026-12 之前这里混进过两类东西：`**加粗**`（终端原样打印星号）和一段
    /// 解释"为什么给 --config 加 global"的开发者推理（clap 的内部约束、哪个
    /// 子命令会报 unexpected argument）——那段在**六处** help 里各重复一遍。
    /// 用户在终端里要的是"这个参数干什么、缺省是什么"，不是实现笔记。
    #[test]
    fn help_text_is_written_for_terminal_not_markdown() {
        use clap::CommandFactory;
        let mut command = Args::command();
        let mut renders: Vec<(String, String)> = vec![
            ("top -h".to_string(), command.render_help().to_string()),
            (
                "top --help".to_string(),
                command.render_long_help().to_string(),
            ),
        ];
        for name in command
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect::<Vec<_>>()
        {
            if let Some(sub) = command.find_subcommand_mut(&name) {
                renders.push((format!("{name} -h"), sub.render_help().to_string()));
                renders.push((format!("{name} --help"), sub.render_long_help().to_string()));
            }
        }
        for (where_, text) in renders {
            assert!(
                !text.contains("**"),
                "{where_} 里有未渲染的 Markdown 加粗（终端只会打印星号）：\n{text}"
            );
            for dev_note in ["clap", "unexpected argument", "`global`"] {
                assert!(
                    !text.contains(dev_note),
                    "{where_} 里混进了开发者推理（{dev_note}）：\n{text}"
                );
            }
        }
    }

    /// 工作区**默认启用**：它是纯客户端能力，不该要求部署方先写一行配置。
    ///
    /// 锁住的是实测踩到的症状——全新二进制安装的部署里，面板模块清单里
    /// 根本没有 `echo-agent.workspace`（`emit_modules_list` 只发 enabled 的
    /// 模块，禁用即从清单消失，用户在界面上既看不到也无从启用）。
    #[test]
    fn workspace_does_not_need_explicit_enable() {
        assert!(!needs_explicit_enable(agent_module_workspace::MODULE_ID));
    }

    /// 平台实例模块**默认启用**：它由 `[instances.<平台>]` 配置派生，没有
    /// 那段配置就没有这个条目——"存在"本身就是部署方的显式声明。
    ///
    #[test]
    fn instance_modules_do_not_need_explicit_enable() {
        assert!(!needs_explicit_enable(
            &crate::instance_manifests::module_id_for("example")
        ));
    }

    /// 内嵌 Panel 仍然要显式启用：默认开它等于默认对外监听一个端口。
    #[test]
    fn panel_still_needs_explicit_enable() {
        assert!(needs_explicit_enable(agent_module_panel::MODULE_ID));
    }

    /// 本仓声明的内置模块永远不需要"显式启用"（它们本来就默认挂载）。
    #[test]
    fn builtin_modules_never_need_explicit_enable() {
        for id in agent_module_host::BUILTIN_MODULE_IDS {
            assert!(!needs_explicit_enable(id), "{id}");
        }
    }
}

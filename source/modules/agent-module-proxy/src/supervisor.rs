//! mihomo 进程托管（systemd transient 单元）。
//!
//! # 为什么是 transient 单元而不是 `--scope`
//!
//! `systemd-run --user --scope` 把进程放进**调用者的 cgroup**——Core 一退出
//! （自更新、重启、crash）代理跟着没了。于是每次重启 Core 都要重新等代理
//! 就绪，而这段时间里的请求本来是可以直接成功的。
//!
//! `--unit=...` 起的是独立的 transient **service**，归 `systemd --user` 所有，
//! 与 Core 的 cgroup 平级。Core 重启它照跑。
//!
//! # 为什么不用预置单元文件
//!
//! 预置文件要求"装的时候就得知道端口 / 路径 / 订阅"，而这些恰恰是面板要改的
//! 东西；改成模板再 `daemon-reload` 只是把同一个问题绕一圈。transient 单元
//! 每次启动按当前设置现拼，改完即生效。
//!
//! # 已核验的行为
//!
//! - 单元名固定（`settings.unit_name`）→ 重启前先 `stop`，不会堆积同名实例
//! - `--collect`：单元失败/退出后被 GC，同名可以再次启动（否则第二次启动会
//!   报 "unit already exists"）
//! - `Restart=on-failure` + `RestartSec=3`：mihomo 崩了由 systemd 拉起来，
//!   不依赖 Core 的看门狗（Core 自己也可能在重启）
//!
//! # 作用域（`--user` 还是 system）
//!
//! 单元的归属必须与 Core **自己的**归属一致，否则拿不到状态、也停不掉：
//! 两个 manager 互不可见。此前这里硬编码 `--user`，而实际部署是 system
//! service，于是每个操作都得到
//! `Failed to connect to bus: No medium found`——错误信息看不出"作用域错了"。
//!
//! 现在按 [`Scope::resolve`] 判定（`ECHO_SERVICE_SCOPE` → 探 unit 文件 →
//! 兜底 user），与 `scripts/update.sh` 同一口径。

use std::path::Path;
use std::time::{Duration, Instant};

use super::settings::Settings;

/// 单元状态快照。
#[derive(Debug, Clone, Default)]
pub struct UnitState {
    /// `active` / `inactive` / `failed` / `activating` …
    pub active_state: String,
    /// `running` / `dead` / `exited` …
    pub sub_state: String,
    pub main_pid: u32,
    /// 上一次退出码（0 = 从没退出过或正常退出）。
    pub exec_main_status: i32,
}

impl UnitState {
    pub fn is_running(&self) -> bool {
        self.active_state == "active"
    }
}

/// systemd 作用域。
///
/// 两个 manager 互相看不见：单元在哪一个里，就只能用那一个去查/停。判错的
/// 表现不是"找不到单元"，而是 `Failed to connect to bus: No medium found`
/// （system 部署下敲 `--user` 的典型症状，因为根本没有 user bus）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    System,
    User,
}

impl Scope {
    /// 判定当前该用哪个作用域。
    ///
    /// 顺序与 `scripts/update.sh` 的 `resolve_service_scope` 一致，理由是同一个：
    /// 环境变量是"我正被谁管着"的唯一可信来源，文件探测只在手工运行时可用。
    /// 两处口径分叉会得到"更新脚本敲对了、模块敲错了"这种最难查的组合。
    pub fn resolve(settings: &Settings) -> Self {
        match settings.service_scope.trim().to_ascii_lowercase().as_str() {
            "system" => return Self::System,
            "user" => return Self::User,
            // `auto` / 空 / 任何没见过的值：走探测（不认识的配置不该让模块
            // 直接失败——它只是个托管开关，不是安全边界）。
            _ => {}
        }
        if let Ok(value) = std::env::var("ECHO_SERVICE_SCOPE") {
            match value.trim().to_ascii_lowercase().as_str() {
                "system" => return Self::System,
                "user" => return Self::User,
                _ => {}
            }
        }
        // 手工在 shell 里跑时环境里没有 ECHO_SERVICE_SCOPE，只能看文件。
        // 刻意用**文件存在**而不是 `is-active`：服务停着的时候两个作用域都是
        // inactive，探不出任何东西。
        if Path::new("/etc/systemd/system/echo-agent-core.service").exists() {
            return Self::System;
        }
        Self::User
    }

    /// 该作用域下 systemctl / systemd-run 需要的额外参数。
    fn flag(self) -> &'static [&'static str] {
        match self {
            Self::System => &[],
            Self::User => &["--user"],
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }
}

/// 把作用域前缀拼到参数前面（`systemctl` 与 `systemd-run` 用同一套前缀）。
fn with_scope<'a>(scope: Scope, args: &[&'a str]) -> Vec<&'a str> {
    let mut all: Vec<&str> = scope.flag().to_vec();
    all.extend_from_slice(args);
    all
}

/// systemctl 调用的统一出口（超时 10s：manager 卡死时不能把命令泵一起拖住）。
fn systemctl(args: &[&str]) -> Result<String, String> {
    run("systemctl", args, Duration::from_secs(10))
}

/// systemd-run 调用（起 transient 单元，本身是快操作）。
fn systemd_run(args: &[&str]) -> Result<String, String> {
    run("systemd-run", args, Duration::from_secs(30))
}

// 单测绝不调用宿主 systemd；每个测试线程可独立模拟单元状态。
#[cfg(test)]
thread_local! {
    pub(crate) static FAKE_PID: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn run(program: &str, args: &[&str], _: Duration) -> Result<String, String> {
    if program == "systemd-run" {
        FAKE_PID.set(std::process::id());
        return Ok(String::new());
    }
    if args.contains(&"stop") {
        FAKE_PID.set(0);
        return Ok(String::new());
    }
    match FAKE_PID.get() {
        0 => Err("unit not loaded".into()),
        pid => Ok(format!("ActiveState=active\nMainPID={pid}")),
    }
}

#[cfg(not(test))]
fn run(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("启动 {program} 失败：{error}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{program} 超过 {} 秒无响应（systemd 用户实例卡住了？）",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("等待 {program} 失败：{error}")),
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("收集 {program} 输出失败：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "{program} {} 失败：{}",
            args.join(" "),
            stderr.trim().chars().take(400).collect::<String>()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// 读单元状态（单元不存在不是错误——回默认空状态）。
pub fn state(settings: &Settings) -> UnitState {
    let scope = Scope::resolve(settings);
    let unit = settings.unit_name.trim();
    let args = with_scope(
        scope,
        &[
            "show",
            unit,
            "-p",
            "ActiveState",
            "-p",
            "SubState",
            "-p",
            "MainPID",
            "-p",
            "ExecMainStatus",
        ],
    );
    let Ok(text) = systemctl(&args) else {
        return UnitState::default();
    };
    let mut state = UnitState::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key {
            "ActiveState" => state.active_state = value.to_string(),
            "SubState" => state.sub_state = value.to_string(),
            "MainPID" => state.main_pid = value.parse().unwrap_or(0),
            "ExecMainStatus" => state.exec_main_status = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    state
}

/// 停掉单元（不存在 / 未激活都当成功——幂等）。
pub fn stop(settings: &Settings) -> Result<(), String> {
    let scope = Scope::resolve(settings);
    let unit = settings.unit_name.trim();
    match systemctl(&with_scope(scope, &["stop", unit])) {
        Ok(_) => Ok(()),
        // "Unit ... not loaded" 是正常状态（第一次启动前就是这个）。
        Err(error) if error.contains("not loaded") || error.contains("not found") => Ok(()),
        // 接不上 bus 是**配置错误**而不是"单元不存在"，必须点名作用域——
        // 否则用户只会看到一句 `Failed to connect to bus: No medium found`，
        // 完全不知道改哪里（实测就是这样卡住的）。
        Err(error) if is_bus_error(&error) => Err(format!(
            "{error}\n\
             这说明 systemd 作用域选错了：Core 当前按 {} 作用域管理代理单元，\
             但这个 manager 接不上。请在「代理 → 设置 → 服务作用域」里显式指定\
             （system / user），或确认 Core 自己是以哪个作用域启动的。",
            scope.as_str()
        )),
        Err(error) => Err(error),
    }
}

/// 判断错误是不是"接不上 systemd bus"（作用域选错的典型症状）。
fn is_bus_error(error: &str) -> bool {
    error.contains("Failed to connect to bus")
        || error.contains("No medium found")
        || error.contains("Connection refused")
}

/// 启动代理（幂等：先停旧的，再按当前设置起新的）。
///
/// 调用方负责在阻塞线程里跑它——里面既有下载又有等端口。
pub fn start(settings: &Settings, data_dir: &Path) -> Result<(), String> {
    #[cfg(not(test))]
    let binary = super::binary::locate(settings, data_dir)?;
    // 测试不执行任何代理文件（临时目录也可能 noexec）。
    #[cfg(test)]
    let binary = {
        let path = settings.effective_binary_path(data_dir);
        if !path.is_file() {
            return Err("mihomo 测试占位文件不存在".into());
        }
        path
    };
    let config_path = super::config_path(data_dir);
    if !config_path.exists() {
        return Err(format!(
            "配置文件不存在：{}（先点「同步订阅」生成它）",
            config_path.display()
        ));
    }
    let unit = settings.unit_name.trim();
    let scope = Scope::resolve(settings);
    // 先停：同名单元正在跑时 `systemd-run --unit` 会报 already exists。
    stop(settings)?;

    let workdir = data_dir.to_string_lossy().into_owned();
    let binary_text = binary.to_string_lossy().into_owned();
    let config_text = config_path.to_string_lossy().into_owned();
    let unit_arg = format!("--unit={unit}");
    let workdir_arg = format!("WorkingDirectory={workdir}");
    // `systemd-run` 的前缀与 `systemctl` 同一套（`--user` 或无前缀 = system），
    // 用 `with_scope` 统一，避免这里再分一次叉。
    let args = with_scope(
        scope,
        &[
            // 独立单元：Core 重启不带走它。
            &unit_arg,
            // 失败/退出后 GC：否则同名单元下一次启动会撞 "already exists"。
            "--collect",
            "--description=echo-agent proxy egress (managed by echo-agent.proxy module)",
            "-p",
            "Restart=on-failure",
            "-p",
            "RestartSec=3",
            "-p",
            &workdir_arg,
            &binary_text,
            "-d",
            &workdir,
            "-f",
            &config_text,
        ],
    );
    systemd_run(&args)?;
    Ok(())
}

/// 只接受该 systemd 主进程拥有的本地监听。/proc/<pid>/net/tcp 是整个
/// 网络命名空间的表，必须再用 fd 的 socket inode 过滤，不能只看端口。
fn listeners(pid: u32) -> Option<std::collections::HashSet<u16>> {
    use std::{collections::HashSet, fs};
    let sockets: HashSet<_> = fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .flatten()
        .filter_map(|entry| fs::read_link(entry.path()).ok())
        .collect();
    let table = fs::read_to_string(format!("/proc/{pid}/net/tcp")).ok()?;
    let mut ports = HashSet::new();
    for line in table.lines().skip(1) {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields.len() < 10 || fields[3] != "0A" {
            continue;
        }
        let (ip, port) = fields[1].split_once(':')?;
        if matches!(ip, "0100007F" | "00000000")
            && sockets.contains(Path::new(&format!("socket:[{}]", fields[9])))
        {
            ports.insert(u16::from_str_radix(port, 16).ok()?);
        }
    }
    Some(ports)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Ports {
    pub mixed: u16,
    pub controller: u16,
}

/// 配置文件只用于定位控制口；已加载的 mixed-port 要问运行中的 mihomo。
pub(crate) fn probe(unit: &UnitState, controller: u16) -> Option<Ports> {
    if !unit.is_running() || unit.main_pid == 0 {
        return None;
    }
    let ports = listeners(unit.main_pid)?;
    if !ports.contains(&controller) {
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let response = client
        .get(format!("http://127.0.0.1:{controller}/configs"))
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let config: serde_json::Value = serde_json::from_str(&response.text().ok()?).ok()?;
    let mixed = u16::try_from(config.get("mixed-port")?.as_u64()?).ok()?;
    (mixed != controller && ports.contains(&mixed)).then_some(Ports { mixed, controller })
}

pub fn wait_ready(settings: &Settings, timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if probe(&state(settings), settings.controller_port)
            .is_some_and(|ports| ports.mixed == settings.mixed_port)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Err(format!(
        "无法确认控制口 {} 和代理端口 {} 已就绪",
        settings.controller_port, settings.mixed_port
    ))
}

/// 等代理组出现且有成员（provider 拉回来之后才有）。
///
/// 单独一步：`/version` 200 时 provider 通常还在拉订阅，此时切节点会 404。
pub fn wait_provider(settings: &Settings, group: &str, timeout: Duration) -> Result<usize, String> {
    let url = format!(
        "http://127.0.0.1:{}/proxies/{}",
        settings.controller_port,
        urlencode(group)
    );
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| format!("构造 HTTP 客户端失败：{error}"))?;
    let started = Instant::now();
    let mut last = String::from("未发起请求");
    while started.elapsed() < timeout {
        match client.get(&url).send() {
            Ok(response) if response.status().is_success() => {
                let text = response.text().unwrap_or_default();
                let members = serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .and_then(|value| value.get("all").and_then(|all| all.as_array()).map(|a| a.len()))
                    .unwrap_or(0);
                if members > 0 {
                    return Ok(members);
                }
                last = "代理组还没有成员（订阅仍在拉取）".into();
            }
            Ok(response) => last = format!("HTTP {}", response.status()),
            Err(error) => last = error.to_string(),
        }
        std::thread::sleep(Duration::from_millis(600));
    }
    Err(format!(
        "等待代理组 {group} 就绪超时（{}s）：{last}",
        timeout.as_secs()
    ))
}

/// 最小 URL 编码（组名含 emoji 与中文，直接拼进路径会 400）。
fn urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlencode_handles_cjk_and_slash() {
        assert_eq!(urlencode("ChatGPT"), "ChatGPT");
        assert_eq!(urlencode("a/b"), "a%2Fb");
        // 中文必须被编码（组名里有节点名时可读性更好，但也可能带中文）
        assert!(urlencode("美国").starts_with('%'));
    }

    fn test_settings() -> Settings {
        Settings {
            unit_name: "echo-agent-proxy-nonexistent-unit-for-test".into(),
            ..Settings::default()
        }
    }

    /// 单元不存在时读状态不能报错——它是最常见的状态（第一次启动前）。
    #[test]
    fn missing_unit_reads_as_empty_state() {
        let state = state(&test_settings());
        assert!(!state.is_running());
        assert_eq!(state.main_pid, 0);
    }

    /// 停一个不存在的单元是幂等的（启动流程会先 stop）。
    #[test]
    fn stopping_a_missing_unit_is_ok() {
        stop(&test_settings()).expect("停不存在的单元必须当成功");
    }

    // ── 作用域判定（2026-12）──────────────────────────────────────
    //
    // 真实事故：Core 以 **system** service 运行，而这里硬编码 `--user`，于是
    // 每个操作都报 `Failed to connect to bus: No medium found`——错误信息里
    // 完全看不出"作用域错了"。下面钉住判定顺序与显式覆盖。

    #[test]
    fn explicit_setting_wins_over_detection() {
        let settings = Settings {
            service_scope: "system".into(),
            ..Settings::default()
        };
        assert_eq!(Scope::resolve(&settings), Scope::System);

        let settings = Settings {
            service_scope: "user".into(),
            ..Settings::default()
        };
        assert_eq!(Scope::resolve(&settings), Scope::User);
    }

    /// 大小写与空白不该影响判定——面板里的输入框是字符串。
    #[test]
    fn explicit_setting_is_case_and_space_insensitive() {
        let settings = Settings {
            service_scope: "  SYSTEM ".into(),
            ..Settings::default()
        };
        assert_eq!(Scope::resolve(&settings), Scope::System);
    }

    /// `auto` 与无法识别的值都走探测，而不是报错：这只是托管开关，
    /// 不是安全边界，认不出就按环境猜。
    #[test]
    fn auto_and_unknown_fall_through_to_detection() {
        let detected = Scope::resolve(&Settings::default());
        for value in ["auto", "", "nonsense"] {
            let settings = Settings {
                service_scope: value.into(),
                ..Settings::default()
            };
            assert_eq!(
                Scope::resolve(&settings),
                detected,
                "「{value}」应回落到探测结果"
            );
        }
    }

    /// 作用域前缀只该加在 user 上：system 的 `systemctl stop x` 不能变成
    /// `systemctl --system stop x`（那个参数在某些版本上不被接受）。
    #[test]
    fn scope_prefix_shape() {
        assert_eq!(with_scope(Scope::System, &["stop", "u"]), vec!["stop", "u"]);
        assert_eq!(
            with_scope(Scope::User, &["stop", "u"]),
            vec!["--user", "stop", "u"]
        );
    }

    /// 接不上 bus 的错误必须被识别出来（要给它补一句"作用域选错了"）。
    #[test]
    fn bus_errors_are_recognized() {
        assert!(is_bus_error(
            "systemctl --user stop x 失败：Failed to connect to bus: No medium found"
        ));
        assert!(is_bus_error("systemctl 失败：Connection refused"));
        assert!(!is_bus_error("systemctl stop x 失败：Unit x.service not loaded"));
    }
}

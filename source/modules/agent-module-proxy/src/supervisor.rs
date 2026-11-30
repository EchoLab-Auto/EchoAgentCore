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

/// systemctl 调用的统一出口（超时 10s：manager 卡死时不能把命令泵一起拖住）。
fn systemctl(args: &[&str]) -> Result<String, String> {
    run("systemctl", args, Duration::from_secs(10))
}

/// systemd-run 调用（起 transient 单元，本身是快操作）。
fn systemd_run(args: &[&str]) -> Result<String, String> {
    run("systemd-run", args, Duration::from_secs(30))
}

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
pub fn state(unit: &str) -> UnitState {
    let Ok(text) = systemctl(&[
        "--user",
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
    ]) else {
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
pub fn stop(unit: &str) -> Result<(), String> {
    match systemctl(&["--user", "stop", unit]) {
        Ok(_) => Ok(()),
        // "Unit ... not loaded" 是正常状态（第一次启动前就是这个）。
        Err(error) if error.contains("not loaded") || error.contains("not found") => Ok(()),
        Err(error) => Err(error),
    }
}

/// 启动代理（幂等：先停旧的，再按当前设置起新的）。
///
/// 调用方负责在阻塞线程里跑它——里面既有下载又有等端口。
pub fn start(settings: &Settings, data_dir: &Path) -> Result<(), String> {
    let binary = super::binary::locate(settings, data_dir)?;
    let config_path = super::config_path(data_dir);
    if !config_path.exists() {
        return Err(format!(
            "配置文件不存在：{}（先点「同步订阅」生成它）",
            config_path.display()
        ));
    }
    let unit = settings.unit_name.trim();
    // 先停：同名单元正在跑时 `systemd-run --unit` 会报 already exists。
    stop(unit)?;

    let workdir = data_dir.to_string_lossy().into_owned();
    let binary_text = binary.to_string_lossy().into_owned();
    let config_text = config_path.to_string_lossy().into_owned();
    systemd_run(&[
        "--user",
        // 独立单元：Core 重启不带走它。
        &format!("--unit={unit}"),
        // 失败/退出后 GC：否则同名单元下一次启动会撞 "already exists"。
        "--collect",
        "--description=echo-agent proxy egress (managed by echo-agent.proxy module)",
        "-p",
        "Restart=on-failure",
        "-p",
        "RestartSec=3",
        "-p",
        &format!("WorkingDirectory={workdir}"),
        &binary_text,
        "-d",
        &workdir,
        "-f",
        &config_text,
    ])?;
    Ok(())
}

/// 等控制口可用（起进程之后）。
///
/// 判据是 `/version` 能回 200：端口在监听不等于配置已加载完（mihomo 先监听
/// 再拉 provider），而"配置加载完"才是 provider 能用的前提。
pub fn wait_ready(settings: &Settings, timeout: Duration) -> Result<(), String> {
    let url = format!(
        "http://127.0.0.1:{}/version",
        settings.controller_port
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|error| format!("构造 HTTP 客户端失败：{error}"))?;
    let started = Instant::now();
    let mut last = String::from("未发起请求");
    while started.elapsed() < timeout {
        match client.get(&url).send() {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => last = format!("HTTP {}", response.status()),
            Err(error) => last = error.to_string(),
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    Err(format!(
        "等待控制口 {} 就绪超时（{}s）：{last}",
        settings.controller_port,
        timeout.as_secs()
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

    /// 单元不存在时读状态不能报错——它是最常见的状态（第一次启动前）。
    #[test]
    fn missing_unit_reads_as_empty_state() {
        let state = state("echo-agent-proxy-nonexistent-unit-for-test");
        assert!(!state.is_running());
        assert_eq!(state.main_pid, 0);
    }

    /// 停一个不存在的单元是幂等的（启动流程会先 stop）。
    #[test]
    fn stopping_a_missing_unit_is_ok() {
        stop("echo-agent-proxy-nonexistent-unit-for-test")
            .expect("停不存在的单元必须当成功");
    }
}

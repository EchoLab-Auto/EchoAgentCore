//! 端到端：像**宿主那样**驱动模块二进制（帧协议 → 握手 → 调工具）。
//!
//! # 为什么这条测试不可替代
//!
//! 前面的单测证明"函数对"，`stdio_e2e` 证明"MCP 协议对"。这条证明的是第三件
//! 事：**这个二进制作为宿主的一个模块能不能被装上**——握手帧的形状、贡献的
//! `Custom` 载荷、`Invoke` 的寻址、结果在线上的编码。三者任何一处不对，前面
//! 两组测试都会全绿而真机全错。
//!
//! 复刻的是 `echo-module-host::stdio` 的帧格式（4 字节小端长度 + JSON 帧体），
//! 与 `serve_stdio` 对得上：这也是"独立产物"这个交付形态本身的验收条件。

use std::process::Stdio;
use std::time::Duration;

use echo_module_sdk::echo_module_api::{self, HostToModule, ModuleToHost};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

const PROTOCOL: &str = "echo-module";
const VERSION: u32 = 1;

/// 假 server 随 crate 一起放（`<crate>/test/`）：它只服务本 crate 的测试，
/// 放在仓根或别处会让 `cargo test -p agent-module-mcp` 依赖相对路径的层数。
fn fake_server() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test")
        .join("fake-server.mjs")
}

fn has_node() -> bool {
    which("node")
}

fn which(binary: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(binary);
                candidate.is_file()
            })
        })
        .unwrap_or(false)
}

/// 一个最小的"半个宿主"。
struct Host {
    child: Child,
}

impl Host {
    fn spawn() -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_agent-module-mcp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .expect("拉起模块二进制");
        Self { child }
    }

    async fn send(&mut self, message: &HostToModule) {
        let body = serde_json::to_vec(message).expect("帧体序列化");
        let stdin = self.child.stdin.as_mut().expect("stdin");
        stdin
            .write_all(&(body.len() as u32).to_le_bytes())
            .await
            .expect("写长度前缀");
        stdin.write_all(&body).await.expect("写帧体");
        stdin.flush().await.expect("flush");
    }

    /// 读一帧（带超时：模块卡住时给出可读的失败，而不是挂住 CI）。
    async fn recv(&mut self) -> ModuleToHost {
        let mut stdout = self.child.stdout.take().expect("stdout");
        let frame = tokio::time::timeout(Duration::from_secs(20), async {
            let mut len = [0u8; 4];
            stdout.read_exact(&mut len).await.expect("读长度前缀");
            let mut body = vec![0u8; u32::from_le_bytes(len) as usize];
            stdout.read_exact(&mut body).await.expect("读帧体");
            serde_json::from_slice::<ModuleToHost>(&body).expect("帧体解码")
        })
        .await;
        self.child.stdout = Some(stdout);
        frame.expect("20 秒内应有帧（模块卡住或崩溃）")
    }

    /// 读到 `Ready` 为止，返回过程中收集到的贡献列表。
    async fn handshake(&mut self, config: Value) -> Vec<Value> {
        self.send(&HostToModule::Hello(echo_module_api::Hello {
            protocol: PROTOCOL.to_string(),
            version: VERSION,
            module_id: "echo-agent.mcp".to_string(),
            config,
        }))
        .await;
        let mut contributions = Vec::new();
        loop {
            match self.recv().await {
                ModuleToHost::Welcome(_) => {}
                ModuleToHost::Register(register) => {
                    contributions = register
                        .contributions
                        .iter()
                        .filter_map(|item| serde_json::to_value(item).ok())
                        .collect();
                }
                ModuleToHost::Ready => return contributions,
                ModuleToHost::Log(record) => {
                    eprintln!("[module] {:?}", record);
                }
                other => panic!("握手阶段出现意外帧：{other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn module_handshake_registers_tools_from_a_real_server() {
    if !has_node() {
        eprintln!("跳过：环境里没有 node");
        return;
    }
    let mut host = Host::spawn();
    let contributions = host
        .handshake(json!({
            "data_dir": std::env::temp_dir().join(format!("echo-mcp-host-{}", std::process::id())).to_string_lossy(),
            "startup_budget_ms": 4000,
            "servers": [{
                "name": "fake",
                "command": "node",
                "args": [fake_server().to_string_lossy()],
                "call_timeout_secs": 10
            }]
        }))
        .await;

    // 1) 工具真的注册上来了，且名字是映射后的形状。
    let names: Vec<&str> = contributions
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .collect();
    assert!(
        names.contains(&"mcp__fake__echo"),
        "应有映射后的工具名，实际：{names:?}"
    );
    assert!(names.contains(&"mcp__fake__fail"), "实际：{names:?}");

    // 2) 载荷形状是宿主 `ToolContribution` 认的那一套：`package` / `module`
    //    都是归属模块（默认本模块 `echo-agent.mcp`——MCP 工具没有自己的包），
    //    超时按 server 声明（宿主的外圈守卫据此放宽）。
    let echo = contributions
        .iter()
        .find(|item| item.get("name").and_then(Value::as_str) == Some("mcp__fake__echo"))
        .expect("echo 工具");
    let payload = echo.get("payload").expect("payload");
    // 2026-12 能力统一：载荷是能力数组，不再是"一个平面对象 = 一个工具"。
    let decls = echo_defs::capability::decode(payload).expect("载荷必须是能力数组");
    assert_eq!(decls.len(), 1);
    let decl = decls[0].as_tool().expect("必须是工具声明");
    assert_eq!(decl.package.as_deref(), Some("echo-agent.mcp"));
    assert_eq!(decl.module.as_deref(), Some("echo-agent.mcp"));
    assert_eq!(decl.timeout_hint_secs, Some(10));
    assert!(
        decl.description.contains("MCP server「fake」"),
        "描述里必须标出来源：{decl:?}"
    );
    assert_eq!(decl.parameters["required"][0], "text");

    // 3) Invoke 真的打到 server 并回结果。
    host.send(&HostToModule::Invoke(echo_module_api::Invoke {
        call_id: "c1".to_string(),
        contribution: "mcp__fake__echo".to_string(),
        ctx: Default::default(),
        payload: json!({"text": "你好"}),
    }))
    .await;
    loop {
        match host.recv().await {
            ModuleToHost::InvokeResult(result) => {
                assert_eq!(result.call_id, "c1");
                match result.outcome {
                    echo_module_api::InvokeOutcome::Ok { text, .. } => {
                        assert_eq!(text, "echo: 你好");
                    }
                    other => panic!("应为成功，实际 {other:?}"),
                }
                break;
            }
            ModuleToHost::Log(_) => {}
            other => panic!("等结果时出现意外帧：{other:?}"),
        }
    }
}

/// 不存在的 server 不该让握手失败：那个 server 的工具缺席，其余照常。
///
/// 这条守的是"装了一个起不来的 server，别把整个模块拖死"——宿主看到的应该是
/// "少几个工具"，而不是"这个模块启动失败"。
#[tokio::test]
async fn broken_server_does_not_break_the_handshake() {
    let mut host = Host::spawn();
    let contributions = host
        .handshake(json!({
            "data_dir": std::env::temp_dir().join(format!("echo-mcp-broken-{}", std::process::id())).to_string_lossy(),
            "startup_budget_ms": 800,
            "servers": [{
                "name": "broken",
                "command": "/nonexistent/mcp-server-xyz",
                "args": []
            }]
        }))
        .await;
    // 没有任何**工具**贡献（只有一个 server，而它起不来）。面板管理命令
    // （`Contribution::Command`）恒在，不算工具。
    let tools: Vec<&Value> = contributions
        .iter()
        .filter(|item| item.get("kind").and_then(Value::as_str) == Some("custom"))
        .collect();
    assert!(tools.is_empty(), "起不来的 server 不该贡献工具：{tools:?}");
    assert!(
        contributions
            .iter()
            .any(
                |item| item.get("kind").and_then(Value::as_str) == Some("command")
                    && item.get("name").and_then(Value::as_str) == Some("mcp.servers")
            ),
        "面板管理命令应当注册：{contributions:?}"
    );
}

/// 面板管理命令的端到端路径：`mcp.servers` 读清单+状态、`mcp.servers.set`
/// 校验后经宿主 `config` 服务写覆盖层、`mcp.servers.reset` 清覆盖层。
///
/// 这条测试复刻的是面板走 `InvokeModuleOp` 的全部线上形状：`Invoke`（贡献名 =
/// 方法名）→ `InvokeResult.result`（case 里传的结构化数据）。
#[tokio::test]
async fn admin_commands_round_trip_through_invoke() {
    let mut host = Host::spawn();
    let data_dir = std::env::temp_dir().join(format!(
        "echo-mcp-admin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let contributions = host
        .handshake(json!({
            "data_dir": data_dir.to_string_lossy(),
            "startup_budget_ms": 300,
            "servers": [{
                "name": "off",
                "command": "/nonexistent/mcp-off",
                "enabled": false
            }, {
                "name": "broken",
                "command": "/nonexistent/mcp-broken",
                "call_timeout_secs": 5
            }]
        }))
        .await;
    assert!(contributions.iter().any(|item| {
        item.get("kind").and_then(Value::as_str) == Some("command")
            && item.get("name").and_then(Value::as_str) == Some("mcp.servers.set")
    }));

    // ① `mcp.servers`：返回两条配置 + override 标志（宿主 config.get 回「无覆盖」）。
    let listed = invoke_admin(&mut host, "mcp.servers", json!({})).await;
    assert_eq!(listed.get("override"), Some(&Value::Bool(false)));
    let servers = listed
        .get("servers")
        .and_then(Value::as_array)
        .expect("servers 数组");
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].get("name").and_then(Value::as_str), Some("off"));
    assert_eq!(servers[0].get("enabled"), Some(&Value::Bool(false)));
    assert!(
        servers[0]
            .get("status")
            .map(Value::is_null)
            .unwrap_or(false),
        "停用的 server 没有状态"
    );
    assert_eq!(
        servers[1].get("name").and_then(Value::as_str),
        Some("broken")
    );

    // ② `mcp.servers.set`：非法（重名）在落盘前就被拒 —— 错误码 mcp_bad_config。
    let rejected = invoke_admin(
        &mut host,
        "mcp.servers.set",
        json!({"servers": [
            {"name": "a", "command": "x"},
            {"name": "a", "command": "y"}
        ]}),
    )
    .await;
    assert!(rejected.get("error").is_some(), "重名必须报错：{rejected}");

    // ③ 合法清单：模块发 HostCall `config.set`，把含缺省值的完整形状写进覆盖层。
    let saved = invoke_admin(
        &mut host,
        "mcp.servers.set",
        json!({"servers": [{"name": "fs", "command": "npx", "args": ["-y", "pkg"]}]}),
    )
    .await;
    assert_eq!(saved.get("saved"), Some(&Value::Bool(true)), "{saved}");
    let written = LAST_CONFIG_SET.with(|cell| cell.borrow().clone());
    let servers = written
        .as_ref()
        .and_then(|payload| payload.pointer("/values/servers"))
        .and_then(Value::as_array)
        .expect("config.set 必须带 values.servers");
    assert_eq!(servers[0].get("name").and_then(Value::as_str), Some("fs"));
    assert_eq!(
        servers[0].get("transport").and_then(Value::as_str),
        Some("stdio")
    );
    assert_eq!(
        servers[0].get("call_timeout_secs").and_then(Value::as_u64),
        Some(120)
    );

    // ④ `mcp.servers.reset`：走宿主 config.reset。
    let cleared = invoke_admin(&mut host, "mcp.servers.reset", json!({})).await;
    assert_eq!(
        cleared.get("cleared"),
        Some(&Value::Bool(true)),
        "{cleared}"
    );
}

thread_local! {
    /// 最近一次 `config.set` 的 HostCall 载荷（替身宿主记录，断言用）。
    static LAST_CONFIG_SET: std::cell::RefCell<Option<Value>> = const { std::cell::RefCell::new(None) };
}

/// 调一条管理命令；期间替身宿主自动应答模块发出的 `HostCall`（`config`
/// 服务的 get/set/reset）。返回 `InvokeResult.result`，或 `{"error": message}`。
async fn invoke_admin(host: &mut Host, method: &str, payload: Value) -> Value {
    host.send(&HostToModule::Invoke(echo_module_api::Invoke {
        call_id: format!("admin-{method}"),
        contribution: method.to_string(),
        ctx: Default::default(),
        payload,
    }))
    .await;
    loop {
        match host.recv().await {
            ModuleToHost::Log(_) => {}
            ModuleToHost::HostCall(call) => {
                let result = answer_config_call(&call);
                host.send(&HostToModule::HostCallResult(
                    echo_module_api::HostCallResult {
                        call_id: call.call_id,
                        outcome: echo_module_api::HostCallOutcome::Ok { result },
                    },
                ))
                .await;
            }
            ModuleToHost::InvokeResult(result) => match result.outcome {
                echo_module_api::InvokeOutcome::Ok { result, .. } => return result,
                echo_module_api::InvokeOutcome::Error { code, message } => {
                    return json!({"error": format!("{code}: {message}")})
                }
            },
            other => panic!("等管理命令回执时出现意外帧：{other:?}"),
        }
    }
}

/// 替身宿主的 `config` 服务：get 返回 `{"config": {}, "overrides": {}}`（无覆盖），
/// set / reset 记一下并回成功。
fn answer_config_call(call: &echo_module_api::HostCall) -> Value {
    assert_eq!(call.service, "config", "只应调 config 服务：{call:?}");
    match call.method.as_str() {
        "get" => json!({"config": {}, "overrides": {}}),
        "set" => {
            LAST_CONFIG_SET.with(|cell| *cell.borrow_mut() = Some(call.payload.clone()));
            json!({"saved": true, "restart_required": true})
        }
        "reset" => {
            LAST_CONFIG_SET.with(|cell| *cell.borrow_mut() = None);
            json!({"cleared": true, "restart_required": true})
        }
        other => json!({"error": format!("unexpected config method {other}")}),
    }
}

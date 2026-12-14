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
        let mut stdin = self.child.stdin.as_mut().expect("stdin");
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

    // 2) 载荷形状是宿主 `ToolContribution` 认的那一套：包标签按 server 分组，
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
    assert_eq!(decl.package.as_deref(), Some("mcp:fake"));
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
    // 没有任何工具贡献（只有一个 server，而它起不来）。
    assert!(
        contributions.is_empty(),
        "起不来的 server 不该贡献工具：{contributions:?}"
    );
}

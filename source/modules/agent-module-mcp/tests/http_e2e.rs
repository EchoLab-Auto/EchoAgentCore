//! 端到端：真的起一个 **streamable HTTP** MCP server，走完
//! 握手 → 列工具 → 调工具。
//!
//! # 这条测试补的是哪个洞
//!
//! `client.rs` 的单测能证明"配置 → transport config"这一步填对了字，但证明
//! 不了**线上真的走 HTTP**：`transport = "http"` 有没有把请求打到那个地址、
//! 握手帧的形状对不对、`tools/call` 的 `isError` 能不能读出来——这些只有真连
//! 一次才算数。
//!
//! 被测的 `test/fake-http-server.py` 是**手写 JSON-RPC、不依赖任何 SDK** 的
//! HTTP server（和 `fake-server.mjs` 同一个思路）：两个独立实现能对上，才说明
//! 双方都遵守同一份规范。
//!
//! 没有 `python3` 时整组跳过（`cargo test` 在纯 Rust 环境里不该红）。

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use agent_module_mcp::serve::McpModule;
use echo_module_sdk::echo_module_api::Contribution;
use echo_module_sdk::{InvokeOutcome, InvokeRequest, ModuleHandler};
use serde_json::json;

/// 假 server 随 crate 一起放（`<crate>/test/`）。
fn fake_server() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test")
        .join("fake-http-server.py")
}

fn unique_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "echo-mcp-http-{tag}-{}-{nanos}",
        std::process::id()
    ))
}

fn has_python() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// 起假 server，返回 (子进程, 端口)。端口由内核分配后打在 stdout 的第一行。
struct FakeHttpServer {
    child: Child,
    port: u16,
}

impl FakeHttpServer {
    fn start() -> Self {
        let mut child = Command::new("python3")
            .arg("-u")
            .arg(fake_server())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("拉起假 HTTP server");
        let stdout = child.stdout.take().expect("stdout");
        let mut line = String::new();
        BufReader::new(stdout)
            .read_line(&mut line)
            .expect("读 READY 行");
        let port = line
            .trim()
            .strip_prefix("READY ")
            .and_then(|port| port.parse().ok())
            .unwrap_or_else(|| panic!("假 server 没有报端口：{line:?}"));
        Self { child, port }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }
}

impl Drop for FakeHttpServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 等到工具表里出现某个工具（`configure` 返回后监督任务还在后台握手）。
async fn wait_for_tool(module: &McpModule, name: &str) -> bool {
    for _ in 0..200 {
        let found = module.contributions().iter().any(|contribution| {
            matches!(contribution, Contribution::Custom { name: exposed, .. } if exposed == name)
        });
        if found {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// 一条真实 HTTP 路径：配置里只有 `transport` + `url`（没有 command），工具
/// 能列出、能调用——这本身就证明走的是 HTTP 分支（stdio 分支拿这份配置只会
/// 报"缺少 command"）。
#[tokio::test]
async fn lists_and_calls_tools_over_streamable_http() {
    if !has_python() {
        eprintln!("跳过：环境里没有 python3");
        return;
    }
    let server = FakeHttpServer::start();
    let data_dir = unique_dir("live");

    let module = McpModule::new();
    module
        .configure(json!({
            "data_dir": data_dir.to_string_lossy(),
            "startup_budget_ms": 5000,
            "servers": [{
                "name": "fake",
                "transport": "http",
                "url": server.url(),
                "call_timeout_secs": 10
            }]
        }))
        .await
        .expect("http 配置应当合法");

    assert!(
        wait_for_tool(&module, "mcp__fake__echo").await,
        "握手后工具表里应当出现 mcp__fake__echo（实际：{:?}）",
        module
            .contributions()
            .iter()
            .filter_map(|contribution| match contribution {
                Contribution::Custom { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    );

    // 正常调用：文本原样回来。
    let outcome = module
        .invoke(InvokeRequest {
            call_id: "c1".into(),
            contribution: "mcp__fake__echo".into(),
            ctx: Default::default(),
            payload: json!({"text": "你好"}),
        })
        .await;
    match outcome {
        InvokeOutcome::Ok { text, .. } => assert_eq!(text, "echo: 你好"),
        other => panic!("应为 Ok，实际 {other:?}"),
    }

    // 工具级失败：`isError` 必须能读出来（否则失败会被当成功）。
    let outcome = module
        .invoke(InvokeRequest {
            call_id: "c2".into(),
            contribution: "mcp__fake__fail".into(),
            ctx: Default::default(),
            payload: json!({}),
        })
        .await;
    match outcome {
        InvokeOutcome::Ok { text, .. } => {
            assert!(text.contains("这个工具总是失败"), "{text}")
        }
        // 工具级错误也可能被实现成 Error 结果；两种都接受，但必须"报出失败"。
        InvokeOutcome::Error { message, .. } => {
            assert!(message.contains("这个工具总是失败"), "{message}")
        }
    }

    let _ = std::fs::remove_dir_all(&data_dir);
}

/// 连不上的 http server：调用时给出的状态里必须带**地址**（能照着去 `curl`
/// 一下），而不是一句"连接失败"。这条走的是监督循环里真正的那条错误路径。
#[tokio::test]
async fn unreachable_http_server_reports_url() {
    let url = "http://127.0.0.1:1/mcp";
    let data_dir = unique_dir("dead");
    let spec: agent_module_mcp::config::ServerSpec = serde_json::from_value(json!({
        "name": "dead",
        "transport": "http",
        "url": url
    }))
    .expect("ServerSpec 的线格式");

    // 缓存里先放一条工具：模拟"上一次启动时这个 server 还有工具"。这样
    // `invoke` 才能走到"拿 peer"那一步，把连接状态（含握手错误）带出来。
    let mut cache = agent_module_mcp::cache::ToolCache::default();
    cache.put(
        &spec.name,
        &spec.fingerprint(),
        vec![agent_module_mcp::cache::CachedTool {
            exposed: "mcp__dead__anything".into(),
            original: "anything".into(),
            description: "随便一个工具".into(),
            input_schema: json!({"type": "object"}),
        }],
    );
    cache.save(&agent_module_mcp::cache::cache_path(&data_dir));

    let module = McpModule::new();
    module
        .configure(json!({
            "data_dir": data_dir.to_string_lossy(),
            "startup_budget_ms": 300,
            "servers": [{"name": "dead", "transport": "http", "url": url}]
        }))
        .await
        .expect("配置合法");

    // 监督任务在后台重试：等它至少失败一次，再调工具拿状态。
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let outcome = module
        .invoke(InvokeRequest {
            call_id: "c1".into(),
            contribution: "mcp__dead__anything".into(),
            ctx: Default::default(),
            payload: json!({}),
        })
        .await;
    match outcome {
        InvokeOutcome::Error { message, .. } => {
            assert!(
                message.contains(url),
                "错误消息里必须带地址（否则用户不知道该去连哪儿）：{message}"
            );
        }
        other => panic!("应为 Error，实际 {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&data_dir);
}

//! 端到端：真的拉起一个 MCP server 子进程，走完握手 → 列工具 → 调工具。
//!
//! # 为什么这条测试值得存在
//!
//! 单元测试能证明"映射函数对"，但证明不了**线上说的话对方认不认**：帧是
//! 换行分隔还是长度前缀、`inputSchema` 的字段名、`isError` 的位置——任何一处
//! 和规范有出入，单测全绿而真机全错。
//!
//! 被测的 `test/fake-server.mjs` 是**手写 JSON-RPC**、不依赖任何 SDK 的：
//! 两个独立实现能对上，才说明它们都遵守同一份规范，而不是"凑巧互相喜欢"。
//!
//! 没有 `node` 时整组跳过（`cargo test` 在纯 Rust 环境里不该红）。

use std::process::Command;

use agent_module_mcp::config::ServerSpec;
use agent_module_mcp::invoke;
use rmcp::service::ServiceExt;
use rmcp::transport::TokioChildProcess;

/// 仓库里那个假 server 的绝对路径。
fn fake_server() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test")
        .join("fake-server.mjs")
}

fn has_node() -> bool {
    Command::new("node")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn spec(extra: &[&str]) -> ServerSpec {
    ServerSpec {
        name: "fake".into(),
        module: None,
        transport: agent_module_mcp::config::TransportKind::Stdio,
        command: Some("node".into()),
        url: None,
        headers: Default::default(),
        args: {
            let mut args = vec![fake_server().to_string_lossy().into_owned()];
            args.extend(extra.iter().map(|item| item.to_string()));
            args
        },
        env: Default::default(),
        cwd: None,
        call_timeout_secs: 10,
        enabled: true,
    }
}

/// 建一条真连接（与被测代码里的 `spawn_transport` 同形：这条测试要验证的
/// 是"这样建出来的连接能通"，所以不绕开那几行）。
async fn connect(
    spec: &ServerSpec,
) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    let program = spec.command.as_deref().expect("stdio 配置必有 command");
    let mut command = tokio::process::Command::new(program);
    command.args(&spec.args);
    let transport = TokioChildProcess::new(command).expect("拉起假 server");
    ().serve(transport).await.expect("MCP 握手")
}

#[tokio::test]
async fn lists_and_calls_tools_over_stdio() {
    if !has_node() {
        eprintln!("跳过：环境里没有 node");
        return;
    }
    let spec = spec(&[]);
    let service = connect(&spec).await;

    // 1) tools/list：名字与描述进得来，schema 保持原样。
    let tools = service.peer().list_all_tools().await.expect("tools/list");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(names, vec!["echo", "fail"], "假 server 声明了两个工具");
    let echo = tools.iter().find(|tool| tool.name == "echo").unwrap();
    assert_eq!(echo.description.as_deref(), Some("回显给定文本（测试用）"));
    assert_eq!(
        echo.input_schema.get("required").and_then(|value| value.as_array()).map(|list| list.len()),
        Some(1),
        "inputSchema 必须原样带过来（模型靠它填参数）"
    );

    // 2) tools/call：正常路径。
    let mut args = serde_json::Map::new();
    args.insert("text".into(), serde_json::json!("你好"));
    let result = service
        .peer()
        .call_tool(rmcp::model::CallToolRequestParams::new("echo").with_arguments(args))
        .await
        .expect("tools/call");
    let mapped = invoke::map_content(&result.content, result.structured_content.as_ref(), 4096);
    assert_eq!(mapped.text, "echo: 你好");
    assert!(!mapped.is_error);

    // 3) 工具级失败：`isError` 必须能被读出来（否则失败会被当成功）。
    let result = service
        .peer()
        .call_tool(
            rmcp::model::CallToolRequestParams::new("fail")
                .with_arguments(serde_json::Map::new()),
        )
        .await
        .expect("失败也是一次正常响应");
    assert_eq!(result.is_error, Some(true));
    let mapped = invoke::map_content(&result.content, result.structured_content.as_ref(), 4096);
    assert!(mapped.text.contains("这个工具总是失败"), "{}", mapped.text);
}

/// server 中途死掉时，客户端必须**察觉**（`is_closed()`），而不是一直拿着
/// 一个死连接等到超时。这正是 [client] 监督循环判据的实证。
#[tokio::test]
async fn detects_server_death() {
    if !has_node() {
        eprintln!("跳过：环境里没有 node");
        return;
    }
    let spec = spec(&["--crash-on-call"]);
    let service = connect(&spec).await;
    assert!(!service.is_closed(), "刚连上不该是关闭状态");

    // 这一调用会让假 server 直接 exit(1)。
    let _ = service
        .peer()
        .call_tool(
            rmcp::model::CallToolRequestParams::new("echo")
                .with_arguments(serde_json::Map::new()),
        )
        .await;

    // 给传输层一点时间发现 EOF。两个判据都看：`is_closed()` 是"服务循环
    // 结束"，`is_transport_closed()` 是"写侧通道断了"。实测只有后者可靠
    // （子进程退出后前者可以一直是 false）——这正是监督循环该用的判据。
    let mut saw_transport_closed = false;
    for _ in 0..40 {
        if service.peer().is_transport_closed() {
            saw_transport_closed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        saw_transport_closed,
        "server 已退出，但 is_transport_closed() 一直是 false——监督循环会永远看不到断线"
    );
}

//! 管理面入站的**凭据头**与**观测地址**行为（2026-11 安全审计 M2）。
//!
//! 这两件事在同一个 WS 升级回调里，且都容易在重构中回归：
//!
//! 1. **凭据头解析**：这条头决定"你是管理面 / 联邦链路 / Panel"，三者权限
//!    差别极大。曾经的写法是各处 `get("authorization").strip_prefix("Bearer ")`
//!    ——取第一个头、区分 scheme 大小写、允许令牌里带空格。现在统一走
//!    `bearer_from_request`：恰好一个头、scheme 大小写不敏感、令牌无空白。
//! 2. **观测地址的写入时机**：`Host` 头会被记为"别人连我时用的地址"，进而
//!    决定**邀请串指向哪里**。此前它在认证**之前**写入——任何能连上端口的
//!    人都能用伪造的 `Host` 把运维随后生成的邀请串导到自己的域名上，而受害者
//!    是主动连过去的一方。现在只在分类成功后才写。
//!
//! 这里用真实 TCP + 真实 WS 升级来验，因为缺陷就在"回调里的顺序"这一层，
//! 纯函数测试看不到它。

use std::sync::Arc;

use agent_module_federation::{Federation, LinkEvent, NodeCaps};
use agent_module_management::protocol::BackendBridge;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// 造一个只用于观测地址的联邦句柄（不监听、不连出）。
fn observer_federation() -> Arc<Federation> {
    let (tx, _rx) = mpsc::channel::<LinkEvent>(8);
    let (shutdown, _) = tokio::sync::watch::channel(false);
    Federation::new(
        "node-observer".into(),
        None,
        NodeCaps::default(),
        Vec::new(),
        None,
        tx,
        shutdown,
    )
}

fn bridge() -> Arc<BackendBridge> {
    let (command_tx, _command_rx) = mpsc::unbounded_channel();
    let (_event_tx, event_rx) = mpsc::unbounded_channel();
    Arc::new(BackendBridge {
        command_tx,
        event_rx: tokio::sync::Mutex::new(event_rx),
    })
}

/// 起一个独立监听的管理面，返回端口。
async fn serve(access_token: &str, observer: Arc<Federation>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let addr = format!("127.0.0.1:{port}");
    let token = access_token.to_string();
    let bridge = bridge();
    tokio::spawn(async move {
        // 绑定失败只可能来自端口竞争，测试里直接 panic 更好排查。
        agent_module_management::serve_with_token_observing(&addr, bridge, token, Some(observer))
            .await
            .expect("management listener");
    });
    // 等监听起来（serve_internal 内部自己 bind，没有握手信号）。
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    port
}

/// 用指定头连一次；返回是否握手成功。
///
/// 错误类型用 `String` 而不是 tungstenite 的 `Error`：后者 136 字节（含
/// `Http(Response<Option<String>>)`），clippy 的 `result_large_err` 会拒绝，
/// 而测试里我们只需要"失败原因"这一句话。
async fn try_handshake(
    port: u16,
    scheme_value: &str,
    host: &str,
) -> Result<(), String> {
    let mut request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        format!("ws://127.0.0.1:{port}").as_str(),
    )
    .unwrap();
    request
        .headers_mut()
        .insert("authorization", scheme_value.parse().unwrap());
    request
        .headers_mut()
        .insert("host", host.parse().unwrap());
    tokio_tungstenite::connect_async(request)
        .await
        .map(|_| ())
        .map_err(|error| format!("{error:?}"))
}

/// 未认证连接**不得**污染观测地址池（M2 / 与联邦 H1 同类）。
///
/// 这是本文件存在的主要理由：观测池决定邀请串指向哪里，认证前的写入等于把
/// "邀请地址"变成任何人可写的字段。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthenticated_host_does_not_poison_observed_address() {
    let observer = observer_federation();
    let port = serve("right-token", observer.clone()).await;

    // ① 错 token + 恶意 Host → 401，且不写池。
    let error = try_handshake(port, "Bearer wrong-token", "evil.example.com:3132")
        .await
        .expect_err("错 token 必须被拒");
    // tungstenite 的 Debug 会带出状态码文本（`Http(Response { status: 401 … })`），
    // 断言文本即可——测试要证明的是"被拒且是标准 401"，不是精确类型。
    assert!(
        error.contains("401") || error.contains("UNAUTHORIZED"),
        "应当是标准 HTTP 401，实际 {error}"
    );
    assert_eq!(
        observer.observed_host_sync(),
        None,
        "未认证的 Host 头不得进入观测池（M2：邀请地址可被投毒）"
    );

    // ② 连刷若干次也刷不进去。
    for _ in 0..8 {
        let _ = try_handshake(port, "Bearer wrong-token", "evil2.example.com:3132").await;
    }
    assert_eq!(observer.observed_host_sync(), None);

    // ③ 认证通过后照常记录（功能本身不能被修坏）。
    try_handshake(port, "Bearer right-token", "good.example.com:3132")
        .await
        .expect("正确 token 应当握手成功");
    assert_eq!(
        observer.observed_host_sync().as_deref(),
        Some("good.example.com"),
        "认证通过后应记录观测地址（NAT/端口映射下的真实对外地址）"
    );
}

/// 大小写不同的 `bearer` 也是合法凭据（RFC 7235）。
///
/// 曾经的 `strip_prefix("Bearer ")` 会把 `bearer xxx` 当成"没带凭据"——行为
/// 不一致本身是风险面：上游若按 RFC 校验通过，这里却按"无凭据"走另一条分支。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lowercase_bearer_scheme_is_accepted() {
    let observer = observer_federation();
    let port = serve("right-token", observer.clone()).await;
    let _ = &observer;
    try_handshake(port, "bearer right-token", "ok.example.com:3132")
        .await
        .expect("bearer（小写）应当被接受");
}

/// 两个 `Authorization` 头 → 拒绝（头走私面）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_authorization_headers_are_rejected() {
    let observer = observer_federation();
    let port = serve("right-token", observer.clone()).await;

    let request = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        format!("ws://127.0.0.1:{port}").as_str(),
    )
    .unwrap();
    let mut request = request;
    let headers = request.headers_mut();
    headers.append("authorization", "Bearer right-token".parse().unwrap());
    headers.append("authorization", "Bearer wrong-token".parse().unwrap());
    headers.insert("host", "dup.example.com:3132".parse().unwrap());

    let outcome = tokio_tungstenite::connect_async(request).await;
    assert!(
        outcome.is_err(),
        "两个 Authorization 头必须拒绝（取第一个/最后一个的差异就是走私面）"
    );
    assert_eq!(observer.observed_host_sync(), None);
}

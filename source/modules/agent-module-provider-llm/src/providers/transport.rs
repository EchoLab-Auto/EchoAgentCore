//! 三个协议客户端共用的 HTTP 传输层：超时口径与**连接阶段重试**。
//!
//! ## 为什么单独一层（2026-11 事故）
//!
//! 现场：`model request failed: HTTP 请求失败: error sending request for url
//! (https://api.deepseek.com/anthropic/v1/messages)`，耗时精确落在 10008–10022ms。
//! 那一刻 curl 连打 30 次全部成功，DeepSeek 侧也没有 429 —— 也就是说请求
//! **根本没到应用层**：10 秒的 `connect_timeout` 被本机链路的抖动吃掉了
//! （实测同机有线网卡首次请求卡满 10.0027s 后失败，第二次起 130ms）。
//!
//! 三处一起改，缺一条都还是同样的表象：
//!
//! 1. **连接超时放宽到 25s** —— 10s 对"Wi-Fi 抖动一次"太紧；
//! 2. **连接阶段失败自动重试一次** —— 这类抖动重试一次基本就过；`chat`
//!    与 `chat_stream` 的握手都发生在**还没读到任何字节**时，重发安全；
//! 3. **错误消息带上 source 链** —— reqwest 的 `Display` 只有
//!    `error sending request for url (...)`，看不出失败在 DNS / TCP / TLS
//!    哪一跳，下次出问题仍然只能靠猜。
//!
//! ## 为什么可以只看 `is_timeout()`
//!
//! 客户端**不设总超时**（思考模式 + 大 completion 预算下一次响应可以合法跑
//! 好几分钟），所以 `reqwest::Error::is_timeout()` 只能来自 `connect_timeout`
//! ——连接从未建立，重发不会造成重复计费。这也是本模块不重试 `is_body` /
//! `is_decode` / `is_status` 的原因：那几种发生时上游可能已经处理了请求。

use std::time::Duration;

use echo_defs::llm::LlmError;

/// 连接建立超时（2026-11：10s → 25s，见模块文档）。
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);

/// 读空闲超时（2026-10 巡检 P1）：上游连接建立后慢速滴流（每秒 1 字节）
/// 可以挂住 turn 数小时——connect_timeout 管不到已建立的连接。只杀
/// "无字节流动"：send 等首字节 / text 读体各自的空闲窗口；总时长仍
/// 不设限（合法长响应不受误伤）。
pub(super) const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 连接阶段失败的重试次数（不含首次尝试）。
const TRANSPORT_RETRIES: usize = 1;

/// 每次重试前的等待（抖动是毫秒级的，不需要长退避）。
const TRANSPORT_BACKOFF_MS: [u64; 1] = [600];

/// provider 出站客户端该走哪条路。
///
/// 这是 `ProxyMode` 在**传输层**的投影：三态必须落到三个不同的客户端构造，
/// 而不是压成一个 `Option<&str>`——因为 `None` 有两种相反的含义：
///
/// - "没配代理" → 该跟随环境变量（`HTTPS_PROXY` 等），与历史行为一致；
/// - "明确不要代理" → 必须**关掉**环境变量探测，否则设了直连仍在绕。
///
/// 压成 `Option` 就必然丢掉其中一种，而丢掉哪一种都会在某个部署上错。
#[derive(Debug, Clone, Copy)]
pub enum ChannelProxy<'a> {
    /// 跟随 reqwest 默认行为（读环境变量）。"没配"时的正确语义。
    Environment,
    /// 经指定代理 URL。
    Url(&'a str),
    /// 显式直连：连环境变量代理也不看。
    Direct,
}

/// 代理三态 → [`ChannelProxy`]（`create_provider` 与列表请求共用同一口径）。
///
/// `channel_requires_proxy` 是 `Auto` 的事实来源（目前只有 ChatGPT 订阅通道
/// 为 true）；`url` 是代理模块当前报告的地址（`None` = 没装 / 没运行）。
///
/// 为什么独立成函数：这条判定此前写在 `create_provider_with` 里，而"列模型"
/// 也需要它。两处各写一遍，迟早有一处忘改——那会让列表请求走一条与聊天不同
/// 的网络路径，表现为"聊天正常、刷新模型超时"。
pub fn choice(
    proxy_mode: echo_defs::proxy::ProxyMode,
    channel_requires_proxy: bool,
    url: Option<&str>,
) -> ChannelProxy<'_> {
    match (proxy_mode.uses_proxy(channel_requires_proxy), url) {
        // 明确不要代理：连环境变量也抑制（否则 `HTTPS_PROXY` 会把它绕回去）。
        (false, _) => ChannelProxy::Direct,
        // 要走代理且知道地址。
        (true, Some(url)) => ChannelProxy::Url(url),
        // 要走但不知道地址（代理模块没装 / 没运行）→ 跟随环境变量。
        (true, None) => ChannelProxy::Environment,
    }
}

/// 造一个统一口径的客户端（跟随环境变量，与引入代理开关之前一致）。
///
/// 不设总超时（见模块文档）；`connect_timeout` 之外只留 reqwest 的默认值。
pub(super) fn client() -> reqwest::Client {
    client_with(ChannelProxy::Environment)
}

/// 按三态选择造客户端。
pub fn client_with(choice: ChannelProxy<'_>) -> reqwest::Client {
    let builder = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT);
    let builder = match choice {
        ChannelProxy::Environment => builder,
        ChannelProxy::Direct => builder.no_proxy(),
        ChannelProxy::Url(url) => match reqwest::Proxy::all(url) {
            Ok(proxy) => builder.proxy(proxy),
            Err(error) => {
                // 代理地址写错时**不能静默直连**：那会让"我以为走了代理"
                // 变成"其实直连"，而这个通道可能因此完全不通。宁可让它
                // 按直连失败并大声记录，也不要静默走另一条路。
                tracing::warn!(%url, %error, "代理地址无效，回落直连（请检查代理设置）");
                builder.no_proxy()
            }
        },
    };
    match builder.build() {
        Ok(client) => client,
        Err(error) => {
            // 极不可能发生。回落客户端**没有任何超时**，所以要把原因说出来，
            // 否则"为什么挂住了"会被归咎于上游。
            tracing::warn!(%error, "reqwest builder failed, using client without timeouts");
            reqwest::Client::new()
        }
    }
}

/// 发一次请求：读空闲超时 + 连接阶段失败重试一次。
///
/// 接收 `build` 而不是 `RequestBuilder`：重发必须能重建请求（`RequestBuilder`
/// 在 `send()` 时被消费）。
pub(super) async fn send_with_retry<F>(build: F) -> Result<reqwest::Response, LlmError>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut attempt = 0usize;
    loop {
        match tokio::time::timeout(READ_IDLE_TIMEOUT, build().send()).await {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(error)) => {
                let detail = describe(&error);
                if attempt < TRANSPORT_RETRIES && retryable(&error) {
                    let backoff = TRANSPORT_BACKOFF_MS[attempt.min(TRANSPORT_BACKOFF_MS.len() - 1)];
                    attempt += 1;
                    tracing::warn!(
                        attempt,
                        backoff_ms = backoff,
                        error = %detail,
                        "upstream connection failed; retrying once"
                    );
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                    continue;
                }
                return Err(LlmError::Http(detail));
            }
            Err(_) => {
                return Err(LlmError::Http(format!(
                    "send idle timeout: no response headers from upstream for {}s",
                    READ_IDLE_TIMEOUT.as_secs()
                )))
            }
        }
    }
}

/// 读响应体（同样只杀"无字节流动"，不设总时长）。
pub(super) async fn body_text(response: reqwest::Response) -> Result<String, LlmError> {
    match tokio::time::timeout(READ_IDLE_TIMEOUT, response.text()).await {
        Ok(result) => result.map_err(|error| LlmError::Http(describe(&error))),
        Err(_) => Err(LlmError::Http(format!(
            "read idle timeout: no bytes from upstream for {}s",
            READ_IDLE_TIMEOUT.as_secs()
        ))),
    }
}

/// 这个失败是否值得重发。
///
/// 只看"连接没建立"这一类（见模块文档）：`is_timeout()` 在本客户端上只能来自
/// `connect_timeout`，`is_connect()` 是明确的连接失败。body / decode / status
/// / redirect 全部不重发——那时上游可能已经处理过请求。
fn retryable(error: &reqwest::Error) -> bool {
    if error.is_body() || error.is_decode() || error.is_status() || error.is_redirect() {
        return false;
    }
    error.is_connect() || error.is_timeout()
}

/// 把 reqwest 错误展开成「一句话 + source 链」。
///
/// reqwest 的 `Display` 只给 `error sending request for url (...)`，看不出是
/// DNS、TCP 还是 TLS 失败。source 链里才有 `dns error` /
/// `tcp connect error` / `TLS handshake` 这类判据。
fn describe(error: &reqwest::Error) -> String {
    let mut out = error.to_string();
    let mut source = std::error::Error::source(error);
    let mut depth = 0;
    while let Some(inner) = source {
        depth += 1;
        if depth > 4 {
            break;
        }
        let text = inner.to_string();
        if !text.is_empty() && !out.contains(&text) {
            out.push_str(" ← ");
            out.push_str(&text);
        }
        source = inner.source();
    }
    if error.is_timeout() {
        out.push_str(" [connect timeout]");
    } else if error.is_connect() {
        out.push_str(" [connect failed]");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_appends_source_chain_and_kind() {
        // 用真实失败构造：连接一个必然被拒的本地端口。
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(500))
            .build()
            .expect("client");
        // 127.0.0.1:1 在本机不会有人监听 → 立即 Connection refused。
        let error = runtime
            .block_on(async { client.get("http://127.0.0.1:1/").send().await })
            .expect_err("connection must fail");
        let text = describe(&error);
        assert!(
            text.contains("error sending request"),
            "应保留 reqwest 的主消息: {text}"
        );
        assert!(
            text.contains('←'),
            "应附上 source 链（否则仍然看不出失败在哪一跳）: {text}"
        );
        assert!(retryable(&error), "拒绝连接属于可重试的连接失败: {text}");
    }

    #[test]
    fn idle_timeout_constants_are_sane() {
        assert!(CONNECT_TIMEOUT >= Duration::from_secs(20));
        assert!(CONNECT_TIMEOUT < READ_IDLE_TIMEOUT);
    }
}

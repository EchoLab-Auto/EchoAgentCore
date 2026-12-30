use super::*;
use crate::providers::{
    anthropic::AnthropicProvider, openai::OpenAiProvider, transport::ChannelProxy,
};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const TOKEN: &str = r#"{"access_token":"new","refresh_token":"rotated","expires_in":3600}"#;

// 任务局部覆盖令牌文件与两个端点，不改 HOME、环境代理或全局 URL。
struct Mock {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    async fn start(script: Vec<(u16, &'static str)>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            let mut replies = script.into_iter();
            while let Ok((socket, _)) = listener.accept().await {
                let mut stream = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    if stream.read_line(&mut headers).await.unwrap() == 0 {
                        return;
                    }
                }
                let len = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse()
                            .ok()
                    })
                    .unwrap_or(0);
                let mut body = vec![0; len];
                stream.read_exact(&mut body).await.unwrap();
                seen.lock()
                    .unwrap()
                    .push(headers + &String::from_utf8_lossy(&body));
                let (status, text) = replies.next().unwrap_or((400, "unexpected request"));
                let reply = format!("HTTP/1.1 {status} Mock\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",text.len());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        Self { base, requests }
    }

    async fn run(&self, test: impl std::future::Future<Output = ()>) {
        let path = std::env::temp_dir().join(format!("w1b-{}.json", uuid::Uuid::new_v4()));
        auth::MOCK
            .scope((path, self.base.clone()), async {
                let result = tokio::time::timeout(std::time::Duration::from_secs(12), test).await;
                auth::clear().unwrap();
                result.unwrap();
            })
            .await;
    }
}

fn credential() -> ChatGptAuth {
    ChatGptAuth {
        access_token: "old".into(),
        refresh_token: "original".into(),
        account_id: "A".into(),
        expires_at_ms: i64::MAX,
        ..Default::default()
    }
}

fn subscription(snapshot: ChatGptAuth) -> ChatGptProvider {
    ChatGptProvider::new_with_proxy_mode(snapshot, "test", None, false).unwrap()
}

fn request() -> ChatRequest {
    ChatRequest {
        model: "test".into(),
        messages: vec![ChatMessage::user("hello")],
        tools: None,
        temperature: None,
        max_tokens: None,
    }
}

#[tokio::test]
async fn expiry_and_401_across_instances_share_one_rotation() {
    let mock = Mock::start(vec![(200, TOKEN)]).await;
    mock.run(async {
        let expired = ChatGptAuth {
            expires_at_ms: 0,
            ..credential()
        };
        auth::save(&expired).unwrap();
        let first = subscription(expired.clone());
        let second = subscription(expired.clone());
        let rejected = subscription(credential());
        let (a, b, c, d) = tokio::join!(biased;
            first.fresh_auth(), second.fresh_auth(), rejected.refresh_after_unauthorized("old"),
            auth::ensure_fresh_with(Some(&mock.base)));
        for fresh in [
            a.unwrap(),
            b.unwrap(),
            c.unwrap(),
            d.unwrap(),
            auth::load().unwrap().unwrap(),
        ] {
            assert_eq!(fresh.refresh_token, "rotated");
            assert_eq!(fresh.account_id, "A");
        }
        let stale = subscription(expired);
        auth::save(&ChatGptAuth {
            account_id: "B".into(),
            access_token: "other".into(),
            ..credential()
        })
        .unwrap();
        assert!(stale.fresh_auth().await.is_err());
        assert!(stale.refresh_after_unauthorized("old").await.is_err());
        assert_eq!(auth::load().unwrap().unwrap().account_id, "B");
        auth::clear().unwrap();
        assert!(stale.fresh_auth().await.is_err());
    })
    .await;
    let seen = mock.requests.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].starts_with("POST /token ") && seen[0].contains("refresh_token=original"));
}

#[tokio::test]
async fn subscription_401_once_and_hint_preserved() {
    let mock = Mock::start(vec![(401, "expired"), (200, TOKEN), (401, "expired")]).await;
    mock.run(async {
        auth::save(&credential()).unwrap();
        let err = subscription(credential())
            .chat(&request())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("login-chatgpt"));
    })
    .await;
    let seen = mock.requests.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen[0].contains("Bearer old") && seen[2].contains("Bearer new"));
}

#[tokio::test]
async fn subscription_401_does_not_reset_gateway_budget() {
    let mock = Mock::start(vec![
        (429, "busy"),
        (401, "expired"),
        (200, TOKEN),
        (503, "busy"),
        (500, "last"),
    ])
    .await;
    mock.run(async {
        auth::save(&credential()).unwrap();
        let err = subscription(credential())
            .chat(&request())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("last"));
    })
    .await;
    assert_eq!(mock.requests.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn openai_stream_options_fallback_keeps_budget() {
    let mock = Mock::start(vec![
        (503, "busy"),
        (400, "stream_options"),
        (429, "busy"),
        (500, "last"),
    ])
    .await;
    let provider = OpenAiProvider::new(&mock.base, "fake", "test").with_proxy(ChannelProxy::Direct);
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = provider.chat_stream(&request(), tx).await.unwrap_err();
    assert!(err.to_string().contains("last"));
    let seen = mock.requests.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert!(seen[1].contains("stream_options") && !seen[2].contains("stream_options"));
}

#[tokio::test]
async fn anthropic_gateway_limit_and_html_hint() {
    let mock = Mock::start(vec![
        (400, "Upstream request failed"),
        (429, "busy"),
        (503, "<html>last</html>"),
    ])
    .await;
    let provider =
        AnthropicProvider::new(&mock.base, "fake", "test").with_proxy(ChannelProxy::Direct);
    let err = provider.chat(&request()).await.unwrap_err().to_string();
    assert!(err.contains("last") && err.contains("Base URL"), "{err}");
    assert_eq!(mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn no_replay_after_stream_delta() {
    let mock = Mock::start(vec![
        (200,"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"function\":{\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n"),
        (200,"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"busy\"}}\n\n"),
        (200,"data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.failed\"}\n\n"),
    ]).await;
    mock.run(async {
        let openai =
            OpenAiProvider::new(&mock.base, "fake", "test").with_proxy(ChannelProxy::Direct);
        let anthropic =
            AnthropicProvider::new(&mock.base, "fake", "test").with_proxy(ChannelProxy::Direct);
        let chatgpt = subscription(credential());
        for provider in [&openai as &dyn LlmProvider, &anthropic, &chatgpt] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            assert!(provider.chat_stream(&request(), tx).await.is_err());
            assert!(rx.try_recv().is_ok());
        }
    })
    .await;
    assert_eq!(mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn connection_budget_survives_gateway_retry() {
    use crate::providers::transport::send_with_transient_retry;
    let mock = Mock::start(vec![(503, "busy")]).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    // 只绑定不监听，避免释放端口后被其它测试抢占。
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let refused = format!("http://{}", socket.local_addr().unwrap());
    let calls = std::cell::Cell::new(0);
    let result = send_with_transient_retry(|| {
        calls.set(calls.get() + 1);
        client.post(if calls.get() == 2 {
            &mock.base
        } else {
            &refused
        })
    })
    .await;
    assert!(matches!(result, Err(LlmError::Http(_))));
    assert_eq!(calls.get(), 3);
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn expiry_uses_live_proxy_not_snapshot() {
    let origin = Mock::start(vec![]).await;
    let proxy = Mock::start(vec![(200, TOKEN)]).await;
    let url = proxy.base.clone();
    origin
        .run(async {
            let expired = ChatGptAuth {
                expires_at_ms: 0,
                ..credential()
            };
            auth::save(&expired).unwrap();
            let provider = subscription(expired)
                .with_proxy_resolver(Some(Arc::new(move || Some(url.clone()))));
            assert_eq!(provider.fresh_auth().await.unwrap().access_token, "new");
        })
        .await;
    assert!(origin.requests.lock().unwrap().is_empty());
    assert!(proxy.requests.lock().unwrap()[0].starts_with(&format!("POST {}/token ", origin.base)));
}

use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const FIRST: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hello\"}\n\n";
const END: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"!\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{}}\n\ndata: [DONE]\n\n";

#[derive(Clone, Copy)]
enum Case {
    Cancel,
    Stream,
    Chat,
}

async fn serve(listener: &TcpListener, case: Case) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut socket = BufReader::new(socket);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut headers).await.unwrap(), 0);
    }
    assert!(headers.starts_with("POST /responses "));
    let len: usize = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length: ")?
                .parse()
                .ok()
        })
        .unwrap();
    socket.read_exact(&mut vec![0; len]).await.unwrap();
    let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{FIRST}", FIRST.len() + END.len());
    socket.write_all(reply.as_bytes()).await.unwrap();
    if matches!(case, Case::Cancel) {
        // 不送尾包，也不主动关连接：接收端退出必须打断空闲读。
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
    } else {
        socket.write_all(END.as_bytes()).await.unwrap();
    }
}

async fn check(case: Case) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let path = std::env::temp_dir().join(format!("w2-{}.json", uuid::Uuid::new_v4()));
    let auth = ChatGptAuth {
        access_token: "synthetic".into(),
        account_id: "test".into(),
        expires_at_ms: i64::MAX,
        ..Default::default()
    };
    let provider = ChatGptProvider::new_with_proxy_mode(auth, "test", None, false).unwrap();
    let request = ChatRequest {
        model: "test".into(),
        messages: vec![ChatMessage::user("hello")],
        tools: None,
        temperature: None,
        max_tokens: None,
    };
    let client = auth::MOCK.scope((path, base), async {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let response = match case {
            Case::Cancel => {
                let (result, ()) = tokio::join!(provider.chat_stream(&request, tx), async move {
                    assert_eq!(rx.recv().await.unwrap().content_delta.as_deref(), Some("hello"));
                    drop(rx);
                });
                assert!(matches!(result, Err(LlmError::Api(msg)) if msg == "stream consumer closed (cancelled?)"));
                return;
            }
            Case::Stream => {
                let response = provider.chat_stream(&request, tx).await.unwrap();
                for expected in ["hello", "!"] {
                    assert_eq!(rx.try_recv().unwrap().content_delta.as_deref(), Some(expected));
                }
                assert!(rx.try_recv().is_err());
                response
            }
            Case::Chat => provider.chat(&request).await.unwrap(),
        };
        assert_eq!(response.content.as_deref(), Some("hello!"));
    });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(serve(&listener, case), client);
    })
    .await
    .expect("应及时结束且不能重发（mock 只处理一次请求）");
    assert_eq!(
        listener.into_std().unwrap().accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn dropping_receiver_interrupts_idle_stream_without_replay() {
    check(Case::Cancel).await;
}

#[tokio::test]
async fn stream_and_chat_assemble_the_same_response() {
    check(Case::Stream).await;
    check(Case::Chat).await;
}

#[test]
fn closed_receiver_propagates_from_every_delta_kind() {
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    for event in [
        serde_json::json!({"type":"response.output_text.delta", "delta":"a"}),
        serde_json::json!({"type":"response.reasoning_summary_text.delta", "delta":"b"}),
        serde_json::json!({"type":"response.output_item.added", "item":{"type":"function_call"}}),
        serde_json::json!({"type":"response.function_call_arguments.delta", "delta":"{}"}),
    ] {
        let result = apply_event(&event, &mut ChatStreamAccumulator::new(), Some(&tx));
        assert!(
            matches!(result, Err(LlmError::Api(msg)) if msg == "stream consumer closed (cancelled?)")
        );
    }
}

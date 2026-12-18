//! 「列出这家供应商有哪些模型」——四种协议口径的实现（2026-12）。
//!
//! ## 为什么需要它
//!
//! 重构前一条配置绑死一个模型：用户想知道"这家还有哪些模型"，只能去厂商文档
//! 抄一个名字回来手敲。敲错一个字符就是一次 `404 model not found`，而这个错
//! 误看起来像"供应商挂了"。把列表能力放到 Core 里，界面才能给出一个真实可选
//! 的下拉，而不是让用户凭记忆打字。
//!
//! ## 四种口径
//!
//! | 通道 | 端点 | 认证 | 响应 |
//! |---|---|---|---|
//! | OpenAI 兼容（openai / deepseek / 中转站 / OpenCode） | `{base}/models` | `Authorization: Bearer` | `{"data":[{"id":…}]}` |
//! | Anthropic Messages（anthropic / claude / kimi） | `{base}/v1/models` | `x-api-key` + `anthropic-version` | `{"data":[{"id":…}]}` |
//! | Ollama | `{base}/api/tags` | 无 | `{"models":[{"name":…}]}` |
//! | ChatGPT 订阅 | — | OAuth 令牌 | **不提供**（见下） |
//!
//! ## 三条刻意的"不做"
//!
//! 1. **不静默失败**：不支持 / 没 key / 上游不回列表，一律回一句能读懂的原因
//!    （`Err(String)`），绝不返回空数组。空清单在界面上等于"这家没有模型"，
//!    而真实原因可能是"你还没填 key"——那会把用户引到完全错误的方向。
//! 2. **不猜模型名**：不发一次探测请求去"试"哪些模型能用。列表接口说什么就是
//!    什么，它没说就不显示。
//! 3. **不写配置**：本模块只回结果，落盘由宿主决定（写盘是状态副作用，模块
//!    不做——与 `admin` / `api_admin` 同一条纪律）。
//!
//! ## 超时
//!
//! 列表请求**必须**有总超时。它挂在设置页的"刷新"按钮上，无总超时的话上游
//! 慢速滴流能把按钮按成永久 loading。这里给 20 秒——列表接口正常在 1 秒内
//! 返回，超过 20 秒基本可以断定这条通道不通。

use crate::providers::transport;
use crate::ProviderConfig;

/// 列表请求的总超时。理由见模块文档：它不能像 chat 那样允许跑几分钟。
const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 一条通信用哪种协议去要模型列表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    /// OpenAI 兼容：`GET {base}/models` + Bearer。
    OpenAi,
    /// Anthropic Messages：`GET {base}/v1/models` + `x-api-key`。
    Anthropic,
    /// Ollama：`GET {base}/api/tags`。
    Ollama,
    /// 这条通道没有可用的列表接口；字符串是给用户看的原因。
    Unsupported(&'static str),
}

/// ChatGPT 订阅没有"模型列表"这个概念：模型由服务端按订阅档位决定。
const CHATGPT_REASON: &str =
    "ChatGPT 订阅通道不提供模型列表（模型由订阅档位决定），请直接填写模型名";

/// 按 `provider` 判定协议口径。
///
/// 只看 `provider`：端点形状的差异（DeepSeek 的 `/anthropic` 要剥回去）在
/// [`target_of`] 里处理——那是"怎么拼 URL"的事，不是"用哪个协议"的事。
fn flavor_of(provider: &str) -> Flavor {
    match provider {
        "ollama" => Flavor::Ollama,
        // 订阅制网关与 OAuth 通道：列表接口要么不存在，要么需要另一套令牌。
        "openai-chatgpt" | "chatgpt" => Flavor::Unsupported(CHATGPT_REASON),
        "anthropic" | "claude" => Flavor::Anthropic,
        // Kimi For Coding 是 Anthropic 协议 + `output_config.effort`，列表接口
        // 与 Anthropic 同形；上游不支持时会回 404，按"不支持"如实上报。
        "kimi" | "moonshot-coding" => Flavor::Anthropic,
        // 其余一律按 OpenAI 兼容处理（deepseek / third-party / opencode-go /
        // 用户自建网关都是这条路），但 `/anthropic` 结尾的端点要剥回去。
        _ => Flavor::OpenAi,
    }
}

/// 由 `ProviderConfig` 得到的**列模型目标**：（协议口径, 完整 URL, 空则用缺省）。
fn target_of(cfg: &ProviderConfig) -> (Flavor, String) {
    let flavor = flavor_of(&cfg.provider);
    let base = cfg.base_url.trim().trim_end_matches('/');
    let url = match flavor {
        Flavor::Unsupported(_) => String::new(),
        Flavor::Ollama => {
            let base = if base.is_empty() {
                "http://localhost:11434"
            } else {
                base
            };
            format!("{}/api/tags", base.trim_end_matches("/v1"))
        }
        Flavor::Anthropic => {
            let base = if base.is_empty() {
                "https://api.anthropic.com"
            } else {
                base
            };
            // `{base}/v1/models`；base 已带 `/v1` 时不重复加。
            if base.ends_with("/v1") {
                format!("{base}/models")
            } else {
                format!("{base}/v1/models")
            }
        }
        Flavor::OpenAi => {
            // OpenCode 网关（Go 订阅 / Zen 按量）的各种 base_url 写法要与聊天
            // 请求同一口径归一化：`…/inference/go` 会拼出 `…/inference/go/models`
            // （404），空值更会落到 api.openai.com——列模型与聊天不能各走一条路。
            let base = if is_opencode(&cfg.provider) {
                crate::opencode_base_url(base)
            } else {
                // DeepSeek 的 Messages 端点（`…/anthropic`）不实现列表——回到它的
                // OpenAI 兼容根。这样「用 /anthropic 聊天 + 列模型」也能工作。
                let base = base.strip_suffix("/anthropic").unwrap_or(base);
                if base.is_empty() {
                    "https://api.openai.com/v1".to_string()
                } else {
                    base.to_string()
                }
            };
            // base 已带 `/v1` 时直接拼 `/models`；纯 host（如 api.deepseek.com）
            // 也直接拼 `/models`（那是它的 OpenAI 兼容根）。
            format!("{}/models", base.trim_end_matches('/'))
        }
    };
    (flavor, url)
}

/// 这条 provider 是不是 OpenCode 网关（Go 订阅 / Zen 按量共用一套网关规则）。
fn is_opencode(provider: &str) -> bool {
    matches!(provider, "opencode-go" | "opencode")
}

/// 条目是不是**对话**模型。
///
/// OpenAI 官方的 `/models` 与多数兼容网关不带 `type` 字段 → 一律视为对话模型。
/// OpenCode 的 `/models` 明确写了 `type`：`chat` 之外还有 `decision`（判定模型）
/// 与 `embedding`（向量模型）——混进下拉只会让用户选到之后请求报错。
fn is_chat_model(item: &serde_json::Value) -> bool {
    match item.get("type").and_then(|v| v.as_str()) {
        // 没有 `type`（OpenAI 官方与多数兼容网关）。
        None => true,
        // `chat` 是 OpenCode 的对话模型；`model` 是 Anthropic 列表里的对象类型
        // （`{"type":"model","id":…}`），不是"非对话"的意思。
        Some(kind) => matches!(kind, "chat" | "model"),
    }
}

/// 解析 OpenAI / Anthropic 同形的 `{"data":[{"id":…}]}`。
fn parse_openai_style(text: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("模型列表不是合法 JSON: {e}"))?;
    let data = value
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "模型列表缺少 data 数组".to_string())?;
    let models: Vec<String> = data
        .iter()
        .filter(|item| is_chat_model(item))
        .filter_map(|item| item.get("id").and_then(|id| id.as_str()))
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    if models.is_empty() {
        return Err("上游返回了模型列表，但里面没有任何可对话的模型".into());
    }
    Ok(models)
}

/// 解析 Ollama 的 `{"models":[{"name":…,"model":…}]}`。
fn parse_ollama_style(text: &str) -> Result<Vec<String>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("模型列表不是合法 JSON: {e}"))?;
    let data = value
        .get("models")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "模型列表缺少 models 数组".to_string())?;
    let models: Vec<String> = data
        .iter()
        .filter_map(|item| {
            item.get("name")
                .or_else(|| item.get("model"))
                .and_then(|v| v.as_str())
        })
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect();
    if models.is_empty() {
        return Err("Ollama 返回了模型列表，但里面没有任何模型名".into());
    }
    Ok(models)
}

/// 供界面判断"这条通道能不能刷模型"（不必等一次失败的请求）。
pub fn supports_listing(provider: &str) -> bool {
    !matches!(flavor_of(provider), Flavor::Unsupported(_))
}

/// 列出 `cfg` 指向的那家供应商此刻可用的模型。
///
/// - `Ok(models)` = 拿到了（非空、去空白、保持上游顺序）；
/// - `Err(原因)` = 拿不到，`原因` 是**可以直接展示给用户的中文句子**。
pub async fn list_models(cfg: &ProviderConfig) -> Result<Vec<String>, String> {
    let (flavor, url) = target_of(cfg);
    if let Flavor::Unsupported(reason) = flavor {
        return Err(reason.to_string());
    }
    if flavor != Flavor::Ollama && cfg.api_key.trim().is_empty() {
        // 没有密钥就先说清楚：否则 401 会被误读成"这家不支持列表"。
        return Err("还没有配置 API Key——先填密钥再刷新模型列表".into());
    }

    // 代理三态与 provider 构建同一口径（ChatGPT 通道才默认走代理；这里
    // ChatGPT 已被 Unsupported 挡掉，所以 `requires_proxy` 恒为 false）。
    let choice = transport::choice(cfg.proxy_mode, false, cfg.proxy_url.as_deref());
    let client = transport::client_with(choice);

    let mut request = client.get(&url);
    match flavor {
        Flavor::OpenAi => {
            request = request.header("authorization", format!("Bearer {}", cfg.api_key));
            if is_opencode(&cfg.provider) {
                // 与聊天请求同一口径：OpenCode 网关要求自报 UA，并把会话身份
                // 放在 `x-opencode-session` 头里（列模型当前不校验，但两条路
                // 不能一套带、一套不带）。
                request = request
                    .header("x-opencode-session", crate::new_session_id())
                    .header("user-agent", crate::client_user_agent());
            }
        }
        Flavor::Anthropic => {
            request = request
                .header("x-api-key", cfg.api_key.clone())
                // Anthropic 的版本头是**必填**的，缺了会 400 而不是 401——
                // 那条错误看不出是缺头，所以这里直接写死一个稳定版本。
                .header("anthropic-version", "2023-06-01");
        }
        Flavor::Ollama | Flavor::Unsupported(_) => {}
    }

    let response = match tokio::time::timeout(LIST_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return Err(format!("连不上上游（{url}）: {error}")),
        Err(_) => {
            return Err(format!(
                "请求超时：{} 秒内没等到上游响应（{url}）",
                LIST_TIMEOUT.as_secs()
            ))
        }
    };
    let status = response.status();
    let text = match tokio::time::timeout(LIST_TIMEOUT, response.text()).await {
        Ok(Ok(text)) => text,
        Ok(Err(error)) => return Err(format!("读取上游响应失败: {error}")),
        Err(_) => return Err("读取上游响应超时".into()),
    };
    if !status.is_success() {
        // 404 是最常见的一种：这条通道确实没有列表接口。
        let hint = if status.as_u16() == 404 {
            "（这条通道可能不提供模型列表接口，请直接填写模型名）"
        } else {
            ""
        };
        return Err(format!(
            "上游返回 HTTP {status}{hint}: {}",
            text.trim().chars().take(200).collect::<String>()
        ));
    }
    match flavor {
        Flavor::Ollama => parse_ollama_style(&text),
        _ => parse_openai_style(&text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(provider: &str, base_url: &str, key: &str) -> ProviderConfig {
        ProviderConfig {
            provider: provider.into(),
            base_url: base_url.into(),
            model: "m".into(),
            api_key: key.into(),
            ..Default::default()
        }
    }

    /// OpenAI 兼容：`{base}/models`，base 已带 /v1 时不重复。
    #[test]
    fn openai_target_appends_models_once() {
        let (flavor, url) = target_of(&cfg("openai", "https://api.openai.com/v1", "k"));
        assert_eq!(flavor, Flavor::OpenAi);
        assert_eq!(url, "https://api.openai.com/v1/models");

        let (_, url) = target_of(&cfg("deepseek", "https://api.deepseek.com", "k"));
        assert_eq!(url, "https://api.deepseek.com/models");

        let (_, url) = target_of(&cfg("third-party", "https://gw.example.com/v1/", "k"));
        assert_eq!(url, "https://gw.example.com/v1/models");
    }

    /// DeepSeek 的 `/anthropic` 端点列模型要回到 OpenAI 兼容根。
    #[test]
    fn deepseek_anthropic_endpoint_lists_from_openai_root() {
        let (flavor, url) = target_of(&cfg("deepseek", "https://api.deepseek.com/anthropic", "k"));
        assert_eq!(flavor, Flavor::OpenAi);
        assert_eq!(url, "https://api.deepseek.com/models");
    }

    /// OpenCode 网关的 base_url 归一化与聊天请求同口径：各种写法都落到
    /// `…/v1/models`，不会拼出 `…/inference/go/models` 这种 404 地址。
    #[test]
    fn opencode_target_normalizes_base_url() {
        for configured in [
            "",
            "https://opencode.ai/inference",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference/go/",
            "https://opencode.ai/inference/go/openai/v1/chat/completions",
            "https://opencode.ai/inference/go/openai/v1",
        ] {
            let (flavor, url) = target_of(&cfg("opencode-go", configured, "k"));
            assert_eq!(flavor, Flavor::OpenAi);
            assert_eq!(
                url, "https://opencode.ai/inference/go/openai/v1/models",
                "configured={configured}"
            );
        }
        let (_, url) = target_of(&cfg(
            "opencode",
            "https://opencode.ai/inference/openai/v1",
            "k",
        ));
        assert_eq!(url, "https://opencode.ai/inference/openai/v1/models");
    }

    /// opencode 的 `/models` 响应带 `type`：决策 / 向量模型不能进对话模型清单；
    /// 没带 `type` 的（OpenAI 官方与多数兼容网关）照旧全收。
    #[test]
    fn opencode_type_filters_out_non_chat_models() {
        let models = parse_openai_style(
            r#"{"data":[
                {"id":"deepseek-v4.1-flash","type":"chat"},
                {"id":"jev-1.14","type":"decision"},
                {"id":"text-embedding-3-small","type":"embedding"},
                {"id":"plain-no-type"}
            ]}"#,
        )
        .expect("解析");
        assert_eq!(
            models,
            vec!["deepseek-v4.1-flash".to_string(), "plain-no-type".to_string()]
        );
        // 全是非对话模型 → 报错，而不是回一个空清单。
        assert!(parse_openai_style(r#"{"data":[{"id":"e","type":"embedding"}]}"#).is_err());
        // Anthropic 列表的对象自带 `{"type":"model"}`：那是对象类型，不是模态，
        // 必须照常保留（否则 Anthropic / Kimi 的清单会被整张滤空）。
        let anthropic = parse_openai_style(r#"{"data":[{"type":"model","id":"claude-x"}]}"#)
            .expect("Anthropic 风格列表必须能解析");
        assert_eq!(anthropic, vec!["claude-x".to_string()]);
    }

    /// 起一个最小的 HTTP 测试端：记下收到的请求头，回固定 JSON。
    async fn spawn_models_server(
        body: &'static str,
        captured: std::sync::Arc<std::sync::Mutex<String>>,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 4096];
            let mut req = Vec::new();
            loop {
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            *captured.lock().unwrap() = String::from_utf8_lossy(&req).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    /// OpenCode 列模型与聊天同口径：带 `x-opencode-session` 与自报 UA，
    /// 并把响应里的非对话模型滤掉。
    #[tokio::test]
    async fn opencode_listing_sends_gateway_headers_and_filters_models() {
        let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let base = spawn_models_server(
            r#"{"data":[{"id":"deepseek-v4.1-flash","type":"chat"},{"id":"text-embedding-3-small","type":"embedding"}]}"#,
            std::sync::Arc::clone(&captured),
        )
        .await;
        let models = list_models(&cfg("opencode-go", &base, "sk-test"))
            .await
            .expect("列模型成功");
        assert_eq!(models, vec!["deepseek-v4.1-flash".to_string()]);
        let req = captured.lock().unwrap().to_ascii_lowercase();
        assert!(req.contains("x-opencode-session:"), "缺会话头: {req}");
        assert!(req.contains("user-agent:"), "缺自报 UA: {req}");
    }
    /// Anthropic：`{base}/v1/models`，base 带 /v1 时不重复。
    #[test]
    fn anthropic_target_appends_v1_models() {
        let (flavor, url) = target_of(&cfg("anthropic", "https://api.anthropic.com", "k"));
        assert_eq!(flavor, Flavor::Anthropic);
        assert_eq!(url, "https://api.anthropic.com/v1/models");

        let (_, url) = target_of(&cfg("claude", "https://gw.example.com/v1", "k"));
        assert_eq!(url, "https://gw.example.com/v1/models");
    }

    /// Ollama：`/api/tags`（base 带 /v1 时先剥掉，它是 OpenAI 兼容层的前缀）。
    #[test]
    fn ollama_target_uses_tags() {
        let (flavor, url) = target_of(&cfg("ollama", "http://localhost:11434", ""));
        assert_eq!(flavor, Flavor::Ollama);
        assert_eq!(url, "http://localhost:11434/api/tags");

        let (_, url) = target_of(&cfg("ollama", "http://box:11434/v1", ""));
        assert_eq!(url, "http://box:11434/api/tags");
    }

    /// 空 base_url 走各协议的缺省端点（不是空串拼出来的半截 URL）。
    #[test]
    fn empty_base_url_falls_back_to_provider_defaults() {
        let (_, url) = target_of(&cfg("openai", "", "k"));
        assert_eq!(url, "https://api.openai.com/v1/models");
        let (_, url) = target_of(&cfg("anthropic", "", "k"));
        assert_eq!(url, "https://api.anthropic.com/v1/models");
        let (_, url) = target_of(&cfg("ollama", "", ""));
        assert_eq!(url, "http://localhost:11434/api/tags");
    }

    /// ChatGPT 订阅明确不支持，且原因写给用户看。
    #[test]
    fn chatgpt_is_explicitly_unsupported() {
        let (flavor, url) = target_of(&cfg("openai-chatgpt", "https://chatgpt.com", "k"));
        assert_eq!(flavor, Flavor::Unsupported(CHATGPT_REASON));
        assert!(url.is_empty());
        assert!(!supports_listing("openai-chatgpt"));
        assert!(!supports_listing("chatgpt"));
        assert!(supports_listing("deepseek"));
        assert!(supports_listing("ollama"));
    }

    /// OpenAI / Anthropic 同形响应解析：取 id、去空、保序。
    #[test]
    fn parses_openai_style_payload() {
        let models = parse_openai_style(
            r#"{"object":"list","data":[{"id":"a"},{"id":" b "},{"id":""},{},{"id":"c"}]}"#,
        )
        .expect("解析");
        assert_eq!(
            models,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    /// 形状不对时回可读错误，而不是空数组。
    #[test]
    fn rejects_malformed_payloads() {
        assert!(parse_openai_style("not json").is_err());
        assert!(parse_openai_style(r#"{"nope":1}"#).is_err());
        assert!(
            parse_openai_style(r#"{"data":[]}"#).is_err(),
            "空列表必须是错误：界面不能把它画成「这家没有模型」"
        );
        assert!(parse_ollama_style(r#"{"models":[]}"#).is_err());
    }

    /// Ollama 响应：name 优先，回落 model 字段。
    #[test]
    fn parses_ollama_style_payload() {
        let models = parse_ollama_style(
            r#"{"models":[{"name":"llama3:8b"},{"model":"qwen2.5:7b"},{"name":"  "}]}"#,
        )
        .expect("解析");
        assert_eq!(
            models,
            vec!["llama3:8b".to_string(), "qwen2.5:7b".to_string()]
        );
    }

    /// 没有 key 时不发请求，直接给一句能照做的提示。
    #[tokio::test]
    async fn missing_key_short_circuits_with_actionable_message() {
        let error = list_models(&cfg("openai", "https://api.openai.com/v1", ""))
            .await
            .expect_err("缺 key 必须失败");
        assert!(
            error.contains("API Key"),
            "错误文案要指向真正的下一步：{error}"
        );
    }

    /// 不支持的通道也不发请求。
    #[tokio::test]
    async fn unsupported_channel_short_circuits() {
        let error = list_models(&cfg("openai-chatgpt", "https://chatgpt.com", "k"))
            .await
            .expect_err("必须失败");
        assert!(error.contains("不提供模型列表"), "{error}");
    }
}

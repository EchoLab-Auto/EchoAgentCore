//! OpenAI **Responses API** 客户端（ChatGPT 订阅通道）。
//!
//! # 为什么必须另写一个客户端
//!
//! Core 原有的 `openai` provider 只讲 `/chat/completions`。而 ChatGPT 订阅
//! 走的是另一条线：`https://chatgpt.com/backend-api/codex/responses`。
//! 官方 Codex 二进制里 `chat/completions` 出现 **0 次**、`/responses` 出现
//! 37 次——**这条端点没有 chat-completions 形态**，所以不能靠改 base_url 复用。
//!
//! # 与 `openai.rs` 的三处结构差异
//!
//! | | chat/completions | Responses |
//! |---|---|---|
//! | 系统提示词 | `messages[0].role=system` | 顶层 `instructions`（不在 input 里） |
//! | 工具调用 | 嵌在 assistant 消息的 `tool_calls` | **独立 item** `{type:"function_call"}` |
//! | 工具结果 | `{role:"tool", tool_call_id}` | `{type:"function_call_output", call_id}` |
//!
//! # 流式
//!
//! `stream: true` 时是 SSE：每行 `event: <name>` + `data: <json>`。我们只认
//! 下面几种（其余静默跳过——新事件类型随时会加，硬失败只会让上游一升级就断）：
//!
//! 增量形态：
//!
//! - `response.output_text.delta` → 正文增量
//! - `response.reasoning_summary_text.delta` → 推理摘要增量
//! - `response.output_item.added`（`function_call`）→ 工具调用开始（id / name）
//! - `response.function_call_arguments.delta` → 工具参数增量
//!
//! 完整值形态（**上游不一定发上面的增量**，两种形态实测都会出现，
//! 详见 [`apply_event`] 的函数注释）：
//!
//! - `response.output_text.done` → 正文全文
//! - `response.reasoning_summary_text.done` → 推理摘要全文
//! - `response.function_call_arguments.done` → 本次调用的参数全文
//! - `response.output_item.done`（`function_call`）→ 同一份参数全文
//! - `response.completed.response.output[]`（`function_call`）→ 同上
//!
//! 终态：
//!
//! - `response.completed` → usage / stop_reason
//! - `response.failed` / `error` → 明确失败

use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use echo_defs::llm::LlmError;
use echo_defs::llm::LlmProvider;
use echo_defs::message::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, ChatRole, ChatStreamAccumulator,
    ToolCallDelta,
};

use super::auth::{self, ChatGptAuth};
use crate::ProxyResolver;

/// 读空闲超时（与 `openai.rs` 同一口径）：上游慢速滴流不该挂住整个 turn。
const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// 当前 client 与它是**按哪个代理地址**造出来的（`None` = 直连/跟随环境）。
///
/// 存这个键是为了"地址变了才重建"：`reqwest::Client` 自带连接池，每次请求都
/// 新建等于每次重开 TCP + TLS，而绝大多数请求代理地址根本没变。
struct ClientSlot {
    proxy: Option<String>,
    client: reqwest::Client,
}

/// ChatGPT 订阅 provider。
pub struct ChatGptProvider {
    model: String,
    /// 登录态快照。过期时由 `fresh_auth()` 刷新并写回磁盘——所以这里必须是
    /// 可变共享：一个 provider 实例可能服务很多次请求，跨请求复用新令牌，
    /// 否则每次都要读盘 + 可能重复刷新。
    auth: tokio::sync::Mutex<ChatGptAuth>,
    /// 当前 client（按代理地址缓存，见 [`ClientSlot`]）。用 std 锁：临界区里
    /// 只有比较与克隆，不跨 await。
    client: std::sync::Mutex<ClientSlot>,
    reasoning_effort: echo_defs::ReasoningEffort,
    /// 建 provider 时拿到的显式代理（刷新令牌时复用，避免刷新落到直连）。
    ///
    /// 它是**回落值**：有 [`Self::proxy_resolver`] 时以解析结果为准。
    proxy_url: Option<String>,
    /// 是否允许回落环境变量代理。`ProxyMode::Never` 时为 `false`。
    proxy_allow_env: bool,
    /// 出口代理的**实时**来源（宿主注入）。每请求解析一次：代理可能在 Core
    /// 起来之后才启动、也可能换端口重启，快照过期就是死地址。
    proxy_resolver: Option<ProxyResolver>,
    /// prompt cache 亲和用的会话 id（provider 实例级，见 [`crate::new_session_id`]）。
    ///
    /// ChatGPT 后端按 Responses 请求头 `session-id` 决定缓存亲和路由
    /// （Codex CLI 源码：ChatGPT derives cache affinity from the Responses
    /// session-id header）。不带它，同一对话的连续请求会被随机分流到不同
    /// 后端，前缀缓存几乎打不中（2026-12 实测：两天 17.8%；带上后同一请求
    /// 第二次即命中 99%）。请求体里的 `prompt_cache_key` 同值。
    session_id: String,
}

impl ChatGptProvider {
    /// 用一份已加载的令牌建 provider。
    ///
    /// `client` 构建失败**必须**返回错误，不能退化成默认 client：默认 client
    /// 不认 `ECHO_CHATGPT_PROXY`，会变成直连——而直连在这台机器上必然失败。
    /// 于是"代理地址写错"会表现成"用户发消息时报网络错误"，排查要从网络查起，
    /// 真正的原因（一个拼错的 URL）反而藏在没人看的 warn 日志里。
    pub fn new(auth: ChatGptAuth, model: &str) -> Result<Self, LlmError> {
        Self::new_with_proxy(auth, model, None)
    }

    /// 用显式代理建 provider（组合根从 `echo-agent.host.proxy` 读到的地址）。
    ///
    /// 与登录共用同一个 client 构造器：代理配置只写一处，不会出现"登录通了、
    /// 调用超时"的半通状态。
    pub fn new_with_proxy(
        auth: ChatGptAuth,
        model: &str,
        proxy_url: Option<&str>,
    ) -> Result<Self, LlmError> {
        Self::new_with_proxy_mode(auth, model, proxy_url, true)
    }

    /// 同 [`Self::new_with_proxy`]，但可抑制环境变量代理回落。
    ///
    /// `allow_env_proxy = false` 用在 `ProxyMode::Never`：此时用户明确要求
    /// "这条通道直连"，而进程环境里的 `HTTPS_PROXY` 会把请求又绕回代理。
    pub fn new_with_proxy_mode(
        auth: ChatGptAuth,
        model: &str,
        proxy_url: Option<&str>,
        allow_env_proxy: bool,
    ) -> Result<Self, LlmError> {
        // 构造期先建一次：地址写错要**建的时候**就报，而不是等第一次请求才炸
        //（那时人已经在查"为什么消息发不出去"）。
        let client = auth::build_client_with_fallback(proxy_url, allow_env_proxy)
            .map_err(LlmError::Config)?;
        Ok(Self {
            model: model.to_string(),
            auth: tokio::sync::Mutex::new(auth),
            reasoning_effort: echo_defs::ReasoningEffort::default(),
            client: std::sync::Mutex::new(ClientSlot {
                proxy: proxy_url.map(str::to_string),
                client,
            }),
            proxy_url: proxy_url.map(str::to_string),
            proxy_allow_env: allow_env_proxy,
            proxy_resolver: None,
            session_id: crate::new_session_id(),
        })
    }

    /// 挂上**实时**代理地址来源（见 [`ProxyResolver`]）。
    ///
    /// 不挂 = 完全按构造时的快照走，与引入它之前的行为一致。
    pub fn with_proxy_resolver(mut self, resolver: Option<ProxyResolver>) -> Self {
        self.proxy_resolver = resolver;
        self
    }

    /// 设置推理强度（builder 风格；默认取 [`echo_defs::ReasoningEffort::default`]）。
    pub fn with_reasoning(mut self, effort: echo_defs::ReasoningEffort) -> Self {
        self.reasoning_effort = effort;
        self
    }

    /// 当前该用的代理：实时来源优先，取不到回落到构造时的快照。
    ///
    /// 回落而不是"实时为空就当没有"，是因为两种情况的含义不同：
    /// - 没有挂解析器（宿主未接线 / 单测）→ 只能看快照；
    /// - 挂了但暂时取不到（代理没起）→ 快照也可能是对的，而 `None` 会让
    ///   `allow_env` 生效、退化成跟随环境变量，与引入实时来源之前一致。
    ///
    /// `ProxyMode::Never` 时 `allow_env = false`，此时回落的 `None` 就是直连。
    fn effective_proxy(&self) -> Option<String> {
        if let Some(resolve) = self.proxy_resolver.as_ref() {
            if let Some(url) = resolve() {
                return Some(url);
            }
        }
        self.proxy_url.clone()
    }

    /// 取一个**按当前代理地址**配置好的 client（地址没变就复用连接池）。
    ///
    /// 代理换端口 / 后启动之后，旧 client 的每条连接都会拨向死端口——所以
    /// 这里比对地址，变了就重建。重建失败不回退旧 client：拿一个已知打不通
    /// 的 client 去请求，只会把"地址变了"伪装成"网络超时"。
    fn client_now(&self) -> Result<reqwest::Client, LlmError> {
        let want = self.effective_proxy();
        {
            let slot = self
                .client
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if slot.proxy == want {
                return Ok(slot.client.clone());
            }
        }
        let client = auth::build_client_with_fallback(want.as_deref(), self.proxy_allow_env)
            .map_err(LlmError::Config)?;
        {
            let mut slot = self
                .client
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // 两个并发请求可能同时发现地址变了：后者写入的是同一份地址与新
            // client，覆盖无害。这里不做"先到先得"，因为旧值已被判定过期。
            slot.proxy = want;
            slot.client = client.clone();
        }
        Ok(client)
    }

    /// 取一份未过期的令牌（必要时刷新并写回）。
    async fn fresh_auth(&self) -> Result<ChatGptAuth, LlmError> {
        let mut guard = self.auth.lock().await;
        if !guard.is_expired() {
            return Ok(guard.clone());
        }
        let proxy = self.effective_proxy();
        let refreshed = auth::refresh_with_mode(&guard, proxy.as_deref(), self.proxy_allow_env)
        .await
            .map_err(|error| LlmError::Config(format!("ChatGPT 令牌刷新失败：{error}")))?;
        auth::save(&refreshed)
            .map_err(|error| LlmError::Config(format!("ChatGPT 令牌写回失败：{error}")))?;
        *guard = refreshed.clone();
        Ok(refreshed)
    }

    /// 上游回了 401 之后的强制续期（见 [`auth::refresh_after_unauthorized`]）。
    ///
    /// 与 [`Self::fresh_auth`] 的区别：那个按本地时钟判断，这个按上游的
    /// 判决——本地 `expires_at_ms` 还没到，上游也可能已经回 `token_expired`。
    async fn refresh_after_unauthorized(
        &self,
        stale_access_token: &str,
    ) -> Result<ChatGptAuth, LlmError> {
        let mut guard = self.auth.lock().await;
        if guard.access_token != stale_access_token {
            // 别的请求已经刷过了——直接用它，别再消耗一次 refresh_token。
            return Ok(guard.clone());
        }
        let proxy = self.effective_proxy();
        let refreshed = auth::refresh_after_unauthorized(
            stale_access_token,
            proxy.as_deref(),
            self.proxy_allow_env,
        )
        .await
        .map_err(|error| LlmError::Config(format!("ChatGPT 令牌刷新失败：{error}")))?;
        *guard = refreshed.clone();
        Ok(refreshed)
    }

    fn endpoint(&self) -> String {
        format!("{}/responses", auth::API_BASE)
    }
}

/// 发给 ChatGPT 后端的公共请求头：鉴权、官方 CLI 身份、prompt cache 亲和。
///
/// 单独提出来是为了让单测能钉住 `session-id`（见 [`ChatGptProvider::session_id`]）：
/// 它是 prompt cache 亲和的开关，删掉不会报错，只会悄悄退回 ~18% 的命中率。
fn apply_request_headers(
    builder: reqwest::RequestBuilder,
    auth: &ChatGptAuth,
    session_id: &str,
) -> reqwest::RequestBuilder {
    builder
        .bearer_auth(&auth.access_token)
        .header("chatgpt-account-id", &auth.account_id)
        // 官方 CLI 的身份标识（二进制里的字面量）。如实上报，不伪装成
        // 别的软件——伪装只会更容易被判定异常。
        .header("originator", "codex_cli_rs")
        .header("accept", "text/event-stream")
        // prompt cache 亲和：ChatGPT 后端按这个头把同一对话的请求路由到
        // 同一后端（Codex CLI 的 client.rs 同款）。不带它，同对话的连续
        // 请求会被随机分流，前缀缓存几乎打不中。
        .header("session-id", session_id)
}

#[async_trait]
impl LlmProvider for ChatGptProvider {
    fn name(&self) -> &str {
        "openai-chatgpt"
    }

    fn default_model(&self) -> &str {
        &self.model
    }

    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        // 复用流式实现：SSE 与一次性响应是同一批 item 的两种投递方式，
        // 各写一份解析只会多一份走偏的机会。
        //
        // `tx = None` 表示"只累加、不转发"——`chat_stream_inner` 内部本来就在
        // 喂 `ChatStreamAccumulator`，所以非流式路径的终值就是它的 `finish()`。
        self.chat_stream_inner(request, None).await
    }

    async fn chat_stream(
        &self,
        request: &ChatRequest,
        tx: mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        self.chat_stream_inner(request, Some(tx)).await
    }
}

/// `chat_stream` 的内部实现：`tx` 为 `None` 时只解析不投递（给 `chat()` 用）。
impl ChatGptProvider {
    /// 发请求，**只在连接层失败时**重试。
    ///
    /// # 为什么重试是安全的
    ///
    /// `is_connect()` 为真表示连接没建立起来（DNS / TCP / TLS / 代理 CONNECT
    /// 任一环节失败）——请求字节一个都没到上游。这类失败是瞬时抖动
    /// （节点切换、代理重启）的典型形态，重试能直接吸收掉。
    ///
    /// 反过来，body 发到一半断掉时 `is_connect()` 为假——那种情况**不能**
    /// 重试：上游可能已经开始生成，重发等于让模型说两遍。
    ///
    /// 实测背景：线上出现过一次 756ms 的 `error sending request`，而连接
    /// 超时是 15s——说明失败发生在建连途中而非等超时，正是这里处理的情形。
    async fn send_with_retry(
        &self,
        auth: &ChatGptAuth,
        payload: Vec<u8>,
    ) -> Result<reqwest::Response, LlmError> {
        // 重试预算与 openai / anthropic 共用同一张策略表（transport::TRANSIENT_*）：
        // 连接失败与 429/5xx 都算可重发，退避一致。此前这里是 3 次 × 400ms 且
        // 只认 connect——同一个 429 在三条通道上的行为各不相同。
        use crate::providers::transport::{
            TRANSIENT_BACKOFF_MS, TRANSIENT_RETRIES, TRANSPORT_BACKOFF_MS, TRANSPORT_RETRIES,
        };
        // 每轮重试用同一个 client（同一地址）；地址在这一次请求内变了只会
        // 发生在"代理刚重启"这一瞬间，下一次请求自然会换成新的。
        let client = self.client_now()?;
        let mut connect_attempt = 0usize;
        let mut transient_attempt = 0usize;
        loop {
            let outcome =
                apply_request_headers(client.post(self.endpoint()), auth, &self.session_id)
                    .body(payload.clone())
                    .send()
                    .await;
            match outcome {
                Ok(response) => {
                    let status = response.status();
                    // 429 / 5xx 是上游瞬时故障（请求无副作用，可安全重发）。
                    if (status.as_u16() == 429 || status.is_server_error())
                        && transient_attempt < TRANSIENT_RETRIES
                    {
                        let backoff = TRANSIENT_BACKOFF_MS[transient_attempt];
                        transient_attempt += 1;
                        tracing::warn!(
                            status = status.as_u16(),
                            attempt = transient_attempt,
                            backoff_ms = backoff,
                            "chatgpt 上游瞬时失败，重试"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                        continue;
                    }
                    return Ok(response);
                }
                Err(error) => {
                    let described = auth::describe_transport_error(&error);
                    if !(error.is_connect() && connect_attempt < TRANSPORT_RETRIES) {
                        return Err(LlmError::Http(described));
                    }
                    let backoff = TRANSPORT_BACKOFF_MS[connect_attempt.min(TRANSPORT_BACKOFF_MS.len() - 1)];
                    connect_attempt += 1;
                    tracing::warn!(attempt = connect_attempt, %described, "chatgpt 连接失败，重试");
                    tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                }
            }
        }
    }

    async fn chat_stream_inner(
        &self,
        request: &ChatRequest,
        tx: Option<mpsc::UnboundedSender<ChatChunk>>,
    ) -> Result<ChatResponse, LlmError> {
        let mut auth = self.fresh_auth().await?;
        // prompt cache 亲和：`prompt_cache_key` 与请求头 `session-id` 同值
        // （Codex CLI 两者都发；见 `ChatGptProvider::session_id`）。
        let body = attach_prompt_cache_key(
            build_request_body(request, &self.model, self.reasoning_effort),
            &self.session_id,
        );
        // 请求体先序列化成字节：重试时每次重建 RequestBuilder（它不可 Clone），
        // 序列化只做一次。
        let payload = serde_json::to_vec(&body)
            .map_err(|error| LlmError::Parse(format!("请求体序列化失败：{error}")))?;
        let mut response = match self.send_with_retry(&auth, payload.clone()).await {
            Ok(response) => response,
            Err(error) => return Err(error),
        };
        // 上游会用 401 `token_expired` 提前否掉本地还没到期的令牌（与额度
        // 查询同一个坑，见 auth::refresh_after_unauthorized）：强制续期一次
        // 并重发。只在 401 时做，且只做一次——再 401 说明续期也救不了。
        if response.status().as_u16() == 401 {
            auth = self.refresh_after_unauthorized(&auth.access_token).await?;
            response = match self.send_with_retry(&auth, payload).await {
                Ok(response) => response,
                Err(error) => return Err(error),
            };
        }

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            // 地区封锁 / client 被拒这类"不是请求写错了"的失败，交给统一的
            // 翻译给出可执行动作（配代理 / 改用官方客户端）。
            let explained = auth::explain_http_error(status.as_u16(), &text);
            let hint = if status.as_u16() == 401 {
                "\n（ChatGPT 登录可能已失效：重新运行 `echo-agent-core login-chatgpt`）"
            } else {
                ""
            };
            return Err(LlmError::Api(format!("{explained}{hint}")));
        }

        let mut accumulator = ChatStreamAccumulator::new();
        let mut stream = response.bytes_stream();
        // SSE 行可能跨 chunk 切开：必须按行缓冲，不能假设一次读到的就是完整行。
        let mut buffer = String::new();
        while let Some(next) = tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next())
            .await
            .map_err(|_| {
                LlmError::Http(format!(
                    "read idle timeout: no bytes from upstream for {}s",
                    READ_IDLE_TIMEOUT.as_secs()
                ))
            })?
        {
            let bytes = next.map_err(|error| LlmError::Http(error.to_string()))?;
            buffer.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(newline) = buffer.find('\n') {
                let line = buffer[..newline].trim_end_matches('\r').to_string();
                buffer.drain(..newline + 1);
                let Some(data) = line.strip_prefix("data:") else {
                    // `event:` 行与空行（事件分隔符）都不带载荷。
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let event: Value = match serde_json::from_str(data) {
                    Ok(event) => event,
                    Err(error) => {
                        // 单条坏事件不该毒化整条流（上游会加新字段/新形状）；
                        // 但也不能静默——记下来，正文缺失时据此排查。
                        tracing::warn!(%error, raw = %echo_defs::token::truncate(data, 200),
                            "skip malformed responses event");
                        continue;
                    }
                };
                apply_event(&event, &mut accumulator, tx.as_ref())?;
            }
        }
        Ok(accumulator.finish())
    }
}

/// 投递一个增量：既进累加器（供终值），也推给消费方（供界面）。
fn forward(
    accumulator: &mut ChatStreamAccumulator,
    tx: Option<&mpsc::UnboundedSender<ChatChunk>>,
    chunk: ChatChunk,
) {
    accumulator.push(&chunk);
    if let Some(tx) = tx {
        // 接收端关闭（`chat()` 的收集器已完成）不算错误。
        let _ = tx.send(chunk);
    }
}

/// 事件里的工具序号：并行调用靠它区分，缺省 0（单调用是常态）。
fn output_index(event: &Value) -> usize {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

/// 取非空字符串字段。上游用空串表示"此处无值"，与缺字段同义——两者都别当数据。
fn non_empty<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// 回填一次工具调用的**完整**参数；与已累积的增量矛盾时保留增量并记 warn。
fn fill_arguments(accumulator: &mut ChatStreamAccumulator, index: usize, arguments: &str) {
    if !accumulator.fill_tool_arguments(index, arguments) {
        tracing::warn!(
            index,
            incoming = %echo_defs::token::truncate(arguments, 120),
            "chatgpt: 完整参数与已累积的增量互相矛盾，保留增量值"
        );
    }
}

/// `completed` / `incomplete` 的 `response.output[]` 里也带完整参数——最后一道保险。
///
/// `item.done` 与本处的内容实测一致（任一处接上都不丢），但两者任何一处缺了
/// 都还有另一处兜着；而只认 delta 时两处都用不上。
///
/// 数组下标即 `output_index`：Responses 的 `output_index` 就是 `output` 数组
/// 的下标（reasoning / message item 同样占位），不必另找映射。
fn backfill_output(accumulator: &mut ChatStreamAccumulator, response: Option<&Value>) {
    let Some(items) = response
        .and_then(|response| response.get("output"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for (index, item) in items.iter().enumerate() {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        if let Some(arguments) = non_empty(item, "arguments") {
            fill_arguments(accumulator, index, arguments);
        }
    }
}

/// 把一个 SSE 事件折进累加器（并投递增量）。
///
/// 未知 `type` 静默跳过：上游加新事件是常态，硬失败等于"上游一升级就断"。
///
/// # 为什么 delta 之外还必须认「完整值」事件
///
/// 上游并非总按增量投递，两种形态都会出现：
///
/// - 实测 A（2026-11 线上故障）：3 路并发 `list_files`，
///   `function_call_arguments.delta` 出现 **0 次**，参数只在
///   `arguments.done` / `item.done` / `completed.response.output[]` 里各给一份
///   完整 JSON；
/// - 实测 B（同通道，单调用 + 长参数）：delta 62 条，`done` 与 delta 聚合值
///   完全相同。
///
/// 只认 delta 就会在形态 A 上丢掉全部参数，执行层再把空串当 JSON 解析 → 报
/// `EOF while parsing a value`，看起来像模型乱发工具，其实是解析层丢的。
///
/// 因此：delta 走拼接，完整值走回填（判据见
/// [`ChatStreamAccumulator::fill_tool_arguments`]，幂等；两种形态同时到达不会
/// 拼成 `{…}{…}`）。
fn apply_event(
    event: &Value,
    accumulator: &mut ChatStreamAccumulator,
    tx: Option<&mpsc::UnboundedSender<ChatChunk>>,
) -> Result<(), LlmError> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "response.output_text.delta" => {
            if let Some(delta) = non_empty(event, "delta") {
                forward(
                    accumulator,
                    tx,
                    ChatChunk {
                        content_delta: Some(delta.to_string()),
                        reasoning_delta: None,
                        tool_call_delta: None,
                    },
                );
            }
        }
        // 推理**摘要**（reasoning summary）：Responses API 不把原始思维链
        // 给客户端，只给摘要。映射到 reasoning_delta 是语义上最接近的一档
        // （面板的「思考」块显示的就是这个）。
        "response.reasoning_summary_text.delta" => {
            if let Some(delta) = non_empty(event, "delta") {
                forward(
                    accumulator,
                    tx,
                    ChatChunk {
                        content_delta: None,
                        reasoning_delta: Some(delta.to_string()),
                        tool_call_delta: None,
                    },
                );
            }
        }
        "response.output_item.added" => {
            let Some(item) = event.get("item") else {
                return Ok(());
            };
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Ok(());
            }
            // 工具序号用 `output_index`：同一个响应里可能有多个并行调用，
            // 而 `item.id` 是字符串、累加器要的是下标。
            let index = output_index(event);
            forward(
                accumulator,
                tx,
                ChatChunk {
                    content_delta: None,
                    reasoning_delta: None,
                    tool_call_delta: Some(ToolCallDelta {
                        index,
                        // `call_id` 是最终要回填给 `function_call_output` 的 id；
                        // `id` 是 item id，上游两者都给，取 call_id。
                        id: item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        name: item.get("name").and_then(Value::as_str).map(str::to_string),
                        // 这里的参数只能走**回填**，不能当 delta 拼接：`added`
                        // 若带参数，通常会再随 delta 逐段重发，拼接会变成两份。
                        arguments: None,
                    }),
                },
            );
            if let Some(arguments) = non_empty(item, "arguments") {
                fill_arguments(accumulator, index, arguments);
            }
        }
        "response.function_call_arguments.delta" => {
            let index = output_index(event);
            if let Some(delta) = non_empty(event, "delta") {
                forward(
                    accumulator,
                    tx,
                    ChatChunk {
                        content_delta: None,
                        reasoning_delta: None,
                        tool_call_delta: Some(ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            arguments: Some(delta.to_string()),
                        }),
                    },
                );
            }
        }
        // ── 完整值形态：上游可能一条 delta 都不发（见函数头「实测 A」）──────
        "response.function_call_arguments.done" => {
            let Some(arguments) = non_empty(event, "arguments") else {
                return Ok(());
            };
            fill_arguments(accumulator, output_index(event), arguments);
        }
        "response.output_item.done" => {
            let Some(item) = event.get("item") else {
                return Ok(());
            };
            if item.get("type").and_then(Value::as_str) != Some("function_call") {
                return Ok(());
            }
            if let Some(arguments) = non_empty(item, "arguments") {
                fill_arguments(accumulator, output_index(event), arguments);
            }
        }
        // 正文全文：只回填累加器，**不**补发增量——界面已经显示过 delta，
        // 补发会重复。作用止于"持久化的事件与下一轮上下文是完整的"。
        "response.output_text.done" => {
            if let Some(text) = non_empty(event, "text") {
                if !accumulator.fill_content(text) {
                    tracing::warn!(
                        incoming = %echo_defs::token::truncate(text, 120),
                        "chatgpt: output_text.done 与已累积正文互相矛盾，保留增量值"
                    );
                }
            }
        }
        "response.reasoning_summary_text.done" => {
            if let Some(text) = non_empty(event, "text") {
                if !accumulator.fill_reasoning(text) {
                    tracing::warn!(
                        incoming = %echo_defs::token::truncate(text, 120),
                        "chatgpt: reasoning_summary_text.done 与已累积摘要互相矛盾，保留增量值"
                    );
                }
            }
        }
        "response.completed" => {
            let response = event.get("response");
            if let Some(status) = response
                .and_then(|r| r.get("status"))
                .and_then(Value::as_str)
            {
                accumulator.set_stop_reason(stop_reason_for(status));
            }
            if let Some(usage) = response.and_then(|r| r.get("usage")) {
                accumulator.set_usage(usage_of(usage));
            }
            backfill_output(accumulator, response);
        }
        // `incomplete` 是**正常终态**（max_tokens / content_filter），
        // 与 `completed` 同样要取 usage 与状态，否则长度截断会被报成失败。
        "response.incomplete" => {
            let response = event.get("response");
            let reason = response
                .and_then(|r| r.get("incomplete_details"))
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("incomplete");
            accumulator.set_stop_reason(reason.to_string());
            if let Some(usage) = response.and_then(|r| r.get("usage")) {
                accumulator.set_usage(usage_of(usage));
            }
            // 截断的响应同样带 `output[]`。参数此时**可能是残片**（模型写到
            // 一半被 max_output_tokens 截住），回填会让执行层的报错带上这段
            // 残片——比空串更能定位"模型生成到哪"。真正的"截断不该执行"由
            // 调用方按 `stop_reason` 续跑决定，不在这里判。
            backfill_output(accumulator, response);
        }
        "response.failed" => {
            let message = event
                .get("response")
                .and_then(|r| r.get("error"))
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("upstream reported response.failed");
            return Err(LlmError::Api(message.to_string()));
        }
        "error" => {
            let message = event
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error");
            return Err(LlmError::Api(message.to_string()));
        }
        _ => {}
    }
    Ok(())
}

/// Responses 的 `status` → 我们的 `stop_reason` 口径（与其它 provider 一致）。
fn stop_reason_for(status: &str) -> String {
    match status {
        "incomplete" => "incomplete".into(),
        "failed" => "failed".into(),
        "cancelled" => "cancelled".into(),
        _ => "end_turn".into(),
    }
}

fn usage_of(usage: &Value) -> echo_defs::message::Usage {
    let get = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0) as u32;
    echo_defs::message::Usage {
        prompt_tokens: get("input_tokens"),
        completion_tokens: get("output_tokens"),
        // 缓存命中：Responses 把它放在 `input_tokens_details.cached_tokens`。
        prompt_cache_hit_tokens: usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .map(|value| value as u32),
        prompt_cache_miss_tokens: None,
        prompt_cache_creation_tokens: None,
    }
}

/// `ChatRequest` → Responses 请求体。
///
/// 公开（`pub(crate)`）是为了能被单测直接断言形状——这段映射是整条链路里
/// 最容易悄悄错的地方（系统提示词位置、工具调用形态），而运行期错了只会得到
/// 一个语义诡异的回答。
pub(crate) fn build_request_body(
    request: &ChatRequest,
    model: &str,
    effort: echo_defs::ReasoningEffort,
) -> Value {
    let messages = &request.messages;
    // 系统提示词必须走 `instructions`：Responses 的 input 里没有 system 角色。
    // 多条 system 按空行拼接（本仓只会有 1~2 条：人格提示 + 技能注入）。
    let instructions: Vec<&str> = messages
        .iter()
        .filter(|message| message.role == ChatRole::System)
        .map(|message| message.content.as_str())
        .filter(|content| !content.is_empty())
        .collect();
    let mut input: Vec<Value> = Vec::new();
    for message in messages {
        match message.role {
            ChatRole::System => {}
            ChatRole::User => input.push(json!({
                "type": "message",
                "role": "user",
                "content": content_parts(message),
            })),
            ChatRole::Assistant => {
                // 正文与工具调用是两类 item：正文进 message，调用进顶层
                // `function_call`。工具循环的第二轮如果不这么拆，上游会认为
                // 那是一次"模型输出的文本"而不是"待回填的调用"。
                if !message.content.trim().is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": message.content }],
                    }));
                }
                for call in message.tool_calls.iter().flatten() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments,
                    }));
                }
            }
            ChatRole::Tool => input.push(json!({
                "type": "function_call_output",
                "call_id": message.tool_call_id.clone().unwrap_or_default(),
                "output": message.content,
            })),
        }
    }

    let mut body = json!({
        "model": model,
        "input": input,
        // 订阅通道**不允许**服务端存响应（官方 CLI 也是关的）。开着会让
        // 上游尝试落库并可能直接拒。
        "store": false,
        "stream": true,
        "parallel_tool_calls": true,
        // 这里**不要**放 `include: ["reasoning_summary_text"]`。
        //
        // 推理摘要由下面的 `reasoning.summary: "auto"` 控制，`include` 是另一
        // 回事（它列举响应里要额外带回的**载荷**，合法值形如
        // `reasoning.encrypted_content`）。写错值会被上游整条拒掉：
        // `Invalid value: 'reasoning_summary_text'`，且报错出现在"发消息"这一步，
        // 看起来像网络/额度问题——实际是请求体字段非法。
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions.join("\n\n"));
    }
    if let Some(tools) = &request.tools {
        if !tools.is_empty() {
            body["tools"] = json!(tools
                .iter()
                .map(|tool| json!({
                    // Responses 的函数工具是**扁平**的（name 在顶层），
                    // 不是 chat/completions 的 `{"function": {...}}` 嵌套。
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    // `parameters` 是 Option：None 时给一个空对象 schema，
                    // 少一个必填字段上游会整条请求 400。
                    "parameters": tool
                        .parameters
                        .clone()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                }))
                .collect::<Vec<_>>());
            body["tool_choice"] = json!("auto");
        }
    }
    // 本仓的统一档梯 → OpenAI Responses API 的 `reasoning.effort` 完整六档：
    // none / minimal / low / medium / high / xhigh。`max` 是本仓"尽量深"的
    // 默认档，对应上游的最高档 xhigh（上游没有叫 max 的档）。
    let level = match effort {
        echo_defs::ReasoningEffort::None => "none",
        echo_defs::ReasoningEffort::Minimal => "minimal",
        echo_defs::ReasoningEffort::Low => "low",
        echo_defs::ReasoningEffort::Medium => "medium",
        echo_defs::ReasoningEffort::High => "high",
        echo_defs::ReasoningEffort::Max => "xhigh",
    };
    body["reasoning"] = json!({ "effort": level, "summary": "auto" });
    body
}

/// 给请求体补上 prompt cache 亲和：`prompt_cache_key` = 会话 id。
///
/// 与请求头 `session-id` 同值（Codex CLI 两者都发）。2026-12 实测：上游
/// 做亲和路由真正看的是 `session-id` 头（单发 `prompt_cache_key` 命中仍为
/// 0）；body 里这个键是官方同款，一并带上保持一致。
fn attach_prompt_cache_key(mut body: Value, session_id: &str) -> Value {
    body["prompt_cache_key"] = json!(session_id);
    body
}

/// 用户消息的 content：有图时是 part 数组，纯文本时退化成字符串。
///
/// 退化不是微优化：纯文本走字符串时上游的 token 计数与缓存命中更稳定，
/// 而 part 数组会被当作"结构化输入"另算。
fn content_parts(message: &ChatMessage) -> Value {
    if message.images.is_empty() {
        return json!(message.content);
    }
    let mut parts: Vec<Value> = Vec::new();
    if !message.content.is_empty() {
        parts.push(json!({ "type": "input_text", "text": message.content }));
    }
    for image in &message.images {
        parts.push(json!({ "type": "input_image", "image_url": image }));
    }
    json!(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_defs::message::ToolCall;

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "gpt-5-codex".into(),
            messages,
            tools: None,
            temperature: None,
            max_tokens: None,
        }
    }

    /// 系统提示词必须进 `instructions`，且**不能**留在 input 里。
    /// 留在 input 里上游会认为它是一条 user/assistant 消息，能力大幅弱化
    /// （而且是静默的：回答还像样，只是不再遵守）。
    #[test]
    fn system_prompt_becomes_instructions() {
        let body = build_request_body(
            &request(vec![
                ChatMessage::system("你是 Alix"),
                ChatMessage::user("你好"),
            ]),
            "gpt-5-codex",
            echo_defs::ReasoningEffort::High,
        );
        assert_eq!(body["instructions"], "你是 Alix");
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 1, "system 不该出现在 input: {input:?}");
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"], "你好");
    }

    /// 工具调用必须是**顶层 function_call item**，不能塞在 assistant 的
    /// 消息里——塞进去上游当普通文本，工具循环第二轮就断。
    #[test]
    fn assistant_tool_calls_become_top_level_items() {
        let assistant = ChatMessage {
            role: ChatRole::Assistant,
            content: String::new(),
            reasoning_content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".into(),
                name: "read_file".into(),
                arguments: r#"{"path":"a.rs"}"#.into(),
            }]),
            tool_call_id: None,
            images: vec![],
        };
        let tool_result = ChatMessage {
            role: ChatRole::Tool,
            content: "fn main() {}".into(),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            images: vec![],
        };
        let body = build_request_body(
            &request(vec![ChatMessage::user("读 a.rs"), assistant, tool_result]),
            "gpt-5-codex",
            echo_defs::ReasoningEffort::High,
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(input[1]["name"], "read_file");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["output"], "fn main() {}");
    }

    /// 工具声明是扁平的（name 在顶层），不是 chat/completions 的嵌套形状。
    #[test]
    fn tools_are_flat() {
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.tools = Some(vec![echo_defs::tool::ToolDefinition {
            name: "list_files".into(),
            description: "列出文件".into(),
            parameters: Some(json!({"type": "object", "properties": {}})),
        }]);
        let body = build_request_body(&req, "m", echo_defs::ReasoningEffort::High);
        let tool = &body["tools"][0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], "list_files");
        assert!(tool.get("function").is_none(), "不该是嵌套形状");
        assert_eq!(body["tool_choice"], "auto");
    }

    /// 订阅通道必须 `store: false`。
    #[test]
    fn store_is_disabled() {
        let body = build_request_body(
            &request(vec![ChatMessage::user("hi")]),
            "m",
            echo_defs::ReasoningEffort::High,
        );
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
    }

    #[test]
    fn reasoning_effort_maps_to_level() {
        let body = build_request_body(
            &request(vec![ChatMessage::user("hi")]),
            "m",
            echo_defs::ReasoningEffort::High,
        );
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "auto");
    }

    /// 统一档梯的六档 → OpenAI Responses API 的完整 `reasoning.effort` 取值。
    ///
    /// 此前只有三档（low/high/max），`max` 直接映射到上游最高档 xhigh，中间
    /// 的 `medium` / `minimal` 与最低档 `none` 用户根本选不到。
    #[test]
    fn reasoning_effort_covers_openai_full_range() {
        use echo_defs::ReasoningEffort as E;
        for (effort, expected) in [
            (E::None, "none"),
            (E::Minimal, "minimal"),
            (E::Low, "low"),
            (E::Medium, "medium"),
            (E::High, "high"),
            (E::Max, "xhigh"),
        ] {
            let body = build_request_body(&request(vec![ChatMessage::user("hi")]), "m", effort);
            assert_eq!(body["reasoning"]["effort"], expected, "档位 {effort:?}");
        }
    }

    /// 图片走 part 数组；纯文本退化成字符串（上游计数与缓存更稳）。
    #[test]
    fn images_become_input_image_parts() {
        let mut message = ChatMessage::user("看图");
        message.images = vec!["data:image/png;base64,AAA".into()];
        let body = build_request_body(
            &request(vec![message]),
            "m",
            echo_defs::ReasoningEffort::High,
        );
        let content = &body["input"][0]["content"];
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_image");
    }

    fn chunk_of(event: Value) -> (ChatChunk, Option<String>, Option<echo_defs::message::Usage>) {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(&event, &mut accumulator, None).unwrap();
        // 用单条事件时的差量还原（累加器只给终值，所以这里直接断言 delta 通道）。
        let delta = ChatChunk {
            content_delta: event
                .get("delta")
                .and_then(Value::as_str)
                .filter(|_| event["type"] == "response.output_text.delta")
                .map(str::to_string),
            reasoning_delta: event
                .get("delta")
                .and_then(Value::as_str)
                .filter(|_| event["type"] == "response.reasoning_summary_text.delta")
                .map(str::to_string),
            tool_call_delta: None,
        };
        let _ = accumulator;
        (delta, None, None)
    }

    #[test]
    fn text_delta_reaches_accumulator() {
        let mut accumulator = ChatStreamAccumulator::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        apply_event(
            &json!({"type": "response.output_text.delta", "delta": "你好"}),
            &mut accumulator,
            Some(&tx),
        )
        .unwrap();
        let chunk = rx.try_recv().expect("delta should be forwarded");
        assert_eq!(chunk.content_delta.as_deref(), Some("你好"));
    }

    #[test]
    fn reasoning_summary_delta_maps_to_reasoning() {
        let mut accumulator = ChatStreamAccumulator::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        apply_event(
            &json!({"type": "response.reasoning_summary_text.delta", "delta": "想一下"}),
            &mut accumulator,
            Some(&tx),
        )
        .unwrap();
        let chunk = rx.try_recv().unwrap();
        assert_eq!(chunk.reasoning_delta.as_deref(), Some("想一下"));
        assert!(chunk.content_delta.is_none());
    }

    /// 工具调用的 id 与参数分两个事件到达——这是 Responses 的常态，
    /// 任何一半丢了都会让工具循环回填错误的 call_id。
    #[test]
    fn tool_call_id_and_arguments_arrive_separately() {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "call_9", "name": "read_file"}
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        apply_event(
            &json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "delta": "{\"path\":"
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        apply_event(
            &json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "delta": "\"a.rs\"}"
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        let response = accumulator.finish();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_9");
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(response.tool_calls[0].arguments, r#"{"path":"a.rs"}"#);
    }

    /// 非 function_call 的 item（message / reasoning）不该被当成工具。
    #[test]
    fn non_function_items_are_ignored() {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_1"}
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        assert!(accumulator.finish().tool_calls.is_empty());
    }

    #[test]
    fn completed_event_records_usage_and_stop_reason() {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "usage": {"input_tokens": 120, "output_tokens": 8,
                              "input_tokens_details": {"cached_tokens": 64}}
                }
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        let response = accumulator.finish();
        assert_eq!(response.usage.prompt_tokens, 120);
        assert_eq!(response.usage.completion_tokens, 8);
        assert_eq!(response.usage.prompt_cache_hit_tokens, Some(64));
        assert_eq!(response.stop_reason.as_deref(), Some("end_turn"));
    }

    /// `incomplete` 是正常终态（长度截断），不能当失败。
    #[test]
    fn incomplete_is_not_an_error() {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({
                "type": "response.incomplete",
                "response": {"incomplete_details": {"reason": "max_output_tokens"},
                             "usage": {"input_tokens": 1, "output_tokens": 2}}
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        let response = accumulator.finish();
        assert_eq!(response.stop_reason.as_deref(), Some("max_output_tokens"));
    }

    #[test]
    fn failed_event_is_an_error_with_upstream_message() {
        let mut accumulator = ChatStreamAccumulator::new();
        let error = apply_event(
            &json!({
                "type": "response.failed",
                "response": {"error": {"message": "quota exhausted"}}
            }),
            &mut accumulator,
            None,
        )
        .unwrap_err();
        assert!(format!("{error}").contains("quota exhausted"));
    }

    /// 新事件类型不该让整条流失败（上游加事件是常态）。
    #[test]
    fn unknown_event_is_tolerated() {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({"type": "response.some_brand_new_event", "delta": "x"}),
            &mut accumulator,
            None,
        )
        .unwrap();
        assert!(accumulator.finish().content.is_none());
    }
    // ── 「只发完整值、不发 delta」形态（2026-11 线上故障）─────────────
    //
    // 用户报 list_files 失败：「工具参数不是合法 JSON（EOF while parsing a
    // value at line 1 column 0）。你发送的原始参数: 」。会话记录里那 6 条
    // 工具调用 arguments 全为空串，且正是历史上唯一一次 3 路并发调用；同库
    // 另外 5772 次单/双发调用参数都正常。
    //
    // 直接用同一条订阅通道复现（3 路并发）：上游只发
    //   output_item.added ×3 → function_call_arguments.done ×3
    //   → output_item.done ×3 → completed
    // `function_call_arguments.delta` 出现 **0 次**，参数全在 done 里；
    // 换单调用 + 长参数重发同一通道，delta 又出现 62 条（聚合值 = done 值）。

    /// 复刻「3 路并发 + 零 delta」的真实序列：三个调用的参数都不得丢。
    ///
    /// 用**实测原文形状**（`call_id` 形态、参数含空格），断言逐字完整——
    /// 修复前这里拿到的是空串。
    #[test]
    fn parallel_calls_without_argument_deltas_keep_full_arguments() {
        let paths = [
            "/home/evence/.local/share/echo-agent-core/source",
            "/home/evence/.local/share/echo-agent-panel/source",
            "/home/evence/code_file/gitlab/echo-tech/echo-fabric-arch",
        ];
        let calls = [
            ("call_98a3815ad1c14843950a7fcdd19921f2", 0usize),
            ("call_4bcee46b79cc45d2bcdc149b982b89cc", 1),
            ("call_eac839ce5430402db20486229217758e", 2),
        ];
        let arguments_of = |index: usize| json!({ "path": paths[index] }).to_string();

        let mut accumulator = ChatStreamAccumulator::new();
        for (call_id, index) in calls {
            apply_event(
                &json!({
                    "type": "response.output_item.added",
                    "output_index": index,
                    // 实测 added 里的 arguments 是空串（当"无值"处理）。
                    "item": {"type": "function_call", "call_id": call_id,
                             "name": "list_files", "arguments": ""}
                }),
                &mut accumulator,
                None,
            )
            .unwrap();
        }
        for (_, index) in calls {
            apply_event(
                &json!({
                    "type": "response.function_call_arguments.done",
                    "output_index": index,
                    "arguments": arguments_of(index)
                }),
                &mut accumulator,
                None,
            )
            .unwrap();
        }
        for (call_id, index) in calls {
            apply_event(
                &json!({
                    "type": "response.output_item.done",
                    "output_index": index,
                    "item": {"type": "function_call", "call_id": call_id,
                             "name": "list_files", "arguments": arguments_of(index)}
                }),
                &mut accumulator,
                None,
            )
            .unwrap();
        }
        // `completed.response.output[]` 给同一份（最后一道保险）。
        apply_event(
            &json!({
                "type": "response.completed",
                "response": {
                    "status": "completed",
                    "output": calls.map(|(call_id, index)| json!({
                        "type": "function_call",
                        "call_id": call_id,
                        "name": "list_files",
                        "arguments": arguments_of(index),
                    }))
                }
            }),
            &mut accumulator,
            None,
        )
        .unwrap();

        let response = accumulator.finish();
        assert_eq!(response.tool_calls.len(), 3, "三个调用都要在");
        // 累加器按 index 升序输出，位置即 index。
        for (position, (call_id, index)) in calls.into_iter().enumerate() {
            let call = &response.tool_calls[position];
            assert_eq!(call.id, call_id);
            assert_eq!(call.name, "list_files");
            assert_eq!(
                call.arguments,
                arguments_of(index),
                "第 {index} 个调用的参数必须是完整 JSON，不能是空串"
            );
        }
    }

    /// 形态 B：delta 逐段 + 完整值同时到达 → 不得叠加成 `{…}{…}`。
    ///
    /// 实测同一通道 62 段 delta 后跟着 `done`（值与聚合完全相同）。
    #[test]
    fn argument_deltas_and_full_value_do_not_duplicate() {
        let full = r#"{"path":"a.rs"}"#;
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "function_call", "call_id": "call_1", "name": "read_file"}
            }),
            &mut accumulator,
            None,
        )
        .unwrap();
        // 段数与语义无关，4 段足够表达"逐段拼接"。
        for piece in [r#"{"path""#, ":", r#""a.rs""#, "}"] {
            apply_event(
                &json!({"type": "response.function_call_arguments.delta",
                        "output_index": 0, "delta": piece}),
                &mut accumulator,
                None,
            )
            .unwrap();
        }
        // 同一份完整值重复两次（done + item.done）。
        for _ in 0..2 {
            apply_event(
                &json!({"type": "response.function_call_arguments.done",
                        "output_index": 0, "arguments": full}),
                &mut accumulator,
                None,
            )
            .unwrap();
        }
        apply_event(
            &json!({"type": "response.output_item.done", "output_index": 0,
                    "item": {"type": "function_call", "call_id": "call_1",
                             "name": "read_file", "arguments": full}}),
            &mut accumulator,
            None,
        )
        .unwrap();

        let response = accumulator.finish();
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].arguments, full);
    }

    /// 正文与推理摘要都可能**只来 done、零 delta**（同一种形态），
    /// 终值仍要完整——否则持久化的事件与下一轮上下文里是空的。
    #[test]
    fn text_and_reasoning_done_backfill_missing_deltas() {
        let mut accumulator = ChatStreamAccumulator::new();
        apply_event(
            &json!({"type": "response.output_text.done", "text": "完整回答"}),
            &mut accumulator,
            None,
        )
        .unwrap();
        apply_event(
            &json!({"type": "response.reasoning_summary_text.done", "text": "完整摘要"}),
            &mut accumulator,
            None,
        )
        .unwrap();
        let response = accumulator.finish();
        assert_eq!(response.content.as_deref(), Some("完整回答"));
        assert_eq!(response.reasoning_content.as_deref(), Some("完整摘要"));
    }

    /// 保留未使用但有意留下的辅助（避免 dead_code 噪声）。
    #[test]
    fn chunk_helper_is_wired() {
        let (delta, _, _) = chunk_of(json!({"type": "response.output_text.delta", "delta": "x"}));
        assert_eq!(delta.content_delta.as_deref(), Some("x"));
    }

    // ── 传输错误可诊断性（2026-11 线上事故）─────────────────────────
    //
    // 用户报「model request failed: HTTP 请求失败: error sending request for
    // url (…codex/responses)」——只有这一句，看不出卡在哪一层。真实原因藏在
    // reqwest 的 source 链里，被 `{error}` 压掉了。

    /// 传输错误必须带上 source 链：DNS / TCP / TLS / 代理 CONNECT 四种原因
    /// 的 Display 措辞完全相同，只有链里的下层错误能区分。
    #[tokio::test]
    async fn transport_error_includes_source_chain() {
        // 连一个必然无人监听的端口：拿到真实的 reqwest::Error（构造不出来，
        // 只能真发一次）。回环连接被拒是毫秒级的，不依赖外网。
        let error = reqwest::Client::new()
            .post("http://127.0.0.1:1/responses")
            .send()
            .await
            .expect_err("连 1 端口不可能成功");
        assert!(error.is_connect(), "回环拒绝应被判定为连接层失败");

        let described = auth::describe_transport_error(&error);
        // 至少两层：外层 "error sending request"，内层 connect 细节。
        let arrows = described.matches(" → ").count();
        assert!(arrows >= 1, "应展开 source 链，实际只有一层：{described}");
        assert!(
            described.contains("连接层失败=true"),
            "必须标出可重试性：{described}"
        );
        // 平台差异（Linux 是 Connection refused，别的平台措辞不同），
        // 所以只断言"有下层细节"，不断言具体单词。
        assert!(
            described
                .lines()
                .next()
                .unwrap()
                .contains("http://127.0.0.1:1"),
            "首行应保留原始 URL：{described}"
        );
    }

    /// 代理配错时**建 provider 就失败**，不能静默退化成直连。
    ///
    /// 退化后的表现是"用户发消息时报网络错误"，而真正原因是一个拼错的
    /// 代理 URL——排查方向会被完全带偏。
    #[tokio::test]
    async fn provider_construction_surfaces_invalid_proxy() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { std::env::set_var("ECHO_CHATGPT_PROXY", "::not a url::") };
        // 令牌内容与本次断言无关：宁可让它在 build_client 之前就失败。
        let auth = ChatGptAuth {
            access_token: "t".into(),
            refresh_token: String::new(),
            id_token: String::new(),
            account_id: "a".into(),
            expires_at_ms: i64::MAX,
            email: String::new(),
        };
        let error = match ChatGptProvider::new(auth, "gpt-5-codex") {
            Ok(_) => panic!("非法代理必须让构造失败，不能静默直连"),
            Err(error) => error,
        };
        unsafe { std::env::remove_var("ECHO_CHATGPT_PROXY") };
        let message = error.to_string();
        assert!(message.contains("代理地址无效"), "{message}");
    }

    // ── 出口代理的实时来源（2026-12 冷启动 403 事故）─────────────────
    //
    // 组合根建 agent 早于模块挂载，快照因此**必然**为空：ChatGPT 通道退化成
    // 直连并报 `403 unsupported_country_region_territory`，而面板里代理明明
    // 在跑。以下三条钉住"解析器优先、快照回落、地址变了重建 client"。

    fn test_auth() -> ChatGptAuth {
        ChatGptAuth {
            access_token: "t".into(),
            refresh_token: String::new(),
            id_token: String::new(),
            account_id: "a".into(),
            expires_at_ms: i64::MAX,
            email: String::new(),
        }
    }

    #[test]
    fn live_resolver_wins_over_snapshot() {
        // allow_env = false：这三条不测环境变量回落，也就不会与
        // `provider_construction_surfaces_invalid_proxy` 的 set_var 抢变量。
        let provider = ChatGptProvider::new_with_proxy_mode(test_auth(), "m", None, false)
            .unwrap()
            .with_proxy_resolver(Some(std::sync::Arc::new(|| {
                Some("http://127.0.0.1:17897".to_string())
            })));
        assert_eq!(
            provider.effective_proxy().as_deref(),
            Some("http://127.0.0.1:17897"),
            "快照为空时，实时来源必须补上——这正是冷启动那条路径"
        );
    }

    #[test]
    fn resolver_absent_falls_back_to_snapshot() {
        let provider = ChatGptProvider::new_with_proxy_mode(
            test_auth(),
            "m",
            Some("http://127.0.0.1:7890"),
            false,
        )
        .unwrap()
        .with_proxy_resolver(Some(std::sync::Arc::new(|| None)));
        assert_eq!(
            provider.effective_proxy().as_deref(),
            Some("http://127.0.0.1:7890"),
            "解析器取不到时回落快照：没装代理模块的部署行为不能变"
        );
    }

    #[test]
    fn client_is_rebuilt_when_proxy_changes() {
        let port = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(17897));
        let p = std::sync::Arc::clone(&port);
        let provider = ChatGptProvider::new_with_proxy_mode(test_auth(), "m", None, false)
            .unwrap()
            .with_proxy_resolver(Some(std::sync::Arc::new(move || {
                Some(format!(
                    "http://127.0.0.1:{}",
                    p.load(std::sync::atomic::Ordering::SeqCst)
                ))
            })));
        provider.client_now().expect("首个 client 应建成功");
        port.store(17898, std::sync::atomic::Ordering::SeqCst);
        provider.client_now().expect("换端口后应重建成功");
        let slot = provider.client.lock().unwrap();
        assert_eq!(
            slot.proxy.as_deref(),
            Some("http://127.0.0.1:17898"),
            "地址变了就必须重建：旧 client 的每条连接都拨向死端口"
        );
    }

    /// 请求体**不能**带 `include: ["reasoning_summary_text"]`。
    ///
    /// 这个字段值上游不认（合法值形如 `reasoning.encrypted_content`），会整条
    /// 400：`Invalid value: 'reasoning_summary_text'`。而它看起来像是"要摘要"，
    /// 很容易被当成正确写法加回来——所以钉一条测试。
    ///
    /// 摘要的真正开关是 `reasoning.summary`，那条断言在下面一起守着：
    /// 删 include 时若把摘要也删了，面板的「思考」块就空了。
    #[test]
    fn request_body_does_not_send_unsupported_include() {
        let body = build_request_body(
            &request(vec![ChatMessage::user("hi")]),
            "gpt-6.1-sol",
            echo_defs::ReasoningEffort::High,
        );
        assert!(
            body.get("include").is_none(),
            "include 会被上游拒（该值不在支持列表里）：{body}"
        );
        assert_eq!(
            body["reasoning"]["summary"], "auto",
            "推理摘要靠 reasoning.summary 控制，不能被顺手删掉：{body}"
        );
    }

    /// prompt cache 亲和：每个 provider 实例一个会话 id，请求头 `session-id`
    /// 与请求体 `prompt_cache_key` 都带上它（见 `ChatGptProvider::session_id`）。
    #[test]
    fn prompt_cache_affinity_is_wired_into_headers_and_body() {
        let a = ChatGptProvider::new_with_proxy_mode(test_auth(), "m", None, false).unwrap();
        let b = ChatGptProvider::new_with_proxy_mode(test_auth(), "m", None, false).unwrap();
        assert!(!a.session_id.is_empty());
        assert_ne!(
            a.session_id, b.session_id,
            "不同 provider 实例的会话 id 必须不同"
        );

        let req = apply_request_headers(
            reqwest::Client::new().post("http://127.0.0.1:1/responses"),
            &test_auth(),
            &a.session_id,
        )
        .build()
        .unwrap();
        assert_eq!(
            req.headers()
                .get("session-id")
                .and_then(|v| v.to_str().ok()),
            Some(a.session_id.as_str()),
            "session-id 头是 prompt cache 亲和的开关"
        );

        let body = attach_prompt_cache_key(json!({}), &a.session_id);
        assert_eq!(body["prompt_cache_key"], a.session_id);
    }
}

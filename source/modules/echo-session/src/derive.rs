//! Projection from the event log to model-facing messages, plus compaction.

use echo_defs::message::ChatMessage;
use echo_defs::token::{estimate_history_tokens, estimate_message_tokens};

use crate::event::{
    assistant_message, tool_result_message, user_message, CompactionEvent, SessionEvent,
};

/// Project the full model-facing message list from the log, honoring any
/// compaction events.
///
/// A compaction event covers the `replaced_count` events **before it**: those
/// events' projections are dropped and the summary stands in their place.
/// This is the lossless projection — nothing is trimmed for token budget
/// here; [`derive_messages`] applies the budget on top.
pub fn project_messages(log: &[SessionEvent]) -> Vec<ChatMessage> {
    // Mark event indices covered by compaction events.
    let mut covered = vec![false; log.len()];
    for (index, event) in log.iter().enumerate() {
        if let SessionEvent::Compaction(CompactionEvent { replaced_count, .. }) = event {
            let start = index.saturating_sub(*replaced_count);
            covered[start..index].fill(true);
        }
    }
    let mut messages = Vec::with_capacity(log.len());
    // The agent records each tool call as its own ToolCall event (the
    // assistant text reply is a separate event), so the log never contains an
    // assistant message carrying the tool_use blocks. Without a synthesized
    // assistant tool_use message, every following tool_result would orphan its
    // `tool_use_id` after a reload and the provider rejects the request.
    // Call ids already carried by a real AssistantMessage event are skipped.
    let mut covered_call_ids: std::collections::HashSet<String> = Default::default();
    let mut pending_tool_calls: Vec<echo_defs::message::ToolCall> = Vec::new();
    for (index, event) in log.iter().enumerate() {
        if covered[index] {
            continue;
        }
        match event {
            SessionEvent::UserMessage(event) => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls, &covered_call_ids);
                messages.push(user_message(event));
            }
            SessionEvent::AssistantMessage(event) => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls, &covered_call_ids);
                if !event.tool_calls.is_empty() {
                    covered_call_ids.extend(event.tool_calls.iter().map(|call| call.id.clone()));
                }
                messages.push(assistant_message(event));
            }
            SessionEvent::ToolResult(event) => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls, &covered_call_ids);
                messages.push(tool_result_message(event));
            }
            SessionEvent::ToolCall(event) => {
                pending_tool_calls.push(echo_defs::message::ToolCall {
                    id: event.id.clone(),
                    name: event.name.clone(),
                    arguments: event.arguments.clone(),
                });
            }
            // 推理是**模型不可见**的显示层事实：不进入上下文，也不触发
            // tool_call 缓冲的 flush（推理出现在一步的开头，从不夹在
            // ToolCall 与它的 ToolResult 之间）。
            SessionEvent::Reasoning(_) => {}
            // 中间叙述同属显示层事实（模型看到的该步正文已由 TurnRunner 内存
            // 里的 messages 承载，这里重建上下文时由 ToolCall 事件改写成
            // assistant(tool_calls)，不再重复送入叙述正文）——与推理同口径跳过。
            SessionEvent::Narration(_) => {}
            // 模型往返观测（2026-10-19）：与推理同理——不产出消息、也不
            // 触发 tool_call 缓冲 flush（它总在某步开头，绝不夹在 ToolCall
            // 与它的 ToolResult 之间）。
            SessionEvent::ModelStep(_) => {}
            SessionEvent::Compaction(CompactionEvent { summary, .. }) => {
                flush_tool_calls(&mut messages, &mut pending_tool_calls, &covered_call_ids);
                messages.push(ChatMessage::user(crate::event::render_compaction_summary(
                    summary,
                )));
            }
        }
    }
    flush_tool_calls(&mut messages, &mut pending_tool_calls, &covered_call_ids);
    messages
}

/// Emit buffered `ToolCall` events as one assistant tool_use message, unless
/// every pending call id is already covered by a real assistant message.
fn flush_tool_calls(
    messages: &mut Vec<ChatMessage>,
    pending: &mut Vec<echo_defs::message::ToolCall>,
    covered_call_ids: &std::collections::HashSet<String>,
) {
    if pending.is_empty() {
        return;
    }
    let calls: Vec<echo_defs::message::ToolCall> = pending
        .drain(..)
        .filter(|call| !covered_call_ids.contains(&call.id))
        .collect();
    if calls.is_empty() {
        return;
    }
    messages.push(ChatMessage {
        role: echo_defs::message::ChatRole::Assistant,
        content: String::new(),
        reasoning_content: None,
        tool_calls: Some(calls),
        tool_call_id: None,
        images: vec![],
    });
}

/// Derive the model-facing context under a token budget.
///
/// Trimming happens here, at projection time, never on the log itself. The
/// projection is split at message boundaries so a single oversized message is
/// truncated in place (the same behaviour as the pre-event-sourced trunk).
///
/// The last step repairs tool-call pairing on the projected copy: the durable
/// log can legitimately end mid-pair (a tool that is cancelled, times out, or
/// is killed mid-execution records its `ToolCall` event but its `ToolResult`
/// never lands), and trimming or a compaction boundary can cut between a
/// tool_use message and its result. Providers reject both shapes (Anthropic:
/// HTTP 400 "tool_use ids were found without tool_result blocks"), so dangling
/// calls gain a synthetic error result and orphan results are dropped.
///
/// **调用方负责先按会话过滤**：多会话上下文的 hot path 从事件日志取该会话
/// 的切片（`EventLog::events_for_session`）再传进来，省掉全量克隆与过滤。
/// `Compaction.replaced_count` 按**传入集合的条数**生效，传全量日志会切错
/// 前缀——所以传进来的必须就是"某一会话"的事件（与 `compact_preview` 的
/// 分组口径一致）。
pub fn derive_messages(log: &[SessionEvent], token_budget: usize) -> Vec<ChatMessage> {
    let mut messages = project_messages(log);
    merge_consecutive_assistant_messages(&mut messages);
    trim_to_budget(&mut messages, token_budget);
    repair_tool_pairing(&mut messages);
    messages
}

/// Repair tool-call pairing on a projected message list.
///
/// Runs on the projected copy, never on the log. A tool message is kept only
/// when its `tool_call_id` answers a tool call still waiting for its result;
/// any call left waiting when the pairing breaks (another message role
/// intervenes, or the list simply ends) is closed with a synthetic error
/// result so the model sees the call as interrupted instead of the provider
/// rejecting the whole request.
fn repair_tool_pairing(messages: &mut Vec<ChatMessage>) {
    let mut repaired: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    // Tool calls whose result has not appeared yet, in call order.
    let mut pending: Vec<(String, String)> = Vec::new();
    for message in messages.drain(..) {
        if message.role == echo_defs::message::ChatRole::Tool {
            let position = message
                .tool_call_id
                .as_ref()
                .and_then(|id| pending.iter().position(|(pending_id, _)| pending_id == id));
            // A missing position means an orphan result: its tool_use was
            // trimmed or compacted away. Drop it or the provider rejects the
            // request.
            if let Some(position) = position {
                pending.remove(position);
                repaired.push(message);
            }
            continue;
        }
        close_dangling_calls(&mut repaired, &mut pending);
        if message.role == echo_defs::message::ChatRole::Assistant {
            if let Some(calls) = &message.tool_calls {
                pending.extend(
                    calls
                        .iter()
                        .map(|call| (call.id.clone(), call.name.clone())),
                );
            }
        }
        repaired.push(message);
    }
    close_dangling_calls(&mut repaired, &mut pending);
    *messages = repaired;
}

/// Append a synthetic error result for every tool call that never got one.
/// The `error:` prefix matches the runtime's own failure convention, so the
/// call reads as failed rather than successful-but-empty.
fn close_dangling_calls(messages: &mut Vec<ChatMessage>, pending: &mut Vec<(String, String)>) {
    for (id, name) in pending.drain(..) {
        messages.push(ChatMessage::tool(
            format!("error: tool '{name}' was interrupted before its result was recorded"),
            id,
        ));
    }
}

/// Merge consecutive assistant messages so the request alternates roles.
///
/// The reply-merge path can place an assistant text next to a synthesized
/// tool_use, so two assistant messages can stack up; merging keeps the
/// tool_use attached to the text it accompanies. Tool messages are left
/// untouched (the provider serializer groups them into one user message),
/// and user messages are left untouched because the concurrent-reply merge
/// keys off the per-message sequence marker inside each user message.
fn merge_consecutive_assistant_messages(messages: &mut Vec<ChatMessage>) {
    let mut merged: Vec<ChatMessage> = Vec::with_capacity(messages.len());
    for message in messages.drain(..) {
        match merged.last_mut() {
            Some(last)
                if last.role == message.role
                    && last.role == echo_defs::message::ChatRole::Assistant =>
            {
                last.content.push_str(&message.content);
                match (&mut last.tool_calls, message.tool_calls) {
                    (Some(existing), Some(added)) => existing.extend(added),
                    (existing @ None, added) => *existing = added,
                    _ => {}
                }
                if last.reasoning_content.is_none() {
                    last.reasoning_content = message.reasoning_content;
                }
            }
            _ => merged.push(message),
        }
    }
    *messages = merged;
}

/// Trim a projected message list to the token budget, oldest first.
///
/// Non-destructive with respect to the log: it only mutates the projected
/// copy. Keeps at least the newest message (truncating it in place if needed).
///
/// # 为什么"一次裁到低水位"而不是"超一条丢一条"（2026-11 缓存修复）
///
/// 旧实现每次只丢最老的一条。对**钱包**的伤害不在裁剪本身，而在它让
/// **每一步的请求前缀都不同**：prompt cache（Anthropic 的 `cache_control`
/// 断点、OpenAI/DeepSeek 的前缀缓存）以"从请求开头开始的公共前缀"计费，
/// 前缀一变就整段按未命中重算。于是历史一旦触到预算，那之后每个 step
/// 都是 100% 未命中——这才是"每步全量重发"最贵的形态。
///
/// 现在改成阶梯裁剪：触发时一次裁到 `budget` 的 60%，之后几十步都只在尾部
/// 追加、前缀逐字节不变（缓存全命中），直到再次涨破 100% 才裁下一次。
/// 代价是偶尔多丢 40% 的预算余量，换来的是整段期间 0.1× 的缓存价——
/// 净省。
pub fn trim_to_budget(messages: &mut Vec<ChatMessage>, token_budget: usize) {
    let total = estimate_history_tokens(messages);
    if total > token_budget {
        // 低水位：阶梯裁剪的目标。裁到 60% 而不是刚好等于 budget，
        // 是为了让下一次裁剪尽可能晚发生（每次裁剪都打断缓存前缀）。
        let low_water = token_budget.saturating_mul(3) / 5;
        let mut remaining = total;
        let mut head = 0usize;
        while messages.len() - head > 1 && remaining > low_water {
            remaining = remaining.saturating_sub(estimate_message_tokens(&messages[head]));
            head += 1;
        }
        if head > 0 {
            messages.drain(..head);
        }
    }
    // 单条就超预算时仍就地截断：阶梯裁剪只按条数丢整条，管不了
    // "最后一条自己就装不下"的情形（例如一次贴了超长文档）。
    if let Some(last) = messages.last_mut() {
        if estimate_message_tokens(last) > token_budget {
            echo_defs::token::truncate_message_to_tokens(last, token_budget);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AssistantMessage, ToolCallEvent, ToolResultEvent, UserMessage};

    fn user(content: &str) -> SessionEvent {
        SessionEvent::UserMessage(UserMessage {
            content: content.into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: None,
        })
    }

    fn assistant(content: &str) -> SessionEvent {
        SessionEvent::AssistantMessage(AssistantMessage {
            timestamp: 0,
            content: content.into(),
            reasoning_content: None,
            tool_calls: vec![],
            session: None,
        })
    }

    #[test]
    fn projection_maps_user_and_assistant() {
        let log = vec![user("你好"), assistant("回复")];
        let messages = project_messages(&log);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "你好");
        assert_eq!(messages[1].content, "回复");
    }

    #[test]
    fn projection_preserves_tool_results_after_assistant_calls() {
        let log = vec![
            user("计算"),
            SessionEvent::AssistantMessage(AssistantMessage {
                timestamp: 0,
                content: String::new(),
                reasoning_content: None,
                tool_calls: vec![echo_defs::message::ToolCall {
                    id: "c1".into(),
                    name: "calc".into(),
                    arguments: r#"{"expr":"1+1"}"#.into(),
                }],
                session: None,
            }),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "c1".into(),
                name: "calc".into(),
                session: None,
                arguments: r#"{"expr":"1+1"}"#.into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "c1".into(),
                result: "2".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("结果是 2"),
        ];
        let messages = project_messages(&log);
        // user + assistant(with tool_calls) + tool(result) + assistant
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(messages[2].role, echo_defs::message::ChatRole::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn tool_call_events_synthesize_assistant_tool_use() {
        // The agent's real log pattern: each tool call is its own ToolCall
        // event and the assistant text reply is a separate event, so no
        // assistant message carries the tool_use blocks. The projection must
        // synthesize one, or the tool_result orphans its `tool_use_id` after
        // a reload (HTTP 400 from the provider).
        let log = vec![
            user("列出文件"),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_00_abc".into(),
                name: "bash".into(),
                session: None,
                arguments: r#"{"command":"ls"}"#.into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call_00_abc".into(),
                result: "a.txt".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("已列出"),
        ];
        let messages = project_messages(&log);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, echo_defs::message::ChatRole::User);
        assert_eq!(messages[1].role, echo_defs::message::ChatRole::Assistant);
        let tool_use = messages[1].tool_calls.as_ref().unwrap();
        assert_eq!(tool_use.len(), 1);
        assert_eq!(tool_use[0].id, "call_00_abc");
        assert_eq!(messages[2].role, echo_defs::message::ChatRole::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_00_abc"));
        assert_eq!(messages[3].content, "已列出");

        // The pairing survives a serialize → deserialize reload of the log.
        let json = serde_json::to_string(&log).unwrap();
        let restored: Vec<SessionEvent> = serde_json::from_str(&json).unwrap();
        let messages = project_messages(&restored);
        assert_eq!(
            messages[1].tool_calls.as_ref().unwrap()[0].id,
            "call_00_abc"
        );
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_00_abc"));
    }

    #[test]
    fn parallel_tool_calls_pair_each_result_with_its_tool_use() {
        // The tool loop runs calls sequentially, so the log interleaves
        // ToolCall/ToolResult per call. Each result must still be preceded by
        // an assistant tool_use carrying its id.
        let log = vec![
            user("查一下"),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_A".into(),
                name: "instance_status".into(),
                session: None,
                arguments: "{}".into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call_A".into(),
                result: "ok".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_B".into(),
                name: "bash".into(),
                session: None,
                arguments: r#"{"command":"date"}"#.into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call_B".into(),
                result: "now".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("完毕"),
        ];
        let messages = project_messages(&log);
        // user, assistant(A), tool(A), assistant(B), tool(B), assistant
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[1].tool_calls.as_ref().unwrap()[0].id, "call_A");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_A"));
        assert_eq!(messages[3].tool_calls.as_ref().unwrap()[0].id, "call_B");
        assert_eq!(messages[4].tool_call_id.as_deref(), Some("call_B"));
    }

    #[test]
    fn assistant_message_with_tool_calls_is_not_duplicated() {
        // When a real AssistantMessage event already carries the call, the
        // duplicate ToolCall event must not synthesize a second tool_use.
        let log = vec![
            user("计算"),
            SessionEvent::AssistantMessage(AssistantMessage {
                timestamp: 0,
                content: String::new(),
                reasoning_content: None,
                tool_calls: vec![echo_defs::message::ToolCall {
                    id: "c1".into(),
                    name: "calc".into(),
                    arguments: r#"{"expr":"1+1"}"#.into(),
                }],
                session: None,
            }),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "c1".into(),
                name: "calc".into(),
                session: None,
                arguments: r#"{"expr":"1+1"}"#.into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "c1".into(),
                result: "2".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("结果是 2"),
        ];
        let messages = project_messages(&log);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].tool_calls.as_ref().unwrap().len(), 1);
        assert_eq!(messages[1].tool_calls.as_ref().unwrap()[0].id, "c1");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn consecutive_assistant_messages_are_merged_for_alternation() {
        // The reply-merge path can place an assistant text before the tool
        // events it precedes; the derived context must merge the synthesized
        // tool_use into that text instead of stacking two assistant messages.
        // (Consecutive user messages are preserved: the concurrent-reply
        // merge keys off the per-message sequence marker inside each one.)
        let log = vec![
            user("第一次"),
            user("第二次"),
            SessionEvent::AssistantMessage(AssistantMessage {
                timestamp: 0,
                content: "检查结果".into(),
                reasoning_content: None,
                tool_calls: vec![],
                session: None,
            }),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_00_x".into(),
                name: "bash".into(),
                session: None,
                arguments: "{}".into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call_00_x".into(),
                result: "ok".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("完毕"),
        ];
        let messages = derive_messages(&log, 100_000);
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| match m.role {
                echo_defs::message::ChatRole::User => "user",
                echo_defs::message::ChatRole::Assistant => "assistant",
                echo_defs::message::ChatRole::Tool => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(
            roles,
            vec!["user", "user", "assistant", "tool", "assistant"]
        );
        assert_eq!(messages[0].content, "第一次");
        assert_eq!(messages[1].content, "第二次");
        // The tool_use merged into the preceding assistant text, so no two
        // assistant messages stack.
        assert_eq!(messages[2].tool_calls.as_ref().unwrap()[0].id, "call_00_x");
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_00_x"));
        assert_eq!(messages[4].content, "完毕");
    }

    #[test]
    fn compaction_replaces_covered_prefix() {
        // Compaction covers the `replaced_count` events before it: the a/b/c
        // events are replaced by the summary, and assistant("d") survives.
        let log = vec![
            user("a"),
            user("b"),
            user("c"),
            SessionEvent::Compaction(CompactionEvent {
                replaced_count: 3,
                summary: "前三条已压缩".into(),
                archive: None,
                session: None,
            }),
            assistant("d"),
        ];
        let messages = project_messages(&log);
        assert_eq!(messages.len(), 2);
        assert!(messages[0].content.contains("前三条已压缩"));
        assert_eq!(messages[1].content, "d");
    }

    #[test]
    fn compaction_marker_is_not_doubled_in_projection() {
        // Body-only summaries gain exactly one marker...
        let log = vec![
            user("a"),
            SessionEvent::Compaction(CompactionEvent {
                replaced_count: 1,
                summary: "已压缩 1 条".into(),
                archive: None,
                session: None,
            }),
        ];
        let messages = project_messages(&log);
        assert_eq!(messages[0].content, "[历史摘要] 已压缩 1 条");

        // ...and legacy summaries that embed it keep exactly one.
        let log = vec![
            user("a"),
            SessionEvent::Compaction(CompactionEvent {
                replaced_count: 1,
                summary: "[历史摘要] 已压缩 1 条".into(),
                archive: None,
                session: None,
            }),
        ];
        let messages = project_messages(&log);
        assert_eq!(messages[0].content, "[历史摘要] 已压缩 1 条");
        assert!(!messages[0].content.contains("[历史摘要] [历史摘要]"));
    }

    /// 超预算的单条消息必须就地截断，且带上截断标记（不能静默丢内容）。
    #[test]
    fn trim_truncates_an_oversized_newest_message() {
        // 600 CJK chars ≈ 600 tokens, budget 100 → must be truncated.
        let mut messages = vec![ChatMessage::user("x".repeat(600))];
        trim_to_budget(&mut messages, 100);
        assert_eq!(messages.len(), 1);
        let tokens = echo_defs::token::estimate_message_tokens(&messages[0]);
        assert!(
            tokens <= 100,
            "truncated message must fit the budget, got {tokens} tokens"
        );
        assert!(
            messages[0].content.contains("内容过长已截断"),
            "truncation marker expected"
        );
    }

    /// 预算充裕时一条都不砍（trim 只在超预算时生效）。
    #[test]
    fn trim_leaves_short_histories_untouched() {
        let mut messages = vec![ChatMessage::user("你好"), ChatMessage::assistant("好的")];
        trim_to_budget(&mut messages, 100);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "你好");
    }

    /// 截断必须保住结构化输入标记的头部（`message_sequence` 在那里）——
    /// 丢失它会让面板的输入顺序判读失效。
    #[test]
    fn trim_keeps_the_structured_input_header() {
        let hook = r#"<qq_message_hook>
{"channel":{"type":"private"},"message_sequence":42,"content":"请分析这份超长文档"}</qq_message_hook>"#;
        let mut messages = vec![ChatMessage::user(hook)];
        trim_to_budget(&mut messages, 60);
        let remaining = &messages[0].content;
        assert!(remaining.starts_with("<qq_message_hook>"));
        assert!(remaining.contains("\"message_sequence\":42"));
    }

    /// 阶梯裁剪：一旦超预算就一次裁到低水位（60%），而不是"超一条丢一条"。
    ///
    /// 这条性质是 prompt cache 能命中**整个 turn 期间**的前提：裁剪后到下次
    /// 涨破预算之间，请求前缀逐字节不变（只在尾部追加）。若退回逐条裁剪，
    /// 前缀每步都变，缓存命中率归零。
    #[test]
    fn trim_cuts_down_to_low_water_instead_of_one_by_one() {
        // 20 条 × 100 token ≈ 2000 token 的历史，预算 500。
        let mut messages: Vec<ChatMessage> = (0..20)
            .map(|i| ChatMessage::user(format!("消息{i}：{}", "x".repeat(100))))
            .collect();
        let before = messages.len();
        trim_to_budget(&mut messages, 500);

        let after = echo_defs::token::estimate_history_tokens(&messages);
        assert!(after <= 500, "must fit the budget, got {after}");
        // 关键：不是"刚好卡在 500"，而是一次性裁到低水位（≤ 60% × 500 = 300）。
        assert!(
            after <= 300,
            "ladder trim must cut to the low water mark (≤300), got {after}"
        );
        // 至少保留最新若干条（不能一次全丢）。
        assert!(!messages.is_empty());
        assert!(messages.len() < before, "must have trimmed something");
        // 保留的必须是最新的尾部，顺序不变。
        assert!(messages.last().unwrap().content.starts_with("消息19"));
    }

    #[test]
    fn derive_trims_oldest_first() {
        // 600 CJK chars ≈ 600 tokens per message; budget 100 keeps the last.
        let log = vec![user(&"x".repeat(600)), assistant("最终回复")];
        let messages = derive_messages(&log, 100);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "最终回复");
    }

    /// Runtime invariant: every projected message is reconstructable from the
    /// log — a round-trip through the event log preserves all model-visible
    /// facts (including tool calls and tool results).
    #[test]
    fn invariant_model_visible_means_logged() {
        let log = vec![
            user("你好"),
            SessionEvent::AssistantMessage(AssistantMessage {
                timestamp: 0,
                content: String::new(),
                reasoning_content: Some("思考中".into()),
                tool_calls: vec![echo_defs::message::ToolCall {
                    id: "c1".into(),
                    name: "calc".into(),
                    arguments: r#"{"expr":"1+1"}"#.into(),
                }],
                session: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "c1".into(),
                result: "2".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("结果是 2"),
        ];
        // Serialize → deserialize the log (simulates reload).
        let json = serde_json::to_string(&log).unwrap();
        let restored: Vec<SessionEvent> = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, log, "log survives reload");

        // The projection from the restored log must contain every
        // model-visible fact with its structure intact.
        let messages = project_messages(&restored);
        assert_eq!(messages.len(), 4);
        assert_eq!(
            messages[1].tool_calls.as_ref().unwrap()[0].id,
            "c1",
            "tool call survives reload + projection"
        );
        assert_eq!(
            messages[1].reasoning_content.as_deref(),
            Some("思考中"),
            "reasoning survives reload + projection"
        );
        assert_eq!(
            messages[2].tool_call_id.as_deref(),
            Some("c1"),
            "tool result linkage survives"
        );
    }

    #[test]
    fn dangling_tool_call_gains_synthetic_result() {
        // A cancelled / timed-out / killed tool records its ToolCall event but
        // the ToolResult never lands. Left as-is, the projection ends with an
        // assistant tool_use that no tool_result answers and the provider
        // rejects the whole request (HTTP 400). The derived context must close
        // the pair with a synthetic error result.
        let log = vec![
            user("跑个命令"),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_00_dead".into(),
                name: "bash".into(),
                session: None,
                arguments: r#"{"command":"sleep 999"}"#.into(),
                started_at_ms: None,
            }),
        ];
        let messages = derive_messages(&log, 100_000);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, echo_defs::message::ChatRole::Assistant);
        assert_eq!(
            messages[1].tool_calls.as_ref().unwrap()[0].id,
            "call_00_dead"
        );
        assert_eq!(messages[2].role, echo_defs::message::ChatRole::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_00_dead"));
        assert!(messages[2].content.starts_with("error:"));
    }

    #[test]
    fn dangling_tool_call_is_closed_before_the_next_message() {
        // The synthetic result must sit directly after the assistant tool_use,
        // before any later user message, or the provider still rejects it.
        let log = vec![
            user("跑个命令"),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_00_dead".into(),
                name: "bash".into(),
                session: None,
                arguments: "{}".into(),
                started_at_ms: None,
            }),
            user("先别管了"),
        ];
        let messages = derive_messages(&log, 100_000);
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| match m.role {
                echo_defs::message::ChatRole::User => "user",
                echo_defs::message::ChatRole::Assistant => "assistant",
                echo_defs::message::ChatRole::Tool => "tool",
                _ => "other",
            })
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "tool", "user"]);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_00_dead"));
        assert_eq!(messages[3].content, "先别管了");
    }

    #[test]
    fn orphan_tool_result_is_dropped() {
        // A tool result whose tool_use never made it into the context (e.g.
        // trimming cut between them) must be dropped: the provider rejects a
        // tool_result that answers no tool_use.
        let mut messages = vec![
            ChatMessage::tool("ok", "call_orphan"),
            ChatMessage::user("最新"),
        ];
        repair_tool_pairing(&mut messages);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, echo_defs::message::ChatRole::User);
    }

    #[test]
    fn compaction_orphaned_tool_result_is_dropped() {
        // A compaction boundary between a ToolCall and its ToolResult covers
        // the call but leaves the result: the orphan must be dropped, and the
        // summary itself must not gain dangling calls.
        let log = vec![
            user("旧消息"),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_c".into(),
                name: "bash".into(),
                session: None,
                arguments: "{}".into(),
                started_at_ms: None,
            }),
            SessionEvent::Compaction(CompactionEvent {
                replaced_count: 2,
                summary: "已压缩".into(),
                archive: None,
                session: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call_c".into(),
                result: "ok".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("新回复"),
        ];
        let messages = derive_messages(&log, 100_000);
        assert!(messages
            .iter()
            .all(|m| m.role != echo_defs::message::ChatRole::Tool));
        assert!(messages
            .iter()
            .all(|m| m.tool_call_id.as_deref() != Some("call_c")));
    }

    #[test]
    fn paired_calls_survive_repair_untouched() {
        // Repair must not reorder or alter a healthy paired exchange.
        let log = vec![
            user("查一下"),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "call_A".into(),
                name: "instance_status".into(),
                session: None,
                arguments: "{}".into(),
                started_at_ms: None,
            }),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "call_A".into(),
                result: "ok".into(),
                images: vec![],
                session: None,
                elapsed_ms: None,
            }),
            assistant("完毕"),
        ];
        let messages = derive_messages(&log, 100_000);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[1].tool_calls.as_ref().unwrap()[0].id, "call_A");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_A"));
        assert_eq!(messages[2].content, "ok");
    }
    // ── 推理事件模型不可见（2026-10）────────────────────────────────────

    fn reasoning(content: &str, timestamp: i64) -> SessionEvent {
        SessionEvent::Reasoning(crate::event::ReasoningEvent {
            content: content.into(),
            timestamp,
            session: Some("s1".into()),
        })
    }

    fn model_step(step_index: usize, tool_call_ids: &[&str]) -> SessionEvent {
        SessionEvent::ModelStep(crate::event::ModelStepEvent {
            step_index,
            model: "test-model".into(),
            prompt_tokens: 100,
            completion_tokens: 10,
            tool_call_ids: tool_call_ids.iter().map(|id| (*id).to_string()).collect(),
            turn: None,
            elapsed_ms: Some(5),
            started_at_ms: 1,
            session: Some("s1".into()),
        })
    }

    /// 压缩语义在"先过滤"下仍正确：`replaced_count` 按**本组**事件条数生效
    /// （`compact_preview` 也是按会话分组算的），过滤掉别的会话不会切错前缀。
    #[test]
    fn filtered_projection_keeps_compaction_semantics() {
        let events = vec![
            SessionEvent::UserMessage(UserMessage {
                content: "被替换的旧问题".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some("a".into()),
            }),
            SessionEvent::Compaction(CompactionEvent {
                replaced_count: 1,
                summary: "旧内容的摘要".into(),
                archive: None,
                session: Some("a".into()),
            }),
            SessionEvent::UserMessage(UserMessage {
                content: "新问题".into(),
                timestamp: 2,
                message_sequence: None,
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some("a".into()),
            }),
        ];
        let messages = derive_messages(&events, 100_000);
        let texts: Vec<&str> = messages.iter().map(|m| m.content.as_str()).collect();
        // 旧问题被摘要替换，新问题保留
        assert_eq!(texts.len(), 2, "{messages:?}");
        assert!(texts[0].contains("旧内容的摘要"), "{texts:?}");
        assert_eq!(texts[1], "新问题");
    }

    #[test]
    fn reasoning_events_are_invisible_to_the_model() {
        // 推理只在日志里供显示层使用；投影（模型上下文）必须完全跳过它。
        let log = vec![
            SessionEvent::UserMessage(UserMessage {
                content: "问题".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some("s1".into()),
            }),
            reasoning("中间思考", 2),
            SessionEvent::AssistantMessage(AssistantMessage {
                timestamp: 0,
                content: "回答".into(),
                reasoning_content: None,
                tool_calls: Vec::new(),
                session: Some("s1".into()),
            }),
        ];
        let messages = project_messages(&log);
        assert_eq!(messages.len(), 2, "推理不产生任何消息：{messages:?}");
        assert_eq!(messages[0].content, "问题");
        assert_eq!(messages[1].content, "回答");
    }

    #[test]
    fn reasoning_between_tool_call_and_result_does_not_break_pairing() {
        // 即使推理意外夹在 ToolCall 与其 ToolResult 之间，也不能打断
        // tool_use / tool_result 的配对（否则 provider 会拒绝请求）。
        let log = vec![
            SessionEvent::UserMessage(UserMessage {
                content: "问题".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some("s1".into()),
            }),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                session: Some("s1".into()),
                started_at_ms: Some(2_000),
            }),
            reasoning("夹在中间的思考", 3),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "c1".into(),
                result: "ok".into(),
                images: Vec::new(),
                session: Some("s1".into()),
                elapsed_ms: Some(1),
            }),
        ];
        let messages = project_messages(&log);
        let roles: Vec<_> = messages.iter().map(|m| m.role).collect();
        assert_eq!(roles.len(), 3, "{messages:?}");
        // assistant(tool_use) 必须存在且紧邻 tool 结果
        assert!(messages[1].tool_calls.is_some(), "{messages:?}");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
    }

    /// 2026-10-19 观测缺口：`ModelStep` 是审计事实，模型不可见，且**不得**
    /// 打断 ToolCall → ToolResult 之间的合成（否则 assistant(tool_use) 会
    /// 在 ToolCall 与结果之间被 flush 成一条空 assistant 消息）。
    #[test]
    fn model_step_events_are_invisible_and_do_not_flush_tool_calls() {
        let log = vec![
            SessionEvent::UserMessage(UserMessage {
                content: "跑一下".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some("s1".into()),
            }),
            model_step(0, &["c1"]),
            SessionEvent::ToolCall(ToolCallEvent {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                session: Some("s1".into()),
                started_at_ms: Some(2_000),
            }),
            model_step(1, &[]),
            SessionEvent::ToolResult(ToolResultEvent {
                tool_call_id: "c1".into(),
                result: "ok".into(),
                images: Vec::new(),
                session: Some("s1".into()),
                elapsed_ms: Some(1),
            }),
            assistant("完成"),
        ];
        let messages = project_messages(&log);
        let roles: Vec<_> = messages.iter().map(|m| m.role).collect();
        assert_eq!(roles.len(), 4, "{messages:?}");
        assert_eq!(messages[0].content, "跑一下");
        // assistant(tool_use) 由 ToolCall 合成——中间夹着 ModelStep 也不受影响。
        let calls = messages[1]
            .tool_calls
            .as_ref()
            .expect("assistant tool_use 缺失");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(messages[3].content, "完成");
        // 事件本身不进上下文
        assert!(!messages.iter().any(|m| m.content.contains("test-model")));
    }

    /// `affects_projection` 决定 append 时是否重建投影：只有模型可见事件为真。
    #[test]
    fn observation_events_do_not_affect_projection() {
        assert!(!model_step(0, &["c1"]).affects_projection());
        assert!(!reasoning("想", 1).affects_projection());
        assert!(user("你好").affects_projection());
        assert!(assistant("回复").affects_projection());
    }
}

//! Read-only semantic projections for agent-facing session inspection.
//!
//! These functions read the live `TrunkStore`; they deliberately know nothing
//! about tool schemas, transports, or the on-disk JSON envelope.

use std::collections::HashMap;

use serde_json::{json, Value};

use echo_defs::message::ChatRole;
use echo_defs::session_query::SessionQueryView;
use echo_defs::token::{estimate_history_tokens, estimate_message_tokens, estimate_tokens};
use echo_session::SessionEvent;

use super::TrunkStore;

/// List a persona's sessions, most recently active first.
pub fn list_sessions(trunk: &TrunkStore, limit: usize) -> Value {
    let mut sessions = trunk.all();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_active()));
    let total = sessions.len();
    let sessions: Vec<Value> = sessions
        .into_iter()
        .take(limit)
        .map(|session| {
            // Do not smuggle the previous tool response back through the
            // session list while another turn is running.
            let last_message = session
                .history
                .lock()
                .iter()
                .rev()
                .find(|m| {
                    matches!(m.role, ChatRole::User | ChatRole::Assistant) && !m.content.is_empty()
                })
                .map(|m| echo_defs::truncate(&m.content, 160))
                .unwrap_or_default();
            json!({
                "session_id": session.id,
                "platform": session.session_key.platform,
                "scope": session.session_key.scope,
                "user_id": session.session_key.user_id,
                "nickname": session.nickname,
                "group_name": session.group_name,
                "last_active": session.last_active(),
                "last_message": last_message,
            })
        })
        .collect();
    let mut rows = sessions.into_iter();
    let mut output = bounded_projection(
        json!({"total":total, "truncated":total>limit}),
        [("sessions", &mut rows)],
    );
    // Session lists are newest-first; bounded_projection renders timelines oldest-first.
    output["sessions"].as_array_mut().unwrap().reverse();
    output
}

/// Independent of the model's context window. The tool sends compact JSON,
/// including the envelope, escaped strings and all three audit arrays.
const QUERY_TOKENS: usize = 4096;

pub(super) fn may_expand(name: &str) -> bool {
    // Federation uses peer__tool; older logs also contain peer:tool.
    let name = name.trim().rsplit("__").next().unwrap_or_default();
    !matches!(
        name.rsplit(':').next(),
        None | Some("" | "read_session" | "read_tool_result" | "list_sessions")
    )
}

/// Pair occurrences in log order, not by the last value for an id. Sequential
/// reuse is fine; overlapping calls with the same id have no reliable owner.
fn register<'a, T>(pending: &mut HashMap<&'a str, Option<T>>, id: &'a str, call: T) {
    if !id.trim().is_empty() {
        pending
            .entry(id)
            .and_modify(|slot| *slot = None)
            .or_insert(Some(call));
    }
}

/// Read a bounded, read-only projection. Resolve ids before taking the tail:
/// the assistant that requested the newest result may fall outside `limit`.
pub fn read_session(
    trunk: &TrunkStore,
    session_id: &str,
    view: SessionQueryView,
    limit: usize,
    include_tool_results: bool,
) -> Result<Value, String> {
    match view {
        SessionQueryView::Model => {
            let history = trunk
                .history_for(session_id)
                .ok_or_else(|| format!("会话不存在或尚未加载: {session_id}"))?
                .lock()
                .clone();
            let total = history.len();
            let mut pending = HashMap::new();
            let mut tail = Vec::new();
            for (index, message) in history.iter().enumerate() {
                let name = if message.role == ChatRole::Tool {
                    message
                        .tool_call_id
                        .as_deref()
                        .and_then(|id| pending.remove(id).flatten())
                } else {
                    pending.clear();
                    if message.role == ChatRole::Assistant {
                        for call in message.tool_calls.iter().flatten() {
                            register(&mut pending, &call.id, call.name.as_str());
                        }
                    }
                    None
                };
                if index >= total.saturating_sub(limit) {
                    tail.push((message, name));
                }
            }
            let mut messages = tail.into_iter().rev().map(|(message, name)| {
                let visible = message.role != ChatRole::Tool
                    || (include_tool_results && name.is_some_and(may_expand));
                json!({
                    "role": message.role,
                    "content": visible.then_some(&message.content),
                    "tokens": estimate_message_tokens(message),
                    "tool_calls": message.tool_calls,
                    "tool_call_id": message.tool_call_id,
                    "tool_name": name,
                })
            });
            Ok(bounded_projection(
                json!({
                    "session_id": session_id,
                    "view": "model",
                    "total_messages": total,
                    "total_tokens": estimate_history_tokens(&history),
                    "limit_tokens": trunk.memory_limit_tokens(),
                    "truncated": total > limit,
                    "tool_results_included": include_tool_results,
                    "note": "会话历史投影（非在途请求）：token 统计按原历史计算。工具正文默认隐藏，历史查询结果始终隐藏。",
                }),
                [("messages", &mut messages)],
            ))
        }
        SessionQueryView::Audit => {
            let events = trunk.events_for_session(session_id);
            if events.is_empty() && trunk.get(session_id).is_none() {
                return Err(format!("会话不存在或尚未加载: {session_id}"));
            }
            Ok(audit_projection(
                session_id,
                &events,
                limit,
                include_tool_results,
            ))
        }
    }
}

fn audit_projection(
    session_id: &str,
    events: &[SessionEvent],
    limit: usize,
    include_tool_results: bool,
) -> Value {
    let mut pending = HashMap::new();
    let mut calls = Vec::new();
    let mut steps = Vec::new();
    let mut messages = Vec::new();
    for event in events {
        match event {
            SessionEvent::ToolCall(call) => {
                register(&mut pending, &call.id, calls.len());
                calls.push((call, None));
            }
            SessionEvent::ToolResult(result) => {
                if let Some(index) = pending.remove(result.tool_call_id.as_str()).flatten() {
                    calls[index].1 = Some(result);
                }
            }
            SessionEvent::ModelStep(step) => steps.push(step),
            _ => messages.push(event),
        }
    }
    let total_calls = calls.len();
    let mut tool_calls = calls.into_iter().rev().take(limit).map(|(call, result)| {
        json!({
            "id": call.id,
            "name": call.name,
            "arguments": call.arguments,
            "started_at_ms": call.started_at_ms,
            "elapsed_ms": result.and_then(|result| result.elapsed_ms),
            "completed": result.is_some(),
            "succeeded": result.map(|result| !result.result.starts_with("error:")),
            "result": result.filter(|_| include_tool_results && may_expand(&call.name))
                .map(|result| &result.result),
        })
    });
    let total_steps = steps.len();
    let mut model_steps = steps.into_iter().rev().take(limit).map(|step| {
        json!({
            "step_index": step.step_index,
            "model": step.model,
            "prompt_tokens": step.prompt_tokens,
            "completion_tokens": step.completion_tokens,
            "elapsed_ms": step.elapsed_ms,
            "started_at_ms": step.started_at_ms,
            "tool_call_ids": step.tool_call_ids,
            "turn": step.turn,
        })
    });
    let total_messages = messages.len();
    let mut messages = messages
        .into_iter()
        .rev()
        .take(limit)
        .map(|event| match event {
            SessionEvent::UserMessage(message) => json!({
                "kind": "user", "content": message.content, "timestamp": message.timestamp,
                "message_sequence": message.message_sequence,
            }),
            SessionEvent::AssistantMessage(message) => json!({
                "kind": "assistant", "content": message.content, "timestamp": message.timestamp,
                "reasoning_content": message.reasoning_content,
            }),
            SessionEvent::Reasoning(message) => json!({
                "kind": "reasoning", "content": message.content, "timestamp": message.timestamp,
            }),
            SessionEvent::Narration(message) => json!({
                "kind": "narration", "content": message.content, "timestamp": message.timestamp,
            }),
            SessionEvent::Compaction(message) => json!({
                "kind": "compaction", "content": message.summary,
                "replaced_count": message.replaced_count,
            }),
            _ => unreachable!("tool and step events have separate projections"),
        });
    bounded_projection(
        json!({
            "session_id": session_id,
            "view": "audit",
            "total_messages": total_messages,
            "total_tool_calls": total_calls,
            "total_model_steps": total_steps,
            "truncated": total_messages > limit || total_calls > limit || total_steps > limit,
            "tool_results_included": include_tool_results,
            "note": "原始事件审计投影：耗时为 null 表示旧日志未记录或未匹配到结果。历史查询结果始终隐藏。",
        }),
        [
            ("messages", &mut messages),
            ("tool_calls", &mut tool_calls),
            ("model_steps", &mut model_steps),
        ],
    )
}

/// Only walk the fixed projection schema. Arguments and results are opaque
/// strings, never recursively decoded as JSON (even if they look like it).
fn shorten(value: &mut Value, chars: usize) {
    match value {
        Value::String(text) => {
            if let Some((end, _)) = text.char_indices().nth(chars) {
                text.truncate(end);
                text.push('…');
            }
        }
        Value::Array(items) => {
            // Nested assistant calls / step ids, not the top-level timelines.
            items.truncate((chars / 32).max(1));
            for item in items {
                shorten(item, chars);
            }
        }
        Value::Object(fields) => {
            for field in fields.values_mut() {
                shorten(field, chars);
            }
        }
        _ => {}
    }
}

/// On overflow reserve space for neighboring records, including at least
/// the newest entry of each audit section. Keep ids, timings and field types.
fn compact_record(record: &mut Value) {
    for chars in [1024, 512, 256, 128, 64, 32, 16] {
        if estimate_tokens(&record.to_string()) <= QUERY_TOKENS / 4 {
            break;
        }
        shorten(record, chars);
        if record.is_object() {
            record["truncated"] = json!(true);
        }
    }
}

/// Each iterator yields newest first. Fill round-robin to avoid starving an
/// entire audit section. Only compact when the *serialized response* overflows.
fn bounded_projection<const N: usize>(
    mut output: Value,
    sections: [(&str, &mut dyn Iterator<Item = Value>); N],
) -> Value {
    for (key, _) in &sections {
        output[*key] = json!([]);
    }
    output["budget_truncated"] = json!(false);
    let mut compact = estimate_tokens(&output.to_string()) > QUERY_TOKENS;
    if compact {
        compact_record(&mut output["session_id"]);
    }
    let mut done = [false; N];
    while !done.iter().all(|&finished| finished) {
        for i in 0..N {
            if done[i] {
                continue;
            }
            let key = sections[i].0;
            let Some(mut row) = sections[i].1.next() else {
                done[i] = true;
                continue;
            };
            if compact {
                compact_record(&mut row);
            }
            output[key].as_array_mut().unwrap().push(row);
            if estimate_tokens(&output.to_string()) <= QUERY_TOKENS {
                continue;
            }
            if !compact {
                compact = true;
                compact_record(&mut output["session_id"]);
                for (section, _) in &sections {
                    for record in output[*section].as_array_mut().unwrap() {
                        compact_record(record);
                    }
                }
                if estimate_tokens(&output.to_string()) <= QUERY_TOKENS {
                    continue;
                }
            }
            output[key].as_array_mut().unwrap().pop();
            done[i] = true;
        }
    }
    for (key, _) in sections {
        output[key].as_array_mut().unwrap().reverse();
    }
    if compact {
        output["truncated"] = json!(true);
        output["budget_truncated"] = json!(true);
    }
    debug_assert!(estimate_tokens(&output.to_string()) <= QUERY_TOKENS);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_session::event::ModelStepEvent;
    use echo_session::{AssistantMessage, ToolCallEvent, ToolResultEvent, UserMessage};

    fn fixture() -> TrunkStore {
        let trunk = TrunkStore::new(100_000);
        let session = Some("local:tui::local_user".to_string());
        trunk.append_event(SessionEvent::UserMessage(UserMessage {
            content: "查一下".into(),
            timestamp: 1,
            message_sequence: Some(1),
            source: None,
            images: vec![],
            files: vec![],
            session: session.clone(),
        }));
        trunk.append_event(SessionEvent::ModelStep(ModelStepEvent {
            step_index: 0,
            model: "test-model".into(),
            prompt_tokens: 10,
            completion_tokens: 5,
            tool_call_ids: vec!["c1".into()],
            turn: None,
            elapsed_ms: Some(20),
            started_at_ms: 2,
            session: session.clone(),
        }));
        trunk.append_event(SessionEvent::ToolCall(ToolCallEvent {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{\"path\":\"a.rs\"}".into(),
            session: session.clone(),
            started_at_ms: Some(3),
        }));
        trunk.append_event(SessionEvent::ToolResult(ToolResultEvent {
            tool_call_id: "c1".into(),
            result: "fn main() {}".into(),
            images: vec![],
            session: session.clone(),
            elapsed_ms: Some(7),
        }));
        trunk.append_event(SessionEvent::AssistantMessage(AssistantMessage {
            content: "完成".into(),
            timestamp: 4,
            reasoning_content: None,
            tool_calls: vec![],
            session,
        }));
        trunk
    }

    #[test]
    fn audit_joins_tool_results_and_model_steps_without_reading_disk() {
        let value = read_session(
            &fixture(),
            "local:tui::local_user",
            SessionQueryView::Audit,
            50,
            true,
        )
        .unwrap();
        assert_eq!(value["tool_calls"][0]["name"], "read_file");
        assert_eq!(value["tool_calls"][0]["elapsed_ms"], 7);
        assert_eq!(value["tool_calls"][0]["result"], "fn main() {}");
        assert_eq!(value["model_steps"][0]["elapsed_ms"], 20);
    }

    #[test]
    fn model_and_audit_have_distinct_semantics() {
        let trunk = fixture();
        let model = read_session(
            &trunk,
            "local:tui::local_user",
            SessionQueryView::Model,
            50,
            false,
        )
        .unwrap();
        assert!(model.get("model_steps").is_none());
        assert!(model["total_tokens"].as_u64().unwrap() > 0);
        let audit = read_session(
            &trunk,
            "local:tui::local_user",
            SessionQueryView::Audit,
            50,
            false,
        )
        .unwrap();
        assert_eq!(audit["tool_calls"][0]["result"], Value::Null);
        assert_eq!(audit["tool_calls"][0]["completed"], true);
    }

    const ID: &str = "local:tui::local_user";

    fn call(id: &str, name: &str) -> SessionEvent {
        SessionEvent::ToolCall(ToolCallEvent {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            session: Some(ID.into()),
            started_at_ms: Some(1),
        })
    }

    fn result(id: &str, text: &str) -> SessionEvent {
        SessionEvent::ToolResult(ToolResultEvent {
            tool_call_id: id.into(),
            result: text.into(),
            images: vec![],
            session: Some(ID.into()),
            elapsed_ms: Some(3),
        })
    }

    #[test]
    fn both_views_hide_bodies_and_only_expand_non_query_occurrences() {
        let trunk = TrunkStore::new(100_000);
        for name in [
            "read_session",
            "peer__read_session",
            "read_tool_result",
            "a__b__read_tool_result",
            "old:read_session",
        ] {
            trunk.append_event(call("repeat", name));
            trunk.append_event(result("repeat", r#"{"messages":["NEVER_REINSERT"]}"#));
        }
        trunk.append_event(call("repeat", "peer__read_file"));
        trunk.append_event(result("repeat", "ordinary body"));
        for view in [SessionQueryView::Model, SessionQueryView::Audit] {
            let hidden = read_session(&trunk, ID, view, 50, false).unwrap();
            assert!(!hidden.to_string().contains("ordinary body"));
            assert!(!hidden.to_string().contains("NEVER_REINSERT"));
            let included = read_session(&trunk, ID, view, 50, true).unwrap();
            assert!(!included.to_string().contains("NEVER_REINSERT"));
            assert_eq!(included.to_string().matches("ordinary body").count(), 1);
            let tail = read_session(&trunk, ID, view, 1, true).unwrap();
            assert_eq!(tail["truncated"], true);
            assert_eq!(tail["budget_truncated"], false);
            if view == SessionQueryView::Model {
                assert_eq!(tail["messages"][0]["content"], "ordinary body");
                assert_eq!(tail["messages"][0]["tool_call_id"], "repeat");
                assert_eq!(hidden["messages"][1]["content"], Value::Null);
            } else {
                assert_eq!(tail["tool_calls"][0]["result"], "ordinary body");
                assert_eq!(included["tool_calls"][0]["completed"], true);
                assert_eq!(included["tool_calls"][0]["elapsed_ms"], 3);
                assert_eq!(included["tool_calls"][0]["result"], Value::Null);
            }
        }
    }

    #[test]
    fn orphan_missing_and_ambiguous_ids_do_not_disclose_results() {
        use echo_defs::message::{ChatMessage, ToolCall};
        let events = [
            result("later", "secret before call"),
            call("later", "read_file"),
            call("", "read_file"),
            result("", "secret empty"),
            call("dup", "read_session"),
            call("dup", "read_file"),
            result("dup", "secret ambiguous"),
            result("dup", "secret extra"),
            call("ok", "read_file"),
            result("ok", "first"),
            result("ok", "secret duplicate"),
        ];
        let audit = audit_projection(ID, &events, 50, true);
        assert!(!audit.to_string().contains("secret"));
        assert_eq!(audit["tool_calls"][0]["completed"], false);
        assert_eq!(audit["tool_calls"][4]["result"], "first");

        // Bypass derive_messages' own orphan repair to exercise malformed snapshots.
        let trunk = fixture();
        let mut missing = ChatMessage::tool("secret missing", "");
        missing.tool_call_id = None;
        let calls = [
            ("", "read_file"),
            ("dup", "read_session"),
            ("dup", "read_file"),
            ("ok", "read_file"),
        ]
        .into_iter()
        .map(|(id, name)| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        })
        .collect();
        *trunk.history_for(ID).unwrap().lock() = vec![
            ChatMessage::assistant_with_tool_calls("", None, calls),
            missing,
            ChatMessage::tool("secret empty", ""),
            ChatMessage::tool("secret orphan", "unknown"),
            ChatMessage::tool("secret ambiguous", "dup"),
            ChatMessage::tool("first", "ok"),
            ChatMessage::tool("secret duplicate", "ok"),
        ];
        let model = read_session(&trunk, ID, SessionQueryView::Model, 50, true).unwrap();
        assert!(!model.to_string().contains("secret"));
        assert_eq!(model["messages"][5]["content"], "first");
    }

    fn assert_budget(value: &Value) {
        assert!(estimate_tokens(&value.to_string()) <= 4096);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["budget_truncated"], true);
    }

    #[test]
    fn oversized_records_keep_latest_metadata_and_neighbors_in_both_views() {
        let trunk = fixture();
        let large = "中\"\\\n\u{0001}".repeat(3000);
        let mut request = call("last", "read_file");
        if let SessionEvent::ToolCall(tool) = &mut request {
            tool.arguments = large.clone();
        }
        trunk.append_event(request);
        trunk.append_event(result("last", &format!("最新{large}")));
        let model = read_session(&trunk, ID, SessionQueryView::Model, 50, true).unwrap();
        assert_budget(&model);
        let rows = model["messages"].as_array().unwrap();
        let last = rows.last().unwrap();
        assert_eq!(last["tool_call_id"], "last");
        assert!(last["content"].as_str().unwrap().starts_with("最新"));
        assert_eq!(last["truncated"], true);
        assert_eq!(rows[rows.len() - 2]["tool_calls"][0]["name"], "read_file");
        assert_eq!(rows[0]["role"], "user");

        trunk.append_event(SessionEvent::AssistantMessage(AssistantMessage {
            content: format!("新消息{large}"),
            timestamp: 5,
            reasoning_content: Some(large.clone()),
            tool_calls: vec![],
            session: Some(ID.into()),
        }));
        trunk.append_event(SessionEvent::ModelStep(ModelStepEvent {
            step_index: 1,
            model: "model".into(),
            prompt_tokens: 42,
            completion_tokens: 4,
            tool_call_ids: vec!["last".into(); 5000],
            turn: Some(large),
            elapsed_ms: Some(9),
            started_at_ms: 10,
            session: Some(ID.into()),
        }));
        let audit = read_session(&trunk, ID, SessionQueryView::Audit, 50, true).unwrap();
        assert_budget(&audit);
        assert_eq!(audit["total_messages"], 3);
        assert_eq!(audit["messages"][2]["timestamp"], 5);
        assert_eq!(audit["tool_calls"][1]["id"], "last");
        assert_eq!(audit["tool_calls"][1]["completed"], true);
        assert_eq!(audit["model_steps"][1]["prompt_tokens"], 42);
        assert_eq!(audit["model_steps"][1]["tool_call_ids"][0], "last");
    }

    #[test]
    fn serialized_budget_counts_escaping_envelope_and_all_rows() {
        let trunk = fixture();
        let messages = (0..150)
            .map(|i| {
                echo_defs::message::ChatMessage::user(format!("{i}:{}", "\u{0001}".repeat(30)))
            })
            .collect();
        *trunk.history_for(ID).unwrap().lock() = messages;
        let model = read_session(&trunk, ID, SessionQueryView::Model, 200, false).unwrap();
        assert_budget(&model);
        assert_eq!(model["total_messages"], 150);
        let rows = model["messages"].as_array().unwrap();
        assert!(rows.len() > 1 && rows.len() < 150);
        assert!(rows.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .starts_with("149:"));

        let events: Vec<_> = (0..150)
            .map(|i| call(&i.to_string(), "read_file"))
            .collect();
        let audit = audit_projection(&"长".repeat(10_000), &events, 200, false);
        assert_budget(&audit);
        assert_eq!(audit["total_tool_calls"], 150);
        let calls = audit["tool_calls"].as_array().unwrap();
        assert!(calls.len() > 1 && calls.len() < 150);
        assert_eq!(calls.last().unwrap()["id"], "149");
    }

    #[test]
    fn unknown_session_is_an_error_not_an_empty_context() {
        let error = read_session(
            &TrunkStore::new(1000),
            "missing",
            SessionQueryView::Audit,
            50,
            false,
        )
        .unwrap_err();
        assert!(error.contains("missing"));
    }
}

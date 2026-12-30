//! Volatile per-session window and result indexes. The log remains the only
//! owner of tool text; no paths, bodies or caller-provided session ids in refs.
use super::TrunkStore;
use echo_defs::{ChatMessage, ChatRole};
use echo_session::{window::WindowCursor, SessionEvent};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

#[derive(Default)]
pub(super) struct ContextIndex {
    key: RandomState,
    // A handle is only valid if actually issued by this store in this session.
    issued: HashMap<String, usize>,
    window: Option<(String, usize, WindowCursor)>,
}

impl TrunkStore {
    /// Capture the full repaired history at admission, before legacy truncation
    /// can cut a user payload. Only used by the opt-in request planner.
    pub fn context_source(&self, session: &str) -> Vec<ChatMessage> {
        let events = self.events_for_session(session);
        // The request planner materializes retained media only, before sending.
        echo_session::derive::derive_messages(&events, usize::MAX)
    }

    /// Persist only the start of the selected suffix. On a destructive edit
    /// the index is dropped under the same commit barrier as the log edit.
    pub fn select_context(
        &self,
        session: &str,
        route: &str,
        history_limit: usize,
        available: usize,
        messages: &mut Vec<ChatMessage>,
    ) -> usize {
        let _guard = self.commit_barrier.read();
        let mut state = self.context_indexes.entry(session.to_owned()).or_default();
        let mut cursor = state
            .window
            .as_ref()
            .filter(|(r, h, _)| r == route && *h == history_limit)
            .map(|(_, _, c)| *c)
            .unwrap_or_default();
        let cost = cursor.select(messages, available);
        if cost <= available {
            state.window = Some((route.to_owned(), history_limit, cursor));
        }
        cost
    }

    /// Resolve by id AND exact redacted body. Short-circuited, transformed or
    /// synthetic results must never be advertised as retrievable originals.
    pub fn result_references(
        &self,
        session: &str,
        candidates: &[(usize, &ChatMessage)],
    ) -> HashMap<usize, String> {
        let mut wanted = HashMap::<&str, Vec<(usize, &str)>>::new();
        for &(index, msg) in candidates {
            if msg.role == ChatRole::Tool {
                if let Some(id) = msg.tool_call_id.as_deref().filter(|id| !id.is_empty()) {
                    wanted.entry(id).or_default().push((index, &msg.content));
                }
            }
        }
        let mut out = HashMap::new();
        if wanted.is_empty() || session.is_empty() {
            return out;
        }
        let _guard = self.commit_barrier.read();
        let mut state = self.context_indexes.entry(session.to_owned()).or_default();
        self.event_log.with_events(|events| {
            let mut calls = HashMap::new();
            for (pos, event) in events
                .iter()
                .filter(|e| e.session() == Some(session))
                .enumerate()
            {
                match event {
                    SessionEvent::ToolCall(call) if wanted.contains_key(call.id.as_str()) => {
                        calls
                            .entry(call.id.as_str())
                            .and_modify(|v| *v = false)
                            .or_insert(super::query::may_expand(&call.name));
                    }
                    SessionEvent::ToolResult(result)
                        if calls.remove(result.tool_call_id.as_str()) == Some(true) =>
                    {
                        let Some(entries) = wanted.get(result.tool_call_id.as_str()) else {
                            continue;
                        };
                        for &(index, text) in entries {
                            if text != result.result {
                                continue;
                            }
                            let token = format!("r{:016x}", state.key.hash_one((session, pos)));
                            let stored = state.issued.entry(token.clone()).or_insert(pos);
                            if *stored == pos {
                                out.insert(index, token);
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
        out
    }

    /// Offset is in Unicode scalar values. Bound the serialized page as well as
    /// the character count; JSON escaping can expand even a small input.
    pub fn read_tool_result(
        &self,
        session: &str,
        reference: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Value, String> {
        let invalid = || "结果不可用或已失效".to_string();
        if session.is_empty() || !(1..=8000).contains(&limit) {
            return Err(invalid());
        }
        let (total, mut text) = {
            let _guard = self.commit_barrier.read();
            let pos = self
                .context_indexes
                .get(session)
                .and_then(|s| s.issued.get(reference).copied())
                .ok_or_else(invalid)?;
            self.event_log.with_events(|events| {
                let Some(SessionEvent::ToolResult(result)) = events
                    .iter()
                    .filter(|e| e.session() == Some(session))
                    .nth(pos)
                else {
                    return Err(invalid());
                };
                let total = result.result.chars().count();
                if offset > total {
                    return Err("offset 超出工具结果长度".to_string());
                }
                Ok((
                    total,
                    result
                        .result
                        .chars()
                        .skip(offset)
                        .take(limit)
                        .collect::<String>(),
                ))
            })?
        };
        loop {
            let count = text.chars().count();
            let next = offset + count;
            let page = json!({"ref":reference,"offset":offset,"text":text,"total_chars":total,
                "truncated":next<total,"next_offset":(next<total).then_some(next)});
            if echo_defs::estimate_tokens(&page.to_string()) <= 4096 {
                return Ok(page);
            }
            if count <= 1 {
                return Err(invalid());
            }
            text.truncate(text.char_indices().nth(count / 2).unwrap().0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_session::{ToolCallEvent, ToolResultEvent};

    fn seed(store: &TrunkStore, sid: &str, name: &str, body: &str) {
        store.append_event(SessionEvent::ToolCall(ToolCallEvent {
            id: "call".into(),
            name: name.into(),
            arguments: "{}".into(),
            started_at_ms: None,
            session: Some(sid.into()),
        }));
        store.append_event(SessionEvent::ToolResult(ToolResultEvent {
            tool_call_id: "call".into(),
            result: body.into(),
            images: vec![],
            elapsed_ms: None,
            session: Some(sid.into()),
        }));
    }
    #[tokio::test]
    async fn page_roundtrip_scoped_and_revoked_on_clear() {
        let store = TrunkStore::new(200);
        let body = "中a🦀\n\u{1}".repeat(2048);
        seed(&store, "a", "read_file", &body);
        seed(&store, "b", "read_file", &body);
        let msg = ChatMessage::tool(&body, "call");
        let refs = store.result_references("a", &[(1, &msg)]);
        let id = &refs[&1];
        assert!(store.read_tool_result("b", id, 0, 2).is_err());
        assert!(store
            .result_references("a", &[(1, &ChatMessage::tool("fake", "call"))])
            .is_empty());
        let mut offset = 0;
        let mut restored = String::new();
        loop {
            let page = store
                .clone()
                .read_tool_result("a", id, offset, 8000)
                .unwrap();
            assert!(echo_defs::estimate_tokens(&page.to_string()) <= 4096);
            restored.push_str(page["text"].as_str().unwrap());
            let Some(next) = page["next_offset"].as_u64() else {
                break;
            };
            assert!(next > offset as u64);
            offset = next as usize;
        }
        assert_eq!(restored, body);
        let _ = store.clear_session("a").await;
        seed(&store, "a", "read_file", &body);
        assert!(store.read_tool_result("a", id, 0, 1).is_err());
        seed(&store, "nested", "node__read_session", &body);
        assert!(store.result_references("nested", &[(1, &msg)]).is_empty());
    }
}

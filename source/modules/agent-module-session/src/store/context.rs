//! Volatile per-session window and result indexes. The log remains the only
//! owner of tool text; no paths, bodies or caller-provided session ids in refs.
use super::TrunkStore;
use echo_defs::{estimate_history_tokens, estimate_tokens, ChatMessage, ChatRole};
use echo_session::{window::WindowCursor, SessionEvent};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};

#[derive(Default)]
pub(super) struct ContextIndex {
    key: RandomState,
    // A handle is only valid if actually issued by this store in this session.
    issued: HashMap<String, usize>,
    window: WorkingWindow,
}

/// Full-log offsets must never be applied to an already selected step. Only
/// the cursor and the last budget live here; no duplicate bodies or summaries.
#[derive(Clone, Default, PartialEq, Eq)]
struct WorkingWindow {
    route: Option<String>,
    cursor: WindowCursor,
    available: Option<usize>,
    fold_input: Option<usize>,
}

impl TrunkStore {
    /// Capture the uncut snapshot at admission. Tool folding must precede the
    /// window cut; otherwise an oversized raw result could evict a whole task.
    pub fn context_source(&self, session: &str) -> Vec<ChatMessage> {
        echo_session::derive::repaired_messages(&self.events_for_session(session))
    }

    fn window(&self, session: &str) -> WorkingWindow {
        self.context_indexes
            .get(session)
            .map(|state| state.window.clone())
            .unwrap_or_default()
    }

    /// Shared selector for model requests, cached views, and explicit trims.
    /// Caller holds commit_barrier; result references take no nested read lock.
    fn select_locked(
        &self,
        session: &str,
        messages: &mut Vec<ChatMessage>,
        window: &mut WorkingWindow,
        manual: bool,
    ) -> usize {
        let available = window
            .available
            .unwrap_or(usize::MAX)
            .min(self.memory_limit_tokens());
        if let Some(input) = window.fold_input {
            fold_results(
                self,
                session,
                messages,
                (input / 10).min(4096).min(available / 2),
            );
        }
        if manual {
            window.cursor.trim_now(messages, available)
        } else {
            window.cursor.select(messages, available)
        }
    }

    /// `route` is present only at turn admission, when offsets refer to the
    /// complete history. The rest of the turn operates on its own working copy.
    pub fn select_context(
        &self,
        session: &str,
        route: Option<&str>,
        available: usize,
        fold_input: Option<usize>,
        messages: &mut Vec<ChatMessage>,
    ) {
        let _guard = self.commit_barrier.read();
        let mut window = WorkingWindow {
            route: route.map(str::to_owned),
            available: Some(available),
            fold_input,
            ..Default::default()
        };
        if let Some(route) = route {
            let previous = self.window(session);
            if previous.route.as_deref().is_none_or(|r| r == route) {
                window.cursor = previous.cursor;
            }
        }
        let cost = self.select_locked(session, messages, &mut window, false);
        // An oversized protected minimum will be rejected by the caller.
        // Do not evict the previous working set for an unsent request.
        if route.is_some() && cost <= available {
            self.context_indexes
                .entry(session.to_owned())
                .or_default()
                .window = window;
        }
    }

    /// Called under the projection writer's existing barrier. Don't advance
    /// the saved start on intermediate events (a call may still be in flight).
    pub(super) fn project_window(
        &self,
        session: &str,
        events: &[SessionEvent],
    ) -> Vec<ChatMessage> {
        let mut messages = echo_session::derive::repaired_messages(events);
        let mut window = self.window(session);
        self.select_locked(session, &mut messages, &mut window, false);
        echo_defs::media_store::inline_media_refs_in_messages(&mut messages);
        messages
    }

    /// Compact only the in-memory working set. Publish under a short write
    /// barrier after checking for a concurrent clear, append or budget change.
    /// A captured request owns its messages; this never waits for the model.
    pub fn trim_context(&self, session: &str, folding: bool) -> Result<(usize, usize), String> {
        let (epoch, limit, count, previous, window, mut messages, before) = {
            let _guard = self.commit_barrier.read();
            let handle = self.history_for(session).ok_or("会话不存在")?;
            let before = estimate_history_tokens(&handle.lock());
            if before == 0 {
                return Err("当前会话没有可精简的上下文".into());
            }
            let limit = self.memory_limit_tokens();
            let events = self.events_for_session(session);
            let previous = self.window(session);
            let mut window = previous.clone();
            window.fold_input = folding.then_some(previous.fold_input.unwrap_or(limit));
            let mut messages = echo_session::derive::repaired_messages(&events);
            self.select_locked(session, &mut messages, &mut window, true);
            (
                self.history_epoch(),
                limit,
                events.len(),
                previous,
                window,
                messages,
                before,
            )
        };
        echo_defs::media_store::inline_media_refs_in_messages(&mut messages);
        let after = estimate_history_tokens(&messages);
        if after >= before {
            return Ok((before, before));
        }
        let _guard = self.commit_barrier.write();
        if epoch != self.history_epoch()
            || limit != self.memory_limit_tokens()
            || previous != self.window(session)
            || self
                .event_log
                .with_events(|log| log.iter().filter(|e| e.session() == Some(session)).count())
                != count
        {
            return Err("会话内容或预算已变化，请刷新后重试".into());
        }
        let handle = self.history_for(session).ok_or("会话不存在")?;
        self.context_indexes
            .entry(session.to_owned())
            .or_default()
            .window = window;
        *handle.lock() = messages;
        Ok((before, after))
    }

    pub(super) fn reset_windows(&self) {
        for mut state in self.context_indexes.iter_mut() {
            state.window = WorkingWindow::default();
        }
    }

    /// Resolve by id AND exact redacted body. Short-circuited, transformed or
    /// synthetic results must never be advertised as retrievable originals.
    fn result_references_locked(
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

/// Dedup requires the same operation, arguments and exact returned bytes.
/// Lookup is by logged occurrence, never by trusting a model-provided file path.
fn fold_results(store: &TrunkStore, session: &str, messages: &mut [ChatMessage], cap: usize) {
    if cap < 128 {
        return;
    }
    let mut names = HashMap::new();
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    let mut duplicates = std::collections::HashSet::new();
    for (i, m) in messages.iter().enumerate() {
        if m.role != ChatRole::Tool {
            names.clear();
            for call in m.tool_calls.iter().flatten() {
                names.insert(
                    call.id.as_str(),
                    (call.name.as_str(), call.arguments.as_str()),
                );
            }
            continue;
        }
        let Some((name, args)) = m.tool_call_id.as_deref().and_then(|id| names.remove(id)) else {
            continue;
        };
        if !m.images.is_empty()
            || m.content.len() < 128
            || matches!(name, "read_session" | "read_tool_result" | "list_sessions")
        {
            continue;
        }
        let duplicate = !seen.insert((name, args, m.content.as_str()));
        if duplicate {
            duplicates.insert(i);
        }
        if duplicate || estimate_tokens(&m.content) > cap {
            candidates.push((i, m));
        }
    }
    let refs = store.result_references_locked(session, &candidates);
    for (index, reference) in refs {
        let text = &mut messages[index].content;
        let kind = if duplicates.contains(&index) {
            "重复结果"
        } else {
            "结果过长"
        };
        let marker = format!(
            "\n[{kind}，原文 {} 字符，read_tool_result(ref=\"{reference}\")]\n",
            text.chars().count()
        );
        // Preserve file headers / line numbers and trailing errors, exit codes
        // and test summaries. Budget per character is a conservative upper bound.
        let room = cap.saturating_sub(estimate_tokens(&marker) + 2);
        let content = if duplicates.contains(&index) {
            let status = if text.starts_with("error:") {
                "error:"
            } else {
                ""
            };
            format!("{status}{marker}")
        } else {
            let head: String = text.chars().take(room / 2).collect();
            let tail: String = text
                .chars()
                .rev()
                .take(room / 2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{head}{marker}{tail}")
        };
        if estimate_tokens(&content) < estimate_tokens(text) {
            *text = content;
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
    #[test]
    fn rejected_minimum_does_not_advance_the_start() {
        let store = TrunkStore::new(2000);
        let mut history = vec![
            ChatMessage::user("still relevant"),
            ChatMessage::user("甲".repeat(200)),
        ];
        let mut rejected = history.clone();
        store.select_context("s", Some("p:m"), 10, None, &mut rejected);
        assert_eq!(rejected.len(), 1);
        store.select_context("s", Some("p:m"), 2000, None, &mut history);
        assert_eq!(history.len(), 2);
    }

    #[tokio::test]
    async fn trim_only_changes_the_projection_and_retains_a_live_result() {
        let store = TrunkStore::new(16000);
        let body = format!("header{}exit:1", "甲".repeat(6000));
        seed(&store, "s", "read_file", &body);
        let log = store.event_log();
        let original = store.snapshot_for("s").await;
        let gen = store.dirty_generation();
        let (before, after) = store.trim_context("s", true).unwrap();
        assert!(after < before);
        let rows = store.snapshot_for("s").await;
        assert_eq!(rows.len(), 2);
        let reference = rows[1]
            .content
            .split("ref=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        assert_eq!(
            store.read_tool_result("s", reference, 0, 6).unwrap()["text"],
            "header"
        );
        assert_eq!(store.trim_context("s", true).unwrap(), (after, after));
        assert_eq!(store.dirty_generation(), gen);
        assert_eq!(store.event_log(), log);
        // Loading the same events into a fresh instance loses only the cursor.
        let other = TrunkStore::new(16000);
        other.import_session_events("s", log);
        assert_eq!(other.snapshot_for("s").await, original);
        assert!(other.read_tool_result("s", reference, 0, 6).is_err());
        assert_eq!(other.trim_context("s", false).unwrap(), (before, before));
        let mut next = store.context_source("s");
        store.select_context("s", Some("route"), 16000, Some(16000), &mut next);
        assert_eq!(next, rows);
        store.clear_session("s").await.unwrap();
        assert!(store.read_tool_result("s", reference, 0, 6).is_err());
        assert!(store.trim_context("s", true).is_err());
    }

    #[tokio::test]
    async fn page_roundtrip_scoped_and_revoked_on_clear() {
        let store = TrunkStore::new(200);
        let body = "中a🦀\n\u{1}".repeat(2048);
        seed(&store, "a", "read_file", &body);
        seed(&store, "b", "read_file", &body);
        let msg = ChatMessage::tool(&body, "call");
        let refs = store.result_references_locked("a", &[(1, &msg)]);
        let id = &refs[&1];
        assert!(store.read_tool_result("b", id, 0, 2).is_err());
        assert!(store
            .result_references_locked("a", &[(1, &ChatMessage::tool("fake", "call"))])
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
        assert!(store
            .result_references_locked("nested", &[(1, &msg)])
            .is_empty());
    }
}

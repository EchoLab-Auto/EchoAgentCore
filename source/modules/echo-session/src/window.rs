//! A disposable cursor into a full, repaired projection. No cursor is persisted.
//! Offsets count user turns, not messages (one tool response can span many messages).
use echo_defs::{estimate_message_tokens, ChatMessage, ChatRole};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowCursor {
    turns: usize,
    steps: usize,
}

/// Remove complete old turns first. In an exceptionally long current turn only
/// completed assistant+tool groups may leave, never its input or latest step.
/// Continuation notices do not open a new turn. System blocks are always pinned.
/// Returns the remaining non-system cost; callers must reject an unfit minimum.
impl WindowCursor {
    pub fn select(&mut self, messages: &mut Vec<ChatMessage>, limit: usize) -> usize {
        self.select_inner(messages, limit, false)
    }

    /// Reclaim space now instead of waiting for overflow. The same grouping,
    /// protected minimum and low-water rule apply to both paths.
    pub fn trim_now(&mut self, messages: &mut Vec<ChatMessage>, limit: usize) -> usize {
        self.select_inner(messages, limit, true)
    }

    fn select_inner(
        &mut self,
        messages: &mut Vec<ChatMessage>,
        limit: usize,
        manual: bool,
    ) -> usize {
        let mut starts: Vec<_> = messages
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                (m.role == ChatRole::User
                    && m.content != echo_defs::llm::TRUNCATION_CONTINUE_PROMPT)
                    .then_some(i)
            })
            .collect();
        // An unlabelled legacy prefix is a unit, too.
        if let Some(first) = messages.iter().position(|m| m.role != ChatRole::System) {
            if starts.first() != Some(&first) {
                starts.insert(0, first);
            }
        }
        if starts.is_empty() {
            return 0;
        }
        let mut costs = Vec::with_capacity(messages.len() + 1);
        costs.push(0usize);
        for m in messages.iter() {
            let n = if m.role == ChatRole::System {
                0
            } else {
                estimate_message_tokens(m)
            };
            costs.push(costs.last().copied().unwrap().saturating_add(n));
        }
        let last = starts.len() - 1;
        if self.turns > last {
            *self = Self::default();
        }
        let mut kept = vec![true; messages.len()];
        let mut head = starts[self.turns];
        let mut remaining = costs[messages.len()] - costs[head];
        // Replay the intra-turn cut *before* comparing against the budget.
        // Otherwise a new message resurrects discarded tool costs and the
        // previous question and final answer are evicted unnecessarily.
        let mut groups = Vec::new();
        if self.steps > 0 || self.turns == last {
            let end_turn = starts
                .get(self.turns + 1)
                .copied()
                .unwrap_or(messages.len());
            groups = completed_groups(messages, head, end_turn);
            self.steps = self.steps.min(groups.len());
            for g in groups.iter().take(self.steps) {
                remaining -= costs[g.end] - costs[g.start];
                kept[g.clone()].fill(false);
            }
        }
        let low = if manual { remaining.min(limit) } else { limit }.saturating_mul(3) / 5;
        if remaining > limit || manual {
            while self.turns < last && remaining > low {
                // Preserve two recent completed turns when possible, even on
                // a manual trim; this threshold is not a hard event count.
                if remaining <= limit && last - self.turns <= 2 {
                    break;
                }
                self.turns += 1;
                self.steps = 0;
                head = starts[self.turns];
                remaining = costs[messages.len()] - costs[head];
                if self.turns == last {
                    groups = completed_groups(messages, head, messages.len());
                }
            }
            if self.turns == last && (remaining > limit || (manual && remaining > low)) {
                for g in groups.iter().skip(self.steps) {
                    remaining -= costs[g.end] - costs[g.start];
                    kept[g.clone()].fill(false);
                    self.steps += 1;
                    if remaining <= low {
                        break;
                    }
                }
            }
        }
        let mut i = 0;
        messages.retain(|m| {
            let keep = m.role == ChatRole::System || (i >= head && kept[i]);
            i += 1;
            keep
        });
        remaining
    }
}

/// Only complete assistant + reply groups can be suppressed. Always retain
/// the latest group and do not cross a user boundary when matching IDs.
fn completed_groups(
    messages: &[ChatMessage],
    head: usize,
    end_turn: usize,
) -> Vec<std::ops::Range<usize>> {
    let mut groups = Vec::new();
    for (idx, msg) in messages.iter().enumerate().take(end_turn).skip(head) {
        let Some(calls) = msg.tool_calls.as_ref().filter(|c| !c.is_empty()) else {
            continue;
        };
        if msg.role != ChatRole::Assistant {
            continue;
        }
        let end = idx + 1 + calls.len();
        // Fail closed for missing, extra or duplicate replies. This path
        // never manufactures a result or strips a still pending call.
        let Some(replies) = messages[..end_turn].get(idx + 1..end) else {
            continue;
        };
        if messages.get(end).is_some_and(|m| m.role == ChatRole::Tool) {
            continue;
        }
        let mut ids: std::collections::HashSet<&str> =
            calls.iter().map(|c| c.id.as_str()).collect();
        if ids.len() == calls.len()
            && replies.iter().all(|m| {
                m.role == ChatRole::Tool
                    && m.tool_call_id.as_deref().is_some_and(|id| ids.remove(id))
            })
        {
            groups.push(idx..end);
        }
    }
    groups.pop();
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_defs::ToolCall;

    #[test]
    fn head_is_stable_when_replaying_an_overfull_log() {
        let mut log: Vec<_> = (0..16)
            .map(|i| ChatMessage::user(format!("{i} {}", "甲".repeat(95))))
            .collect();
        let mut cursor = WindowCursor::default();
        let mut first = log.clone();
        assert!(cursor.select(&mut first, 1000) <= 600);
        for _ in 0..3 {
            log.push(ChatMessage::user("新消息"));
            let mut next = log.clone();
            cursor.select(&mut next, 1000);
            assert!(next.starts_with(&first));
        }
    }
    #[test]
    fn tool_groups_are_atomic_and_continuation_keeps_input() {
        let mut log = vec![ChatMessage::system("rules"), ChatMessage::user("原始输入")];
        for i in 0..4 {
            let calls: Vec<_> = (0..2)
                .map(|n| ToolCall {
                    id: format!("{i}_{n}"),
                    name: "read".into(),
                    arguments: "{}".into(),
                })
                .collect();
            log.push(ChatMessage::assistant_with_tool_calls(
                "",
                None,
                calls.clone(),
            ));
            for call in calls.iter().rev() {
                log.push(ChatMessage::tool("甲".repeat(100), &call.id));
            }
        }
        log.push(ChatMessage::user(
            echo_defs::llm::TRUNCATION_CONTINUE_PROMPT,
        ));
        let mut cursor = WindowCursor::default();
        let mut selected = log.clone();
        let cost = cursor.select(&mut selected, 450);
        assert!(cost <= 450);
        assert_eq!(selected[1].content, "原始输入");
        assert_eq!(selected.len(), 6);
        assert_eq!(selected[3].tool_call_id.as_deref(), Some("3_1"));
        log.push(ChatMessage::user("next"));
        cursor.select(&mut log, 450);
        assert_eq!(log.last().unwrap().content, "next");
        assert_eq!(&log[..log.len() - 1], selected.as_slice());
    }
}

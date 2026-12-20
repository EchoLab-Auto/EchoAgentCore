//! The append-only, in-memory event log（落盘在 `agent-module-session` 的
//! `store::persist`：本类型只提供日志语义与取锁，不碰文件系统）。

use std::sync::{Arc, Mutex};

use crate::event::SessionEvent;

/// An append-only, per-session event log.
///
/// Events are only appended; compaction is expressed as a
/// [`SessionEvent::Compaction`] event (a summary replacing a prefix), never
/// by mutating or deleting earlier events. The log is the single source of
/// truth — the model context is derived from it, never stored alongside it.
///
/// 本类型不碰文件系统：落盘是 `agent-module-session` 的 `store::persist`
/// （整份 trunk 文档 + 原子 tmp+rename），版本号归那边所有。
#[derive(Debug, Clone, Default)]
pub struct EventLog {
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl EventLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one event (durable on the next save).
    pub fn append(&self, event: SessionEvent) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
    }

    /// Append many events in order.
    pub fn extend(&self, events: impl IntoIterator<Item = SessionEvent>) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(events);
    }

    /// Read the full log, oldest first.
    ///
    /// **深克隆整份日志**——只用于确实需要全量的场景（持久化序列化、压缩
    /// 预览、全量重投影）。每次 append 后热路径上的单会话投影请用
    /// [`Self::events_for_session`]，否则代价是 O(全部会话的事件数)
    /// （实测：13 个会话 / 4 MB 日志时，每步工具调用要多拷 4 MB）。
    pub fn log(&self) -> Vec<SessionEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 只克隆归属 `session_id` 的事件（顺序与全量日志一致）。
    ///
    /// 单会话投影（`TrunkStore::reproject`）的热路径：过滤在锁内走一遍指针
    /// 比较，只有匹配的事件才深克隆。全量日志里通常有多个会话（同人格下
    /// 每个工作区/工作流一条），按会话取能把克隆量降到 1/N。
    ///
    /// 语义与 `log().into_iter().filter(|e| e.session() == Some(id))` 完全
    /// 一致——包括 `session == None` 的未归因旧事件**不会**被任何会话取到
    /// （与 `derive_messages` 的调用方过滤条件同义）。
    pub fn events_for_session(&self, session_id: &str) -> Vec<SessionEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|event| event.session() == Some(session_id))
            .cloned()
            .collect()
    }

    /// 持锁只读访问全量事件（**不克隆**）。
    ///
    /// 用于"读一遍就走"的场景（序列化到磁盘）。注意闭包在锁内执行：不要
    /// 在里面做重 I/O，也**不要**再调用本 `EventLog` 的任何加锁方法
    /// （`parking_lot::Mutex` 不可重入 → 死锁）。
    pub fn with_events<T>(&self, f: impl FnOnce(&[SessionEvent]) -> T) -> T {
        let events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&events)
    }

    // 📌 顺序不变量（2026-12 顺序修复）：事件日志**只追加**（append）。
    //
    // 曾经有一个 `insert_after_sequence`：把回答插到某条用户消息之后，用来
    // 实现"并发分支的回答按请求顺序归位"。它按 message_sequence 找锚点、
    // 向后跳过一条硬编码的事件类型表，但**不区分会话**——同一智能体的全部
    // 会话共用这一份日志，别会话在轮次中途写进来的用户消息不是可跳过的
    // 类型，扫描就在那里停下，于是回答被插到了本轮的中间（实测 34 条回复
    // 里 7 条如此）。
    //
    // 锚点本身也不可靠：message_sequence 是智能体级计数器（跨会话共用、
    // 重启归 1），不是唯一身份。同会话的轮次本来由会话闸门串行，一轮的事件
    // 连续、回答天然在最后，根本不需要插入。
    //
    // 于是：删掉插入。顺序 = 日志里该会话事件的先后（只对同会话有意义）。
    // 别再引入任何"往日志中间插事件"的路径。

    pub fn len(&self) -> usize {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Drop every event. Callers clearing conversation memory use this
    /// together with resetting the derived projections.
    pub fn clear(&self) {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// 原子整体替换（单次取锁）——压缩落地等「读-改-写」场景的
    /// 正确姿势：调用方先按当前 `log()` 计算新日志，再一次性替换。
    /// 此前 `clear()` + `extend()` 分两次取锁，中间窗口里并发读者
    /// 会看到空日志（2026-10 压缩巡检 🔴）。
    pub fn replace_all(&self, events: Vec<SessionEvent>) {
        *self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = events;
    }

    /// Atomically read-modify-write the whole log under the internal lock.
    ///
    /// The closure receives the current events; return `Some((replacement,
    /// outcome))` to commit `replacement` as the new log (returning `outcome`
    /// to the caller) or `None` to leave the log untouched. Concurrent
    /// appends are ordered against the transform: they either land before it
    /// (visible to the closure) or after it (appended to the replacement) —
    /// an update can never be lost between a separate read and a later write
    /// (the window that a clone-then-`replace_all` pair leaves open).
    pub fn transform<F, T>(&self, f: F) -> Option<T>
    where
        F: FnOnce(&[SessionEvent]) -> Option<(Vec<SessionEvent>, T)>,
    {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (replacement, outcome) = f(&events)?;
        *events = replacement;
        Some(outcome)
    }

    /// 原子删除**归属指定会话**的全部事件（单次取锁），返回删除条数。
    ///
    /// 用于「清理当前会话记忆」——绝不动其他会话（2026-10 用户报告：
    /// 面板「清理历史记忆」实为全量清空，同人格下其他会话记忆一并被
    /// 抹掉）。`session == None` 的旧版事件**不删**（无归属信息，
    /// 宁保守不误删）；调用方语义上应配合 `session_id` 精确传入。
    pub fn retain_excluding_session(&self, session_id: &str) -> usize {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = events.len();
        events.retain(|event| event.session() != Some(session_id));
        before - events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AssistantMessage, UserMessage};

    fn sample_log() -> EventLog {
        let log = EventLog::new();
        log.append(SessionEvent::UserMessage(UserMessage {
            session: None,
            content: "你好".into(),
            timestamp: 1700000000,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        }));
        log.append(SessionEvent::AssistantMessage(AssistantMessage {
            timestamp: 0,
            session: None,
            content: "回复".into(),
            reasoning_content: None,
            tool_calls: vec![],
        }));
        log
    }

    #[test]
    fn append_and_read_in_order() {
        let log = sample_log();
        assert_eq!(log.len(), 2);
        let events = log.log();
        assert_eq!(events[0].kind(), "user/message");
        assert_eq!(events[1].kind(), "assistant/message");
    }

    #[test]
    fn transform_commits_or_keeps_atomically() {
        let log = sample_log();
        // Some: 提交替换并返回 outcome。
        let seen = log.transform(|events| {
            assert_eq!(events.len(), 2);
            Some((events.iter().take(1).cloned().collect(), events.len()))
        });
        assert_eq!(seen, Some(2));
        assert_eq!(log.len(), 1, "replacement committed");
        // None: 日志保持不变。
        let untouched = log.transform(|_| None::<(Vec<SessionEvent>, ())>);
        assert_eq!(untouched, None);
        assert_eq!(log.len(), 1, "None leaves the log untouched");
    }
    // ── 按会话取事件 / 持锁只读（2026-10 性能）──────────────────────────

    fn user_in(session: &str, content: &str) -> SessionEvent {
        SessionEvent::UserMessage(UserMessage {
            session: Some(session.into()),
            content: content.into(),
            timestamp: 1_700_000_000,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        })
    }

    #[test]
    fn events_for_session_filters_and_preserves_order() {
        let log = EventLog::new();
        log.append(user_in("a", "a1"));
        log.append(user_in("b", "b1"));
        log.append(user_in("a", "a2"));
        log.append(SessionEvent::UserMessage(UserMessage {
            session: None, // 未归因旧事件
            content: "legacy".into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        }));
        log.append(user_in("a", "a3"));

        let a = log.events_for_session("a");
        let contents: Vec<&str> = a
            .iter()
            .map(|e| match e {
                SessionEvent::UserMessage(m) => m.content.as_str(),
                _ => "?",
            })
            .collect();
        assert_eq!(contents, vec!["a1", "a2", "a3"], "顺序与全量日志一致");

        // 未归因事件不属于任何会话
        assert_eq!(log.events_for_session("legacy").len(), 0);
        // 未知会话
        assert!(log.events_for_session("nope").is_empty());
        // 与"全量过滤"语义完全等价
        let manual: Vec<SessionEvent> = log
            .log()
            .into_iter()
            .filter(|e| e.session() == Some("a"))
            .collect();
        assert_eq!(a, manual);
    }

    #[test]
    fn with_events_reads_without_cloning() {
        let log = EventLog::new();
        log.append(user_in("a", "x"));
        log.append(user_in("b", "y"));
        // 只读统计：拿到的是 &[SessionEvent]，不产生副本
        let count = log.with_events(|events| events.len());
        assert_eq!(count, 2);
        let sessions: Vec<Option<String>> = log.with_events(|events| {
            events
                .iter()
                .map(|e| e.session().map(str::to_string))
                .collect()
        });
        assert_eq!(sessions.len(), 2);
        // 读操作不改内容
        assert_eq!(log.len(), 2);
    }

    /// 基准：多会话日志下，按会话取事件的克隆量应显著小于全量克隆。
    ///
    /// 断言用**字节量**而非墙钟（CI 上时间抖动太大）：构造 13 个会话、
    /// 每个 100 条带正文的事件，比较两种取法的总字节数。
    #[test]
    fn events_for_session_clones_only_matching_events() {
        let log = EventLog::new();
        // 会话 id 等长（s00..s12）：让各会话的字节量严格相等，断言才能精确
        let sessions: Vec<String> = (0..13).map(|i| format!("s{i:02}")).collect();
        for round in 0..100 {
            for session in &sessions {
                log.append(user_in(
                    session,
                    &format!("{session}-{round}-{}", "x".repeat(200)),
                ));
            }
        }
        let total_bytes = |events: &[SessionEvent]| -> usize {
            events
                .iter()
                .map(|e| match e {
                    SessionEvent::UserMessage(m) => m.content.len(),
                    _ => 0,
                })
                .sum()
        };

        let full = log.with_events(total_bytes);
        let one = log
            .events_for_session("s00")
            .iter()
            .map(|e| match e {
                SessionEvent::UserMessage(m) => m.content.len(),
                _ => 0,
            })
            .sum::<usize>();

        assert_eq!(log.len(), 1300);
        assert_eq!(one, full / 13, "单会话应正好占总量的 1/13");
        // 优化目标：克隆量从 O(全部) 降到 O(本会话)
        assert!(
            one * 10 < full,
            "按会话取事件应显著小于全量克隆：one={one} full={full}"
        );
    }

    #[test]
    fn reasoning_event_serde_roundtrip_and_backward_compat() {
        // 新变体落盘后能读回；缺 timestamp/session 的旧写法也能解析。
        let log = EventLog::new();
        log.append(SessionEvent::Reasoning(crate::event::ReasoningEvent {
            content: "思考".into(),
            timestamp: 1_700_000_000,
            session: Some("s1".into()),
        }));
        let data = serde_json::to_string_pretty(&log.log()).unwrap();
        // 落盘用 `kind` 标签（pretty JSON，别依赖空格形态）
        let doc: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_eq!(
            doc.pointer("/0/kind").and_then(|v| v.as_str()),
            Some("reasoning"),
            "{data}"
        );
        let roundtrip: Vec<SessionEvent> = serde_json::from_str(&data).unwrap();
        assert_eq!(roundtrip, log.log());

        let minimal = r#"[{"kind":"reasoning","content":"旧数据"}]"#;
        let parsed: Vec<SessionEvent> = serde_json::from_str(minimal).unwrap();
        match &parsed[0] {
            SessionEvent::Reasoning(event) => {
                assert_eq!(event.content, "旧数据");
                assert_eq!(event.timestamp, 0);
                assert!(event.session.is_none());
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }
}

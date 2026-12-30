//! 独立归档使用的事件指纹与进度阶段。旧档中的摘要事件见 [`crate::CompactionEvent`]。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 归档快照与清理提交之间用于比对事件内容的 SHA-256 指纹。
/// 保留原类型名；归档传入目标会话或全量日志的完整事件序列。
/// 只比较条数无法识别等长替换，保留指纹则不必再持有一份事件副本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompactionPrefix([u8; 32]);

impl CompactionPrefix {
    /// 按日志顺序序列化每个事件，以事件数及各段字节长度区分序列边界。
    pub fn of(events: &[crate::SessionEvent]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update((events.len() as u64).to_le_bytes());
        for event in events {
            let bytes =
                serde_json::to_vec(event).expect("SessionEvent 的 serde 表示不会序列化失败");
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(&bytes);
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(hasher.finalize().as_slice());
        Self(digest)
    }
}

/// 归档沿用面板既有的进度事件和阶段名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    Archive,
    Done,
    Failed,
}

impl CompactionPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::UserMessage;

    fn user(content: &str) -> crate::SessionEvent {
        crate::SessionEvent::UserMessage(UserMessage {
            content: content.into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: Some("s".into()),
        })
    }

    #[test]
    fn phase_wire_names_are_stable() {
        for (phase, name) in [
            (CompactionPhase::Archive, "archive"),
            (CompactionPhase::Done, "done"),
            (CompactionPhase::Failed, "failed"),
        ] {
            assert_eq!(phase.as_str(), name);
            assert_eq!(serde_json::to_value(phase).unwrap(), name);
        }
    }

    #[test]
    fn only_done_and_failed_are_terminal() {
        assert!(!CompactionPhase::Archive.is_terminal());
        assert!(CompactionPhase::Done.is_terminal());
        assert!(CompactionPhase::Failed.is_terminal());
    }

    #[test]
    fn archive_fingerprint_detects_length_order_and_content_changes() {
        let base = vec![user("a"), user("b"), user("c")];
        let expected = CompactionPrefix::of(&base);
        let mut changed = base.clone();
        changed.push(user("d"));
        assert_eq!(CompactionPrefix::of(&changed[..3]), expected);
        assert_ne!(CompactionPrefix::of(&changed), expected);
        assert_ne!(CompactionPrefix::of(&base[..2]), expected);
        changed.swap(0, 1);
        assert_ne!(CompactionPrefix::of(&changed[..3]), expected);
        changed[0] = user("x");
        assert_ne!(
            CompactionPrefix::of(&changed[..3]),
            CompactionPrefix::of(&[user("b"), user("a"), user("c")])
        );
    }
}

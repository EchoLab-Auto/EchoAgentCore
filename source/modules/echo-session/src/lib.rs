//! EchoAgentCore event-sourced session store.
//!
//! The session log is the single source of truth for the model-facing
//! context: every durable fact is a [`SessionEvent`] appended to the log, and
//! the model context is projected from it by [`derive_messages`].
//!
//! # Design rules (dsh "model-visible means logged")
//!
//! - Anything that reaches a model request must be reconstructable from the
//!   log; [`derive_messages`] is the only projection, and trimming happens
//!   there (projection time), never destructively on the log.
//! - Legacy [`CompactionEvent`] records remain readable. Context selection
//!   does not replace log entries with summaries.
//! - [`SessionHeader`] carries fork/resume metadata (parent, seed length,
//!   origin, delegation depth) so replay can distinguish inherited history
//!   from child work.
//!
//! # Crate layout
//!
//! | module | owns |
//! |---|---|
//! | [`event`] | `SessionEvent` and per-kind payload structs |
//! | [`log`] | the append-only in-memory [`EventLog`] (locking + log semantics) |
//! | [`derive`] | `derive_messages` projection, including legacy summaries |
//! | [`compaction`] | archive fingerprint and progress phases |
//! | [`header`] | `SessionHeader` fork/resume metadata |
//! | [`legacy`] | migration from the pre-event-sourced `echo-sessions.json` v4 format |

pub mod module;

pub mod compaction;
pub mod derive;
pub mod event;
pub mod header;
pub mod legacy;
pub mod log;
pub mod session_key;
pub mod window;

pub use compaction::{CompactionPhase, CompactionPrefix};
pub use derive::{derive_messages, project_messages};
pub use event::{
    AssistantMessage, CompactionEvent, ReasoningEvent, SessionEvent, ToolCallEvent,
    ToolResultEvent, UserMessage,
};
pub use header::SessionHeader;
pub use legacy::{migrate_v4_document, MigrationError};
pub use log::EventLog;
pub use session_key::SessionKey;

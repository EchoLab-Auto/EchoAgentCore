//! Safety regressions for destructive session operations; synthetic data only.
use agent_module_session::TrunkStore;
use echo_session::{CompactionSummary, SessionEvent, UserMessage};
use std::future::Future;
use std::path::PathBuf;
use std::task::{Context, Poll, Waker};

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "echo-session-safety-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn user(text: &str) -> SessionEvent {
    SessionEvent::UserMessage(UserMessage {
        content: text.into(),
        timestamp: 1,
        message_sequence: None,
        source: None,
        images: vec![],
        files: vec![],
        session: Some("s".into()),
    })
}

#[tokio::test]
async fn archive_snapshot_waits_for_compaction_lock_before_reading_history() {
    let dir = Scratch::new("archive-boundary");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(dir.0.join("sessions.json"));
    store.append_event(user("before"));
    let guard = store.compact_lock().await;
    let mut archive = Box::pin(store.archive_session("s"));
    // Old implementation wrote a snapshot here, then waited to clear: a new
    // event would be cleared without ever entering that snapshot.
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(archive.as_mut().poll(&mut cx), Poll::Pending));
    store.append_event(user("arrived-while-waiting"));
    drop(guard);
    let path = archive.await.unwrap();
    let snapshot = std::fs::read_to_string(path).unwrap();
    assert!(snapshot.contains("arrived-while-waiting"));
    assert!(store.events_for_session("s").is_empty());
}

#[tokio::test]
async fn archive_write_failure_keeps_all_events() {
    let dir = Scratch::new("archive-fail");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(dir.0.join("sessions.json"));
    store.append_event(user("must-survive"));
    std::fs::write(dir.0.join("archives"), "not-a-directory").unwrap();
    let before = store.event_log();
    assert!(store.archive_session("s").await.is_err());
    assert_eq!(store.event_log(), before);
}

#[tokio::test]
async fn compaction_save_failure_returns_error_and_keeps_dirty_state() {
    let dir = Scratch::new("compact-save");
    let store = TrunkStore::new(100_000);
    let path = dir.0.join("sessions.json");
    store.set_persist_path(&path);
    for i in 0..6 {
        store.append_event(user(&format!("m{i}")));
    }
    store.save_now_checked().await.unwrap();
    let original = std::fs::read(&path).unwrap();
    let preview = store.compact_preview(2).unwrap();
    let summaries = vec![CompactionSummary::from_group(&preview.groups[0], "summary")];
    std::fs::create_dir(dir.0.join("sessions.json.tmp")).unwrap();
    let result = store.apply_compaction(2, &summaries, None).await;
    assert!(
        result.is_err(),
        "memory-only commit must not be reported as durable success"
    );
    assert!(store.is_dirty());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert!(
        matches!(store.event_log().first(), Some(SessionEvent::Compaction(_))),
        "do not roll back memory and overwrite concurrent events"
    );
}

#[tokio::test]
async fn archive_clear_save_failure_reports_backup_and_unsaved_memory() {
    let dir = Scratch::new("archive-save");
    let store = TrunkStore::new(100_000);
    let path = dir.0.join("sessions.json");
    store.set_persist_path(&path);
    store.append_event(user("backed-up"));
    store.save_now_checked().await.unwrap();
    let original = std::fs::read(&path).unwrap();
    std::fs::create_dir(dir.0.join("sessions.json.tmp")).unwrap();
    let error = store
        .archive_session("s")
        .await
        .expect_err("save failure must propagate");
    assert!(
        error.contains("归档"),
        "backup location/status must remain visible: {error}"
    );
    assert!(store.events_for_session("s").is_empty());
    assert!(store.is_dirty());
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(
        std::fs::read_dir(dir.0.join("archives")).unwrap().count(),
        1
    );
}

fn scoped(id: &str, text: &str) -> SessionEvent {
    let SessionEvent::UserMessage(mut message) = user(text) else {
        unreachable!()
    };
    message.session = Some(id.into());
    SessionEvent::UserMessage(message)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_during_sibling_compaction_preserves_tail_projection_and_disk() {
    let dir = Scratch::new("compact-clear");
    let path = dir.0.join("sessions.json");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    for i in 0..5 {
        for id in ["a", "b", "c"] {
            store.append_event(scoped(id, &format!("{id}-{i}")));
        }
    }
    let original = store.event_log();
    let sibling = store.events_for_session("c");
    let (ready, started) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    let writer = store.clone();
    let compact = tokio::spawn(async move {
        // Follow the loop host's real lock/preview/archive/apply protocol; only
        // the LLM round trip is replaced with a deterministic rendezvous.
        let _guard = writer.compact_lock_scoped(Some("a")).await;
        let preview = writer.compact_preview(2).unwrap();
        let group = preview
            .groups
            .iter()
            .find(|g| g.session.as_deref() == Some("a"))
            .unwrap();
        let backup = writer.archive_snapshot("precompact").await.unwrap();
        ready.send(()).unwrap();
        wait.await.unwrap();
        let plan = CompactionSummary::from_group(group, "a-summary");
        writer
            .apply_compaction(2, &[plan], Some(&backup))
            .await
            .unwrap();
        backup
    });
    started.await.unwrap();
    let cleaner = store.clone();
    let (queued, pending) = tokio::sync::oneshot::channel();
    let clear = tokio::spawn(async move {
        let mut clear = Box::pin(cleaner.clear_session("b"));
        assert!(clear
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        queued.send(()).unwrap();
        clear.await.unwrap();
    });
    pending.await.unwrap();
    assert_eq!(store.event_log(), original);
    store.append_event(scoped("a", "late"));
    store.append_event(scoped("c", "concurrent"));
    resume.send(()).unwrap();
    let backup = compact.await.unwrap();
    clear.await.unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(backup).unwrap()).unwrap();
    assert_eq!(doc["events"], serde_json::to_value(original).unwrap());
    let restored = TrunkStore::new(100_000);
    restored.set_persist_path(path);
    restored.ensure_loaded_or_err().await.unwrap();
    assert_eq!(restored.event_log(), store.event_log());
    for current in [&store, &restored] {
        assert!(current.events_for_session("b").is_empty());
        assert!(current.snapshot_for("b").await.is_empty());
        let a = current.events_for_session("a");
        assert!(matches!(&a[0], SessionEvent::Compaction(e) if e.summary == "a-summary"));
        assert_eq!(
            &a[1..],
            &[scoped("a", "a-3"), scoped("a", "a-4"), scoped("a", "late")]
        );
        let mut expected = sibling.clone();
        expected.push(scoped("c", "concurrent"));
        assert_eq!(current.events_for_session("c"), expected);
        assert_eq!(current.snapshot_for("c").await.len(), 6);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_archives_never_prune_their_own_backup_on_clock_rollback() {
    let dir = Scratch::new("rotate");
    let archives = dir.0.join("archives");
    std::fs::create_dir(&archives).unwrap();
    for n in 0..TrunkStore::DEFAULT_ARCHIVE_MAX_FILES {
        std::fs::write(
            archives.join(format!("sessions-29990101-000000-{n:03}.json")),
            "future",
        )
        .unwrap();
    }
    let foreign = archives.join("sessions-20000101-000000-20250101-000000.json");
    std::fs::write(&foreign, "foreign").unwrap();
    let store = TrunkStore::new(100_000);
    store.set_persist_path(dir.0.join("sessions.json"));
    let start = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut jobs = vec![];
    for id in ["a", "b"] {
        store.append_event(scoped(id, id));
        let writer = store.clone();
        let barrier = start.clone();
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            (id, writer.archive_session(id).await.unwrap())
        }));
    }
    let mut paths = std::collections::HashSet::new();
    for job in jobs {
        let (id, path) = job.await.unwrap();
        assert!(paths.insert(path.clone()));
        let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let events: Vec<SessionEvent> = serde_json::from_value(doc["events"].clone()).unwrap();
        assert!(events.contains(&scoped(id, id)));
    }
    assert_eq!(std::fs::read_to_string(foreign).unwrap(), "foreign");
    assert!(store.event_log().is_empty());
}

use super::*;
use proptest::prelude::*;

/// 设定文件 mtime：`filetime` 0.2 的 `set_file_mtime` 已标记弃用，
/// std 的 `File::set_times` 覆盖同一用途（Rust 1.75+）。
fn set_mtime(path: &std::path::Path, unix_seconds: i64) {
    let modified =
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(unix_seconds.try_into().unwrap());
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

proptest! {
    /// Round-trip for any key whose fields don't contain the `:` separator
    /// (the wire format's only structural character).
    #[test]
    fn session_key_roundtrip(
        platform in "[a-z0-9_]{1,10}",
        scope in "dm|group|tui",
        scope_id in "[0-9]{0,12}",
        user_id in "[0-9]{1,15}",
    ) {
        let key = SessionKey { platform, scope, scope_id, user_id, account: None };
        let id = key.to_session_id();
        let parsed = SessionKey::parse(&id).expect("roundtrip parse");
        prop_assert_eq!(parsed, key);
    }

    /// Arbitrary strings must never panic in parse; malformed input
    /// either parses to a key whose serialisation round-trips or is None.
    #[test]
    fn session_key_parse_never_panics(
        input in ".*",
    ) {
        if let Some(key) = SessionKey::parse(&input) {
            prop_assert_eq!(SessionKey::parse(&key.to_session_id()), Some(key));
        }
    }
}

/// P3-2b：迁移导入把事件追加进事实来源日志并物化历史句柄。
#[test]
fn import_session_events_appends_to_fact_log() {
    let store = TrunkStore::new(100_000);
    let sid = "local:tui::local_user";
    let event = echo_session::SessionEvent::UserMessage(echo_session::UserMessage {
        content: "hello".into(),
        timestamp: 1,
        message_sequence: Some(1),
        source: None,
        images: Vec::new(),
        files: vec![],
        session: Some(sid.into()),
    });
    store.import_session_events(sid, vec![event.clone()]);
    assert_eq!(store.event_log(), vec![event]);
    assert!(store.history_for(sid).is_some());
}

// ── federation Phase 0：node:// 命名空间 ──

#[test]
fn parse_strips_node_prefix_for_local_handling() {
    let key = SessionKey::parse("node://node-abc/qq:group:987:123").expect("qualified id parses");
    assert_eq!(key.platform, "qq");
    assert_eq!(key.scope, "group");
    assert_eq!(key.scope_id, "987");
    assert_eq!(key.user_id, "123");
    // 本机 id 完全不受新前缀逻辑影响
    let plain = SessionKey::parse("qq:group:987:123").unwrap();
    assert_eq!(key, plain);
}

#[test]
fn parse_qualified_preserves_node_attribution() {
    let (node, key) = SessionKey::parse_qualified("node://node-abc/local:workspace:ws1:local_user")
        .expect("qualified parse");
    assert_eq!(node.as_deref(), Some("node-abc"));
    assert_eq!(key.scope, "workspace");

    let (node, key) = SessionKey::parse_qualified("local:tui::local_user").unwrap();
    assert!(node.is_none());
    assert_eq!(key, SessionKey::local_tui());
}

/// 旧版事件归因：hook 内容推导 + 粘滞继承 + 兜底。
#[test]
fn legacy_attribution_splits_interleaved_sessions() {
    use echo_session::event::{AssistantMessage, ToolCallEvent, ToolResultEvent, UserMessage};
    let qq_hook = "<qq_message_hook>\n{\n  \"platform\": \"qq\",\n  \"instance\": \"qq\",\n  \"channel\": {\"type\": \"private\"},\n  \"sender\": {\"user_id\": \"1828980067\"}\n}\n</qq_message_hook>".to_string();
    let group_hook = "<qq_message_hook>\n{\n  \"platform\": \"qq\",\n  \"instance\": \"qq\",\n  \"channel\": {\"type\": \"group\", \"group_id\": \"999\"},\n  \"sender\": {\"user_id\": \"42\"}\n}\n</qq_message_hook>".to_string();
    let backend_hook =
        "<backend_message_hook>\n{\"content\": \"你好\"}\n</backend_message_hook>".to_string();
    let mut events = vec![
        echo_session::SessionEvent::UserMessage(UserMessage {
            content: qq_hook.clone(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: None,
        }),
        echo_session::SessionEvent::ToolCall(ToolCallEvent {
            id: "c1".into(),
            name: "send_private_msg".into(),
            arguments: "{}".into(),
            session: None,
            started_at_ms: None,
        }),
        echo_session::SessionEvent::ToolResult(ToolResultEvent {
            tool_call_id: "c1".into(),
            result: "sent".into(),
            images: vec![],
            session: None,
            elapsed_ms: None,
        }),
        echo_session::SessionEvent::AssistantMessage(AssistantMessage {
            timestamp: 0,
            content: "已回复。".into(),
            reasoning_content: None,
            tool_calls: vec![],
            session: None,
        }),
        echo_session::SessionEvent::UserMessage(UserMessage {
            content: backend_hook.clone(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: None,
        }),
        echo_session::SessionEvent::AssistantMessage(AssistantMessage {
            timestamp: 0,
            content: "你好，本地".into(),
            reasoning_content: None,
            tool_calls: vec![],
            session: None,
        }),
        echo_session::SessionEvent::UserMessage(UserMessage {
            content: group_hook.clone(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: None,
        }),
    ];
    assert!(attribute_legacy_events(&mut events), "changed");
    let sessions: Vec<Option<&str>> = events.iter().map(|e| e.session()).collect();
    assert_eq!(
        sessions,
        vec![
            Some("qq:dm::1828980067"),
            Some("qq:dm::1828980067"),
            Some("qq:dm::1828980067"),
            Some("qq:dm::1828980067"),
            Some("local:tui::local_user"),
            Some("local:tui::local_user"),
            Some("qq:group:999:42"),
        ]
    );
    // 幂等：再跑一遍无改动。
    assert!(!attribute_legacy_events(&mut events));
}

/// 未归因的前导事件挂到首个已知会话；完全无可推导时挂本地。
#[test]
fn legacy_attribution_falls_back_to_first_known_session() {
    use echo_session::event::{AssistantMessage, UserMessage};
    let mut events = vec![
        echo_session::SessionEvent::AssistantMessage(AssistantMessage {
            timestamp: 0,
            content: "孤儿应答".into(),
            reasoning_content: None,
            tool_calls: vec![],
            session: None,
        }),
        echo_session::SessionEvent::UserMessage(UserMessage {
            content: "<qq_message_hook>\n{\"platform\":\"qq\",\"channel\":{\"type\":\"private\"},\"sender\":{\"user_id\":\"7\"}}\n</qq_message_hook>".into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: None,
        }),
    ];
    assert!(attribute_legacy_events(&mut events));
    assert_eq!(
        events[0].session(),
        Some("qq:dm::7"),
        "leading orphan joins first known"
    );

    // 完全无法推导：统一挂本地 TUI 会话。
    let mut plain = vec![echo_session::SessionEvent::UserMessage(UserMessage {
        content: "普通文本（无 hook 标记）".into(),
        timestamp: 0,
        message_sequence: None,
        source: None,
        images: vec![],
        files: vec![],
        session: None,
    })];
    assert!(attribute_legacy_events(&mut plain));
    assert_eq!(plain[0].session(), Some("local:tui::local_user"));
}

/// 同一事件日志交错写入两个会话：各自快照互不可见。
#[tokio::test]
async fn interleaved_events_project_per_session() {
    use echo_session::event::{AssistantMessage, UserMessage};
    let store = TrunkStore::new(10_000);
    let local = store.get_or_create(&SessionKey::local_tui(), "local".into(), None);
    let qq_key = SessionKey::parse("qq:dm::9").unwrap();
    let qq = store.get_or_create(&qq_key, "u".into(), None);
    let pairs = [
        (local.id.clone(), "本地一"),
        (qq.id.clone(), "qq 一"),
        (local.id.clone(), "本地二"),
        (qq.id.clone(), "qq 二"),
    ];
    for (session_id, content) in pairs {
        store.append_event(echo_session::SessionEvent::UserMessage(UserMessage {
            content: content.into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: Some(session_id.clone()),
        }));
        store.append_event(echo_session::SessionEvent::AssistantMessage(
            AssistantMessage {
                timestamp: 0,
                content: format!("{content} 的回复"),
                reasoning_content: None,
                tool_calls: vec![],
                session: Some(session_id),
            },
        ));
    }
    let local_hist = store.snapshot_for(&local.id).await;
    let qq_hist = store.snapshot_for(&qq.id).await;
    assert_eq!(local_hist.len(), 4, "local sees only its 4 messages");
    assert_eq!(qq_hist.len(), 4, "qq sees only its 4 messages");
    assert!(local_hist.iter().all(|m| !m.content.starts_with("qq")));
    assert!(qq_hist.iter().all(|m| !m.content.starts_with("本地")));
}

/// 2026-10-19 观测缺口：`ModelStep` 事件落日志、但不进投影——
/// append 时跳过整份投影重建（`affects_projection == false`），
/// 上下文快照必须与追加前完全一致。
#[tokio::test]
async fn model_step_event_is_logged_without_touching_projection() {
    use echo_session::event::{ModelStepEvent, UserMessage};
    let store = TrunkStore::new(10_000);
    let key = SessionKey::local_tui();
    let session = store.get_or_create(&key, "local".into(), None);
    store.append_event(echo_session::SessionEvent::UserMessage(UserMessage {
        content: "跑".into(),
        timestamp: 0,
        message_sequence: None,
        source: None,
        images: vec![],
        files: vec![],
        session: Some(session.id.clone()),
    }));
    let before = store.snapshot_for(&session.id).await;
    store.append_event(echo_session::SessionEvent::ModelStep(ModelStepEvent {
        step_index: 0,
        model: "m".into(),
        prompt_tokens: 10,
        completion_tokens: 2,
        tool_call_ids: vec!["c1".into()],
        turn: Some("branch".into()),
        elapsed_ms: Some(7),
        started_at_ms: 123,
        session: Some(session.id.clone()),
    }));
    let after = store.snapshot_for(&session.id).await;
    assert_eq!(before.len(), after.len(), "投影不应变化");
    assert_eq!(
        before
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        after.iter().map(|m| m.content.as_str()).collect::<Vec<_>>()
    );
    // 事件本身必须真的落进日志（审计可读）。
    let logged = store
        .event_log()
        .into_iter()
        .filter(|e| matches!(e, echo_session::SessionEvent::ModelStep(_)))
        .count();
    assert_eq!(logged, 1, "ModelStep 未落日志");
}

#[test]
fn session_key_format() {
    let key = SessionKey {
        platform: "qq".into(),
        scope: "dm".into(),
        scope_id: "".into(),
        user_id: "123".into(),
        account: None,
    };
    assert_eq!(key.to_session_id(), "qq:dm::123");
}

#[test]
fn session_key_parse() {
    let key = SessionKey::parse("qq:group:456:789").unwrap();
    assert_eq!(key.platform, "qq");
    assert_eq!(key.scope, "group");
    assert_eq!(key.scope_id, "456");
    assert_eq!(key.user_id, "789");
}

#[test]
fn session_key_parse_legacy() {
    let key = SessionKey::parse("user_12345").unwrap();
    assert_eq!(key.platform, "local");
    assert_eq!(key.scope, "tui");
    assert_eq!(key.user_id, "12345");
}

#[test]
fn session_key_local_tui() {
    let key = SessionKey::local_tui();
    assert_eq!(key.to_session_id(), "local:tui::local_user");
}

#[test]
fn session_key_local_workspace_roundtrip() {
    let key = SessionKey::local_workspace("echo-agent");
    assert_eq!(key.to_session_id(), "local:workspace:echo-agent:local_user");
    // parse 往返：scope=workspace / scope_id=工作区 id
    let parsed = SessionKey::parse("local:workspace:echo-agent:local_user").unwrap();
    assert_eq!(parsed.platform, "local");
    assert_eq!(parsed.scope, "workspace");
    assert_eq!(parsed.scope_id, "echo-agent");
    assert_eq!(parsed.user_id, "local_user");
    assert_eq!(parsed.to_session_id(), key.to_session_id());
}

#[test]
fn session_key_parse_malformed() {
    assert!(SessionKey::parse("abc").is_none());
    assert!(SessionKey::parse("a:b").is_none());
}

/// 工作区通道不随闲置回收（列表行常驻），普通身份照常回收。
#[tokio::test]
async fn evict_idle_keeps_workspace_channels() {
    let store = TrunkStore::new(1000);
    let channel = store.ensure_workspace_channel("proj", "Proj");
    let plain = store.get_or_create(&SessionKey::parse("qq:dm::111").unwrap(), "a".into(), None);
    let past = chrono::Utc::now().timestamp() - (IDENTITY_IDLE_TTL_MS / 1000) * 2;
    channel
        .last_active
        .store(past, std::sync::atomic::Ordering::Relaxed);
    plain
        .last_active
        .store(past, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(store.len(), 2);
    store.evict_idle();
    assert!(
        store.get("local:workspace:proj:local_user").is_some(),
        "workspace channel survives eviction"
    );
    assert!(store.get("qq:dm::111").is_none(), "stale identity evicted");
}

#[tokio::test]
async fn trunk_get_or_create_deduplicates_identities() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("qq:dm::111").unwrap();
    let s = store.get_or_create(&key, "alice".into(), None);
    assert_eq!(s.id, "qq:dm::111");
    assert_eq!(store.len(), 1);

    // Same key returns existing identity.
    let s2 = store.get_or_create(&key, "bob".into(), None);
    assert_eq!(store.len(), 1);
    assert_eq!(s2.nickname, "alice"); // original nickname preserved
}

#[tokio::test]
async fn sessions_have_independent_histories_and_shared_turn_lock() {
    let store = TrunkStore::new(1000);
    let local = store.get_or_create(&SessionKey::local_tui(), "local".into(), None);
    let qq = store.get_or_create(
        &SessionKey::parse("qq:dm::123").unwrap(),
        "alice".into(),
        None,
    );

    // 多会话（2026-09）：上下文相互独立，只有写入锁共享。
    assert!(!Arc::ptr_eq(&local.history, &qq.history));
    assert!(Arc::ptr_eq(&local.turn_lock, &qq.turn_lock));

    // 归属 local 的事件只进 local 的上下文，qq 不受影响。
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            content: "local only".into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
            session: Some("local:tui::local_user".into()),
        },
    ));
    assert_eq!(local.history.lock()[0].content, "local only");
    assert!(qq.history.lock().is_empty(), "qq context untouched");
    assert_eq!(store.trunk_len(), 1, "aggregate over sessions");
}

#[tokio::test]
async fn session_info_has_platform_fields() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("qq:group:789:456").unwrap();
    let s = store.get_or_create(&key, "bob".into(), Some("TestGroup".into()));
    let info = s.info("last msg".into(), &echo_defs::node::NodeIdentity::default());
    assert_eq!(info.platform, "qq");
    assert_eq!(info.scope, "group");
    assert_eq!(info.user_id, "456");
    assert_eq!(info.group_name, Some("TestGroup".into()));
    assert_eq!(info.last_message, "last msg");
    // 空身份 → 字段不下发（嵌入式/测试用法；旧 kernel cell 时代也是这样）。
    assert_eq!(info.node_id, None);
    assert_eq!(info.region_name, None);
}

/// 身份作为**参数**下发：注入什么就写什么（P3 终态，不再经 kernel cell）。
#[tokio::test]
async fn session_info_carries_injected_node_identity() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("local:tui::local_user").expect("valid session id");
    let s = store.get_or_create(&key, "alice".into(), None);
    let identity = echo_defs::node::NodeIdentity::new("node-01abc", "办公机");
    let info = s.info(String::new(), &identity);
    assert_eq!(info.node_id.as_deref(), Some("node-01abc"));
    assert_eq!(info.region_name.as_deref(), Some("办公机"));
    // 区域名为空 = 字段不下发（回退 NodeId 由前端做）。
    let bare = echo_defs::node::NodeIdentity::new("node-01abc", "");
    let info = s.info(String::new(), &bare);
    assert_eq!(info.node_id.as_deref(), Some("node-01abc"));
    assert_eq!(info.region_name, None);
}

// ── Persistence ─────────────────────────────────────────────────────────

fn temp_sessions_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("echo-trunk-{name}-{}.json", std::process::id()))
}

// ── 懒加载（2026-11）─────────────────────────────────────────────────
//
// 启动期不再全量读盘：一份 `echo-sessions-<team>.json` 实测 20+ MB，全量
// 读进来的事件日志会一直钉在内存里（`Arc<Mutex<Vec<SessionEvent>>>`）。现在
// 分两档——元信息（身份/头部）先读，body 等真正要用时才读。
//
// 这批测试锁两条**安全**约束（比性能更关键）：
//   1. 没读过 body 时**绝不覆盖已有的档**（否则空文档抹掉 20 MB 历史）；
//   2. 元信息档能给出会话列表/计数，但事件日志仍为空。

/// 造一份带事件的档，返回路径。
async fn seed_session_file(name: &str, sessions: &[(&str, &str)]) -> std::path::PathBuf {
    let path = temp_sessions_path(name);
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    for (key, content) in sessions {
        let key = SessionKey::parse(key).unwrap();
        store.get_or_create(&key, "u".into(), None);
        store.append_event(echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some(key.to_session_id()),
                content: (*content).into(),
                timestamp: 1700000000,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        ));
    }
    store.save_now().await;
    assert!(path.exists(), "种子档应写出来");
    path
}

/// 未加载的 store **不得**覆盖已有档：序列化出来的是空文档，写下去等于
/// 把磁盘上的历史抹掉。
#[tokio::test]
async fn unloaded_store_never_overwrites_an_existing_file() {
    let path = seed_session_file("lazy-guard", &[("qq:dm:1:1", "早前的历史")]).await;
    let before = std::fs::read_to_string(&path).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    // 未加载就尝试落盘（模拟"周期保存先于任何请求触发"）。
    store.mark_dirty();
    store.save_now().await;

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "未加载的 trunk 写盘会把历史抹成空文档"
    );
}

/// 元信息档：身份读到了（面板能列会话/计数），事件日志仍为空。
#[tokio::test]
async fn ensure_metadata_loads_identities_but_not_events() {
    let path = seed_session_file(
        "lazy-meta",
        &[("qq:dm:1:1", "早前的历史"), ("qq:group:9:2", "群里的历史")],
    )
    .await;

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.ensure_metadata().await;

    assert_eq!(store.load_stage(), LoadStage::Metadata);
    assert!(!store.is_loaded(), "元信息档不是全量");
    assert_eq!(store.len(), 2, "会话身份要读到（否则面板丢会话）");
    assert!(store.event_log().is_empty(), "事件日志不该被元信息档读进来");
    // 头部（v6 档里是 null）应被补成顶层 header，与启动期同语义。
    assert!(store.header().is_some());
}

/// 身份为空但事件非空的旧档：元信息档**退回全量**（否则面板看不到会话）。
///
/// 实测本机 `alix` / `Alice` 的档就是这样：`identities: []`，会话只能从事件
/// 的 `session` 字段派生。跳过事件的元信息档会给出"零会话"，用户以为历史丢了。
#[tokio::test]
async fn metadata_falls_back_to_full_when_identities_are_empty() {
    // 手工构造：有事件、`identities` 为空（模拟旧档）。
    let path = temp_sessions_path("lazy-noident");
    let _ = std::fs::remove_file(&path);
    let doc = serde_json::json!({
        "version": 6,
        "header": null,
        "identities": [],
        "timeline": [],
        "events": [
            {"kind": "user_message", "session": "local:tui::local_user",
             "content": "旧的历史", "timestamp": 1700000000,
             "message_sequence": null, "source": null, "images": []}
        ]
    });
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.ensure_metadata().await;

    assert!(store.is_loaded(), "身份为空时元信息档不够用，必须退回全量");
    assert_eq!(store.len(), 1, "会话要从事件派生出来（面板才有得选）");
    assert_eq!(store.event_log().len(), 1);
}

/// 真·空档（没有会话也没有事件）：同样退回全量——**故意的**。
///
/// 判据只看"身份数为 0"，因为元信息档刻意跳过事件，无法再细分"空档"和
/// "旧档"。对空档而已，body 本来就是空数组，全量加载约等于零成本；反过来
/// 给空档加特例，就得在 `ensure_metadata` 里同时判事件数——那要把 body 读
/// 进来，等于白费懒加载。
#[tokio::test]
async fn empty_file_also_falls_back_and_costs_nothing() {
    let path = temp_sessions_path("lazy-empty");
    let _ = std::fs::remove_file(&path);
    let doc = serde_json::json!({
        "version": 6, "header": null, "identities": [], "timeline": [], "events": []
    });
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    let started = std::time::Instant::now();
    store.ensure_metadata().await;

    assert!(store.is_loaded());
    assert_eq!(store.len(), 0);
    assert!(store.event_log().is_empty());
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "空档的全量加载必须是毫秒级"
    );
}

/// `ensure_loaded` 补齐 body，且从元信息档升级不会丢身份。
#[tokio::test]
async fn ensure_loaded_promotes_metadata_to_full() {
    let path = seed_session_file("lazy-full", &[("qq:dm:1:1", "早前的历史")]).await;

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.ensure_metadata().await;
    store.ensure_loaded().await;

    assert_eq!(store.load_stage(), LoadStage::Full);
    assert_eq!(store.len(), 1);
    assert_eq!(store.event_log().len(), 1, "事件日志要读进来");
    // 历史投影可用（面板/模型都能看到那条消息）。
    let key = SessionKey::parse("qq:dm:1:1").unwrap();
    let history = store
        .history_for(&key.to_session_id())
        .expect("会话投影应存在");
    // 投影是 `Arc<Mutex<Vec<ChatMessage>>>`（克隆共享），按锁内长度断言。
    assert_eq!(history.lock().len(), 1);
}

/// 全量加载之后落盘恢复正常（未加载守卫不该把正常保存也挡住）。
#[tokio::test]
async fn loaded_store_saves_normally() {
    let path = seed_session_file("lazy-save", &[("qq:dm:1:1", "早前的历史")]).await;

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.ensure_loaded().await;
    let key = SessionKey::parse("qq:dm:1:1").unwrap();
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(key.to_session_id()),
            content: "新的".into(),
            timestamp: 1700000001,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    store.save_now().await;

    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    assert_eq!(restored.load_from_file().await, 1);
    assert_eq!(restored.event_log().len(), 2, "新旧事件都在");
}

/// 纯内存 store（无 persist_path）没有东西可读：直接 Full。
#[tokio::test]
async fn memory_only_store_is_full_after_ensure() {
    let store = TrunkStore::new(1000);
    assert_eq!(store.load_stage(), LoadStage::Untouched);
    store.ensure_loaded().await;
    assert!(store.is_loaded());
}

#[tokio::test]
async fn save_and_load_roundtrip_restores_trunk_and_identities() {
    let path = temp_sessions_path("roundtrip");
    let _ = std::fs::remove_file(&path);

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    let key = SessionKey::parse("qq:group:789:456").unwrap();
    let _s = store.get_or_create(&key, "bob".into(), Some("TestGroup".into()));
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(key.to_session_id()),
            content: "你好".into(),
            timestamp: 1700000000,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    store.append_event(echo_session::SessionEvent::AssistantMessage(
        echo_session::event::AssistantMessage {
            timestamp: 0,
            session: Some(key.to_session_id()),
            content: "回复".into(),
            reasoning_content: None,
            tool_calls: vec![],
        },
    ));
    store.save_now().await;
    assert!(path.exists(), "trunk file written");

    let root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(root["version"], 6, "v6 multi-session format");
    assert!(
        root.get("trunk_histories").is_none(),
        "per-session projections are derived from the event log, not persisted"
    );
    assert_eq!(root["events"].as_array().unwrap().len(), 2);
    assert!(root["identities"]
        .as_array()
        .unwrap()
        .iter()
        .all(|identity| identity.get("history").is_none()));

    // A fresh store restores everything.
    let store2 = TrunkStore::new(1000);
    store2.set_persist_path(&path);
    let restored = store2.load_from_file().await;
    assert_eq!(restored, 1, "one identity restored");
    let s2 = store2.get_or_create(&key, "bob".into(), Some("TestGroup".into()));
    let hist = s2.history.lock().clone();
    assert_eq!(hist.len(), 2);
    assert_eq!(hist[0].content, "你好");
    assert_eq!(hist[1].content, "回复");

    let _ = std::fs::remove_file(&path);
}

// ── 媒体落盘迁移（2026-09-24）──
//
// 同步和异步媒体测试共用一把锁；Drop 在释放锁前恢复原值（包括 panic 展开）。
static MEDIA_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct MediaEnvGuard {
    previous: Option<std::ffi::OsString>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl MediaEnvGuard {
    fn install(dir: &std::path::Path, lock: tokio::sync::MutexGuard<'static, ()>) -> Self {
        let previous = std::env::var_os("ECHO_MEDIA_DIR");
        std::env::set_var("ECHO_MEDIA_DIR", dir);
        Self {
            previous,
            _lock: lock,
        }
    }
}

impl Drop for MediaEnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var("ECHO_MEDIA_DIR", value),
            None => std::env::remove_var("ECHO_MEDIA_DIR"),
        }
    }
}

#[test]
fn media_env_restores_on_return_and_unwind() {
    for unwind in [false, true] {
        let lock = MEDIA_ENV_LOCK.blocking_lock();
        let before = std::env::var_os("ECHO_MEDIA_DIR");
        let dir = std::env::temp_dir().join("media-guard-test-only");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = MediaEnvGuard::install(&dir, lock);
            if unwind {
                panic!("simulated media test failure");
            }
        }));
        let _lock = MEDIA_ENV_LOCK.blocking_lock();
        assert_eq!(result.is_err(), unwind);
        assert_eq!(std::env::var_os("ECHO_MEDIA_DIR"), before);
    }
}
#[test]
fn spill_event_media_migrates_inline_images_to_refs() {
    use echo_session::event::{ToolResultEvent, UserMessage};
    let dir = std::env::temp_dir().join(format!(
        "echo-session-media-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let media_env = MediaEnvGuard::install(&dir, MEDIA_ENV_LOCK.blocking_lock());

    // 超过落盘阈值的 data URI（~5.4KB base64）
    let payload = echo_defs::media_store::tests_support_base64(vec![7u8; 4096]);
    let data_uri = format!("data:image/png;base64,{payload}");
    // 真实形态：content 是 hook JSON（内嵌 images 的 data URI）+ images 字段
    let content = format!(
        "<qq_message_hook>\n{{\"content\":\"看图\",\"images\":[\"{data_uri}\"]}}\n</qq_message_hook>"
    );
    let mut events = vec![
        echo_session::SessionEvent::UserMessage(UserMessage {
            content,
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![data_uri.clone(), "https://example.com/a.png".into()],
            files: vec![],
            session: Some("local:tui::local_user".into()),
        }),
        echo_session::SessionEvent::ToolResult(ToolResultEvent {
            tool_call_id: "c1".into(),
            result: "ok".into(),
            images: vec![data_uri.clone()],
            session: Some("local:tui::local_user".into()),
            elapsed_ms: None,
        }),
    ];
    let changed = spill_event_media(&mut events);

    assert!(changed, "migration reports change");
    let (content, images) = match &events[0] {
        echo_session::SessionEvent::UserMessage(m) => (&m.content, &m.images),
        other => panic!("unexpected: {other:?}"),
    };
    // content 里的内嵌 data URI 也被改写为引用（QQ hook JSON 场景）
    assert!(content.contains("/media/"), "content: {content}");
    assert!(!content.contains("data:image"), "content payload gone");
    assert!(images[0].starts_with("/media/"), "{:?}", images[0]);
    assert!(images[0].ends_with(".png"));
    // 远端 URL 原样保留
    assert_eq!(images[1], "https://example.com/a.png");
    let tool_images = match &events[1] {
        echo_session::SessionEvent::ToolResult(r) => &r.images,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(tool_images[0].starts_with("/media/"));

    // 幂等：再跑一次没有改动
    assert!(!spill_event_media(&mut events));
    drop(media_env);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn persisted_refs_inline_on_projection_for_model() {
    // 事件日志里存引用（轻量）；投影（模型上下文）出口还原为 data URI。
    let dir = std::env::temp_dir().join(format!(
        "echo-session-inline-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let media_env = MediaEnvGuard::install(&dir, MEDIA_ENV_LOCK.lock().await);
    let bytes = vec![9u8; 4096];
    let id = echo_defs::media_store::save_image_bytes(&bytes, "image/png").unwrap();
    let reference = echo_defs::media_store::media_ref(&id);

    let store = TrunkStore::new(10_000);
    let _session = store.get_or_create(&SessionKey::local_tui(), "local".into(), None);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            content: "看图".into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![reference.clone()],
            files: vec![],
            session: Some("local:tui::local_user".into()),
        },
    ));
    let snapshot = store.snapshot_for("local:tui::local_user").await;
    drop(media_env);

    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].images.len(), 1, "image survives projection");
    assert!(
        snapshot[0].images[0].starts_with("data:image/png;base64,"),
        "refs inline into data URI for the model: {}",
        snapshot[0].images[0]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn persisted_history_restores_per_session() {
    let path = temp_sessions_path("shared-roundtrip");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    let _local = store.get_or_create(&SessionKey::local_tui(), "local".into(), None);
    let qq_key = SessionKey::parse("qq:dm::123").unwrap();
    let _qq = store.get_or_create(&qq_key, "alice".into(), None);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some("local:tui::local_user".into()),
            content: "from tui".into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    store.append_event(echo_session::SessionEvent::AssistantMessage(
        echo_session::event::AssistantMessage {
            timestamp: 0,
            session: Some("local:tui::local_user".into()),
            content: "tui reply".into(),
            reasoning_content: None,
            tool_calls: vec![],
        },
    ));
    store.save_now().await;

    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    assert_eq!(restored.load_from_file().await, 2);
    let local = restored.get("local:tui::local_user").unwrap();
    let qq = restored.get(&qq_key.to_session_id()).unwrap();
    // 上下文按会话隔离：local 有 2 条，qq 为空。
    assert!(!Arc::ptr_eq(&local.history, &qq.history));
    assert_eq!(local.history.lock().len(), 2);
    assert!(qq.history.lock().is_empty(), "qq context stays empty");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn v1_array_migrates_distinct_histories_per_session() {
    let store = TrunkStore::new(1000);
    let restored = store.deserialize(
        r#"[
            {"id":"local:tui::local_user","platform":"local","scope":"tui","scope_id":"","user_id":"local_user","nickname":"local","last_active":1,"history":[{"role":"user","content":"local"}]},
            {"id":"qq:dm::123","platform":"qq","scope":"dm","scope_id":"","user_id":"123","nickname":"alice","last_active":2,"history":[{"role":"user","content":"qq"}]}
        ]"#,
    );

    assert_eq!(restored, 2);
    // 多会话（2026-09）：v1 的每身份历史归入各自会话的上下文。
    let local = store
        .history_for("local:tui::local_user")
        .expect("local history");
    assert_eq!(local.try_lock().unwrap()[0].content, "local");
    let qq = store.history_for("qq:dm::123").expect("qq history");
    assert_eq!(qq.try_lock().unwrap()[0].content, "qq");
    assert_eq!(store.trunk_len(), 2, "aggregate over both sessions");
}

#[test]
fn v2_shared_object_migrates_into_first_identity() {
    let store = TrunkStore::new(1000);
    let restored = store.deserialize(
        r#"{
            "version": 2,
            "shared_context": true,
            "shared_history": [{"role":"user","content":"shared"}],
            "sessions": [
                {"id":"local:tui::local_user","platform":"local","scope":"tui","scope_id":"","user_id":"local_user","nickname":"local","last_active":1},
                {"id":"qq:dm::123","platform":"qq","scope":"dm","scope_id":"","user_id":"123","nickname":"alice","last_active":2}
            ]
        }"#,
    );

    assert_eq!(restored, 2);
    // v2 共享上下文没有归属信息：归入首个身份（local）。
    let history = store
        .history_for("local:tui::local_user")
        .expect("local history");
    assert_eq!(history.try_lock().unwrap()[0].content, "shared");
    assert!(store
        .history_for("qq:dm::123")
        .map(|h| h.try_lock().unwrap().is_empty())
        .unwrap_or(true));
    assert_eq!(store.len(), 2, "both identities restored");
}

#[test]
fn timeline_push_caps_at_max_and_keeps_newest() {
    let store = TrunkStore::new(1000);
    for i in 0..(TRUNK_TIMELINE_MAX + 50) {
        store.push_timeline(agent_module_management::protocol::TimelineMessage {
            kind: "user".into(),
            content: format!("msg-{i}"),
            session_id: "local:tui::local_user".into(),
            time: i as i64,
            source: None,
            reasoning: None,
            tool: None,
            images: None,
            files: None,
            archive: None,
            seq: 0,
            ord: 0,
        });
    }
    let timeline = store.timeline_snapshot();
    assert_eq!(timeline.len(), TRUNK_TIMELINE_MAX, "capped at the max");
    assert_eq!(
        timeline.first().unwrap().content,
        "msg-50",
        "oldest dropped"
    );
    assert_eq!(
        timeline.last().unwrap().content,
        format!("msg-{}", TRUNK_TIMELINE_MAX + 49)
    );
}

#[tokio::test]
async fn clear_history_wipes_log_trunk_timeline_and_disk() {
    let path = temp_sessions_path("clear-history");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some("local:tui::local_user".into()),
            content: "记住我".into(),
            timestamp: 1700000000,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    store.push_timeline(agent_module_management::protocol::TimelineMessage {
        kind: "user".into(),
        content: "记住我".into(),
        session_id: "local:tui::local_user".into(),
        time: 1700000000,
        source: None,
        reasoning: None,
        tool: None,
        images: None,
        files: None,
        archive: None,
        seq: 0,
        ord: 0,
    });
    store.save_now().await;
    assert_eq!(store.trunk_len(), 1);
    assert_eq!(store.timeline_snapshot().len(), 1);

    store.clear_history().await.unwrap();

    assert_eq!(store.trunk_len(), 0, "trunk projection cleared");
    assert!(store.event_log().is_empty(), "event log cleared");
    assert!(store.timeline_snapshot().is_empty(), "timeline cleared");
    // The persisted file must already reflect the wipe.
    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    restored.load_from_file().await;
    assert_eq!(restored.trunk_len(), 0, "cleared history survives restart");
    assert!(restored.timeline_snapshot().is_empty());
    let _ = std::fs::remove_file(&path);
}

/// 会话级清理（2026-10 用户报告回归）：清一个会话，**另一会话完好**。
///
/// 背景：面板「清理历史记忆」此前映射到全量 `clear_history()`——
/// 同一人格下其他会话（QQ 群/私聊、其他 workspace 会话）的记忆被一并
/// 抹掉。本测试钉住 `clear_session` 的精确性：事件日志、上下文投影、
/// 显示时间线三面都只清目标会话，且磁盘持久化一致。
#[tokio::test]
async fn clear_session_only_wipes_target_and_keeps_siblings() {
    let path = temp_sessions_path("clear-session");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);

    let user_event = |session: &str, content: &str, ts: i64| {
        echo_session::SessionEvent::UserMessage(echo_session::event::UserMessage {
            session: Some(session.into()),
            content: content.into(),
            timestamp: ts,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        })
    };
    let timeline_msg = |session: &str, content: &str, ts: i64| {
        agent_module_management::protocol::TimelineMessage {
            kind: "user".into(),
            content: content.into(),
            session_id: session.into(),
            time: ts,
            source: None,
            reasoning: None,
            tool: None,
            images: None,
            files: None,
            archive: None,
            seq: 0,
            ord: 0,
        }
    };

    // 会话 A（待清理）与 B（必须完好）各写事件 + 时间线条目。
    store.append_event(user_event(
        "local:workspace:proj:alice",
        "A-记忆",
        1700000001,
    ));
    store.append_event(user_event("qq:group:123:456", "B-记忆", 1700000002));
    store.push_timeline(timeline_msg(
        "local:workspace:proj:alice",
        "A-线",
        1700000001,
    ));
    store.push_timeline(timeline_msg("qq:group:123:456", "B-线", 1700000002));
    store.save_now().await;
    assert_eq!(store.event_log().len(), 2);

    store
        .clear_session("local:workspace:proj:alice")
        .await
        .unwrap();

    // ① 事件日志：只剩 B。
    let log = store.event_log();
    assert_eq!(log.len(), 1, "只应保留另一会话的事件: {log:?}");
    assert_eq!(log[0].session(), Some("qq:group:123:456"));
    // ② 上下文投影：A 的投影条目已删、B 的保留。
    let a_cleared = match store.history_for("local:workspace:proj:alice") {
        Some(h) => h.lock().is_empty(),
        None => true,
    };
    assert!(a_cleared, "目标会话投影应清空");
    // ③ 时间线：只剩 B 的条目。
    let timeline = store.timeline_snapshot();
    assert_eq!(timeline.len(), 1, "时间线只应保留另一会话条目");
    assert_eq!(timeline[0].session_id, "qq:group:123:456");

    // ④ 持久化：重启加载后同样只有 B（清理落盘）。
    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    restored.load_from_file().await;
    let restored_log = restored.event_log();
    assert_eq!(restored_log.len(), 1, "磁盘应只存另一会话");
    assert!(
        restored
            .timeline_snapshot()
            .iter()
            .all(|m| m.session_id == "qq:group:123:456"),
        "重启后时间线也不含被清会话"
    );
    let _ = std::fs::remove_file(&path);
}

/// 2026-10 上下文审计 🔴 回归：会话级清理后，身份对象持有的**同一
/// Arc** 必须同步清空——否则 `get_or_create` 命中的旧 `Session.history`
/// 把已清理的内容带进下一次 LLM 请求（清理"复活"），且新投影写进新
/// Arc 与旧 Arc 永久脱节（新消息"失忆"）。
#[tokio::test]
async fn clear_session_empties_the_shared_history_arc() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("local:workspace:proj:alice").unwrap();
    // 身份 + 事件 + 投影就位；`session` 持有 history Arc 的一份拷贝。
    let session = store.get_or_create(&key, "alice".into(), None);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(session.id.clone()),
            content: "被清理的记忆".into(),
            timestamp: 1700000001,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    assert!(!session.history.lock().is_empty(), "投影已物化");

    store.clear_session(&session.id).await.unwrap();

    // 身份持有的旧 Arc 已原地清空（复活路径切断）。
    assert!(
        session.history.lock().is_empty(),
        "clear_session 必须清空身份持有的共享 Arc"
    );
    // 新事件写入后：投影重新物化且只含新内容（新旧 Arc 未脱节）。
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(session.id.clone()),
            content: "清理后的新消息".into(),
            timestamp: 1700000002,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    let history = store.history_for(&session.id).expect("投影重建");
    let contents: Vec<String> = history.lock().iter().map(|m| m.content.clone()).collect();
    assert!(
        contents.iter().all(|c| !c.contains("被清理的记忆")),
        "旧内容不得复活: {contents:?}"
    );
    assert!(
        contents.iter().any(|c| c.contains("清理后的新消息")),
        "新消息应进投影: {contents:?}"
    );
}

/// 2026-10-15 用户报障回归（uuapi 400 "field messages is required"）：
/// 会话级清理后，**身份对象**持有的 Arc 必须继续接收新投影——否则该
/// 会话此后每个请求都只带系统提示词（严格端点 400 / 宽松端点回复退化
/// 成自我介绍式问候），直到重启。
///
/// 上面 `clear_session_empties_the_shared_history_arc` 只断言了
/// `history_for`（投影缓存映射里的新 Arc），身份 Arc 脱节时该映射照样
/// 有内容——必须直接断言 `session.history`（`process_message` 读的
/// 就是它）。
#[tokio::test]
async fn clear_session_keeps_identity_arc_connected_after_new_events() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("local:workspace:proj:bob").unwrap();
    let session = store.get_or_create(&key, "bob".into(), None);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(session.id.clone()),
            content: "旧内容".into(),
            timestamp: 1700000101,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    assert!(!session.history.lock().is_empty(), "投影已物化");

    store.clear_session(&session.id).await.unwrap();
    assert!(session.history.lock().is_empty(), "清理后身份 Arc 为空");

    // 清理后的新事件：身份 Arc 必须同步收敛（不得与新建投影脱节）。
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(session.id.clone()),
            content: "清理后的新消息".into(),
            timestamp: 1700000102,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    let contents: Vec<String> = session
        .history
        .lock()
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert!(
        contents.iter().any(|c| c.contains("清理后的新消息")),
        "身份 Arc 必须随新投影收敛（否则会话永久失忆）: {contents:?}"
    );
    assert!(
        contents.iter().all(|c| !c.contains("旧内容")),
        "旧内容不得复活: {contents:?}"
    );
}

/// 旧版无归属事件（session=None）在会话级清理中**不被误删**（保守语义）。
#[tokio::test]
async fn clear_session_keeps_legacy_unattributed_events() {
    let path = temp_sessions_path("clear-session-legacy");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);

    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some("s1".into()),
            content: "归属 s1".into(),
            timestamp: 1,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: None, // 旧版事件：无归属
            content: "无归属".into(),
            timestamp: 2,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));

    store.clear_session("s1").await.unwrap();

    let log = store.event_log();
    assert_eq!(log.len(), 1, "仅删该会话事件，旧版无归属事件保留: {log:?}");
    assert_eq!(log[0].session(), None);
    let _ = std::fs::remove_file(&path);
}

/// 时间线写路径计数（探针基础设施）：push / cap-drain / 会话级删除三个
/// 单调计数与真实变化一致——[`TrunkStore::probe_timeline`] 的对账恒等式
/// 依赖它们。
#[tokio::test]
async fn timeline_probe_counters_track_writes() {
    use std::sync::atomic::Ordering::Relaxed;
    let store = TrunkStore::new(1000);
    let message = |session: &str| agent_module_management::protocol::TimelineMessage {
        kind: "user".into(),
        content: "x".into(),
        session_id: session.into(),
        time: 1,
        source: None,
        reasoning: None,
        tool: None,
        images: None,
        files: None,
        archive: None,
        seq: 0,
        ord: 0,
    };
    for i in 0..(TRUNK_TIMELINE_MAX + 3) {
        store.push_timeline(message(if i % 2 == 0 { "sA" } else { "sB" }));
    }
    assert_eq!(
        store.timeline_pushed.load(Relaxed),
        (TRUNK_TIMELINE_MAX + 3) as u64
    );
    assert_eq!(store.timeline_drained.load(Relaxed), 3, "cap-drain counted");
    store.clear_session("sA").await.unwrap();
    assert!(
        store.timeline_removed.load(Relaxed) > 0,
        "session-scoped timeline removal counted"
    );
    // 冒烟：探针可执行、不 panic（是否告警由日志观察）。
    store.probe_timeline();
}

/// 探针对账恒等式：期望条目数 = 上次 + Δpush − Δdrain − Δremove；
/// 条目"绕过写路径"地减少时恒等式失衡（探针据此告警，2026-10 时间线
/// 无声消失事故定位基建）。
#[test]
fn timeline_probe_accounting_identity() {
    let last = TimelineProbeSample {
        count: 10,
        head_seq: 5,
        pushed: 10,
        drained: 0,
        removed: 0,
    };
    let now = TimelineProbeSample {
        count: 10,
        head_seq: 5,
        pushed: 13,
        drained: 1,
        removed: 2,
    };
    assert_eq!(last.expected_count_after(&now), 10, "10 + 3 − 1 − 2");
    let vanished = TimelineProbeSample { count: 3, ..now };
    assert_ne!(
        last.expected_count_after(&vanished),
        3,
        "无声减少必须被对账检出"
    );
}

#[tokio::test]
async fn timeline_roundtrips_through_the_persisted_file() {
    let path = temp_sessions_path("timeline-roundtrip");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.push_timeline(agent_module_management::protocol::TimelineMessage {
        kind: "user".into(),
        content: "你好".into(),
        session_id: "qq:dm::123".into(),
        time: 1700000000,
        source: Some(agent_module_management::protocol::TimelineSource {
            instance_name: "qq".into(),
            platform: "qq".into(),
            user_id: "123".into(),
            user_name: "alice".into(),
            channel: "direct".into(),
            group_name: None,
            received_at_ms: 1700000000123,
            message_sequence: 7,
        }),
        reasoning: None,
        tool: None,
        images: None,
        files: None,
        archive: None,
        seq: 0,
        ord: 0,
    });
    store.push_timeline(agent_module_management::protocol::TimelineMessage {
        kind: "backend".into(),
        content: "回复".into(),
        session_id: "qq:dm::123".into(),
        time: 1700000001,
        source: None,
        reasoning: Some(vec!["先分析".into()]),
        tool: None,
        images: None,
        files: None,
        archive: None,
        seq: 0,
        ord: 0,
    });
    store.save_now().await;

    let root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(root["version"], 6, "timeline persisted as v6");
    assert_eq!(root["timeline"].as_array().unwrap().len(), 2);

    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    restored.load_from_file().await;
    let timeline = restored.timeline_snapshot();
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].kind, "user");
    assert_eq!(timeline[0].content, "你好");
    assert_eq!(
        timeline[0].source.as_ref().unwrap().message_sequence,
        7,
        "source provenance restored"
    );
    assert_eq!(
        timeline[1].reasoning.as_deref(),
        Some(vec!["先分析".to_string()].as_slice()),
        "reasoning restored"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn v3_file_without_timeline_loads_with_empty_timeline() {
    let store = TrunkStore::new(1000);
    let restored = store.deserialize(
        r#"{
            "version": 3,
            "trunk_history": [{"role":"user","content":"hi"}],
            "identities": []
        }"#,
    );
    assert_eq!(restored, 0);
    assert!(store.timeline_snapshot().is_empty(), "no timeline → empty");
}

fn push_user(store: &TrunkStore, content: &str) {
    store.push_timeline(agent_module_management::protocol::TimelineMessage {
        kind: "user".into(),
        content: content.into(),
        session_id: "local:tui::local_user".into(),
        time: 0,
        source: None,
        reasoning: None,
        tool: None,
        images: None,
        files: None,
        archive: None,
        seq: 0,
        ord: 0,
    });
}

#[test]
fn snapshot_since_filters_by_entry_seq() {
    let store = TrunkStore::new(1000);
    push_user(&store, "a");
    push_user(&store, "b");
    push_user(&store, "c");
    // seq: a=1, b=2, c=3
    let (delta, seq) = store.timeline_snapshot_since(1).expect("window intact");
    assert_eq!(seq, 3);
    assert_eq!(
        delta.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
        vec!["b", "c"]
    );
    // 空增量：只推进游标，不返回条目（前端不得据此清空聊天）。
    let (delta, seq) = store.timeline_snapshot_since(3).expect("no-op");
    assert!(delta.is_empty());
    assert_eq!(seq, 3);
}

/// 2026-10 架构评审回归：timeline 锁改为同步短锁后，并发 push 与快照
/// 交错时既不丢条目（旧 `try_lock` 失败即丢），也不在 async 中 sleep。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_push_and_snapshot_lose_nothing() {
    let store = Arc::new(TrunkStore::new(1000));
    let mut tasks = Vec::new();
    for writer in 0..8 {
        let store = Arc::clone(&store);
        tasks.push(tokio::spawn(async move {
            for i in 0..50 {
                push_user(&store, &format!("w{writer}-{i}"));
                // 交错读：快照与增量快照都必须拿到结果（不再有 None 降级）。
                let _ = store.timeline_snapshot();
                tokio::task::yield_now().await;
            }
        }));
    }
    for task in tasks {
        task.await.expect("writer task");
    }
    let timeline = store.timeline_snapshot();
    assert_eq!(timeline.len(), 400, "8×50 条并发写入一条都不能丢");
    assert_eq!(store.timeline_seq(), 400);
    let mut seqs: Vec<u64> = timeline.iter().map(|m| m.seq).collect();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), 400, "seq 唯一");
}

#[test]
fn snapshot_since_redelivers_in_place_updated_entry() {
    let store = TrunkStore::new(1000);
    push_user(&store, "a");
    // 模拟 update_timeline_tool 的就地更新：bump 计数器并写回条目 seq。
    let new_seq = store.bump_timeline_seq();
    {
        let mut timeline = store.timeline_mut();
        timeline[0].seq = new_seq;
        timeline[0].content = "a-updated".into();
    }
    let (delta, seq) = store.timeline_snapshot_since(1).expect("window intact");
    assert_eq!(seq, 2);
    assert_eq!(delta.len(), 1, "updated entry re-delivered");
    assert_eq!(delta[0].content, "a-updated");
}

#[test]
fn snapshot_since_returns_none_on_gap_or_future_cursor() {
    let store = TrunkStore::new(1000);
    for i in 0..(TRUNK_TIMELINE_MAX + 10) {
        push_user(&store, &format!("msg-{i}"));
    }
    // 头部已滚出：最老条目 seq = 11，since_seq = 1 的窗口不完整 → None。
    assert!(
        store.timeline_snapshot_since(1).is_none(),
        "gap → full fallback"
    );
    // 恰好贴着现存最老条目（seq 11 的前一个）仍可增量。
    let cursor = store.timeline_snapshot().first().unwrap().seq - 1;
    assert!(store.timeline_snapshot_since(cursor).is_some());
    // 游标超前于当前序号（来自 core 重启前）→ None。
    let current = store.timeline_seq();
    assert!(store.timeline_snapshot_since(current + 1).is_none());
}

#[test]
fn restore_marks_dangling_running_tool_as_interrupted() {
    // 进程被杀（如自更新重启）时 ToolResult 永远不会到达；恢复时必须
    // 把 output=null 的僵尸 running 条目标注为中断并分配新 seq，
    // 否则前端会一直显示"运行中"。
    let store = TrunkStore::new(1000);
    store.deserialize(
        r#"{
            "version": 5,
            "events": [],
            "timeline": [
                {"kind":"tool","content":"bash","session_id":"s","time":1,
                 "tool":{"name":"bash","input":"x","output":null,"failed":false}},
                {"kind":"tool","content":"read_file","session_id":"s","time":2,
                 "tool":{"name":"read_file","input":"y","output":"ok","failed":false}}
            ]
        }"#,
    );
    let timeline = store.timeline_snapshot();
    let zombie = timeline[0].tool.as_ref().unwrap();
    assert!(zombie.failed, "dangling entry marked failed");
    assert!(
        zombie
            .output
            .as_deref()
            .unwrap_or_default()
            .contains("已中断"),
        "interrupted note attached"
    );
    assert!(timeline[0].seq > 0, "interrupted entry gets a fresh seq");
    // 已完成的条目不受影响。
    let done = timeline[1].tool.as_ref().unwrap();
    assert!(!done.failed);
    assert_eq!(done.output.as_deref(), Some("ok"));
    assert_eq!(timeline[1].seq, 0);
    assert_eq!(
        store.timeline_seq(),
        1,
        "seq counter past the patched entry"
    );
}

#[tokio::test]
async fn timeline_seq_survives_save_load() {
    let path = temp_sessions_path("timeline-seq-rehydrate");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    push_user(&store, "a");
    push_user(&store, "b");
    store.save_now().await;

    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    restored.load_from_file().await;
    assert_eq!(
        restored.timeline_seq(),
        2,
        "seq counter rehydrated from disk"
    );
    // 重启后继续 push，序号连续不回退。
    push_user(&restored, "c");
    assert_eq!(restored.timeline_seq(), 3);
    let (delta, _) = restored.timeline_snapshot_since(2).expect("intact");
    assert_eq!(delta.len(), 1);
    assert_eq!(delta[0].content, "c");
    let _ = std::fs::remove_file(&path);
}

/// BASELINE (Phase 0): the v4 persistence format dropped `tool_calls` and
/// `tool_call_id` on the tool round-trip — a tool message serialized then
/// deserialized degraded to plain text. Phase 3 replaced the format with
/// the event-sourced log (`echo_session`), whose event round-trip
/// preserves tool structure (see `echo_session::event` tests). This
/// legacy serializer is retained only for v4-compatible writes and
/// documents the old lossy behaviour.
#[test]
fn baseline_tool_message_structure_is_lost_on_roundtrip() {
    let message = ChatMessage {
        role: echo_defs::message::ChatRole::Assistant,
        content: "".into(),
        reasoning_content: None,
        tool_calls: Some(vec![echo_defs::message::ToolCall {
            id: "call_1".into(),
            name: "send_private_msg".into(),
            arguments: r#"{"user_id":123,"content":"hi"}"#.into(),
        }]),
        tool_call_id: None,
        images: vec![],
    };
    let serialized = serialize_messages(std::slice::from_ref(&message));
    let restored = deserialize_messages(&serialized);
    assert_eq!(restored.len(), 1);
    assert!(
        restored[0].tool_calls.is_none(),
        "baseline: tool_calls are dropped by the v4 format (Phase 3 target: preserved)"
    );
}

#[tokio::test]
async fn load_from_missing_file_returns_zero() {
    let store = TrunkStore::new(1000);
    store.set_persist_path(temp_sessions_path("missing"));
    assert_eq!(store.load_from_file().await, 0);
}

#[tokio::test]
async fn load_handles_malformed_entries_leniently() {
    let path = temp_sessions_path("malformed");
    std::fs::write(
        &path,
        r#"[
            {"id": "ok", "platform": "qq", "scope": "dm", "scope_id": "", "user_id": "1", "nickname": "a", "history": []},
            {"id": "bad", "platform": "qq", "scope": "dm"},
            "not an object"
        ]"#,
    )
    .unwrap();
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    let restored = store.load_from_file().await;
    // Entries with an id are restored leniently (missing fields fall back
    // to defaults); non-object entries are skipped.
    assert_eq!(restored, 2);
    // The partially-populated entry falls back to defaults for the
    // missing fields only (scope_id/user_id → empty/0).
    let fallback = store.get("qq:dm::0").expect("lenient default identity");
    assert_eq!(fallback.session_key.scope_id, "");
    assert_eq!(fallback.session_key.user_id, "0");
    let _ = std::fs::remove_file(&path);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_get_or_create_yields_single_identity() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("qq:dm::999").unwrap();
    let key2 = key.clone();

    // 32 concurrent callers racing on the same key.
    let mut handles = Vec::new();
    for _ in 0..32 {
        let store = store.clone();
        let key = key.clone();
        handles.push(tokio::spawn(async move {
            store.get_or_create(&key, "alice".into(), None)
        }));
    }
    for h in handles {
        let _ = h.await.unwrap();
    }
    assert_eq!(store.len(), 1, "single identity for concurrent callers");
    let _ = key2;
}

#[test]
fn evict_idle_drops_stale_identity_but_keeps_context() {
    let store = TrunkStore::new(1000);
    let key = SessionKey::parse("qq:dm::111").unwrap();
    let stale = store.get_or_create(&key, "alice".into(), None);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(key.to_session_id()),
            content: "kept".into(),
            timestamp: 0,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    // Force last_active far in the past (2× TTL).
    let past = chrono::Utc::now().timestamp() - (IDENTITY_IDLE_TTL_MS / 1000) * 2;
    stale
        .last_active
        .store(past, std::sync::atomic::Ordering::Relaxed);

    let key2 = SessionKey::parse("qq:dm::222").unwrap();
    let recent = store.get_or_create(&key2, "bob".into(), None);
    recent.touch(); // now

    assert_eq!(store.len(), 2);
    store.evict_idle();
    assert_eq!(store.len(), 1);
    assert!(
        store.get(&key2.to_session_id()).is_some(),
        "recent identity survives"
    );
    // 身份被回收，但上下文（投影缓存）保留（历史不随身份标签删除）。
    assert_eq!(store.trunk_len(), 1, "context survives eviction");
    assert!(store.history_for(&key.to_session_id()).is_some());
}

// ── 压缩计划 / 归档快照 / 落地（2026-09 LLM 摘要改造）──

fn ev_user(session: &str, content: &str) -> echo_session::SessionEvent {
    echo_session::SessionEvent::UserMessage(echo_session::event::UserMessage {
        session: Some(session.into()),
        content: content.into(),
        timestamp: 1700000000,
        message_sequence: None,
        source: None,
        images: vec![],
        files: vec![],
    })
}

/// 带 `message_sequence` 的用户事件（请求身份的一个字段；排序只按日志先后，
/// 已不再用它定位插入锚点）。
fn seq_user(session: &str, content: &str, sequence: u64) -> echo_session::SessionEvent {
    echo_session::SessionEvent::UserMessage(echo_session::event::UserMessage {
        session: Some(session.into()),
        content: content.into(),
        timestamp: 1700000000,
        message_sequence: Some(sequence),
        source: None,
        images: vec![],
        files: vec![],
    })
}

fn assistant_reply(session: &str, content: &str) -> echo_session::SessionEvent {
    echo_session::SessionEvent::AssistantMessage(echo_session::event::AssistantMessage {
        session: Some(session.into()),
        timestamp: 1700000001,
        content: content.into(),
        reasoning_content: None,
        tool_calls: vec![],
    })
}

fn ev_tool(session: &str, id: &str) -> echo_session::SessionEvent {
    echo_session::SessionEvent::ToolCall(echo_session::event::ToolCallEvent {
        id: id.into(),
        name: "bash".into(),
        arguments: "{}".into(),
        session: Some(session.into()),
        started_at_ms: None,
    })
}

#[tokio::test]
async fn compact_preview_groups_by_session_and_counts() {
    let store = TrunkStore::new(100_000);
    // 会话 A：5 条（将被压前 3 条），会话 B：1 条（不动）。
    let a = store.ensure_workspace_channel("proj", "Proj");
    let a_id = a.id.clone();
    let b_id = "local:tui::local_user".to_string();
    for i in 0..5 {
        store.append_event(ev_user(&a_id, &format!("a{i}")));
        if i < 3 {
            store.append_event(ev_tool(&a_id, &format!("c{i}")));
        }
    }
    store.append_event(ev_user(&b_id, "b0"));

    // keep=3 → A 组 8 条事件压 5 留 3；B 组只有 1 条不动。
    let preview = store.compact_preview(3).expect("preview");
    assert_eq!(preview.groups.len(), 1, "only session A compacts");
    assert_eq!(preview.total_events, 9);
    let g = &preview.groups[0];
    assert_eq!(g.session.as_deref(), Some(a_id.as_str()));
    assert_eq!(g.replaced_count, 5);
    assert_eq!(g.users, 3, "a0,a1,a2 are the first three user messages");
    assert_eq!(g.tools, 2);

    // keep=10 → 两组都不足（A=8, B=1 ≤ 11）→ 无需压缩。
    assert!(store.compact_preview(10).is_err());
}

#[tokio::test]
async fn compact_preview_rejects_short_log() {
    let store = TrunkStore::new(1000);
    store.append_event(ev_user("local:tui::local_user", "唯一一条"));
    let err = store.compact_preview(40).unwrap_err();
    assert!(err.contains("历史不足"), "got: {err}");
}

#[tokio::test]
async fn apply_compaction_installs_body_summary_and_archive_path() {
    let path = temp_sessions_path("apply-compact");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    let sid = "local:tui::local_user";
    for i in 0..6 {
        store.append_event(ev_user(sid, &format!("m{i}")));
    }
    store.save_now().await;

    let preview = store.compact_preview(2).expect("preview");
    assert_eq!(preview.total_replaced, 4);
    let group = preview
        .groups
        .iter()
        .find(|group| group.session.as_deref() == Some(sid))
        .expect("preview group for the session");
    let summaries = vec![CompactionSummary::from_group(
        group,
        "用户先问了 m0、m1，随后推进到 m2、m3。",
    )];
    let applied = store
        .apply_compaction(2, &summaries, Some("/tmp/archives/x-precompact.json"))
        .await
        .expect("apply");
    assert_eq!(applied.total_replaced, 4);
    assert_eq!(applied.groups, 1);

    // 事件日志：Compaction（正文无前缀 + 归档路径）+ 尾部 2 条。
    let events = store.event_log();
    assert_eq!(events.len(), 3, "1 compaction + 2 kept");
    match &events[0] {
        echo_session::SessionEvent::Compaction(c) => {
            assert_eq!(c.replaced_count, 4);
            assert!(
                !c.summary.contains("[历史摘要]"),
                "body must not embed the marker"
            );
            assert_eq!(
                c.archive.as_deref(),
                Some("/tmp/archives/x-precompact.json")
            );
            assert_eq!(c.session.as_deref(), Some(sid));
        }
        other => panic!("expected compaction, got {other:?}"),
    }

    // 投影：唯一前缀 + 保留的尾部。
    let history = store.snapshot_for(sid).await;
    assert_eq!(history.len(), 3);
    assert!(
        history[0].content.starts_with("[历史摘要] "),
        "got: {}",
        history[0].content
    );
    assert!(!history[0].content.contains("[历史摘要] [历史摘要]"));
    assert!(history[1].content.contains("m4"));
    assert!(history[2].content.contains("m5"));

    // 立即持久化：磁盘文件里能找到归档路径。
    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(disk.contains("x-precompact.json"));
    assert!(disk.contains("m0") || disk.contains("replaced_count"));
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn apply_compaction_keeps_groups_without_a_summary() {
    let store = TrunkStore::new(100_000);
    let a_id = store.ensure_workspace_channel("proj", "Proj").id.clone();
    let b_id = "local:tui::local_user".to_string();
    for i in 0..6 {
        store.append_event(ev_user(&a_id, &format!("a{i}")));
    }
    for i in 0..6 {
        store.append_event(ev_user(&b_id, &format!("b{i}")));
    }
    let preview = store.compact_preview(2).expect("preview");
    assert_eq!(preview.groups.len(), 2);

    // 只为 A 组准备摘要：B 组必须原样保留（不能换出无摘要的 Compaction）。
    let a_group = preview
        .groups
        .iter()
        .find(|group| group.session.as_deref() == Some(a_id.as_str()))
        .expect("preview group for session A");
    let summaries = vec![CompactionSummary::from_group(a_group, "A 组摘要")];
    let applied = store
        .apply_compaction(2, &summaries, None)
        .await
        .expect("apply");
    assert_eq!(applied.groups, 1, "only the summarized group compacts");
    assert_eq!(applied.total_replaced, 4);

    let events = store.event_log();
    let compactions = events
        .iter()
        .filter(|e| matches!(e, echo_session::SessionEvent::Compaction(_)))
        .count();
    assert_eq!(compactions, 1);
    // B 组全部 6 条仍在。
    let b_left = events
        .iter()
        .filter(|e| e.session() == Some(b_id.as_str()))
        .count();
    assert_eq!(b_left, 6);
}

/// **前缀校验（PR2 回归）**：预览后若前缀被改写（同数替换、历史导入等
/// 路径），旧摘要描述的内容与实际将被替换的事件错配——必须拒绝该组，
/// 日志原样保留。
#[tokio::test]
async fn apply_compaction_rejects_stale_prefix_summary() {
    let store = TrunkStore::new(1000);
    let sid = "local:tui::local_user";
    for i in 0..4 {
        store.append_event(seq_user(sid, &format!("m{i}"), i + 1));
    }
    let preview = store.compact_preview(1).expect("preview");
    assert_eq!(preview.total_replaced, 3, "压缩前 3 条，保留 m3");

    // 伪造一份前缀指纹与当前前缀不一致的摘要（= 预览后前缀被改写的形状）。
    let mut summary = CompactionSummary::from_group(&preview.groups[0], "m0/m1/m2 的旧摘要");
    summary.expected_prefix = echo_session::CompactionPrefix::of(&[ev_user(sid, "别的历史")]);

    let result = store.apply_compaction(1, &[summary], None).await;
    assert!(
        result.is_err(),
        "前缀指纹不一致时，旧摘要必须被拒绝（否则摘要与内容错配）"
    );
    let events = store.event_log();
    assert_eq!(events.len(), 4, "日志必须原样保留");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, echo_session::SessionEvent::Compaction(_))),
        "被拒绝的组不能写入 Compaction 事件"
    );
}

/// 预览之后的新事件只会 **append**（前缀不变）——摘要仍然有效，压缩正常
/// 落地，新事件留在保留尾。
#[tokio::test]
async fn apply_compaction_allows_append_after_preview() {
    let store = TrunkStore::new(1000);
    let sid = "local:tui::local_user";
    for i in 0..4 {
        store.append_event(seq_user(sid, &format!("m{i}"), i + 1));
    }
    let preview = store.compact_preview(1).expect("preview");
    assert_eq!(preview.total_replaced, 3);
    // 预览后追加一条回答（保留尾变长，前缀 [m0,m1,m2] 不变）。
    store.append_event(assistant_reply(sid, "保留尾的回答"));

    let summaries = vec![CompactionSummary::from_group(
        &preview.groups[0],
        "前三条摘要",
    )];
    let applied = store
        .apply_compaction(1, &summaries, None)
        .await
        .expect("追加不改变前缀");
    assert_eq!(applied.total_replaced, 3);

    let events = store.event_log();
    assert_eq!(events.len(), 3, "Compaction + m3 + 追加的回答");
    let texts: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            echo_session::SessionEvent::AssistantMessage(m) => Some(m.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["保留尾的回答".to_string()],
        "追加的事件留在保留尾"
    );
}

/// **重复计划拒绝（PR2 回归）**：同一会话在一次落地里出现两条摘要时，
/// 谁优先无法判定；不能「先到先得」部分落地，必须整份计划拒绝。
#[tokio::test]
async fn apply_compaction_rejects_duplicate_plans_for_one_session() {
    let store = TrunkStore::new(1000);
    let sid = "local:tui::local_user";
    for i in 0..4 {
        store.append_event(seq_user(sid, &format!("m{i}"), i + 1));
    }
    let preview = store.compact_preview(1).expect("preview");
    let summaries = vec![
        CompactionSummary::from_group(&preview.groups[0], "第一份摘要"),
        CompactionSummary::from_group(&preview.groups[0], "第二份摘要"),
    ];
    let result = store.apply_compaction(1, &summaries, None).await;
    assert!(result.is_err(), "重复计划必须拒绝");
    assert_eq!(store.event_log().len(), 4, "拒绝时日志不动");
    assert!(!store
        .event_log()
        .iter()
        .any(|e| matches!(e, echo_session::SessionEvent::Compaction(_))));
}

/// **组级隔离（PR2）**：A 组的摘要前缀过期（指纹对不上）→ 只跳过 A（原事件
/// 全留），B 组照常落地。不能因为一个组过期就让整次压缩失败/回滚。
#[tokio::test]
async fn apply_compaction_keeps_failed_group_and_applies_others() {
    let store = TrunkStore::new(100_000);
    let a_id = store.ensure_workspace_channel("proj", "Proj").id.clone();
    let b_id = "local:tui::local_user".to_string();
    for i in 0..4 {
        store.append_event(seq_user(&a_id, &format!("a{i}"), i + 1));
    }
    for i in 0..4 {
        store.append_event(seq_user(&b_id, &format!("b{i}"), i + 10));
    }
    let preview = store.compact_preview(1).expect("preview");
    assert_eq!(preview.groups.len(), 2);
    let a_group = preview
        .groups
        .iter()
        .find(|group| group.session.as_deref() == Some(a_id.as_str()))
        .expect("preview group A");
    let b_group = preview
        .groups
        .iter()
        .find(|group| group.session.as_deref() == Some(b_id.as_str()))
        .expect("preview group B");

    // 伪造 A 的过期前缀（模拟"预览后前缀被改写"）：A 的这块摘要必须被拒绝。
    let mut summary_a = CompactionSummary::from_group(a_group, "A 组旧摘要");
    summary_a.expected_prefix =
        echo_session::CompactionPrefix::of(&[ev_user(&a_id, "别处的历史")]);

    let summaries = vec![summary_a, CompactionSummary::from_group(b_group, "B 组摘要")];
    let applied = store
        .apply_compaction(1, &summaries, None)
        .await
        .expect("B 组校验通过，整次落地不应失败");
    assert_eq!(applied.groups, 1, "只有 B 组落地");
    assert_eq!(applied.total_replaced, 3);

    let events = store.event_log();
    let compactions: Vec<&echo_session::CompactionEvent> = events
        .iter()
        .filter_map(|event| match event {
            echo_session::SessionEvent::Compaction(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(compactions.len(), 1);
    assert_eq!(
        compactions[0].session.as_deref(),
        Some(b_id.as_str()),
        "落地的是 B 组"
    );
    // A 组 4 条原事件全部原样保留。
    let a_left = events
        .iter()
        .filter(|event| event.session() == Some(a_id.as_str()))
        .count();
    assert_eq!(a_left, 4, "失败的 A 组必须原样保留");
}

/// **重复计划（跨调用）**：同一份计划落地两次，第二次必须被拒绝且日志、
/// 代次都不动（幂等失败，不是二次压缩）。
#[tokio::test]
async fn apply_compaction_rejects_replaying_the_same_plan() {
    let store = TrunkStore::new(1000);
    let sid = "local:tui::local_user";
    for i in 0..4 {
        store.append_event(seq_user(sid, &format!("m{i}"), i + 1));
    }
    let preview = store.compact_preview(1).expect("preview");
    let summaries = vec![CompactionSummary::from_group(&preview.groups[0], "摘要")];
    let first = store
        .apply_compaction(1, &summaries, None)
        .await
        .expect("首次落地");
    assert_eq!(first.groups, 1);
    let after_first = store.event_log();
    let epoch_after_first = store.history_epoch();

    let replay = store.apply_compaction(1, &summaries, None).await;
    assert!(replay.is_err(), "重复计划必须拒绝");
    assert_eq!(store.event_log(), after_first, "拒绝的重复计划不改日志");
    assert_eq!(
        store.history_epoch(),
        epoch_after_first,
        "拒绝的重复计划不推进代次"
    );
}

/// **历史代次不可省略（PR2）**：清空后用逐字节相同的事件重建前缀，指纹
/// 会与旧摘要相同——只有 `history_epoch` 能识破"这段历史其实已经换过
/// 一轮"。没有代次校验时这里会静默用旧摘要覆盖新历史。
#[tokio::test]
async fn expired_plan_rejected_even_when_prefix_bytes_are_recreated() {
    let store = TrunkStore::new(1000);
    let sid = "local:tui::local_user";
    let feed = |store: &TrunkStore| {
        for i in 0..4 {
            store.append_event(seq_user(sid, &format!("m{i}"), i + 1));
        }
    };
    feed(&store);
    let preview = store.compact_preview(1).expect("preview");
    let summaries = vec![CompactionSummary::from_group(&preview.groups[0], "旧摘要")];

    store.clear_session(sid).await.unwrap();
    feed(&store);
    assert_eq!(store.event_log().len(), 4, "前缀已逐字节重建");

    let err = store
        .apply_compaction(1, &summaries, None)
        .await
        .expect_err("跨越清空的计划必须拒绝");
    assert!(
        err.contains("代次") || err.contains("过期"),
        "错误应说明计划过期：{err}"
    );
    assert_eq!(store.event_log().len(), 4, "拒绝时日志不动");
    assert!(!store
        .event_log()
        .iter()
        .any(|e| matches!(e, echo_session::SessionEvent::Compaction(_))));
}

/// 摘要指向的组在预览后整个消失（会话被清空/删除）：按过期计划拒绝，
/// 不能 panic、不能凭空写入 Compaction。
#[tokio::test]
async fn apply_compaction_rejects_summary_for_vanished_group() {
    let store = TrunkStore::new(1000);
    let sid = "local:tui::local_user";
    for i in 0..4 {
        store.append_event(seq_user(sid, &format!("m{i}"), i + 1));
    }
    let preview = store.compact_preview(1).expect("preview");
    let summaries = vec![CompactionSummary::from_group(&preview.groups[0], "摘要")];
    store.clear_session(sid).await.unwrap();
    assert!(store.event_log().is_empty());

    let err = store
        .apply_compaction(1, &summaries, None)
        .await
        .expect_err("组已消失，计划必须过期");
    assert!(err.contains("不在日志中") || err.contains("过期"), "{err}");
    assert!(store.event_log().is_empty(), "拒绝时日志保持为空");
}

/// 预览把**当前代次**盖在每一组上：落地据此判断计划是否跨越了清空/压缩。
#[tokio::test]
async fn compact_preview_stamps_groups_with_the_current_history_epoch() {
    let store = TrunkStore::new(100_000);
    let a_id = store.ensure_workspace_channel("proj", "Proj").id.clone();
    let b_id = "local:tui::local_user".to_string();
    for i in 0..4 {
        store.append_event(seq_user(&a_id, &format!("a{i}"), i + 1));
        store.append_event(seq_user(&b_id, &format!("b{i}"), i + 10));
    }
    let epoch = store.history_epoch();
    let preview = store.compact_preview(1).expect("preview");
    assert_eq!(preview.groups.len(), 2);
    assert!(
        preview
            .groups
            .iter()
            .all(|group| group.history_epoch == epoch),
        "每组都必须携带预览时的代次"
    );
}

#[test]
fn archive_cache_shares_with_clones_but_not_independent_stores() {
    let root = temp_sessions_path("archive-cache");
    std::fs::create_dir(&root).unwrap();
    let dir = root.join("archives");
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("test.json");
    let store = TrunkStore::new(1000);
    let other = TrunkStore::new(1000);
    for instance in [&store, &other] {
        instance.set_persist_path(root.join("sessions.json"));
    }
    let clone = store.clone();
    let raw = serde_json::json!({"events": [ev_user("s", "a"), ev_user("s", "b")]});
    std::fs::write(&path, raw.to_string()).unwrap();
    let modified = path.metadata().unwrap().modified().unwrap();
    let (events, error) = store.archive_prefix_events("test.json", "s", 1);
    assert!(error.is_none());
    assert_eq!(events.len(), 1);

    // 用同长度坏文档并恢复 mtime，确保两实例面对完全相同的缓存键。
    std::fs::write(&path, vec![b'!'; raw.to_string().len()]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let (hit, error) = clone.archive_prefix_events("test.json", "s", 1);
    assert!(error.is_none());
    assert_eq!(hit.len(), 1);
    assert!(other.archive_prefix_events("test.json", "s", 1).1.is_some());
    assert!(clone.archive_prefix_events("test.json", "s", 2).1.is_some());
    std::fs::remove_file(path).unwrap();
    assert!(clone.archive_prefix_events("test.json", "s", 1).1.is_some());
    std::fs::remove_dir(dir).unwrap();
    std::fs::remove_dir(root).unwrap();
}

#[tokio::test]
async fn archive_snapshot_writes_memory_state_with_reason() {
    let path = temp_sessions_path("archive-snapshot");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.append_event(ev_user("local:tui::local_user", "未落盘的最新消息"));
    // 故意不 save_now()：快照必须来自内存，而不是落后的磁盘文件。

    let archive = store.archive_snapshot("precompact").await.expect("archive");
    assert!(archive.contains("precompact"), "reason in name: {archive}");
    let data = std::fs::read_to_string(&archive).unwrap();
    assert!(
        data.contains("未落盘的最新消息"),
        "snapshot must serialize the in-memory state"
    );
    assert!(data.contains("\"events\""));
    let _ = std::fs::remove_file(&archive);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn archive_history_copies_file_clears_and_marks_timeline() {
    let path = temp_sessions_path("archive-history");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.append_event(ev_user("local:tui::local_user", "归档前的消息"));
    store.save_now().await;
    assert!(path.exists());

    let archive = store.archive_history().await.expect("archive path");
    // 归档文件可读且含原消息
    let data = std::fs::read_to_string(&archive).unwrap();
    assert!(data.contains("归档前的消息"));
    assert!(std::path::Path::new(&archive).starts_with(path.parent().unwrap().join("archives")));
    // 归档返回后（clear + 重新 push 之后）内存 timeline 即带系统提示行
    {
        let timeline = store.timeline.lock();
        assert!(
            timeline.iter().any(|m| m.content.contains("历史已归档")),
            "timeline carries the archive notice, got: {:?}",
            timeline.iter().map(|m| &m.content).collect::<Vec<_>>()
        );
    }
    // 历史已清空：重载为 0 条事件，但提示行随 clear 后的落盘持久化——
    // 磁盘上的 timeline 保留归档提示（用户下次打开能看到"历史已归档"）。
    let restored = store.load_from_file().await;
    assert_eq!(restored, 0, "history cleared after archive");
    {
        let timeline = store.timeline.lock();
        assert!(
            timeline.iter().any(|m| m.content.contains("历史已归档")),
            "archive notice persists across reload"
        );
    }
    let _ = std::fs::remove_file(&archive);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn archive_history_without_persist_path_errors() {
    let store = TrunkStore::new(1000);
    store.append_event(ev_user("local:tui::local_user", "内存消息"));
    let err = store.archive_history().await.expect_err("no persist path");
    assert!(err.contains("没有可归档"), "{err}");
}

#[tokio::test]
async fn archive_history_without_existing_file_errors() {
    let path = temp_sessions_path("archive-missing");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path); // 路径已配但文件尚未写过
    let err = store.archive_history().await.expect_err("no file yet");
    assert!(err.contains("没有可归档"), "{err}");
}

// ── 归档两阶段提交（问题 1）：确定性慢 IO 窗口 ─────────────────────────
//
// 归档 IO 用测试钩子卡住（不 sleep 赌调度）：钩子进入 = 快照与提交凭据
// 已确定；测试线程在这个窗口里执行 append / push / 周期保存，再放行。
// 旧实现整个窗口持有 commit_barrier 写锁，这些写会直接卡死；新实现
// 只在锁内捕获快照、锁外写归档、锁内核对后清理。

struct ArchiveScratch(std::path::PathBuf);

impl ArchiveScratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "echo-archive-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for ArchiveScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 安装“归档 IO 卡住”钩子：返回（已进入钩子的通知，放行门）。
fn install_archive_io_gate(
    store: &TrunkStore,
    _marker: &str,
) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    store.install_archive_io_hook(Box::new(move || {
        let _ = entered_tx.send(());
        // 测试失败时 release 端会先被丢弃：recv 返回 Err，钩子照常退出，
        // 不把 blocking 线程永久挂住。
        let _ = release_rx.recv();
    }));
    (entered_rx, release_tx)
}

fn wait_archive_io_gate(entered: &std::sync::mpsc::Receiver<()>) {
    entered
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("archive should reach the blocking IO gate");
}

fn event_text(event: &echo_session::SessionEvent) -> String {
    serde_json::to_string(event).expect("event serializes")
}

fn events_text(events: &[echo_session::SessionEvent]) -> String {
    events.iter().map(event_text).collect()
}

fn archive_backup_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(dir.join("archives"))
        .map(|read| read.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    files.sort();
    files
}

/// 归档 IO 阻塞期间：其他会话 append/push 与周期保存都必须能完成；
/// 目标会话归档仍可提交（只核对目标会话，不被其他会话的追加拒绝）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_io_window_keeps_other_session_writes_and_periodic_save_live() {
    let dir = ArchiveScratch::new("io-other");
    let path = dir.path().join("sessions.json");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    store.append_event(ev_user("s", "target-before"));
    store.append_event(ev_user("o", "other-before"));

    let (entered, release) = install_archive_io_gate(&store, "io-other");
    let archive_store = store.clone();
    let archive_task = tokio::spawn(async move { archive_store.archive_session("s").await });
    wait_archive_io_gate(&entered);

    let writer_store = store.clone();
    let writer = tokio::task::spawn_blocking(move || {
        writer_store.append_event(ev_user("o", "other-during"));
        writer_store.push_timeline(agent_module_management::protocol::TimelineMessage::system(
            "other-note",
            "o",
            1,
        ));
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), writer)
        .await
        .expect("other-session append/push must not block behind archive IO")
        .expect("writer task");
    tokio::time::timeout(std::time::Duration::from_secs(5), store.save_now_checked())
        .await
        .expect("periodic save must not block behind archive IO")
        .expect("periodic save");
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("other-during"),
        "periodic save during the archive window wrote the live log"
    );

    release.send(()).unwrap();
    let archive = archive_task.await.expect("join").expect("archive succeeds");

    assert!(store.events_for_session("s").is_empty(), "target cleared");
    assert!(
        events_text(&store.events_for_session("o")).contains("other-during"),
        "other-session events retained"
    );
    let backup = std::fs::read_to_string(&archive).unwrap();
    assert!(backup.contains("target-before"));
    assert!(
        !backup.contains("other-during"),
        "backup is the pre-IO snapshot"
    );
    assert!(
        store
            .timeline
            .lock()
            .iter()
            .any(|entry| entry.session_id == "s" && entry.content.contains("会话历史已归档")),
        "archive notice pushed after the commit check"
    );
}

/// 目标会话在归档 IO 窗口内 append：提交必须拒绝清理，在线历史与备份都保留。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_rejects_target_append_during_io_and_keeps_history_with_backup() {
    let dir = ArchiveScratch::new("io-target-append");
    let path = dir.path().join("sessions.json");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    store.append_event(ev_user("s", "before"));
    store.append_event(ev_user("o", "other"));

    let (entered, release) = install_archive_io_gate(&store, "io-target-append");
    let archive_store = store.clone();
    let archive_task = tokio::spawn(async move { archive_store.archive_session("s").await });
    wait_archive_io_gate(&entered);

    let writer_store = store.clone();
    let writer =
        tokio::task::spawn_blocking(move || writer_store.append_event(ev_user("s", "during")));
    tokio::time::timeout(std::time::Duration::from_secs(5), writer)
        .await
        .expect("target append must not block behind archive IO")
        .expect("writer task");

    release.send(()).unwrap();
    let error = archive_task
        .await
        .expect("join")
        .expect_err("target changed during IO must refuse the clear");
    assert!(error.contains("归档期间历史已变化"), "{error}");
    assert!(error.contains("备份已保留"), "{error}");

    let live = events_text(&store.events_for_session("s"));
    assert!(live.contains("before") && live.contains("during"), "{live}");
    assert!(
        events_text(&store.events_for_session("o")).contains("other"),
        "other-session writes survive a rejected clear"
    );
    let files = archive_backup_files(dir.path());
    assert_eq!(
        files.len(),
        1,
        "one backup written before the rejected clear"
    );
    let backup = std::fs::read_to_string(&files[0]).unwrap();
    assert!(backup.contains("before"));
    assert!(
        !backup.contains("during"),
        "the backup holds the snapshot (pre-append) state"
    );
}

/// 同条数改写也必须挡住：只比条数会漏掉 replace_all / 归并插入后的同数替换。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_rejects_same_count_target_rewrite_during_io() {
    let dir = ArchiveScratch::new("io-target-rewrite");
    let path = dir.path().join("sessions.json");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    store.append_event(ev_user("s", "original"));

    let (entered, release) = install_archive_io_gate(&store, "io-target-rewrite");
    let archive_store = store.clone();
    let archive_task = tokio::spawn(async move { archive_store.archive_session("s").await });
    wait_archive_io_gate(&entered);

    // 条数保持 1：不是 append，而是同数替换（例如 insert/归并路径把同条数
    // 事件改写掉）。提交校验若只看条数会把它当“未变化”。
    store.event_log.replace_all(vec![ev_user("s", "rewritten")]);

    release.send(()).unwrap();
    let error = archive_task
        .await
        .expect("join")
        .expect_err("same-count rewrite must refuse the clear");
    assert!(error.contains("归档期间历史已变化"), "{error}");

    let live = store.events_for_session("s");
    assert_eq!(live.len(), 1, "same count as the snapshot");
    assert!(event_text(&live[0]).contains("rewritten"), "{live:?}");
    let files = archive_backup_files(dir.path());
    assert_eq!(files.len(), 1);
    let backup = std::fs::read_to_string(&files[0]).unwrap();
    assert!(backup.contains("original"));
    assert!(!backup.contains("rewritten"));
}

/// 目标会话时间线就地修改（内容变化 + seq 推进）也必须拒绝清理。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_rejects_target_timeline_patch_during_io() {
    let dir = ArchiveScratch::new("io-target-timeline");
    let path = dir.path().join("sessions.json");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    store.append_event(ev_user("s", "event"));
    store.push_timeline(agent_module_management::protocol::TimelineMessage::system(
        "original-entry",
        "s",
        1,
    ));

    let (entered, release) = install_archive_io_gate(&store, "io-target-timeline");
    let archive_store = store.clone();
    let archive_task = tokio::spawn(async move { archive_store.archive_session("s").await });
    wait_archive_io_gate(&entered);

    {
        let mut timeline = store.timeline_mut();
        let entry = timeline
            .iter_mut()
            .find(|entry| entry.session_id == "s")
            .expect("target timeline entry");
        entry.content = "patched-entry".into();
        entry.seq = store.bump_timeline_seq();
    }

    release.send(()).unwrap();
    let error = archive_task
        .await
        .expect("join")
        .expect_err("in-place timeline patch must refuse the clear");
    assert!(error.contains("归档期间历史已变化"), "{error}");
    assert!(
        store
            .timeline
            .lock()
            .iter()
            .any(|entry| entry.session_id == "s" && entry.content == "patched-entry"),
        "live timeline keeps the patch"
    );
    let files = archive_backup_files(dir.path());
    assert_eq!(files.len(), 1);
    let backup = std::fs::read_to_string(&files[0]).unwrap();
    assert!(backup.contains("original-entry"));
    assert!(!backup.contains("patched-entry"));
}

/// 全量 archive_history 做全量核对：归档 IO 窗口内其他会话追加同样拒绝清理。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_history_rejects_other_session_append_during_io() {
    let dir = ArchiveScratch::new("io-full");
    let path = dir.path().join("sessions.json");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    store.append_event(ev_user("s", "target-before"));
    store.append_event(ev_user("o", "other-before"));

    let (entered, release) = install_archive_io_gate(&store, "io-full");
    let archive_store = store.clone();
    let archive_task = tokio::spawn(async move { archive_store.archive_history().await });
    wait_archive_io_gate(&entered);

    let writer_store = store.clone();
    let writer = tokio::task::spawn_blocking(move || {
        writer_store.append_event(ev_user("o", "other-during"))
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), writer)
        .await
        .expect("append must not block behind archive IO")
        .expect("writer task");

    release.send(()).unwrap();
    let error = archive_task
        .await
        .expect("join")
        .expect_err("full archive must verify the whole log");
    assert!(error.contains("归档期间历史已变化"), "{error}");
    assert!(events_text(&store.events_for_session("s")).contains("target-before"));
    assert!(events_text(&store.events_for_session("o")).contains("other-during"));
    let files = archive_backup_files(dir.path());
    assert_eq!(files.len(), 1);
    let backup = std::fs::read_to_string(&files[0]).unwrap();
    assert!(backup.contains("target-before") && backup.contains("other-before"));
    assert!(!backup.contains("other-during"));
}

#[test]
fn prune_archives_keeps_newest_and_ignores_foreign_stems() {
    let dir = std::env::temp_dir().join(format!("echo-prune-{}", std::process::id()));
    let archives = dir.join("archives");
    std::fs::create_dir_all(&archives).unwrap();
    // 6 份本 stem 归档（mtime 递增）+ 1 份别的 stem + 1 个非 json
    for i in 0..6 {
        let f = archives.join(format!("echo-sessions-x-2026100{i}-000000-precompact.json"));
        std::fs::write(&f, "{}").unwrap();
        set_mtime(&f, 1_700_000_000 + i as i64);
    }
    std::fs::write(archives.join("other-stem-20261001-000000.json"), "{}").unwrap();
    std::fs::write(archives.join("echo-sessions-x-note.txt"), "x").unwrap();

    TrunkStore::prune_archives(&archives, "echo-sessions-x", 2);

    let left: Vec<String> = std::fs::read_dir(&archives)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // 本 stem 只剩最新 2 份
    let own: Vec<&String> = left
        .iter()
        .filter(|n| n.starts_with("echo-sessions-x-") && n.ends_with(".json"))
        .collect();
    assert_eq!(own.len(), 2, "left: {left:?}");
    assert!(left.contains(&"echo-sessions-x-20261004-000000-precompact.json".to_string()));
    assert!(left.contains(&"echo-sessions-x-20261005-000000-precompact.json".to_string()));
    // 别的 stem 与非 json 不受影响
    assert!(left.contains(&"other-stem-20261001-000000.json".to_string()));
    assert!(left.contains(&"echo-sessions-x-note.txt".to_string()));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn prune_archives_does_not_swallow_longer_stems() {
    // 2026-10 审计回归：前缀匹配锚定时间戳段——stem `echo-sessions-x`
    // 不得统计/删除 `echo-sessions-x-y` 的归档（旧 starts_with 会命中）。
    let dir = std::env::temp_dir().join(format!("echo-prune-anchor-{}", std::process::id()));
    let archives = dir.join("archives");
    std::fs::create_dir_all(&archives).unwrap();
    let long_stem = archives.join("echo-sessions-x-y-20261001-000000.json");
    std::fs::write(&long_stem, "{}").unwrap();
    set_mtime(&long_stem, 1_700_000_000);
    for (i, ts) in ["20261002-000000", "20261003-000000"].iter().enumerate() {
        let f = archives.join(format!("echo-sessions-x-{ts}.json"));
        std::fs::write(&f, "{}").unwrap();
        set_mtime(&f, 1_700_000_100 + i as i64);
    }

    TrunkStore::prune_archives(&archives, "echo-sessions-x", 1);

    let left: Vec<String> = std::fs::read_dir(&archives)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    // 本 stem 只保留最新 1 份；更长 stem 的文件不受影响。
    assert!(
        left.contains(&"echo-sessions-x-20261003-000000.json".to_string()),
        "newest own kept: {left:?}"
    );
    assert!(
        !left.contains(&"echo-sessions-x-20261002-000000.json".to_string()),
        "older own pruned: {left:?}"
    );
    assert!(
        left.contains(&"echo-sessions-x-y-20261001-000000.json".to_string()),
        "longer stem untouched: {left:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// 2026-10 性能回归：单会话 append 后的重投影**只看本会话**的事件。
///
/// 旧实现先 `event_log.log()` 深克隆整份日志（含所有会话）再过滤，等于每次
/// append 都付 O(全部会话) 的字符串拷贝。现在走
/// `EventLog::events_for_session`。这个测试锁定"别把热路径改回全量克隆"的
/// 行为面：多会话下写一个会话，另一个会话的投影不受影响、且本会话内容正确。
#[test]
fn append_reprojects_only_the_owning_session() {
    let store = TrunkStore::new(10_000);
    let a = store.get_or_create(&SessionKey::local_tui(), "user-a".into(), None);
    let b = store.get_or_create(
        &SessionKey {
            platform: "local".into(),
            scope: "workspace".into(),
            scope_id: "other".into(),
            user_id: "local_user".into(),
            account: None,
        },
        "user-b".into(),
        None,
    );

    for i in 0..3 {
        store.append_event(echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some(a.id.clone()),
                content: format!("A{i}"),
                timestamp: 1_700_000_000 + i,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        ));
        store.append_event(echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some(b.id.clone()),
                content: format!("B{i}"),
                timestamp: 1_700_000_000 + i,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        ));
    }

    // 两个会话的投影各自独立、互不串显
    let a_contents: Vec<String> = a.history.lock().iter().map(|m| m.content.clone()).collect();
    let b_contents: Vec<String> = b.history.lock().iter().map(|m| m.content.clone()).collect();
    assert_eq!(a_contents, vec!["A0", "A1", "A2"], "A 只含自己的消息");
    assert_eq!(b_contents, vec!["B0", "B1", "B2"], "B 只含自己的消息");
}

/// 推理（Reasoning）事件经重投影进入**显示历史**、但不进模型上下文。
///
/// 这条把 2026-10 根治的三处接线串起来验：落日志 → 派生含推理 →
/// 模型投影跳过。
#[test]
fn reasoning_events_reach_display_history_but_not_model_context() {
    let store = TrunkStore::new(10_000);
    let session = store.get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let sid = session.id.clone();

    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(sid.clone()),
            content: "问题".into(),
            timestamp: 1_700_000_000,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    store.append_event(echo_session::SessionEvent::Reasoning(
        echo_session::event::ReasoningEvent {
            content: "内部思考".into(),
            timestamp: 1_700_000_001,
            session: Some(sid.clone()),
        },
    ));
    store.append_event(echo_session::SessionEvent::AssistantMessage(
        echo_session::event::AssistantMessage {
            timestamp: 0,
            content: "回答".into(),
            reasoning_content: None,
            tool_calls: vec![],
            session: Some(sid.clone()),
        },
    ));

    // 显示历史：含推理条目
    let (messages, total, _) = store.display_history_for_session(&sid, 100);
    let kinds: Vec<&str> = messages.iter().map(|m| m.kind.as_str()).collect();
    assert_eq!(total, 3);
    assert_eq!(kinds, vec!["user", "reasoning", "backend"], "{messages:?}");

    // 模型上下文：不含推理正文（只有 user + assistant）
    let ctx: Vec<String> = session
        .history
        .lock()
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(ctx, vec!["问题", "回答"], "推理不得进入模型上下文: {ctx:?}");
}

/// 2026-10 上下文审计 🔴 回归：token 预算热更——收窄立即重投影裁剪
/// 生效；getter 反映新值（此前预算构造时固化，保存后要重启才生效）。
#[tokio::test]
async fn set_memory_limit_tokens_reprojects_immediately() {
    let store = TrunkStore::new(10_000);
    let key = SessionKey::local_tui();
    let session = store.get_or_create(&key, "user".into(), None);
    for i in 0..10 {
        store.append_event(echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some(session.id.clone()),
                content: format!("消息{i}-{}", "长".repeat(200)),
                timestamp: 1700000000 + i,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        ));
    }
    let before = session.history.lock().len();
    assert_eq!(before, 10, "宽预算下全部保留");

    // 收窄到约 1 条消息的预算：立即重投影生效。
    store.set_memory_limit_tokens(200);
    assert_eq!(store.memory_limit_tokens(), 200);
    let after = session.history.lock().len();
    assert!(after < before, "收窄后投影应被裁剪: {after} !< {before}");

    // 放宽回大预算：下一条事件后投影按新预算容纳（旧事件不可恢复）。
    store.set_memory_limit_tokens(10_000);
    store.append_event(echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: Some(session.id.clone()),
            content: "新消息".into(),
            timestamp: 1700000100,
            message_sequence: None,
            source: None,
            images: vec![],
            files: vec![],
        },
    ));
    let contents: Vec<String> = session
        .history
        .lock()
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert!(contents.iter().any(|c| c.contains("新消息")));
}

/// 2026-10 上下文审计回归：归档名带毫秒段——同秒两次归档不得同名
/// 覆盖；新旧格式（含 -precompact）都被茎匹配识别。
#[test]
fn archive_name_with_millis_never_collides_within_a_second() {
    // 新格式（带毫秒）茎匹配
    for name in [
        "echo-sessions-x-20261013-074421-123.json",
        "echo-sessions-x-20261013-074421-123-precompact.json",
        // 旧格式（无毫秒）向后兼容
        "echo-sessions-x-20261013-074421.json",
        "echo-sessions-x-20261013-074421-precompact.json",
    ] {
        assert!(
            TrunkStore::is_own_archive_name(name, "echo-sessions-x"),
            "recognized: {name}"
        );
    }
    // 非本 stem / 非归档名不误识
    for name in [
        "echo-sessions-x-y-20261013-074421-123.json",
        "echo-sessions-x-note.txt",
        "echo-sessions-x-2026101X-074421-123.json",
        "echo-sessions-x-20261013-07442112.json", // 时间戳连写无分隔
    ] {
        assert!(
            !TrunkStore::is_own_archive_name(name, "echo-sessions-x"),
            "rejected: {name}"
        );
    }
}

/// 2026-10 上下文审计回归：淘汰按文件名内嵌时间戳排序——mtime 失真
/// （文件被复制/恢复）不影响"保留最新"。
#[test]
fn prune_archives_orders_by_filename_timestamp_not_mtime() {
    let dir = std::env::temp_dir().join(format!("echo-prune-name-{}", std::process::id()));
    let archives = dir.join("archives");
    std::fs::create_dir_all(&archives).unwrap();
    // 文件名时间戳递增，但 mtime 故意**倒置**（最新文件 mtime 最旧）。
    for i in 0..4 {
        let f = archives.join(format!("echo-sessions-x-2026101{i}-000000-001.json"));
        std::fs::write(&f, "{}").unwrap();
        set_mtime(&f, 1_700_000_000 - i as i64 * 100);
    }

    TrunkStore::prune_archives(&archives, "echo-sessions-x", 2);

    let left: Vec<String> = std::fs::read_dir(&archives)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        left.contains(&"echo-sessions-x-20261012-000000-001.json".to_string())
            && left.contains(&"echo-sessions-x-20261013-000000-001.json".to_string()),
        "filename-newest kept despite inverted mtimes: {left:?}"
    );
    assert_eq!(left.len(), 2, "left: {left:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn apply_compaction_keeps_events_arriving_after_preview() {
    let path = temp_sessions_path("compact-drift");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    let sid = "local:tui::local_user";
    // 预览口径：10 条事件，keep_recent=3 → 压缩前 7 条
    for i in 0..10 {
        store.append_event(ev_user(sid, &format!("消息 {i}")));
    }
    let preview = store.compact_preview(3).expect("preview");
    assert_eq!(preview.total_replaced, 7);
    // 摘要生成窗口内新到 2 条（漂移）——旧实现会把它们挤出保留尾
    store.append_event(ev_user(sid, "窗口期新消息 A"));
    store.append_event(ev_user(sid, "窗口期新消息 B"));

    let summaries = vec![echo_session::CompactionSummary::from_group(
        &preview.groups[0],
        "[历史摘要] 前 7 条的摘要",
    )];
    let applied = store
        .apply_compaction(3, &summaries, None)
        .await
        .expect("apply");

    let events = store.event_log.log();
    // 修复后的切片语义：替换 = **预览切片**（前 7 条），窗口期新到的
    // A/B 与旧保留尾（消息 7/8/9）全部留在保留尾——不再有"按应用时点
    // len-keep 重算"把旧尾最老 a 条挤进无摘要前缀的静默丢档。
    let compaction = events
        .iter()
        .find_map(|e| match e {
            echo_session::SessionEvent::Compaction(c) => Some(c),
            _ => None,
        })
        .expect("compaction event");
    assert_eq!(
        compaction.replaced_count, 7,
        "replaced slice must be the preview count, not runtime drift"
    );
    let texts: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            echo_session::SessionEvent::UserMessage(m) => Some(m.content.clone()),
            _ => None,
        })
        .collect();
    for expected in [
        "消息 7",
        "消息 8",
        "消息 9",
        "窗口期新消息 A",
        "窗口期新消息 B",
    ] {
        assert!(
            texts.iter().any(|t| t.contains(expected)),
            "{expected} must survive: {texts:?}"
        );
    }
    assert_eq!(texts.len(), 5, "5 kept user messages: {texts:?}");
    assert_eq!(applied.total_replaced, 7);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn archive_history_uses_memory_snapshot_not_stale_disk_file() {
    // 2026-10 审计回归：归档源必须是**内存快照**——磁盘最多落后
    // 30s 保存周期，窗口内新到的事件此前"未归档即被清"（归档与
    // 日志双失，仅剩内存里的残影）。
    let path = temp_sessions_path("archive-memory");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    store.append_event(ev_user("local:tui::local_user", "已落盘的消息"));
    store.save_now().await;
    // 保存之后又到一条（窗口期事件，磁盘上没有）。
    store.append_event(ev_user("local:tui::local_user", "未落盘的窗口期消息"));

    let archive = store.archive_history().await.expect("archive");
    let data = std::fs::read_to_string(&archive).unwrap();
    assert!(
        data.contains("未落盘的窗口期消息"),
        "archive must contain the in-memory event disk has not saved yet"
    );
    assert!(data.contains("已落盘的消息"));
    let _ = std::fs::remove_file(&archive);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn archive_session_clears_only_the_target_session() {
    // 2026-10 审计回归：会话级归档——A 被归档并清空，B 原样保留；
    // 归档文件是整档快照（恢复时可直接作为会话文件手工换回）。
    let path = temp_sessions_path("archive-scoped");
    let _ = std::fs::remove_file(&path);
    let store = TrunkStore::new(100_000);
    store.set_persist_path(&path);
    let a_id = store.ensure_workspace_channel("proj", "Proj").id.clone();
    let b_id = "local:tui::local_user".to_string();
    for i in 0..3 {
        store.append_event(ev_user(&a_id, &format!("A{i}")));
    }
    for i in 0..3 {
        store.append_event(ev_user(&b_id, &format!("B{i}")));
    }

    let archive = store.archive_session(&a_id).await.expect("archive");
    let data = std::fs::read_to_string(&archive).unwrap();
    assert!(
        data.contains("A0") && data.contains("B0"),
        "snapshot is the whole-file archive"
    );

    // 只剩 B 的 3 条事件；A 被清空。
    let events = store.event_log();
    let a_left = events
        .iter()
        .filter(|e| e.session() == Some(a_id.as_str()))
        .count();
    let b_left = events
        .iter()
        .filter(|e| e.session() == Some(b_id.as_str()))
        .count();
    assert_eq!(a_left, 0, "target session cleared");
    assert_eq!(b_left, 3, "other sessions untouched");
    // timeline 里 A 的条目被清、B 保留；提示行走统一入列路径（带 seq）。
    {
        let timeline = store.timeline.lock();
        assert!(
            timeline
                .iter()
                .all(|m| m.session_id != a_id || m.content.contains("会话历史已归档")),
            "only the scoped archive notice may remain for the archived session"
        );
        assert!(timeline
            .iter()
            .any(|m| m.content.contains("会话历史已归档")));
        assert!(
            timeline.last().is_some_and(|m| m.seq > 0),
            "archive notice went through the counted push path (seq assigned)"
        );
    }
    let _ = std::fs::remove_file(&archive);
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn compact_history_is_serialized_by_compact_lock() {
    use std::sync::Arc;
    let store = Arc::new(TrunkStore::new(1000));
    let guard1 = store.compact_lock().await;
    // 全局锁持有期间，另一个全局锁 / 任何单会话锁都必须等。
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), store.compact_lock())
            .await
            .is_err(),
        "compact_lock must be exclusive while held"
    );
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            store.compact_lock_scoped(Some("sess-a")),
        )
        .await
        .is_err(),
        "全局锁持有期间，单会话锁也要等"
    );
    drop(guard1);
    let _guard2 = store.compact_lock().await;
}

/// 会话范围只约束事件选择，不能拆开共享历史的编排锁。
#[tokio::test]
async fn compact_lock_serializes_shared_history() {
    let store = TrunkStore::new(1000);
    let guard_a = store.compact_lock_scoped(Some("sess-a")).await;
    assert!(tokio::time::timeout(
        std::time::Duration::from_millis(50),
        store.compact_lock_scoped(Some("sess-b")),
    )
    .await
    .is_err());
    // 同一会话的第二个锁必须等。
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            store.compact_lock_scoped(Some("sess-a")),
        )
        .await
        .is_err(),
        "same session must be exclusive"
    );
    drop(guard_a);
    // 会话锁持有期间，全局锁（全量清理/压缩）必须等。
    let guard_c = store.compact_lock_scoped(Some("sess-c")).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), store.compact_lock())
            .await
            .is_err(),
        "global lock waits for session-scoped holders"
    );
    drop(guard_c);
    let _global = store.compact_lock().await;
}

/// 真实会话文件离线体检（人工触发，不进 CI）：
///
/// ```text
/// ECHO_COMPACTION_LIVE_FILE=~/.config/echo-agent-core/echo-sessions-EchoCode.json \
///   cargo test -p echo-agent --lib live_compaction_on_real_session_file -- --ignored
/// ```
///
/// 在**文件副本**上走完整链路（载入 → 预览 → 归档 → 应用），验证真实
/// 数据的分组/统计与归档产物；绝不触碰原文件。
#[tokio::test]
#[ignore = "manual: needs a real session file via ECHO_COMPACTION_LIVE_FILE"]
async fn live_compaction_on_real_session_file() {
    let source = std::env::var("ECHO_COMPACTION_LIVE_FILE")
        .expect("set ECHO_COMPACTION_LIVE_FILE to a sessions JSON file");
    let dir = std::env::temp_dir().join(format!("echo-live-compact-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let copy = dir.join("sessions.json");
    std::fs::copy(&source, &copy).expect("copy session file");

    let store = TrunkStore::new(800_000);
    store.set_persist_path(&copy);
    let restored = store.load_from_file().await;
    assert!(restored > 0, "sessions restored");
    let preview = store.compact_preview(40).expect("preview");
    eprintln!(
        "预览：共 {} 条事件 → 压缩 {} 条，{} 组",
        preview.total_events,
        preview.total_replaced,
        preview.groups.len()
    );
    for group in &preview.groups {
        eprintln!(
            "  - {}: {} 条（{} 用户 / {} 工具调用）",
            group.session.as_deref().unwrap_or("<legacy>"),
            group.replaced_count,
            group.users,
            group.tools
        );
    }
    let archive = store
        .archive_snapshot("precompact-live")
        .await
        .expect("archive");
    eprintln!("归档：{archive}");
    assert!(std::path::Path::new(&archive).exists());

    // 以规则回退文案落地（离线无 LLM；真实链路里这里是模型摘要）。
    let summaries: Vec<CompactionSummary> = preview
        .groups
        .iter()
        .map(|g| {
            CompactionSummary::from_group(g, format!("[offline-体检] {} 条事件", g.replaced_count))
        })
        .collect();
    let applied = store
        .apply_compaction(40, &summaries, Some(&archive))
        .await
        .expect("apply");
    eprintln!(
        "已应用：{} 条 → {} 组（保留 {}）",
        applied.total_replaced, applied.groups, applied.kept
    );
    // 每个受影响会话的投影第一条应是唯一前缀的摘要。
    for group in &preview.groups {
        let Some(sid) = &group.session else { continue };
        let history = store.snapshot_for(sid).await;
        assert!(
            history[0].content.starts_with("[历史摘要] "),
            "session {sid} projection should lead with the summary"
        );
        assert!(!history[0].content.contains("[历史摘要] [历史摘要]"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn archive_snapshot_without_persistence_errors() {
    let store = TrunkStore::new(1000);
    let err = store.archive_snapshot("precompact").await.unwrap_err();
    assert!(err.contains("未启用持久化"), "got: {err}");
}

// ── 时间线分页（2026-10）──────────────────────────────────────────────────
//
// 背景：时间线上限 1024 条、压缩后约 0.6 MB。首屏/重连一次性收完既拖慢首帧，
// 也让"只想看最后一屏"的场景白付传输与解析。
//
// ## 锚点必须是 `ord`（不是 seq，也不是"已加载条数"）
//
// - `seq` 服务增量同步：**就地更新会推进它**（位置不变、序号变大）→ 缓冲区里
//   非单调（实测 1024 条里 46 处）。按 seq 定位会过早截断，逐页拼接只还原
//   842/1024。
// - "已加载条数"也不稳：分页期间的新增会让"从尾部数 N 条"整体错位，同样漏。
// - `ord` 只在 push 时分配、**此后永不改变**且严格递增 → 稳定锚点 + 可二分。
//
// 下面第三例专门构造 seq 乱序 + 中途新增，钉住这条不变量。
/// 旧文件里「部分条目有 ord、部分为 0」的混合状态 → 恢复后 ord 必须**整体**
/// 重排成严格递增。只补 0 项会得到 [1,5,3] 这类乱序，`timeline_page` 的
/// 二分定位随之失效（翻页开始漏条目），所以这里钉住"重排"而不是"填补"。
#[test]
fn restore_timeline_renumbers_mixed_ord_strictly_increasing() {
    let store = TrunkStore::new(200_000);
    let mut timeline = Vec::new();
    for (index, ord) in [0u64, 5, 0, 7, 0].into_iter().enumerate() {
        let mut message = agent_module_management::protocol::TimelineMessage::backend(
            format!("m{index}"),
            "s1",
            1000 + index as i64,
            None,
        );
        message.ord = ord;
        timeline.push(message);
    }

    store
        .restore_timeline(timeline)
        .expect("empty timeline accepts restore");

    let snapshot = store.timeline_snapshot();
    let ords: Vec<u64> = snapshot.iter().map(|m| m.ord).collect();
    assert_eq!(ords, vec![1, 2, 3, 4, 5], "混合状态应整体重排为 1..=n");
    assert!(
        ords.windows(2).all(|pair| pair[0] < pair[1]),
        "ord 必须严格递增，否则二分定位失效：{ords:?}"
    );

    // 严格递增 ⇒ 按最老条目做锚点必须定位到开头（空页 = 已到顶）。
    let (page, more) = store.timeline_page(ords[0], 10);
    assert!(page.is_empty(), "锚点为最老条目时不应再返回条目");
    assert!(!more);
}

#[test]
fn timeline_window_tail_returns_newest_page_and_flags_truncation() {
    let store = TrunkStore::new(200_000);
    for i in 0..50 {
        store.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
            format!("m{i}"),
            "s1",
            1000 + i,
            None,
        ));
    }

    let (all, more) = store.timeline_window_tail(50);
    assert_eq!(all.len(), 50);
    assert!(!more, "恰好等于总数时不算截断");

    let (page, more) = store.timeline_window_tail(10);
    assert_eq!(page.len(), 10);
    assert!(more);
    assert_eq!(page.first().unwrap().content, "m40");
    assert_eq!(page.last().unwrap().content, "m49");

    let (all_zero, more_zero) = store.timeline_window_tail(0);
    assert_eq!(all_zero.len(), 50);
    assert!(!more_zero);
}

#[test]
fn timeline_page_walks_backwards_by_ord_without_gaps_or_duplicates() {
    let store = TrunkStore::new(200_000);
    for i in 0..50 {
        store.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
            format!("m{i}"),
            "s1",
            1000 + i,
            None,
        ));
    }

    let (head, more) = store.timeline_window_tail(10);
    assert!(more);
    let mut collected: Vec<String> = head.iter().map(|m| m.content.clone()).collect();
    let mut pages = 0;
    loop {
        let anchor = store
            .timeline_snapshot()
            .iter()
            .find(|m| m.content == collected[0])
            .map(|m| m.ord)
            .expect("锚点条目必须还在");
        let (page, more) = store.timeline_page(anchor, 10);
        if page.is_empty() {
            assert!(!more, "空页必须是 '没有更多'");
            break;
        }
        let mut next: Vec<String> = page.iter().map(|m| m.content.clone()).collect();
        next.extend(collected);
        collected = next;
        pages += 1;
        if !more {
            break;
        }
        assert!(pages < 10, "翻页不应无限循环");
    }

    let expected: Vec<String> = (0..50).map(|i| format!("m{i}")).collect();
    assert_eq!(collected, expected, "分页拼接必须还原出完整时间线");
}

/// seq 乱序（就地更新推进 seq）+ 分页期间新增 → 按 ord 翻页仍完整还原。
#[test]
fn timeline_page_survives_non_monotonic_seq_and_live_appends() {
    let store = TrunkStore::new(200_000);
    for i in 0..30 {
        store.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
            format!("m{i}"),
            "s1",
            1000 + i,
            None,
        ));
    }
    // 模拟就地更新：中段条目的 seq 被推进（位置不变、序号变大）
    {
        let mut timeline = store.timeline_mut();
        for (n, idx) in [3usize, 7, 11, 15, 19, 23].iter().enumerate() {
            timeline[*idx].seq = 900 + n as u64;
        }
    }
    let seqs: Vec<u64> = store.timeline_snapshot().iter().map(|m| m.seq).collect();
    assert!(
        seqs.windows(2).any(|w| w[1] <= w[0]),
        "测试前置：seq 必须出现非单调"
    );

    // 首屏
    let (head, _) = store.timeline_window_tail(10);
    let mut collected: Vec<String> = head.iter().map(|m| m.content.clone()).collect();
    let anchor_of = |store: &TrunkStore, first: &str| {
        store
            .timeline_snapshot()
            .iter()
            .find(|m| m.content == first)
            .map(|m| m.ord)
            .expect("锚点条目必须还在")
    };

    // 第一次翻页后**新增 5 条**（模拟实时输出）——"按已加载条数"会在这里错位
    let (page1, more1) = store.timeline_page(anchor_of(&store, &collected[0]), 10);
    let mut next: Vec<String> = page1.iter().map(|m| m.content.clone()).collect();
    next.extend(collected.clone());
    collected = next;
    assert!(more1);
    for i in 30..35 {
        store.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
            format!("m{i}"),
            "s1",
            2000 + i,
            None,
        ));
    }

    // 继续翻到开头
    let mut pages = 0;
    loop {
        let (page, more) = store.timeline_page(anchor_of(&store, &collected[0]), 10);
        if page.is_empty() {
            break;
        }
        let mut next: Vec<String> = page.iter().map(|m| m.content.clone()).collect();
        next.extend(collected);
        collected = next;
        pages += 1;
        assert!(pages < 10);
        if !more {
            break;
        }
    }
    // 已加载部分必须是 m0..m29 的完整序列（新增的 30..34 在尾部、不属于这里）
    let expected: Vec<String> = (0..30).map(|i| format!("m{i}")).collect();
    assert_eq!(
        collected, expected,
        "seq 乱序 + 中途新增时，按 ord 翻页仍须完整还原（不漏不重）"
    );
}

#[test]
fn timeline_page_at_start_and_beyond_bounds() {
    let store = TrunkStore::new(200_000);
    assert!(store.timeline_page(0, 10).0.is_empty(), "空时间线返回空页");

    for i in 0..5 {
        store.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
            format!("m{i}"),
            "s1",
            1000 + i,
            None,
        ));
    }

    // 锚点 = 最老条目 → 已到开头
    let oldest_ord = store.timeline_snapshot().first().unwrap().ord;
    let (page, more) = store.timeline_page(oldest_ord, 10);
    assert!(page.is_empty());
    assert!(!more);

    // 游标超前（异常输入，如 Core 重启后 ord 重排）：不 panic，退化为
    // "从末尾取一页"——前端去重即可，不会因此看不到历史。
    let (page, more) = store.timeline_page(9999, 10);
    assert_eq!(page.len(), 5, "游标超前应退化为末尾一页，而不是空");
    assert!(!more);

    // before_ord = 0 → 退化为"从末尾取一页"（等价于首屏）
    let (page, more) = store.timeline_page(0, 3);
    assert_eq!(page.len(), 3);
    assert_eq!(page.last().unwrap().content, "m4");
    assert!(more);
}

// ── 数据保护：加载失败不得变成"覆盖授权"（2026-11）─────────────────────
//
// 事故形状（A）：`read_persist_file()` 把"没有路径 / 读失败"都压成 `None`，
// `deserialize()` 把"非法 JSON"压成 `0`；两条路都直接把 `LoadStage` 推到
// `Full` 并清掉 dirty。于是**一次读失败 = 下一次 append 之后整份历史被
// 新数据覆盖**。下面这批用例锁住"区分三态 + 失败不写盘 + 可观察"。

fn user_event(session: &str, content: &str) -> echo_session::SessionEvent {
    echo_session::SessionEvent::UserMessage(echo_session::event::UserMessage {
        session: Some(session.to_string()),
        content: content.into(),
        timestamp: 1700000000,
        message_sequence: None,
        source: None,
        images: vec![],
        files: vec![],
    })
}

/// 非法 JSON：不得被当作"空档"，且**绝不覆盖**原文件；失败要可观察。
#[tokio::test]
async fn corrupt_document_is_never_overwritten_and_is_observable() {
    let path = temp_sessions_path("protect-corrupt");
    let _ = std::fs::remove_file(&path);
    let corrupt = "{ this is not json at all";
    std::fs::write(&path, corrupt).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert!(
        !store.is_loaded(),
        "解析失败不能声明已加载（那等于给覆盖发许可）"
    );
    let error = store.load_error().expect("加载失败必须可观察");
    assert!(
        matches!(error, PersistLoadError::Invalid { .. }),
        "应分类为格式非法: {error:?}"
    );

    // 之后有新数据要落盘：必须**保持原文件不动**，脏位保持（等人工处理）。
    store.append_event(user_event("local:tui::local_user", "新的"));
    store.save_now().await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        corrupt,
        "非法档不得被覆盖"
    );
    assert!(store.is_dirty(), "没写出去就不能清脏位");
}

/// 读失败（这里是"路径是个目录"）不能被当成"没有文件"。
#[tokio::test]
async fn read_error_is_not_mistaken_for_a_missing_file() {
    let path = temp_sessions_path("protect-readerror");
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(&path).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.load_stage(), LoadStage::Failed);
    let error = store.load_error().expect("读失败必须可观察");
    assert!(
        matches!(error, PersistLoadError::Read { .. }),
        "应分类为读失败: {error:?}"
    );
    // 原目录原样保留。
    assert!(path.is_dir());
    let _ = std::fs::remove_dir_all(&path);
}

/// 真的没有文件 = 新人格：不是错误，仍然允许第一次落盘。
#[tokio::test]
async fn missing_file_is_not_an_error() {
    let path = temp_sessions_path("protect-missing");
    let _ = std::fs::remove_file(&path);

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert!(store.load_error().is_none(), "没有文件不是错误");
    assert!(store.is_loaded());

    store.append_event(user_event("local:tui::local_user", "第一条"));
    store.save_now().await;
    assert!(path.exists(), "新人格第一次保存必须能写出去");
    let _ = std::fs::remove_file(&path);
}

/// 合法空档（v6 空文档）仍按"已加载"处理——区分失败与空数据。
#[tokio::test]
async fn legal_empty_document_is_not_an_error() {
    let path = temp_sessions_path("protect-empty");
    let _ = std::fs::remove_file(&path);
    std::fs::write(
        &path,
        serde_json::json!({
            "version": 6, "header": null, "identities": [], "timeline": [], "events": []
        })
        .to_string(),
    )
    .unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert!(store.load_error().is_none(), "空数据不是错误");
    assert!(store.is_loaded());
    let _ = std::fs::remove_file(&path);
}

// ── 写盘快照一致性（B1）：快照之后 append 的数据不能被 dirty=false 吞掉 ──

/// 快照完成 → 写盘提交之间又 append 了一条：本轮写出去的是旧快照，
/// 新数据必须**仍然**是脏的（否则下一次周期保存不会发生 → 重启后丢失）。
#[tokio::test]
async fn append_between_snapshot_and_commit_keeps_dirty() {
    let path = temp_sessions_path("dirty-generation");
    let _ = std::fs::remove_file(&path);

    let store = std::sync::Arc::new(TrunkStore::new(1000));
    store.set_persist_path(&path);
    store.append_event(user_event("local:tui::local_user", "第一条"));

    // 确定性地把一条 append 塞进"快照之后、提交之前"的那条 await 窗口里
    // （真实并发下这个窗口只有一次 fs await 宽，测试必须能精确命中）。
    let weak = std::sync::Arc::downgrade(&store);
    *store
        .hooks
        .before_commit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        if let Some(store) = weak.upgrade() {
            store.append_event(user_event("local:tui::local_user", "快照之后"));
        }
    }));

    store.save_now().await;
    assert!(
        store.is_dirty(),
        "写盘期间 append 的数据不能被 dirty=false 吞掉（lost update）"
    );

    // 下一轮保存把两条都写出去，此后才允许变干净。
    store.save_now().await;
    assert!(!store.is_dirty());

    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    restored.load_from_file().await;
    assert_eq!(restored.event_log().len(), 2, "两条事件都要在盘上");
    let _ = std::fs::remove_file(&path);
}

// ── 克隆共享状态（B2）────────────────────────────────────────────────

/// `TrunkStore` 的克隆必须共享 dirty / header / persist_path（外加
/// save_lock）——会话命令层就是把 `agent.trunk.clone()` 包进
/// `Arc<TrunkStore>` 再写盘的；各持一份状态会出现"清空历史落盘了，
/// 本体还觉得自己是脏的 / 反过来"。
#[tokio::test]
async fn clone_shares_dirty_header_and_persist_path() {
    let path = temp_sessions_path("clone-shared");
    let _ = std::fs::remove_file(&path);

    let store = TrunkStore::new(1000);
    let clone = store.clone();

    // 路径：克隆之后设的也要可见（克隆时拷贝值就会漏）。
    store.set_persist_path(&path);
    assert_eq!(
        clone.persist_path(),
        Some(path.clone()),
        "克隆必须共享 persist_path"
    );
    // header：分支/续跑元数据，克隆写、本体读。
    clone.set_header(echo_session::SessionHeader::top_level("trunk"));
    assert!(store.header().is_some(), "克隆必须共享 header");
    // dirty：克隆 mark，本体落盘才应该清。
    clone.mark_dirty();
    assert!(store.is_dirty(), "克隆必须共享 dirty");
    clone.save_now().await;
    assert!(
        !store.is_dirty(),
        "经克隆落盘 == 本 store 落盘（同一份文件、同一把写锁）"
    );
    assert!(path.exists());
    let _ = std::fs::remove_file(&path);
}

/// 失败态卡住不写；文件修好之后可以**显式**重试（不是自动重读）。
#[tokio::test]
async fn retry_load_recovers_after_the_file_is_repaired() {
    let path = temp_sessions_path("protect-retry");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, "not json").unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;
    assert_eq!(store.load_stage(), LoadStage::Failed);

    // 失败态下 ensure_loaded 不反复读盘（stage 保持 Failed）。
    store.ensure_loaded().await;
    assert_eq!(store.load_stage(), LoadStage::Failed);

    // 修好文件 → 显式重试 → 恢复正常（并且能落盘了）。
    // （"修文件"= 把坏档换成一份合法档：这里先删掉再写，模拟运维替换。）
    let _ = std::fs::remove_file(&path);
    let good = TrunkStore::new(1000);
    good.set_persist_path(&path);
    good.get_or_create(&SessionKey::local_tui(), "u".into(), None);
    good.append_event(user_event("local:tui::local_user", "修好了"));
    good.save_now().await;
    assert!(good.is_loaded());

    assert_eq!(store.retry_load().await, 1, "修复后应恢复出身份");
    assert!(store.is_loaded());
    assert!(store.load_error().is_none());
    let _ = std::fs::remove_file(&path);
}

// ── 2026-11 第二轮纠正：失败负缓存 / 严格校验 / 指纹并发 / 显式恢复 ──────

fn write_json_file(path: &std::path::Path, value: &serde_json::Value) {
    std::fs::write(path, serde_json::to_string(value).unwrap()).unwrap();
}

fn event_json(event: &echo_session::SessionEvent) -> serde_json::Value {
    serde_json::to_value(event).unwrap()
}

fn v6_document(events: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "version": 6,
        "header": null,
        "identities": [],
        "timeline": [],
        "events": events,
    })
}

/// Failed 是负缓存：即使原文件被人工修好，自动路径也不重试；只有显式
/// `retry_failed_load` 才允许再读一次。
#[tokio::test]
async fn failed_load_is_negative_cached_until_explicit_retry() {
    let path = temp_sessions_path("round2-negative-cache");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, "{ definitely not json").unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.load_stage(), LoadStage::Failed);

    // 人工修好文件：自动路径（ensure_loaded / load_from_file）仍然不重试。
    let event = user_event("local:tui::local_user", "修复后应能显式加载");
    write_json_file(&path, &v6_document(vec![event_json(&event)]));
    store.ensure_loaded().await;
    assert_eq!(store.load_stage(), LoadStage::Failed, "Failed 必须负缓存");
    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.load_stage(), LoadStage::Failed);
    assert!(store.event_log().is_empty(), "失败期间不能追加任何事件");

    // 显式出口：干净空 store 才允许清负缓存，然后重试一次。
    store.retry_failed_load().expect("clean store may retry");
    assert_eq!(store.load_stage(), LoadStage::Untouched);
    store.ensure_loaded().await;
    assert_eq!(store.load_stage(), LoadStage::Full);
    assert_eq!(store.event_log().len(), 1);
    let _ = std::fs::remove_file(&path);
}

/// 当前版 v6 的坏事件必须在**任何 store 变更之前**被拒绝；重复加载也
/// 不会把前面合法的事件追加进去（旧实现的 filter_map + 重试会重复 append）。
#[tokio::test]
async fn current_version_bad_event_is_rejected_without_partial_append() {
    let path = temp_sessions_path("round2-bad-event");
    let _ = std::fs::remove_file(&path);
    let good = event_json(&user_event("local:tui::local_user", "合法事件"));
    let bad = serde_json::json!({"kind": "future_unknown_event", "content": "坏事件"});
    let original = v6_document(vec![good, bad]);
    write_json_file(&path, &original);
    let original_text = std::fs::read_to_string(&path).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.load_stage(), LoadStage::Failed);
    assert!(store.event_log().is_empty(), "坏档不能部分追加事件");
    let error = store.load_error().expect("坏事件必须可观察");
    assert!(
        matches!(
            error,
            PersistLoadError::Corrupt {
                section: "events",
                index: 1,
                ..
            }
        ),
        "应定位到 events[1]: {error:?}"
    );

    // 第二轮加载仍然不追加（负缓存 + 解析前失败）。
    assert_eq!(store.load_from_file().await, 0);
    assert!(store.event_log().is_empty());

    // 新事件也不能把坏档覆盖掉。
    store.append_event(user_event("local:tui::local_user", "失败后的新事件"));
    store.save_now().await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original_text,
        "坏档原文件必须保持不变"
    );
    assert!(store.is_dirty(), "没写出去就不能清脏位");
    let _ = std::fs::remove_file(&path);
}

/// 未来版本（version > PERSIST_VERSION）直接拒绝，不能因为 events 看起来
/// 合法就放行。
#[tokio::test]
async fn future_version_document_is_rejected_and_original_kept() {
    let path = temp_sessions_path("round2-future-version");
    let _ = std::fs::remove_file(&path);
    let event = user_event("local:tui::local_user", "未来版本事件");
    let mut document = v6_document(vec![event_json(&event)]);
    document["version"] = serde_json::json!(7);
    write_json_file(&path, &document);
    let original = std::fs::read_to_string(&path).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    let error = store.load_error().expect("未来版本必须可观察");
    assert!(
        matches!(
            error,
            PersistLoadError::UnsupportedVersion {
                version: 7,
                supported: 6,
                ..
            }
        ),
        "应报告 v7 > v6: {error:?}"
    );
    store.append_event(user_event("local:tui::local_user", "也不许覆盖"));
    store.save_now().await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let _ = std::fs::remove_file(&path);
}

/// 加载不允许在非空 store 上重载/合并：文件事件不能追加到已有事件后面。
#[tokio::test]
async fn load_into_non_empty_store_is_rejected_before_read() {
    let path = seed_session_file("round2-not-empty", &[("qq:dm:1:1", "种子历史")]).await;
    let before = std::fs::read_to_string(&path).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.append_event(user_event("local:tui::local_user", "加载前的新事件"));
    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.load_stage(), LoadStage::Failed);
    assert!(matches!(
        store.load_error(),
        Some(PersistLoadError::NotEmpty { .. })
    ));
    assert_eq!(store.event_log().len(), 1, "已有新事件保持原样");
    assert_eq!(
        store.event_log()[0].session(),
        Some("local:tui::local_user")
    );

    store.save_now().await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "非空 store 的加载拒绝不能授权覆盖原文件"
    );
    let _ = std::fs::remove_file(&path);
}

/// `load_from_file` 完成时只 note 加载开始前的代次：解析期间 mark_dirty
/// 不能被 `note_persisted(当前 dirty_generation())` 吞掉。
#[tokio::test]
async fn load_notes_generation_captured_before_read() {
    let path = seed_session_file("round2-load-generation", &[("qq:dm:1:1", "历史")]).await;
    let store = std::sync::Arc::new(TrunkStore::new(1000));
    store.set_persist_path(&path);
    let weak = std::sync::Arc::downgrade(&store);
    *store
        .hooks
        .before_load_commit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        if let Some(store) = weak.upgrade() {
            store.mark_dirty();
        }
    }));

    store.ensure_loaded().await;
    assert!(store.is_loaded());
    assert!(
        store.is_dirty(),
        "加载期间 mark_dirty 的代次必须保留（不能被完成时的当前代次吞掉）"
    );
    let _ = std::fs::remove_file(&path);
}

/// 解析期间 append 的新事件不能被文件历史插到后面/前面造成错序；隔离
/// 提交检测到非空后明确拒绝，保留新事件、原文件不动、失败可观察。
#[tokio::test]
async fn append_during_load_is_rejected_not_reordered() {
    let path = seed_session_file("round2-load-append", &[("qq:dm:1:1", "文件历史")]).await;
    let before = std::fs::read_to_string(&path).unwrap();
    let store = std::sync::Arc::new(TrunkStore::new(1000));
    store.set_persist_path(&path);
    let weak = std::sync::Arc::downgrade(&store);
    *store
        .hooks
        .before_load_commit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        if let Some(store) = weak.upgrade() {
            store.append_event(user_event("local:tui::local_user", "加载期间的新事件"));
        }
    }));

    store.ensure_loaded().await;
    assert_eq!(store.load_stage(), LoadStage::Failed);
    assert!(matches!(
        store.load_error(),
        Some(PersistLoadError::ConcurrentWrite { events: 1, .. })
    ));
    assert_eq!(store.event_log().len(), 1, "新事件不能被丢弃");
    assert_eq!(
        store.event_log()[0].session(),
        Some("local:tui::local_user")
    );
    assert!(store.is_dirty(), "新事件还没落盘");

    // 非空 store 不允许隐式恢复；原文件也不许被覆盖。
    assert!(store.retry_failed_load().is_err());
    store.save_now().await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let _ = std::fs::remove_file(&path);
}

/// `restore_timeline` 只能整表替换**空时间线**：失败期间/并发 append 的
/// 新条目不能被恢复动作覆盖。
#[test]
fn restore_timeline_refuses_to_overwrite_non_empty_timeline() {
    let store = TrunkStore::new(1000);
    push_user(&store, "已有的新条目");
    let before = store.timeline_snapshot();
    let error = store
        .restore_timeline(vec![
            agent_module_management::protocol::TimelineMessage::backend(
                "来自文件".to_string(),
                "local:tui::local_user".to_string(),
                1,
                None,
            ),
        ])
        .expect_err("非空时间线必须拒绝整表覆盖");
    assert!(error.contains("refusing whole-table replace"), "{error}");
    let after = store.timeline_snapshot();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].content, before[0].content, "已有条目不能被覆盖");
}

/// 跨独立 store 的陈旧快照保存必须明确拒绝（不能靠 path_save_lock 排队
/// 让后写的旧快照覆盖新快照）。
#[tokio::test]
async fn independent_store_stale_snapshot_save_is_rejected() {
    let path = seed_session_file("round2-stale", &[("qq:dm:1:1", "种子")]).await;

    let first = TrunkStore::new(1000);
    first.set_persist_path(&path);
    first.load_from_file().await;
    assert!(first.is_loaded());

    let stale = TrunkStore::new(1000);
    stale.set_persist_path(&path);
    stale.load_from_file().await;
    assert!(stale.is_loaded());

    first.append_event(user_event("qq:dm:1:1", "来自第一个 store"));
    first.save_now().await;
    assert!(
        first.last_save_error().is_none(),
        "第一个 store 基于最新快照，保存应成功: {:?}",
        first.last_save_error()
    );

    stale.append_event(user_event("qq:dm:1:1", "来自陈旧 store"));
    stale.save_now().await;
    assert!(
        matches!(
            stale.last_save_error(),
            Some(PersistSaveError::StaleSnapshot { .. })
        ),
        "陈旧快照必须明确拒绝: {:?}",
        stale.last_save_error()
    );
    assert!(stale.is_dirty(), "被拒绝的保存不能清脏位");
    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(disk.contains("来自第一个 store"));
    assert!(!disk.contains("来自陈旧 store"), "旧快照不能覆盖新快照");
    let _ = std::fs::remove_file(&path);
}

/// 同一 store 的磁盘文件被外部写者改掉：保存也要拒绝（指纹不匹配）。
#[tokio::test]
async fn external_file_change_after_load_rejects_save() {
    let path = seed_session_file("round2-external", &[("qq:dm:1:1", "种子")]).await;
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;

    std::fs::write(&path, "外部写者写入的完全不同的内容").unwrap();
    store.append_event(user_event("qq:dm:1:1", "本 store 的新事件"));
    store.save_now().await;
    assert!(matches!(
        store.last_save_error(),
        Some(PersistSaveError::StaleSnapshot { .. })
    ));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "外部写者写入的完全不同的内容"
    );
    let _ = std::fs::remove_file(&path);
}

/// clone 共享指纹基线：clone 写成功后，本体继续写**不应**被误判为陈旧。
#[tokio::test]
async fn clone_shares_origin_so_sequential_saves_are_not_stale() {
    let path = seed_session_file("round2-clone-origin", &[("qq:dm:1:1", "种子")]).await;
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;
    let clone = store.clone();

    clone.append_event(user_event("qq:dm:1:1", "clone 写入"));
    clone.save_now().await;
    assert!(
        clone.last_save_error().is_none(),
        "{:?}",
        clone.last_save_error()
    );

    store.append_event(user_event("qq:dm:1:1", "本体写入"));
    store.save_now().await;
    assert!(
        store.last_save_error().is_none(),
        "{:?}",
        store.last_save_error()
    );

    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(disk.contains("clone 写入"));
    assert!(disk.contains("本体写入"));
    let _ = std::fs::remove_file(&path);
}

/// 全量加载后的重复 `load_from_file` 是幂等空操作，不会重复追加事件。
#[tokio::test]
async fn loaded_store_does_not_reload_or_duplicate_events() {
    let path = seed_session_file("round2-reload", &[("qq:dm:1:1", "种子")]).await;
    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;
    store.append_event(user_event("qq:dm:1:1", "新事件"));
    assert_eq!(store.event_log().len(), 2);

    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.event_log().len(), 2, "不允许重载/重复追加");
    store.save_now().await;
    assert!(store.last_save_error().is_none());
    let _ = std::fs::remove_file(&path);
}

/// 显式恢复出口：必须由调用方给出确切备份路径；不自动命名、不覆盖已有
/// 备份；移走坏档后空 store 可以写一份新档。
#[tokio::test]
async fn explicit_recovery_moves_bad_file_only_to_caller_path() {
    let path = temp_sessions_path("round2-recover");
    let backup = temp_sessions_path("round2-recover-backup");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&backup);
    let corrupt = "{ broken session document";
    std::fs::write(&path, corrupt).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert_eq!(store.load_from_file().await, 0);
    assert_eq!(store.load_stage(), LoadStage::Failed);

    store
        .recover_failed_load(Some(&backup))
        .await
        .expect("clean failed store may be explicitly recovered");
    assert!(!path.exists(), "坏档已按调用方路径移走");
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), corrupt);
    assert_eq!(store.load_stage(), LoadStage::Full);
    assert!(store.load_error().is_none());

    store.append_event(user_event("local:tui::local_user", "恢复后的新事件"));
    store.save_now().await;
    assert!(path.exists(), "恢复后第一次保存必须能写新档");
    assert!(
        store.last_save_error().is_none(),
        "{:?}",
        store.last_save_error()
    );

    let restored = TrunkStore::new(1000);
    restored.set_persist_path(&path);
    restored.load_from_file().await;
    assert_eq!(restored.event_log().len(), 1);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&backup);
}

/// 恢复 API 不能在有新数据时静默丢数据。
#[tokio::test]
async fn explicit_recovery_refuses_non_empty_store() {
    let path = temp_sessions_path("round2-recover-nonempty");
    let backup = temp_sessions_path("round2-recover-nonempty-backup");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&backup);
    std::fs::write(&path, "{ broken").unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;
    store.append_event(user_event("local:tui::local_user", "失败期间的新数据"));

    assert!(store.retry_failed_load().is_err());
    assert!(store.recover_failed_load(Some(&backup)).await.is_err());
    assert!(path.exists(), "拒绝恢复时坏档必须原地不动");
    assert!(!backup.exists(), "拒绝恢复时不能产生备份");
    assert_eq!(store.event_log().len(), 1, "新数据必须保留");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&backup);
}

/// 加载期间新写入的**时间线条目**也不能被文件时间线整表覆盖。
#[tokio::test]
async fn timeline_during_load_is_rejected_not_overwritten() {
    let path = temp_sessions_path("round2-load-timeline");
    let _ = std::fs::remove_file(&path);
    let seed = TrunkStore::new(1000);
    seed.set_persist_path(&path);
    seed.get_or_create(&SessionKey::parse("qq:dm:1:1").unwrap(), "u".into(), None);
    seed.append_event(user_event("qq:dm:1:1", "文件事件"));
    seed.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
        "文件时间线".to_string(),
        "qq:dm:1:1".to_string(),
        1,
        None,
    ));
    seed.save_now().await;
    assert!(path.exists());
    let before = std::fs::read_to_string(&path).unwrap();

    let store = std::sync::Arc::new(TrunkStore::new(1000));
    store.set_persist_path(&path);
    let weak = std::sync::Arc::downgrade(&store);
    *store
        .hooks
        .before_load_commit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        if let Some(store) = weak.upgrade() {
            store.push_timeline(agent_module_management::protocol::TimelineMessage::backend(
                "加载期间的新时间线".to_string(),
                "local:tui::local_user".to_string(),
                2,
                None,
            ));
        }
    }));

    store.ensure_loaded().await;
    assert_eq!(store.load_stage(), LoadStage::Failed);
    assert!(matches!(
        store.load_error(),
        Some(PersistLoadError::ConcurrentWrite { timeline: 1, .. })
    ));
    let timeline = store.timeline_snapshot();
    assert_eq!(timeline.len(), 1, "新时间线不能被整表覆盖");
    assert_eq!(timeline[0].content, "加载期间的新时间线");
    store.save_now().await;
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    let _ = std::fs::remove_file(&path);
}

/// 两个独立 store 同时保存：路径锁 + 指纹必须保证**恰好一个**成功，另一个
/// 明确 StaleSnapshot（不能两个都通过检查后互相覆盖）。
#[tokio::test]
async fn concurrent_independent_saves_leave_one_stale_rejected() {
    let path = seed_session_file("round2-concurrent-stale", &[("qq:dm:1:1", "种子")]).await;

    let first = TrunkStore::new(1000);
    first.set_persist_path(&path);
    first.load_from_file().await;
    let second = TrunkStore::new(1000);
    second.set_persist_path(&path);
    second.load_from_file().await;

    first.append_event(user_event("qq:dm:1:1", "并发 A"));
    second.append_event(user_event("qq:dm:1:1", "并发 B"));
    tokio::join!(first.save_now(), second.save_now());

    let first_stale = matches!(
        first.last_save_error(),
        Some(PersistSaveError::StaleSnapshot { .. })
    );
    let second_stale = matches!(
        second.last_save_error(),
        Some(PersistSaveError::StaleSnapshot { .. })
    );
    assert!(
        first_stale ^ second_stale,
        "必须恰好一个陈旧写者被拒：first={:?}, second={:?}",
        first.last_save_error(),
        second.last_save_error()
    );
    let disk = std::fs::read_to_string(&path).unwrap();
    assert!(disk.contains("并发 A") ^ disk.contains("并发 B"));
    assert!(!(disk.contains("并发 A") && disk.contains("并发 B")));
    let _ = std::fs::remove_file(&path);
}

/// 显式恢复不允许覆盖已存在的备份文件（备份路径由调用方给，也必须安全）。
#[tokio::test]
async fn explicit_recovery_refuses_existing_backup_path() {
    let path = temp_sessions_path("round2-recover-existing");
    let backup = temp_sessions_path("round2-recover-existing-backup");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&backup);
    std::fs::write(&path, "{ broken").unwrap();
    std::fs::write(&backup, "已有备份不能覆盖").unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;
    assert_eq!(store.load_stage(), LoadStage::Failed);

    let error = store
        .recover_failed_load(Some(&backup))
        .await
        .expect_err("已存在的备份路径必须拒绝");
    assert!(error.contains("备份路径已存在"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&backup).unwrap(),
        "已有备份不能覆盖"
    );
    assert!(path.exists(), "拒绝恢复时原坏档仍在原地");
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(&backup);
}

// ── 2026-11 第二轮补充：历史变更代次 vs 加载提交 ────────────────────────
//
// 验收边界：`clear_history` / `clear_session` / `apply_compaction` 与加载
// 提交共用 `commit_barrier`，并推进 `history_epoch`。加载提交在写锁内
// 比对代次——解析期间发生的清空/压缩不能被"安装文件历史"覆盖。
//
// 为什么单靠空 store 检查不够：清空之后 store 恰好是空的，空检查会放行，
// 文件里的旧历史就会把刚清掉的内容装回来。

/// 加载解析期间发生 clear_history：提交必须被拒，store 保持空（清空赢），
/// 原文件既不被加载提交覆盖、也不被失败态 store 写空。
#[tokio::test]
async fn clear_history_during_load_is_not_overwritten_by_file_history() {
    let path = seed_session_file("round2-clear-vs-load", &[("qq:dm:1:1", "文件历史")]).await;
    let before = std::fs::read_to_string(&path).unwrap();

    let store = std::sync::Arc::new(TrunkStore::new(1000));
    store.set_persist_path(&path);
    let weak = std::sync::Arc::downgrade(&store);
    *store
        .hooks
        .before_load_commit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(move || {
        if let Some(store) = weak.upgrade() {
            // 确定性模拟"解析完成 → 提交"窗口里用户点了清空。
            let (events, timeline) = store.clear_history_in_memory();
            assert_eq!(events, 0, "加载尚未提交，清空看到的是空日志");
            assert_eq!(timeline, 0);
        }
    }));

    store.ensure_loaded().await;
    assert_eq!(store.load_stage(), LoadStage::Failed);
    assert!(
        matches!(
            store.load_error(),
            Some(PersistLoadError::ConcurrentWrite {
                events: 0,
                timeline: 0,
                ..
            })
        ),
        "代次变化必须可观察为并发写冲突: {:?}",
        store.load_error()
    );
    assert!(store.event_log().is_empty(), "清空后不能被文件历史装回来");
    assert!(store.timeline_snapshot().is_empty());

    store.save_now().await;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "加载提交和失败态保存都不能改写原文件"
    );
    let _ = std::fs::remove_file(&path);
}

/// 清空/压缩都要推进历史代次（加载提交的比对依据），且各自的工作都在
/// `commit_barrier` 写锁内完成（同步、不跨 await）。
#[tokio::test]
async fn clear_session_and_compaction_advance_history_epoch() {
    let store = TrunkStore::new(1000);
    store.get_or_create(&SessionKey::parse("qq:dm:1:1").unwrap(), "u".into(), None);
    for index in 0..4 {
        store.append_event(user_event("qq:dm:1:1", &format!("事件 {index}")));
    }
    let before_clear_session = store.history_epoch();
    store.clear_session("qq:dm:1:1").await.unwrap();
    assert!(
        store.history_epoch() > before_clear_session,
        "clear_session 必须推进 history_epoch"
    );
    assert!(store.event_log().is_empty());

    for index in 0..4 {
        store.append_event(user_event("qq:dm:1:1", &format!("压缩前 {index}")));
    }
    let before_compaction = store.history_epoch();
    let preview = store.compact_preview(1).expect("preview");
    assert_eq!(preview.groups[0].history_epoch, before_compaction);
    let summary = CompactionSummary::from_group(&preview.groups[0], "前三条压缩成摘要");
    let applied = store
        .apply_compaction(1, &[summary], None)
        .await
        .expect("4 条事件、替换前 3 条应当可以压缩");
    assert_eq!(applied.total_replaced, 3);
    assert!(
        store.history_epoch() > before_compaction,
        "apply_compaction 必须推进 history_epoch"
    );

    let before_clear_history = store.history_epoch();
    store.clear_history().await.unwrap();
    assert!(
        store.history_epoch() > before_clear_history,
        "clear_history 必须推进 history_epoch"
    );
    assert!(store.event_log().is_empty());
}

/// 上层入口的 fail-closed 面：`ensure_loaded_or_err` 在 Failed 负缓存下
/// 必须返回错误（不能装作加载成功去跑 turn），显式重试成功后才 Ok。
#[tokio::test]
async fn ensure_loaded_or_err_reports_failure_until_explicit_retry() {
    let path = temp_sessions_path("round2-ensure-or-err");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, "{ broken").unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    let error = store
        .ensure_loaded_or_err()
        .await
        .expect_err("坏档必须让入口拿到错误，而不是空历史");
    assert!(!error.is_empty(), "错误必须可读");
    assert!(store.is_load_failed());
    assert!(!store.is_loaded());

    // 人工修好文件后，自动路径仍是负缓存（不每轮重读），错误仍在。
    let event = user_event("local:tui::local_user", "修复后的历史");
    write_json_file(&path, &v6_document(vec![event_json(&event)]));
    assert!(store.ensure_loaded_or_err().await.is_err());
    assert!(store.event_log().is_empty(), "负缓存期间不能追加事件");

    store.retry_failed_load().expect("干净空 store 可显式重试");
    store
        .ensure_loaded_or_err()
        .await
        .expect("修复后应加载成功");
    assert!(store.is_loaded());
    assert_eq!(store.event_log().len(), 1);
    let _ = std::fs::remove_file(&path);
}

// ── checked 落盘接口（2026-11 跨组闭环：退休收尾必须知道真正写没写成）──

/// 纯内存 store：没有磁盘目标 = 成功（代次对齐），不能报"永久 dirty"。
#[tokio::test]
async fn save_now_checked_accepts_memory_only_store() {
    let store = TrunkStore::new(1000);
    push_user(&store, "只在内存里的一条");
    assert!(store.is_dirty(), "前置：有未落盘改动");

    store
        .save_now_checked()
        .await
        .expect("memory-only 没有磁盘目标，必须算成功");
    assert!(!store.is_dirty(), "代次要对齐，不能留下永久 dirty");
    assert!(store.last_save_error().is_none());
}

/// 坏档 + 有路径：`save_now_checked` 必须 `Err`（且原文件不被覆盖）。
///
/// 同时钉住"不读 `last_save_error` 判本次结果"：加载失败**不进**那个槽
/// （它不是一次"写失败"，而是一次拒绝写）。只看那个槽会把本次失败误判成
/// 成功——这正是 Strict 退休曾把坏档当"写得成"的原因。
#[tokio::test]
async fn save_now_checked_reports_load_failure_and_keeps_the_corrupt_file() {
    let path = temp_sessions_path("checked-load-failed");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, "{ 坏档").unwrap();
    let before = std::fs::read_to_string(&path).unwrap();

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    assert!(store.ensure_loaded_or_err().await.is_err());
    assert!(
        store.last_save_error().is_none(),
        "前置：加载失败不进 save_error 槽（只看它会误判）"
    );

    let error = store.save_now_checked().await.expect_err("坏档必须报错");
    assert!(
        matches!(error, PersistSaveError::LoadFailed { .. }),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "原文件必须原样保留"
    );
    let _ = std::fs::remove_file(&path);
}

/// 已有档但 body 未加载：无改动 = 没东西要写（Ok）；有未落盘改动 = Err。
#[tokio::test]
async fn save_now_checked_not_loaded_skip_depends_on_dirty() {
    let path = seed_session_file("checked-not-loaded", &[("qq:dm:1:1", "已有历史")]).await;

    let clean = TrunkStore::new(1000);
    clean.set_persist_path(&path);
    clean.ensure_metadata().await;
    assert!(!clean.is_loaded());
    assert!(!clean.is_dirty());
    clean
        .save_now_checked()
        .await
        .expect("没改动 = 没有东西要写，不算失败");

    let dirty = TrunkStore::new(1000);
    dirty.set_persist_path(&path);
    dirty.ensure_metadata().await;
    dirty.mark_dirty();
    assert!(
        matches!(
            dirty.save_now_checked().await,
            Err(PersistSaveError::NotLoaded { .. })
        ),
        "有改动却写不出去，必须报错"
    );
    let _ = std::fs::remove_file(&path);
}

/// rename 失败（父目录不可写）必须 `Err`，且原文件保持不动、dirty 保留。
///
/// 确定性做法：预建 `path.tmp`（可写）与 `path.save-lock`，再把父目录设为
/// 只读——写 tmp 能成功（文件已存在，截断只需文件写权限），rename 需要
/// 目录写权限 → 必然失败。root 无视权限位：探测到就跳过，不制造假失败。
#[cfg(unix)]
#[tokio::test]
async fn save_now_checked_reports_rename_failure_and_keeps_the_original() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "echo-checked-rename-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("sessions.json");

    let seed = TrunkStore::new(1000);
    seed.set_persist_path(&path);
    seed.append_event(user_event("local:tui::local_user", "种子"));
    seed.save_now().await;
    assert!(path.exists(), "前置：种子档写出来");

    let store = TrunkStore::new(1000);
    store.set_persist_path(&path);
    store.load_from_file().await;
    assert!(store.is_loaded());
    store.append_event(user_event("local:tui::local_user", "新的一条"));
    assert!(store.is_dirty());

    // 预建 tmp 与锁文件：只读目录下"打开已有文件"仍允许，rename 不允许。
    std::fs::write(format!("{}.tmp", path.display()), "").unwrap();
    std::fs::write(format!("{}.save-lock", path.display()), "").unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    // root 无视目录权限：探测到就跳过（不把环境差异当成产品失败）。
    let probe = dir.join("probe");
    if std::fs::write(&probe, b"x").is_ok() {
        let _ = std::fs::remove_file(&probe);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let before = std::fs::read_to_string(&path).unwrap();
    let error = store
        .save_now_checked()
        .await
        .expect_err("rename 失败必须报错");
    assert!(matches!(error, PersistSaveError::Io { .. }), "{error:?}");
    assert!(
        error.to_string().contains("rename 失败"),
        "必须是提交阶段失败：{error}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        before,
        "原文件必须原样保留"
    );
    assert!(store.is_dirty(), "没写成就不能清 dirty");

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn scoped_guard_rejects_identical_rebuild_even_after_sibling_clear() {
    for full in [false, true] {
        let dir = ArchiveScratch::new("guard-rebuild");
        let store = TrunkStore::new(100_000);
        store.set_persist_path(dir.path().join("sessions.json"));
        let events: Vec<_> = (1..=5).map(|i| seq_user("a", "same", i)).collect();
        store.import_session_events("a", events.clone());
        let guard = store.compact_lock_scoped(Some("a")).await;
        let preview = store.compact_preview(2).unwrap();
        let plan = CompactionSummary::from_group(&preview.groups[0], "stale");
        let backup = guard.archive_before_summary().await.unwrap();
        store.clear_session("b").await.unwrap();
        // 模拟绕过编排锁的替换；仅指纹校验或沿用先前 B 清理的豁免都会误装。
        if full {
            store.clear_history_in_memory();
        } else {
            store.clear_session_in_memory("a");
        }
        store.import_session_events("a", events.clone());
        assert!(guard.apply(2, &[plan], Some(&backup)).await.is_err());
        assert_eq!(store.event_log(), events);
    }
}

#[tokio::test]
async fn scoped_guard_excludes_sibling_before_archive_and_through_save() {
    use std::future::Future;
    use std::task::{Context, Waker};
    let dir = ArchiveScratch::new("guard-save");
    let store = TrunkStore::new(100_000);
    store.set_persist_path(dir.path().join("sessions.json"));
    for i in 1..=5 {
        store.append_event(seq_user("a", "entry", i));
    }
    store.append_event(ev_user("b", "keep"));
    let guard = store.compact_lock_scoped(Some("a")).await;
    let preview = store.compact_preview(2).unwrap();
    let plans = [CompactionSummary::from_group(&preview.groups[0], "summary")];
    let blocked = || {
        let mut clear = Box::pin(store.clear_session("b"));
        assert!(clear.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
        assert_eq!(store.events_for_session("b").len(), 1);
    };
    blocked();
    let backup = guard.archive_before_summary().await.unwrap();
    let save = store.save_lock.lock().await;
    let mut apply = Box::pin(guard.apply(2, &plans, Some(&backup)));
    assert!(apply.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    assert_eq!(store.events_for_session("a").len(), 3);
    blocked();
    drop(save);
    apply.await.unwrap();
    drop(guard);
    store.clear_session("b").await.unwrap();
}

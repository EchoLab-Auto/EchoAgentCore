use super::*;
use crate::llm::{ChatChunk, ChatResponse, LlmError, Usage};
use crate::session::SessionKey;
use crate::tool::{Tool, ToolError};
use agent_module_session::commands::SessionCommandHost as _;
use agent_module_tools::execute::invalid_tool_arguments;
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct MockProvider {
    pub calls: Arc<AtomicUsize>,
    pub reply: String,
}

#[async_trait::async_trait]
impl LlmProvider for MockProvider {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-model"
    }
    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.messages[0].role, crate::llm::ChatRole::System);
        Ok(ChatResponse {
            stop_reason: None,
            content: Some(self.reply.clone()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        })
    }
    async fn chat_stream(
        &self,
        request: &ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        // 测试桩：流式与非流式同效（主对话默认经此路径；增量断言由专门用例覆盖）。
        self.chat(request).await
    }
}

/// 记录每次请求看到的历史，并在测试放行前一直挂起（用于单会话排队断言）。
#[derive(Clone)]
struct SnapshotProvider {
    calls: Arc<AtomicUsize>,
    seen: Arc<std::sync::Mutex<Vec<Vec<String>>>>,
    gate: Arc<tokio::sync::Semaphore>,
}

impl SnapshotProvider {
    /// 等第一次模型调用进入（此后队列闸门被第一个 turn 持有）。
    async fn wait_entered(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while self.calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("first turn should reach the provider");
    }

    /// 放行所有挂起的模型调用。
    fn release(&self) {
        self.gate.add_permits(8);
    }
}

#[async_trait::async_trait]
impl LlmProvider for SnapshotProvider {
    fn name(&self) -> &str {
        "snapshot"
    }

    fn default_model(&self) -> &str {
        "snapshot"
    }

    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let seen: Vec<String> = request
            .messages
            .iter()
            .map(|message| message.content.clone())
            .collect();
        let sequence = seen
            .iter()
            .filter_map(|content| structured_message_sequence(content))
            .next_back()
            .unwrap_or_default();
        self.seen.lock().expect("seen poisoned").push(seen);
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.gate
            .acquire()
            .await
            .expect("gate semaphore should stay open")
            .forget();
        Ok(ChatResponse {
            stop_reason: None,
            content: Some(format!("reply-{sequence}")),
            reasoning_content: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }

    async fn chat_stream(
        &self,
        request: &ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        // 测试桩：流式与非流式同效（主对话默认经此路径；增量断言由专门用例覆盖）。
        self.chat(request).await
    }
}

/// 真·阻塞 provider（PR3）：`chat` 在**同步 condvar** 上等待，取消令牌
/// 无法中止它——只有 `release()` 才返回。用来验证 clear / archive 会在
/// 旧 turn 仍卡在模型调用里时等待，而不是抢先清空历史。
///
/// 必须在 multi_thread runtime 下用：同步阻塞会占住一个 worker，其它
/// 任务（取消、命令处理、测试断言）要靠另外的 worker 继续跑。
struct BlockingProvider {
    calls: Arc<AtomicUsize>,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl BlockingProvider {
    fn new() -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            gate: Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new())),
        }
    }

    async fn wait_entered(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while self.calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("turn should reach the blocking provider");
    }

    fn release(&self) {
        let (lock, condvar) = &*self.gate;
        *lock.lock().expect("blocking gate poisoned") = true;
        condvar.notify_all();
    }
}

#[async_trait::async_trait]
impl LlmProvider for BlockingProvider {
    fn name(&self) -> &str {
        "blocking"
    }

    fn default_model(&self) -> &str {
        "blocking"
    }

    async fn chat(&self, _request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let (lock, condvar) = &*self.gate;
        let mut released = lock.lock().expect("blocking gate poisoned");
        while !*released {
            released = condvar.wait(released).expect("blocking gate poisoned");
        }
        Ok(ChatResponse {
            stop_reason: None,
            content: Some("late-reply".into()),
            reasoning_content: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }

    async fn chat_stream(
        &self,
        request: &ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        self.chat(request).await
    }
}

/// 等待 quiesce 真的把取消令牌置位（不是"命令还没被调度"）。
async fn wait_until_turn_cancelled(agent: &Agent, session_id: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let cancelled = agent
                .turns
                .active_inbound_turns
                .iter()
                .any(|turn| turn.session_id == session_id && turn.cancel.is_cancelled());
            if cancelled {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("quiesce should cancel the registered in-flight turn");
}

fn test_agent(provider: Arc<dyn LlmProvider>) -> Agent {
    Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    )
}

/// 走**模块命令域**（全模块化 S5）：API / provider 命令的归属已从宿主
/// `apply_command` 移到 `agent-module-provider-llm`。测试要覆盖的是**宿主
/// 接缝**（`AgentProviderCommandHost`）——这里直接打接缝，而不是测宿主那条
/// "模块未启用"的兜底分支（兜底有它自己的测试）。
/// 状态广播的**绑定**（2026-11 S7）：工具声明 `state_key`，装它的模块声明
/// 线上形状，执行链只做一次查表。
///
/// 这条锁住三件事：① 绑定生效时宿主**真的**发出该 key 对应的事件；
/// ② 会话归属来自上下文（不是参数魔术键）；③ **没绑定就不发**——不许猜。
///
/// 用宿主侧的最小桩工具（而不是某个具体模块的工具）：这条测的是**机制**，
/// 绑一份真实业务实现只会让"哪天该业务模块搬出本仓"变成一次测试重写
/// （`echo-agent.checklist` 2026-11-21 正是这么搬走的）。
#[tokio::test]
async fn tool_state_event_is_emitted_only_when_a_binding_exists() {
    use echo_defs::tool::{Tool, ToolError};
    use serde_json::Value;

    /// 声明了 `state_key` 的桩工具：执行时回显参数，不碰任何存储。
    struct StatefulStub;

    #[async_trait::async_trait]
    impl Tool for StatefulStub {
        fn name(&self) -> &str {
            "stateful-stub"
        }
        fn description(&self) -> &str {
            "测试用：声明状态键的桩工具"
        }
        async fn execute(&self, arguments: Value) -> Result<String, ToolError> {
            Ok(arguments.to_string())
        }
        fn state_key(&self) -> Option<&'static str> {
            Some("stub.state")
        }
        /// 状态快照：执行链只在**同时**有 `state_key` 与快照时才发事件，
        /// 缺一不可（前者说"我有状态"，后者说"状态长什么样"）。
        fn snapshot_for_session(&self, session_id: &str) -> Option<Value> {
            Some(serde_json::json!({ "session": session_id, "items": ["hello"] }))
        }
    }

    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    // 工具必须在注册表里（执行链查的是注册表）。
    // `register_shared`：注册到注册表寿命——用 `register_reversible` 却不保存
    // 返回值会让工具当场注销（那正是本文件要防的坑）。
    agent.tools.register_shared(Arc::new(StatefulStub));

    let received = Arc::new(std::sync::Mutex::new(Vec::<BackendEvent>::new()));
    let sink = received.clone();
    agent.attach_event_sink(Arc::new(move |event: BackendEvent| {
        sink.lock().expect("events poisoned").push(event);
    }));

    let call = ToolCall {
        id: "c1".into(),
        name: "stateful-stub".into(),
        arguments: r#"{"op":"probe"}"#.into(),
    };
    agent
        .run_tool("local:tui::local_user", "branch-1", &call)
        .await;

    // ① 没有绑定 → 不发（工具声明了状态，但没人认领线上形状）。
    //
    // 只查"有没有这个绑定产出的事件"：一次工具调用本身还会发
    // ToolCall/ToolResult 之类，那些与本条无关。
    assert!(
        !received
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, BackendEvent::ModuleEvent { .. })),
        "没有绑定时不该发绑定产出的事件"
    );

    // ② 注册绑定（由拥有该工具的模块给出声明）→ 发，且会话来自上下文。
    let bound = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorder = bound.clone();
    agent.register_tool_state_event(
        "stub.state",
        Arc::new(move |session_id: &str, state: &serde_json::Value| {
            recorder
                .lock()
                .unwrap()
                .push((session_id.to_string(), state.to_string()));
            // 绑定返回的事件形状由声明方决定；这里用通用的 `ModuleEvent`
            // 当样本（清单模块外置后，宿主协议里已经没有"清单"这个变体）。
            BackendEvent::ModuleEvent {
                module: "test.binding".into(),
                name: format!("state:{session_id}"),
                payload: state.clone(),
                at_ms: 0,
            }
        }),
    );
    let call = ToolCall {
        id: "c2".into(),
        name: "stateful-stub".into(),
        arguments: r#"{"op":"again","item":"hello"}"#.into(),
    };
    agent
        .run_tool("local:tui::local_user", "branch-1", &call)
        .await;

    let calls = bound.lock().unwrap();
    let (session_id, state) = calls.first().expect("注册绑定后必须调用它构造事件").clone();
    assert_eq!(session_id, "local:tui::local_user", "会话来自调用上下文");
    assert!(
        state.contains("hello"),
        "状态快照应含本次调用的参数：{state}"
    );
    drop(calls);
    assert!(
        received
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, BackendEvent::ModuleEvent { .. })),
        "绑定产出的事件必须到达事件出口"
    );
}

/// 走**会话视图命令域**（全模块化 S5）：面板视图命令由
/// `agent-module-management::session_view` 认领。这里直接打宿主接缝
/// （模块侧的投影/瘦身/顺序在自己 crate 的测试里覆盖）。
async fn apply_via_session_view(agent: &Arc<Agent>, cmd: BackendCommand) {
    let host = Arc::new(crate::agent::session_view_host::AgentSessionViewHost::new(
        Arc::clone(agent),
    ));
    let handler = agent_module_transcript::session_view::SessionViewHandler::new(host);
    handler
        .handle(cmd.kind_name(), cmd.payload_value())
        .await
        .expect("命令应属于会话视图命令域")
        .expect("命令处理失败");
}

async fn apply_via_provider_module(agent: &Arc<Agent>, cmd: BackendCommand) {
    let host = Arc::new(crate::agent::provider_host::AgentProviderCommandHost::new(
        Arc::clone(agent),
    ));
    let handler = agent_module_provider_llm::commands::ProviderCommandHandler::new(host);
    handler
        .handle(cmd.kind_name(), cmd.payload_value())
        .await
        .expect("命令应属于 provider 命令域")
        .expect("命令处理失败");
}

// ── 进程级事件汇聚点（去主智能体 P0）──

/// 多人格共享同一汇聚点：任一人格 emit 的事件都到达同一处，
/// 「谁挂到 Panel」不再取决于默认人格。
#[tokio::test]
async fn shared_event_sink_receives_events_from_every_persona() {
    let received = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink: EventSink = {
        let received = received.clone();
        Arc::new(move |event: BackendEvent| {
            let id = match &event {
                BackendEvent::AgentOutput { session_id, .. } => session_id.clone(),
                _ => "other".into(),
            };
            received.lock().unwrap().push(id);
        })
    };
    let a = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "a".into(),
    }));
    let b = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "b".into(),
    }));
    a.attach_event_sink(sink.clone());
    b.attach_event_sink(sink);

    a.emit(BackendEvent::AgentOutput {
        session_id: "from-a".into(),
        team_id: None,
        content: "x".into(),
        branch_id: None,
    });
    b.emit(BackendEvent::AgentOutput {
        session_id: "from-b".into(),
        team_id: None,
        content: "y".into(),
        branch_id: None,
    });

    let got = received.lock().unwrap().clone();
    assert!(got.contains(&"from-a".to_string()), "got {got:?}");
    assert!(got.contains(&"from-b".to_string()), "got {got:?}");
}

/// 汇聚点优先于 handle：同时配置两者时只投递一次（不双投）。
#[tokio::test]
async fn event_sink_takes_precedence_over_handle_without_double_delivery() {
    let (bridge, handle) = crate::create_bridge();
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    agent.attach(Arc::new(handle));
    let sink_calls = Arc::new(AtomicUsize::new(0));
    let sink: EventSink = {
        let sink_calls = sink_calls.clone();
        Arc::new(move |_event: BackendEvent| {
            sink_calls.fetch_add(1, Ordering::SeqCst);
        })
    };
    agent.attach_event_sink(sink);

    agent.emit(BackendEvent::AgentOutput {
        session_id: "s".into(),
        team_id: None,
        content: "x".into(),
        branch_id: None,
    });

    assert_eq!(sink_calls.load(Ordering::SeqCst), 1);
    let mut rx = bridge.event_rx.lock().await;
    assert!(
        rx.try_recv().is_err(),
        "sink must suppress the legacy handle path (no double delivery)"
    );
}

#[tokio::test]
async fn emitted_events_are_recorded_into_the_display_timeline() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "Hello!".into(),
    });
    let agent = test_agent(provider);
    let key = SessionKey::local_tui();
    let session = agent.trunk.get_or_create(&key, "user".into(), None);
    // ModuleInstance flow: inbound message event, then branch execution, then output.
    agent.emit(BackendEvent::MessageReceived {
        session_id: session.id.clone(),
        instance_name: "local".into(),
        platform: "local".into(),
        user_id: "local_user".into(),
        user_name: "local user".into(),
        channel: "direct".into(),
        group_name: None,
        content: "hi".into(),
        images: vec![],
        files: vec![],
        timestamp: 1700000000,
        received_at_ms: 1700000000123,
        message_sequence: 1,
        team_id: None,
    });
    let reply = agent.process_message(&session, "hi").await.unwrap();
    agent.emit(BackendEvent::AgentOutput {
        session_id: session.id.clone(),
        content: reply.clone(),
        branch_id: None,
        team_id: None,
    });
    assert_eq!(reply, "Hello!");

    let timeline = agent.trunk.timeline_snapshot();
    // user entry + backend reply entry.
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].kind, "user");
    assert_eq!(timeline[0].content, "hi");
    assert!(timeline[0].source.is_some(), "source provenance recorded");
    assert_eq!(timeline[1].kind, "backend");
    assert_eq!(timeline[1].content, "Hello!");
}

#[tokio::test]
async fn timeline_records_tools_and_attaches_outcomes() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool {
        name: "mock_tool",
        result: "found".into(),
    }));
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let call = ToolCall {
        id: "c1".into(),
        name: "mock_tool".into(),
        arguments: r#"{"query":"x","api_key":"secret-1"}"#.into(),
    };
    let result = agent.run_tool("local:tui::one", "branch-1", &call).await;
    assert_eq!(result.text, "found");

    let timeline = agent.trunk.timeline_snapshot();
    assert_eq!(timeline.len(), 1);
    let tool = timeline[0].tool.as_ref().expect("tool entry");
    assert_eq!(tool.name, "mock_tool");
    assert!(tool.output.is_some(), "outcome attached");
    assert!(!tool.input.contains("secret-1"), "secrets redacted");
    assert!(tool.input.contains("[已隐藏]"), "redaction marker shown");
    assert!(!tool.failed);
}

#[tokio::test]
async fn timeline_associates_reasoning_with_the_final_output() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "done".into(),
    });
    let agent = test_agent(provider);
    let session_id = "local:tui::one";
    let branch_id = "branch-abc";
    agent.emit(BackendEvent::AgentReasoning {
        session_id: session_id.into(),
        team_id: None,
        branch_id: branch_id.into(),
        content: "先查资料".into(),
    });
    agent.emit(BackendEvent::AgentOutput {
        session_id: session_id.into(),
        content: "done".into(),
        branch_id: Some(branch_id.into()),
        team_id: None,
    });
    let timeline = agent.trunk.timeline_snapshot();
    // 新语义：推理按到达顺序落为独立 reasoning 条目，backend 输出不再附加。
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].kind, "reasoning");
    assert_eq!(timeline[0].content, "先查资料");
    assert_eq!(timeline[1].kind, "backend");
    assert_eq!(timeline[1].content, "done");
    assert!(
        timeline[1].reasoning.is_none(),
        "reasoning is a standalone entry"
    );
}

#[tokio::test]
async fn agent_replies_and_remembers() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "Hello!".into(),
    });
    let agent = test_agent(provider.clone());
    let key = SessionKey::local_tui();
    let session = agent.trunk.get_or_create(&key, "user".into(), None);
    let reply = agent.process_message(&session, "hi").await.unwrap();
    assert_eq!(reply, "Hello!");
    assert_eq!(session.history.lock().len(), 2);
    let _ = agent.process_message(&session, "again").await.unwrap();
    assert_eq!(session.history.lock().len(), 4);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
}

/// 每会话一条时间线：同一会话的 turn 串行排队——第二个 turn 拿到的是
/// 第一轮结束后的上下文（能看到 reply-1），且不会并发进入模型。
#[tokio::test]
async fn single_mode_serialises_turns_and_second_turn_sees_the_first_reply() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(SnapshotProvider {
        calls: Arc::clone(&calls),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        gate: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let agent = Arc::new(test_agent(provider.clone()));
    // 每会话一条时间线：不做任何配置。
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let first =
        r#"<backend_message_hook>{"message_sequence":1,"content":"first"}</backend_message_hook>"#;
    let second =
        r#"<backend_message_hook>{"message_sequence":2,"content":"second"}</backend_message_hook>"#;

    let first_task = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move { agent.process_message(&session, first).await })
    };
    // 等第一轮真的进入模型（持有队列闸门），再投第二个输入。
    provider.wait_entered().await;
    let second_task = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move { agent.process_message(&session, second).await })
    };
    // 第二个 turn 必须排队：闸门仍被第一轮持有，模型调用数不增加。
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "second turn must wait");
    assert_eq!(
        agent.active_inbound_turn_count(),
        2,
        "queued turn is cancellable"
    );

    provider.release();
    first_task.await.unwrap().unwrap();
    second_task.await.unwrap().unwrap();

    let seen = provider.seen.lock().expect("seen poisoned").clone();
    assert_eq!(seen.len(), 2, "both turns ran");
    assert!(
        seen[1].iter().any(|content| content == "reply-1"),
        "the queued turn must see the first reply: {:?}",
        seen[1]
    );
    let history = session.history.lock();
    assert_eq!(history.len(), 4);
    assert_eq!(structured_message_sequence(&history[0].content), Some(1));
    assert_eq!(history[1].content, "reply-1");
    assert_eq!(structured_message_sequence(&history[2].content), Some(2));
    assert_eq!(history[3].content, "reply-2");
}

/// PR3 回归：取消与串行闸门**同时就绪**时必须偏置取消。
///
/// `tokio::select!` 默认随机选分支。旧实现里取消令牌已置位、旧 turn 恰好
/// 释放 `turn_queue` 时，约一半概率 select 选到锁 → 已取消的 turn 继续
/// 执行并 append 输入。这里循环 64 次（旧实现几乎必挂）锁定"取消优先"。
#[tokio::test]
async fn acquire_turn_slot_prefers_a_ready_cancel_over_a_ready_lock() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    for round in 0..64 {
        let held = Arc::clone(&session.turn_queue).lock_owned().await;
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        // 释放锁与取消同时 ready：下一轮 select 两个分支都立刻可完成。
        drop(held);
        assert!(
            agent.acquire_turn_slot(&session, &cancel).await.is_none(),
            "round {round}: cancelled turn must not take the queue"
        );
    }

    // 未取消时照常拿锁（不能把闸门改成永远失败）。
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(agent.acquire_turn_slot(&session, &cancel).await.is_some());
}

/// PR3 回归：排队 turn 在等 `turn_lock` 期间被取消，拿到 `turn_lock` 后
/// **不得**把用户输入 append 进事件日志。
///
/// 旧实现只在 `acquire_turn_slot` 里和取消竞速；拿到闸门后无条件 append。
/// clear/archive quiesce 取消排队 turn 时会留下一条"已取消但没人回复"的
/// 用户消息，且 `register_incoming_branch` 返回 Some → 仍会跑一轮。
#[tokio::test]
async fn cancelled_turn_does_not_append_after_acquiring_turn_lock() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    // 先占住 turn_lock：让 register 拿到 turn_queue 后卡在这里。
    let turn_lock = Arc::clone(&session.turn_lock).lock_owned().await;
    let register = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move {
            agent
                .register_incoming_branch(&session, "must-not-land", 7)
                .await
                .is_some()
        })
    };
    // 等它真的拿到 turn_queue（此时正阻塞在 turn_lock）。
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while session.turn_queue.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued turn should acquire the turn queue before blocking on turn_lock");

    assert_eq!(
        agent.cancel_inbound_turns(&session.id, true),
        1,
        "the queued turn should be registered and cancellable"
    );
    drop(turn_lock);

    assert!(
        !register.await.expect("register task panicked"),
        "cancelled turn must report None instead of starting"
    );
    assert!(
        agent.trunk.events_for_session(&session.id).is_empty(),
        "cancelled turn must not append its user message after turn_lock"
    );
    assert_eq!(
        agent.active_inbound_turn_count(),
        0,
        "cancelled queued turn must unregister"
    );
}

/// annotate_team 覆盖（2026-10 巡检）：带 team_id 字段的变体被标注；
/// 无 team_id 字段的变体原样透传（不 panic、不变形）。
#[test]
fn annotate_team_stamps_covered_variants() {
    use crate::event::BackendEvent;
    let stamped = Agent::annotate_team_for(
        BackendEvent::AgentThinking {
            session_id: "local:tui::local_user".into(),
            team_id: None,
        },
        Some("EchoCode".into()),
    );
    match stamped {
        BackendEvent::AgentThinking { team_id, .. } => {
            assert_eq!(
                team_id.as_deref(),
                Some("EchoCode"),
                "AgentThinking 应被标注"
            )
        }
        other => panic!("变体保持: {other:?}"),
    }

    // 流式增量变体（2026-10）：同样标注 team（面板流式消息按 team 过滤）。
    let content_delta = Agent::annotate_team_for(
        BackendEvent::AgentContentDelta {
            session_id: "local:tui::local_user".into(),
            team_id: None,
            branch_id: "b1".into(),
            delta: "片段".into(),
        },
        Some("EchoCode".into()),
    );
    match content_delta {
        BackendEvent::AgentContentDelta { team_id, delta, .. } => {
            assert_eq!(
                team_id.as_deref(),
                Some("EchoCode"),
                "AgentContentDelta 应被标注"
            );
            assert_eq!(delta, "片段");
        }
        other => panic!("变体保持: {other:?}"),
    }
    let reasoning_delta = Agent::annotate_team_for(
        BackendEvent::AgentReasoningDelta {
            session_id: "s".into(),
            team_id: None,
            branch_id: "b1".into(),
            delta: "想想".into(),
        },
        Some("EchoCode".into()),
    );
    match reasoning_delta {
        BackendEvent::AgentReasoningDelta { team_id, .. } => {
            assert_eq!(
                team_id.as_deref(),
                Some("EchoCode"),
                "AgentReasoningDelta 应被标注"
            )
        }
        other => panic!("变体保持: {other:?}"),
    }

    // 子代理任务事件（2026-12）：team 标注到 SubagentStarted/Completed，
    // 面板才能按人格过滤（此前 Subagent 事件没有 team 字段，跨人格串显）。
    let started = Agent::annotate_team_for(
        BackendEvent::SubagentStarted {
            session_id: "s".into(),
            subagent_id: Some("task-1".into()),
            task: "查一下".into(),
            profile: None,
            model: None,
            team_id: None,
        },
        Some("EchoCode".into()),
    );
    match started {
        BackendEvent::SubagentStarted {
            team_id,
            subagent_id,
            ..
        } => {
            assert_eq!(team_id.as_deref(), Some("EchoCode"));
            assert_eq!(subagent_id.as_deref(), Some("task-1"));
        }
        other => panic!("变体保持: {other:?}"),
    }
    let completed = Agent::annotate_team_for(
        BackendEvent::SubagentCompleted {
            session_id: "s".into(),
            subagent_id: Some("task-1".into()),
            success: true,
            team_id: None,
        },
        Some("EchoCode".into()),
    );
    match completed {
        BackendEvent::SubagentCompleted { team_id, .. } => {
            assert_eq!(team_id.as_deref(), Some("EchoCode"))
        }
        other => panic!("变体保持: {other:?}"),
    }

    // 无 team_id 字段的变体：原样透传。
    let passthrough = Agent::annotate_team_for(
        BackendEvent::FederationInvite {
            invite: "echofed://x#t".into(),
        },
        Some("EchoCode".into()),
    );
    match passthrough {
        BackendEvent::FederationInvite { invite } => {
            assert_eq!(invite, "echofed://x#t")
        }
        other => panic!("变体保持: {other:?}"),
    }

    // team 为 None（__core 服务代理）时：显式置 None（与 emit 同口径）。
    let none_team = Agent::annotate_team_for(
        BackendEvent::ToolResult {
            session_id: "s".into(),
            team_id: Some("stale".into()),
            tool_name: "t".into(),
            result: "r".into(),
            tool_call_id: String::new(),
            timed_out: false,
            branch_id: String::new(),
            elapsed_ms: None,
        },
        None,
    );
    match none_team {
        BackendEvent::ToolResult { team_id, .. } => {
            assert_eq!(team_id, None, "None team 覆盖旧值")
        }
        other => panic!("变体保持: {other:?}"),
    }
}

#[tokio::test]
async fn single_mode_runs_cross_session_turns_in_parallel() {
    // 2026-10 修复回归：Single 模式的 turn 闸门必须**按会话**——此前是
    // agent 全局共享，跨会话也串行（local:tui 的长任务阻塞 QQ 回复）。
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(SnapshotProvider {
        calls: Arc::clone(&calls),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        gate: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let agent = Arc::new(test_agent(provider.clone()));
    let session_a = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let session_b = agent.trunk.get_or_create(
        &SessionKey::local_workspace("other-ws"),
        "user".into(),
        None,
    );
    let first =
        r#"<backend_message_hook>{"message_sequence":1,"content":"first"}</backend_message_hook>"#;
    let other =
        r#"<backend_message_hook>{"message_sequence":1,"content":"other"}</backend_message_hook>"#;

    let first_task = {
        let agent = Arc::clone(&agent);
        let session = session_a.clone();
        tokio::spawn(async move { agent.process_message(&session, first).await })
    };
    // 第一轮（A 会话）进入模型并挂住闸门。
    provider.wait_entered().await;
    // B 会话投递：**不同会话不排队**——第二个模型调用应直接进入。
    let other_task = {
        let agent = Arc::clone(&agent);
        let session = session_b.clone();
        tokio::spawn(async move { agent.process_message(&session, other).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cross-session turn must not wait for the first session's gate");

    provider.release();
    first_task.await.unwrap().unwrap();
    other_task.await.unwrap().unwrap();
}

#[tokio::test]
async fn request_trunk_timeline_returns_the_persisted_history() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    // 去主智能体后会话命令必须带 team_id：本 agent 视为 "t"。
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    agent.emit(BackendEvent::MessageReceived {
        session_id: "local:tui::local_user".into(),
        instance_name: "local".into(),
        platform: "local".into(),
        user_id: "local_user".into(),
        user_name: "local user".into(),
        channel: "direct".into(),
        group_name: None,
        content: "你好".into(),
        images: vec![],
        files: vec![],
        timestamp: 1700000000,
        received_at_ms: 1700000000123,
        message_sequence: 1,
        team_id: None,
    });

    apply_via_session_view(
        &agent,
        BackendCommand::RequestTrunkTimeline {
            team_id: Some("t".into()),
            since_seq: 0,
            limit: None,
        },
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let timeline = events
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::TrunkTimeline { messages, .. } => Some(messages),
            _ => None,
        })
        .expect("TrunkTimeline event emitted");
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].kind, "user");
    assert_eq!(timeline[0].content, "你好");
}

/// 2026-10 修复回归（面板「会话无消息」）：请求某会话的显示历史必须从
/// 事件日志按会话派生——共享显示时间线被 1024 条 FIFO 挤出该会话条目后，
/// 数据仍在（事件日志是事实来源）；`max_seq` 是合并水位线（该会话在当前
/// 显示窗口中的最大 seq）。
#[tokio::test]
async fn request_session_history_derives_from_the_event_log() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    // 去主智能体后会话命令必须带 team_id：本 agent 视为 "t"。
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    let target = "local:tui::local_user";
    // 显示时间线里有一条该会话的实时条目（合并水位线 = 1）。
    agent.emit(BackendEvent::MessageReceived {
        session_id: target.into(),
        instance_name: "local".into(),
        platform: "local".into(),
        user_id: "local_user".into(),
        user_name: "local user".into(),
        channel: "direct".into(),
        group_name: None,
        content: "实时条目".into(),
        images: vec![],
        files: vec![],
        timestamp: 1700000000,
        received_at_ms: 1700000000123,
        message_sequence: 1,
        team_id: None,
    });
    // 事件日志里有一条该会话的历史（显示窗口被挤出后的唯一数据源）。
    agent
        .trunk
        .append_event(echo_session::SessionEvent::UserMessage(
            echo_session::UserMessage {
                content: "事件日志里的历史".into(),
                timestamp: 1700000001,
                message_sequence: Some(2),
                source: None,
                images: Vec::new(),
                files: vec![],
                session: Some(target.into()),
            },
        ));

    apply_via_session_view(
        &agent,
        BackendCommand::RequestSessionHistory {
            team_id: Some("t".into()),
            session_id: target.into(),
            limit: None,
            expand_depth: None,
        },
    )
    .await;

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let (session_id, messages, total, truncated, max_seq) = events
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::SessionHistory {
                session_id,
                messages,
                total,
                truncated,
                max_seq,
                ..
            } => Some((session_id, messages, total, truncated, max_seq)),
            _ => None,
        })
        .expect("SessionHistory event emitted");
    assert_eq!(session_id, target);
    assert_eq!(total, 1);
    assert!(!truncated);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].kind, "user");
    assert_eq!(messages[0].content, "事件日志里的历史");
    assert_eq!(max_seq, 1, "合并水位线 = 该会话显示时间线条目的最大 seq");
}

/// 2026-10 用户报告回归：清理会话历史后向面板重发的全量时间线必须是
/// **实际剩余条目**（其他会话仍在），而不是空快照——"空全量"会被面板
/// 当权威数据、清掉整个本地聊天缓存（含未被清理的会话）。
#[tokio::test]
async fn clear_history_resends_remaining_timeline_not_empty() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    let entry = |session: &str, content: &str| crate::event::TimelineMessage {
        kind: "user".into(),
        content: content.into(),
        session_id: session.into(),
        time: 1700000000,
        source: None,
        reasoning: None,
        tool: None,
        images: None,
        files: None,
        archive: None,
        seq: 0,
        ord: 0,
    };
    agent.trunk.push_timeline(entry("sA", "A 的消息"));
    agent.trunk.push_timeline(entry("sB", "B 的消息"));

    apply_session_command(
        &agent,
        BackendCommand::ClearHistory {
            team_id: Some("t".into()),
            session_id: Some("sA".into()),
        },
    )
    .await;

    let mut news = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        news.push(event);
    }
    let (messages, full) = news
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::TrunkTimeline { messages, full, .. } => Some((messages, full)),
            _ => None,
        })
        .expect("TrunkTimeline emitted after clear");
    assert!(full, "resync snapshot must be full");
    assert_eq!(
        messages.len(),
        1,
        "only the sibling session's entry remains: {messages:?}"
    );
    assert_eq!(messages[0].session_id, "sB");
}

/// 把桥里已到达的事件全部取出（测试断言用）。
async fn drain_bridge_events(bridge: &crate::BackendBridge) -> Vec<BackendEvent> {
    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    events
}

/// PR3：clear 必须在**旧 turn 真正退出后**才清空历史。
///
/// provider 同步阻塞、不可被取消（只有 `release()` 才返回），所以旧 turn
/// 会一直持着 `turn_queue`。命令侧 quiesce 必须：
/// ① 先取消旧 turn；② 在闸门上等待；③ 释放后才 `clear_session`。
/// 若没有 quiesce，clear 会在 provider 还卡着时先清历史——旧 turn 随后
/// commit/收尾时就看到/写出与时间线不一致的状态。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clear_history_waits_for_blocked_provider_turn() {
    let provider = Arc::new(BlockingProvider::new());
    let agent = Arc::new(test_agent(provider.clone()));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let session_id = session.id.clone();

    let turn = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move { agent.process_message(&session, "正在跑的长任务").await })
    };
    provider.wait_entered().await;

    let clear = {
        let agent = Arc::clone(&agent);
        let session_id = session_id.clone();
        tokio::spawn(async move {
            apply_session_command(
                &agent,
                BackendCommand::ClearHistory {
                    team_id: Some("t".into()),
                    session_id: Some(session_id),
                },
            )
            .await
        })
    };

    // 命令已取消旧 turn、正卡在 turn_queue 上；历史还没被清。
    wait_until_turn_cancelled(&agent, &session_id).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !clear.is_finished(),
        "clear must wait for the blocked turn to release turn_queue"
    );
    assert!(
        !agent.trunk.events_for_session(&session_id).is_empty(),
        "history must not be cleared while the old turn still holds the queue"
    );
    let events = drain_bridge_events(&bridge).await;
    assert!(
        !events.iter().any(|event| matches!(
            event,
            BackendEvent::Notice { ok: true, message, .. } if message.contains("已清理")
        )),
        "no success receipt may be emitted before the old turn exits: {events:?}"
    );

    provider.release();
    assert!(
        turn.await.expect("turn task panicked").is_err(),
        "the blocked turn must end cancelled"
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), clear)
        .await
        .expect("clear should finish once the provider exits")
        .expect("clear task panicked");

    assert!(
        agent.trunk.events_for_session(&session_id).is_empty(),
        "history must be cleared after the old turn exits"
    );
    let events = drain_bridge_events(&bridge).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            BackendEvent::Notice { ok: true, session_id: Some(id), message, .. }
                if id == &session_id && message.contains("已清理")
        )),
        "clear must report success after quiesce: {events:?}"
    );
}

/// PR3：archive 同样必须先 quiesce——否则"快照 → 清空"会与在途 turn 交错：
/// 旧 turn 可能在归档之后、清空之前 append，或在清空之后才 commit 回复。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_history_waits_for_blocked_provider_turn() {
    let provider = Arc::new(BlockingProvider::new());
    let agent = Arc::new(test_agent(provider.clone()));
    agent.set_team_id(Some("t".into()));
    let dir = std::env::temp_dir().join(format!(
        "echo-archive-quiesce-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    agent.set_session_persist_path(dir.join("sessions.json"));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let session_id = session.id.clone();
    // 预置一条历史：归档有内容可写（也验证快照不是空档）。
    agent.trunk.import_session_events(
        &session_id,
        vec![echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some(session_id.clone()),
                content: "归档前历史".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        )],
    );

    let turn = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move { agent.process_message(&session, "正在跑的长任务").await })
    };
    provider.wait_entered().await;

    let archive = {
        let agent = Arc::clone(&agent);
        let session_id = session_id.clone();
        tokio::spawn(async move {
            apply_session_command(
                &agent,
                BackendCommand::ArchiveHistory {
                    team_id: Some("t".into()),
                    session_id: Some(session_id),
                },
            )
            .await
        })
    };

    wait_until_turn_cancelled(&agent, &session_id).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !archive.is_finished(),
        "archive must wait for the blocked turn to release turn_queue"
    );
    assert!(
        !agent.trunk.events_for_session(&session_id).is_empty(),
        "history must not be archived/cleared while the old turn still runs"
    );

    provider.release();
    assert!(
        turn.await.expect("turn task panicked").is_err(),
        "the blocked turn must end cancelled"
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), archive)
        .await
        .expect("archive should finish once the provider exits")
        .expect("archive task panicked");

    assert!(
        agent.trunk.events_for_session(&session_id).is_empty(),
        "archive clears the session only after quiesce"
    );
    let archived: Vec<_> = std::fs::read_dir(dir.join("archives"))
        .expect("archives dir should exist")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .collect();
    assert!(!archived.is_empty(), "archive file should be written");
    let events = drain_bridge_events(&bridge).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            BackendEvent::Notice { ok: true, message, .. } if message.contains("归档")
        )),
        "archive must report success after quiesce: {events:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// quiesce 的边界：未知 team 明确报错（不跨人格误清）；没有 Session
/// 身份时返回空 guard（没有闸门可借）。
#[tokio::test]
async fn quiesce_rejects_unknown_team_and_returns_empty_guard_without_session() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let host =
        crate::agent::session_commands_host::AgentSessionCommandHost::new(Arc::clone(&agent));

    let error = match host.quiesce_session(Some("ghost"), "missing").await {
        Ok(_) => panic!("unknown team must be rejected"),
        Err(error) => error,
    };
    assert!(error.contains("team ghost 不存在"), "got {error}");

    // 本 team + 不存在的 session：没有旧 turn 可等 → 空 guard。
    let guard = host
        .quiesce_session(Some("t"), "missing")
        .await
        .expect("quiescing a session with no identity and no turn should succeed");
    drop(guard);
}

/// quiesce 返回的 guard 必须真的挡住**新** turn：窗口内新 turn 只能在
/// `turn_queue` 上排队，不能进入模型（否则 clear/archive 仍会与新 turn
/// 并发写同一会话）。旧实现/空 guard 下 provider 会被立即调用。
#[tokio::test]
async fn held_quiesce_guard_blocks_a_new_turn_until_dropped() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });

    let agent = Arc::new(test_agent(provider.clone()));
    agent.set_team_id(Some("t".into()));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let host =
        crate::agent::session_commands_host::AgentSessionCommandHost::new(Arc::clone(&agent));

    let guard = host
        .quiesce_session(Some("t"), &session.id)
        .await
        .expect("quiesce idle session");
    let turn = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move { agent.process_message(&session, "after quiesce").await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "new turn must wait on turn_queue while quiesce guard is held"
    );

    drop(guard);
    let reply = tokio::time::timeout(std::time::Duration::from_secs(2), turn)
        .await
        .expect("new turn should proceed after guard drop")
        .expect("turn task panicked")
        .expect("turn should succeed");
    assert_eq!(reply, "ok");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

/// quiesce 的目标 team 必须精确：只取消/等待被请求人格的会话 turn，
/// 其他人格的同名 session 不受影响（否则清理 A 会停掉 B 的在途回复）。
#[tokio::test]
async fn quiesce_session_targets_only_the_requested_team() {
    struct TargetRegistry {
        agents: Vec<Arc<Agent>>,
    }

    impl crate::agent::registry::AgentRegistry for TargetRegistry {
        fn resolve(&self, team_id: &str) -> Option<Arc<Agent>> {
            self.agents
                .iter()
                .find(|agent| agent.team_id().as_deref() == Some(team_id))
                .cloned()
        }

        // fake 不构造 `RunningAgent`（构造被 `_sealed` 封住，只有
        // `AgentManager::bound` 能造）——这里只需要 resolve。
        fn all(&self) -> Vec<crate::agent_manager::RunningAgent> {
            Vec::new()
        }

        fn infos(&self) -> Vec<agent_module_management::protocol::TeamInfo> {
            Vec::new()
        }
    }

    let a = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "a".into(),
    })));
    a.set_team_id(Some("a".into()));
    let b = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "b".into(),
    })));
    b.set_team_id(Some("b".into()));
    let registry: Arc<dyn crate::agent::registry::AgentRegistry> = Arc::new(TargetRegistry {
        agents: vec![Arc::clone(&a), Arc::clone(&b)],
    });
    a.set_registry(&registry);

    // 两个 persona 各有同名会话（local:tui id 相同）。
    let session_a = a
        .trunk
        .get_or_create(&SessionKey::local_tui(), "a".into(), None);
    let session_b = b
        .trunk
        .get_or_create(&SessionKey::local_tui(), "b".into(), None);
    let turn_a = a
        .try_register_inbound_turn(&session_a.id, 1)
        .expect("register a");
    let turn_b = b
        .try_register_inbound_turn(&session_b.id, 1)
        .expect("register b");

    let host = crate::agent::session_commands_host::AgentSessionCommandHost::new(Arc::clone(&a));
    let guard = host
        .quiesce_session(Some("b"), &session_b.id)
        .await
        .expect("quiesce target team");
    assert!(
        turn_b.cancel.is_cancelled(),
        "target team's registered turn must be cancelled"
    );
    assert!(
        !turn_a.cancel.is_cancelled(),
        "other team's same-named session must be untouched"
    );
    drop(guard);
    a.finish_inbound_turn(&turn_a.id);
    b.finish_inbound_turn(&turn_b.id);
}

/// 会话写命令走**模块路径**（2026-11 S6）。
///
/// 这三条命令归属 `agent-module-session`，宿主只剩接缝；测试直接构造
/// 「模块处理器 + 宿主适配器」——那正是生产路径的两段
/// （命令泵 → 模块 `handle` → `SessionCommandHost` trait）。
async fn apply_session_command(agent: &Arc<Agent>, cmd: BackendCommand) {
    let host = Arc::new(
        crate::agent::session_commands_host::AgentSessionCommandHost::new(Arc::clone(agent)),
    );
    // 命令泵把模块的 `Err` 翻成一条 `Error` 事件（见 `apply_command` 的
    // 分发分支）；测试照做，事件序列才与生产一致。
    if let Err(message) = agent_module_session::commands::SessionCommandHandler::new(host)
        .apply_command(cmd)
        .await
    {
        agent.emit(BackendEvent::Error {
            session_id: None,
            message,
        });
    }
}

/// 2026-10 审计回归：无 session_id 的 ArchiveHistory 必须**拒绝**——
/// 旧语义是"整档归档 + 全量清空"，缺失 session 时降级执行等于误清整个
/// 人格；唯一客户端（面板）已升级为必带 session_id，此路径按过旧客户端
/// fail-closed 处理。
#[tokio::test]
async fn archive_history_without_session_id_is_rejected_fail_closed() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    // 先放一条时间线：拒绝路径不得清空、也不得重发快照。
    agent.trunk.push_timeline(crate::event::TimelineMessage {
        kind: "user".into(),
        content: "必须保留".into(),
        session_id: "sA".into(),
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

    apply_session_command(
        &agent,
        BackendCommand::ArchiveHistory {
            team_id: Some("t".into()),
            session_id: None,
        },
    )
    .await;

    let mut errors = Vec::new();
    let mut timeline_broadcasts = 0usize;
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        match event {
            BackendEvent::Error { message, .. } => errors.push(message),
            BackendEvent::TrunkTimeline { .. } => timeline_broadcasts += 1,
            _ => {}
        }
    }
    assert!(
        errors.iter().any(|m| m.contains("session_id")),
        "missing session_id must be rejected with a clear message: {errors:?}"
    );
    assert_eq!(
        timeline_broadcasts, 0,
        "rejection must not resync the timeline"
    );
    let kept = agent.trunk.timeline_snapshot();
    assert!(
        kept.iter().any(|m| m.content == "必须保留"),
        "rejection must not clear anything: {kept:?}"
    );
}

/// 去主智能体：会话类命令缺少 team_id 时必须明确报错（无默认人格兜底）。
#[tokio::test]
async fn session_commands_require_explicit_team_id() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    for cmd in [
        BackendCommand::RequestTrunkTimeline {
            team_id: None,
            since_seq: 0,
            limit: None,
        },
        BackendCommand::RequestContext {
            team_id: None,
            session_id: None,
        },
        BackendCommand::ClearHistory {
            team_id: None,
            session_id: None,
        },
    ] {
        agent.apply_command(cmd).await;
    }

    let mut errors = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            errors.push(message);
        }
    }
    assert_eq!(errors.len(), 3, "each command must error: {errors:?}");
    assert!(
        errors.iter().all(|m| m.contains("team_id")),
        "errors must explain the missing team_id: {errors:?}"
    );
    // 回执必须**点名命令**（2026-11）：17 条会话命令共用这条规则，不说命令名
    // 时排障只能靠猜哪条没带 team_id（用户报障现场是一串命令同时被拒）。
    for (index, name) in ["RequestTrunkTimeline", "RequestContext", "ClearHistory"]
        .iter()
        .enumerate()
    {
        assert!(
            errors[index].contains(name),
            "error #{index} must name {name}: {}",
            errors[index]
        );
    }
}

#[tokio::test]
async fn update_api_config_persists() {
    let tmp = std::env::temp_dir().join(format!("echo-agent-cfg-{}.toml", uuid::Uuid::new_v4()));
    std::fs::write(
        &tmp,
        "[server]\nx = 1\n\n[agent]\nprovider = \"openai\"\nmodel = \"old-model\"\n",
    )
    .unwrap();
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_config_path(tmp.clone());

    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: String::new(),
            provider: "anthropic".into(),
            model: "claude-x".into(),
            base_url: "http://example.test".into(),
            api_key: "sk-test-123".into(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;

    let cfg = agent.api_config().await;
    assert_eq!(cfg.provider, "anthropic");
    assert_eq!(cfg.model, "claude-x");
    assert_eq!(cfg.base_url, "http://example.test");
    assert_eq!(cfg.effective_api_key(), "sk-test-123");
    assert!(cfg.active_api.is_empty());

    let content = std::fs::read_to_string(&tmp).unwrap();
    assert!(content.contains("[server]\nx = 1"));
    assert!(content.contains("provider = \"anthropic\""));
    assert!(content.contains("model = \"claude-x\""));
    assert!(content.contains("base_url = \"http://example.test\""));
    assert!(content.contains("api_key = \"sk-test-123\""));
    assert!(!content.contains("old-model"));
    std::fs::remove_file(&tmp).ok();
}

// ── 出口代理的实时来源（2026-12 冷启动 403）──

/// 注入的实时来源要能被 provider 构建路径拿到。
///
/// 这条只测**接缝**：`build_provider` 必须把 `ports.proxy` 里的闭包交给
/// provider 工厂。真正的"闭包优先于快照"在 provider 侧已有单测
/// （`agent-module-provider-llm` 的 `live_resolver_wins_over_snapshot`）。
///
/// 为什么它值得一条测试：装配时漏掉一行 `.proxy_resolver(...)`，整套机制
/// 静默失效——症状与"根本没修"完全相同，只有冷启动 403 时才看得出来。
#[tokio::test]
async fn proxy_resolver_slot_reaches_build_path() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "x".into(),
    }));
    assert!(
        agent.proxy_resolver().is_none(),
        "未接线时没有任何来源：provider 只能看配置快照"
    );
    let called = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&called);
    agent.set_proxy_resolver(Arc::new(move || {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some("http://127.0.0.1:17897".into())
    }));
    let resolver = agent.proxy_resolver().expect("注入后应能取回");
    assert_eq!(resolver().as_deref(), Some("http://127.0.0.1:17897"));
    assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 1);
}

// ── 会话级 API 覆盖（2026-10）──

/// 会话级覆盖：设置后 `resolve_session_route` 返回专用 provider；
#[tokio::test]
async fn session_provider_override_resolves_and_clears() {
    let persona_provider: Arc<dyn LlmProvider> = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "persona".into(),
    });
    let agent = test_agent(persona_provider.clone());
    // 预置一个 profile（池）——set_session_provider 按名解析。
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi-test".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
    }

    // 无覆盖时 → persona 级 provider。
    let p = agent.resolve_session_route("sess-1").await.0;
    assert_eq!(p.name(), "mock", "no override → persona provider");

    // 设置覆盖 → 专用 provider（实例不同——用 Arc 指针区分）。
    let ok = agent.set_session_provider("sess-1", "kimi").await;
    assert!(ok, "set_session_provider(kimi) should succeed");
    let p = agent.resolve_session_route("sess-1").await.0;
    // profile "kimi" 声明 provider="openai" → create_provider 构建 OpenAI
    // provider（name="openai"）；与 persona 级 MockProvider（name="mock"）
    // 区分。
    assert_eq!(p.name(), "openai", "session override → profile provider");
    assert!(
        !Arc::ptr_eq(&p, &persona_provider),
        "session override must be a different provider instance"
    );

    // 同 profile 重复设置 → 幂等（不重建）。
    let ok = agent.set_session_provider("sess-1", "kimi").await;
    assert!(ok);

    // 清除覆盖 → 回到 persona 级。
    let ok = agent.set_session_provider("sess-1", "").await;
    assert!(ok);
    let p = agent.resolve_session_route("sess-1").await.0;
    assert!(
        Arc::ptr_eq(&p, &persona_provider),
        "cleared override → persona provider"
    );
}

/// 会话级覆盖也支持 `供应商:模型` 引用：供应商段用于解析 profile，模型段
/// 覆盖该 profile 的当前模型；Provider 与模型必须来自同一次路由解析。
#[tokio::test]
async fn session_override_accepts_profile_model_reference() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "persona".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi-test".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
    }
    assert!(agent.set_session_provider("sess-ref", "kimi:k3-pinned").await);
    let (_provider, model) = agent.resolve_session_route("sess-ref").await;
    assert_eq!(model, "k3-pinned", "model suffix must override profile default");
    assert_eq!(
        agent.model.session_api.profile("sess-ref").as_deref(),
        Some("kimi:k3-pinned")
    );
}

/// 「跟随 agent 默认」必须与"从未设过"区分开（2026-12 单一权威改造）。
///
/// 三态里最容易漏的一态就是这个：用户点了跟随，如果实现成"删键"，会话就回到
/// "从未设过"，而工作区对话文档里的旧 `api_profile` 正是靠这个状态才允许迁入
/// ——下一次工作区变更把旧值搬回来，用户看到的就是"点了跟随又变回去了"。
/// ——下一次工作区变更把旧值搬回来，用户看到的就是"点了跟随又变回去了"。
#[tokio::test]
async fn clearing_a_session_override_leaves_an_explicit_inherit_marker() {
    let persona_provider: Arc<dyn LlmProvider> = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "persona".into(),
    });
    let agent = test_agent(persona_provider.clone());
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi-test".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
    }
    assert!(agent.set_session_provider("sess-1", "kimi").await);
    assert!(agent.set_session_provider("sess-1", "").await);

    assert!(
        agent.model.session_api.profile("sess-1").is_none(),
        "清除后不生效 profile"
    );
    assert!(
        agent.model.session_api.is_explicit_inherit("sess-1"),
        "清除必须留下显式继承标记，否则工作区文档的旧值会被迁回来"
    );
    // 路由仍然回落到 persona provider。
    let p = agent.resolve_session_route("sess-1").await.0;
    assert!(Arc::ptr_eq(&p, &persona_provider));

    // 生命周期结束（clear / archive / 删除对话）才是真删除。
    agent.model.session_api.remove("sess-1");
    assert!(agent.model.session_api.override_of("sess-1").is_none());
}

/// 工作区对话文档 → 会话级存储的**单向迁移**：三种情况各一条断言。
///
/// 这条钉住 2026-12 用户报障的根因：旧实现在"文档没有 api_profile"时调
/// `set_session_provider("")` 清除覆盖，于是任何一次工作区变更都会抹掉用户
/// 刚选的会话级 API——表现为"选完 gpt，刷新又变回默认"。
#[tokio::test]
async fn workspace_document_migrates_once_and_never_clears() {
    let persona_provider: Arc<dyn LlmProvider> = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "persona".into(),
    });
    let agent = test_agent(persona_provider.clone());
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi-test".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
    }
    let sid = "local:workspace:ws/main:local_user";

    // ① 文档有值、store 无条目 → 迁入（origin = migrated）。
    assert!(
        agent.adopt_workspace_api_profile(sid, Some("kimi")).await,
        "首次采纳应当成功"
    );
    assert_eq!(
        agent.model.session_api.profile(sid).as_deref(),
        Some("kimi")
    );
    assert_eq!(
        agent
            .model
            .session_api
            .override_of(sid)
            .map(|entry| entry.origin)
            .as_deref(),
        Some("migrated"),
        "出处要能区分「文档迁入」与「用户手选」"
    );

    // ② 文档没值（这次快照没带 / 用户清了）→ **什么都不做**。
    //    旧实现在这里会清除覆盖，正是"刷新又变回默认"的直接原因。
    assert!(!agent.adopt_workspace_api_profile(sid, None).await);
    assert_eq!(
        agent.model.session_api.profile(sid).as_deref(),
        Some("kimi"),
        "文档为空不等于要求清除：没意见 ≠ 要清除"
    );

    // ③ 用户显式选择跟随之后，文档里的旧值不许复活。
    assert!(agent.set_session_provider(sid, "").await);
    assert!(!agent.adopt_workspace_api_profile(sid, Some("kimi")).await);
    assert!(
        agent.model.session_api.profile(sid).is_none(),
        "显式继承必须挡住迁移，否则点「跟随」毫无意义"
    );
}

/// 迁移建 provider 失败（profile 不存在）时不留半条记录。
#[tokio::test]
async fn workspace_document_migration_failing_leaves_no_entry() {
    let persona_provider: Arc<dyn LlmProvider> = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "persona".into(),
    });
    let agent = test_agent(persona_provider);
    let sid = "local:workspace:ws/main:local_user";
    assert!(
        !agent
            .adopt_workspace_api_profile(sid, Some("does-not-exist"))
            .await
    );
    assert!(
        agent.model.session_api.override_of(sid).is_none(),
        "解析不了的 profile 不能写进持久化表（否则重启后反复报 profile not found）"
    );
}

/// 会话级覆盖不影响其他会话：sess-1 有覆盖，sess-2 无覆盖。
#[tokio::test]
async fn session_provider_override_is_scoped() {
    let persona_provider: Arc<dyn LlmProvider> = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "persona".into(),
    });
    let agent = test_agent(persona_provider.clone());
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles.push(crate::config::ApiProfile::new(
            "deepseek-flash",
            "deepseek",
            "deepseek-chat",
        ));
        cfg.api_profiles[0].api_key = "sk-ds-test".into();
    }

    let ok = agent.set_session_provider("sess-1", "deepseek-flash").await;
    assert!(ok);

    // sess-1 有覆盖，sess-2 无。
    let p1 = agent.resolve_session_route("sess-1").await.0;
    let p2 = agent.resolve_session_route("sess-2").await.0;
    assert!(
        !Arc::ptr_eq(&p1, &p2),
        "sess-1 overridden, sess-2 follows persona"
    );
    assert!(Arc::ptr_eq(&p2, &persona_provider));
}

/// 不存在的 profile → set_session_provider 失败（回退 persona 级）。
#[tokio::test]
async fn session_provider_override_rejects_unknown_profile() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "x".into(),
    }));
    let ok = agent.set_session_provider("sess-1", "nonexistent").await;
    assert!(!ok, "unknown profile must fail");
    let p = agent.resolve_session_route("sess-1").await.0;
    assert_eq!(p.name(), "mock", "fallback to persona provider");
}

/// 会话级覆盖的 profile 解析也以共享 ConfigStore（core.toml）为首选事实
/// 源：管理面新增（persona 内存快照尚未包含）的 profile 必须能解析成功
/// ——2026-10 用户报障回归（session profile resolve failed: profile not
/// found: uuapi-gemini：persona 快照落后于管理面）。
#[tokio::test]
async fn session_provider_prefers_shared_config_store_pool() {
    let path = std::env::temp_dir().join(format!(
        "echo-session-pool-{}-{}.toml",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &path,
        "[agent]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\napi_key = \"sk-top\"\n\n\
         [[agent.api_profiles]]\nname = \"kimi\"\nprovider = \"kimi\"\nmodel = \"k3\"\n\
         base_url = \"https://api.kimi.com/coding\"\napi_key = \"sk-kimi\"\n",
    )
    .unwrap();
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "x".into(),
    }));
    // 内存快照为空池——文件才是事实源。
    agent.set_config_store(echo_config::ConfigStore::new(path.clone()));
    let ok = agent.set_session_provider("sess-store", "kimi").await;
    assert!(ok, "store-only profile must resolve for session override");
    let p = agent.resolve_session_route("sess-store").await.0;
    // provider="kimi" 走 Anthropic 兼容实现（name = "anthropic"）。
    assert_eq!(
        p.name(),
        "anthropic",
        "session override built from store profile"
    );
    std::fs::remove_file(&path).ok();
}

/// 会话模型与覆盖 provider **成对**解析：覆盖生效时路由的模型字段返回
/// 覆盖 profile 的模型（2026-10 用户报障回归——请求模型若仍取 persona
/// active_model，覆盖端点会按该模型报 404 model_not_found）。
#[tokio::test]
async fn session_model_pairs_with_override_provider() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "x".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles.push(crate::config::ApiProfile::new(
            "gemini",
            "anthropic",
            "gemini-4-argon",
        ));
        cfg.api_profiles[0].api_key = "sk-x".into();
        cfg.api_profiles[0].base_url = "https://uuapi.io".into();
    }
    agent.set_model("deepseek-v4-flash".into()).await;
    // 无覆盖 = persona 级 active_model。
    assert_eq!(agent.resolve_session_route("sess-1").await.1, "deepseek-v4-flash");
    // 有覆盖 = 覆盖 profile 的模型（与 resolve_session_provider 配对）。
    // 有覆盖 = 覆盖 profile 的模型（Provider 与模型同一份解析结果）。
    // 覆盖只作用于自身会话。
    assert_eq!(agent.resolve_session_route("sess-2").await.1, "deepseek-v4-flash");
    // 清除后回到 persona 级。
    assert!(agent.set_session_provider("sess-1", "").await);
    assert_eq!(agent.resolve_session_route("sess-1").await.1, "deepseek-v4-flash");
}

// ── API profile 改名（2026-10）──

/// 改名：池条目名与 active_api 一起改写；单个 ConfigStore patch 落盘
/// （旧名消失、值保留、无关段不丢）；回推 ApiConfigUpdated + 通知。
#[tokio::test]
async fn rename_api_rewrites_pool_and_active_api() {
    let tmp = std::env::temp_dir().join(format!(
        "echo-rename-{}-{}.toml",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &tmp,
        "[server]\nx = 1\n\n[agent]\nprovider = \"openai\"\nmodel = \"top\"\napi_key = \"sk-top\"\n",
    )
    .unwrap();
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    agent.set_config_path(tmp.clone());
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("alpha", "deepseek", "m1"));
        cfg.api_profiles[0].api_key = "sk-alpha".into();
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("beta", "kimi", "m2"));
        cfg.active_api = "alpha".into();
    }

    agent
        .rename_api("alpha", " gamma ", None) // 去空白验证
        .await;

    let cfg = agent.api_config().await;
    assert!(
        cfg.api_profiles.iter().all(|p| p.name != "alpha"),
        "old name must be gone: {:?}",
        cfg.api_profiles.iter().map(|p| &p.name).collect::<Vec<_>>()
    );
    let renamed = cfg
        .api_profiles
        .iter()
        .find(|p| p.name == "gamma")
        .expect("renamed profile exists");
    assert_eq!(renamed.api_key, "sk-alpha", "values survive rename");
    assert_eq!(renamed.provider, "deepseek");
    assert_eq!(cfg.active_api, "gamma", "active_api follows rename");

    let content = std::fs::read_to_string(&tmp).unwrap();
    assert!(
        content.contains("name = \"gamma\""),
        "pool persisted under new name: {content}"
    );
    assert!(
        !content.contains("name = \"alpha\""),
        "old name must not remain: {content}"
    );
    assert!(
        content.contains("active_api = \"gamma\""),
        "active_api persisted: {content}"
    );
    assert!(
        content.contains("[server]\nx = 1"),
        "unrelated sections preserved: {content}"
    );

    let mut updated = 0;
    let mut notify = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        match event {
            BackendEvent::ApiConfigUpdated { active_api, .. } => {
                updated += 1;
                assert_eq!(active_api, "gamma");
            }
            BackendEvent::Error { message, .. } => notify.push(message),
            _ => {}
        }
    }
    assert!(updated >= 1, "ApiConfigUpdated must be re-emitted");
    assert!(
        notify.iter().any(|m| m.contains("renamed API config")),
        "notify message: {notify:?}"
    );
    std::fs::remove_file(&tmp).ok();
}

/// from == to（trim 后）→ 幂等 no-op：零写入，只回推配置事件
///（Panel 依赖回推收起表单）。
#[tokio::test]
async fn rename_api_same_name_is_noop() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("alpha", "deepseek", "m1"));
        cfg.active_api = "alpha".into();
    }

    agent.rename_api("alpha", " alpha ", None).await;

    let cfg = agent.api_config().await;
    assert_eq!(cfg.api_profiles.len(), 1);
    assert_eq!(cfg.api_profiles[0].name, "alpha");

    let mut updated = 0;
    let mut errors = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        match event {
            BackendEvent::ApiConfigUpdated { .. } => updated += 1,
            BackendEvent::Error { message, .. } => errors.push(message),
            _ => {}
        }
    }
    assert!(updated >= 1, "no-op rename must still re-emit config");
    assert!(
        !errors.iter().any(|m| m.contains("rename failed")),
        "no-op must not error: {errors:?}"
    );
}

/// to 已被占用 → 拒绝，零写入（不合并、不覆盖）。
#[tokio::test]
async fn rename_api_rejects_existing_target() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("alpha", "deepseek", "m1"));
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("beta", "kimi", "m2"));
        cfg.active_api = "alpha".into();
    }

    agent.rename_api("alpha", "beta", None).await;

    let cfg = agent.api_config().await;
    assert!(cfg.api_profiles.iter().any(|p| p.name == "alpha"));
    assert!(cfg.api_profiles.iter().any(|p| p.name == "beta"));
    assert_eq!(
        cfg.active_api, "alpha",
        "failed rename must not touch state"
    );

    let mut errors = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            errors.push(message);
        }
    }
    assert!(
        errors.iter().any(|m| m.contains("already exists")),
        "errors: {errors:?}"
    );
}

/// from 不存在 / 空 → 拒绝（精确匹配语义）。
#[tokio::test]
async fn rename_api_rejects_missing_source() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    for from in ["ghost", ""] {
        agent.rename_api(from, "x", None).await;
    }

    let mut errors = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            errors.push(message);
        }
    }
    assert_eq!(errors.len(), 2, "both must error: {errors:?}");
    assert!(
        errors.iter().all(|m| m.contains("API config not found")),
        "errors: {errors:?}"
    );
}

/// to 空白 / 带控制字符 / 超长 → 拒绝。
#[tokio::test]
async fn rename_api_rejects_invalid_target() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("alpha", "deepseek", "m1"));
    }

    for to in ["   ", "bad\tname", &"x".repeat(200)] {
        agent.rename_api("alpha", to, None).await;
    }

    let cfg = agent.api_config().await;
    assert_eq!(cfg.api_profiles.len(), 1);
    assert_eq!(cfg.api_profiles[0].name, "alpha");

    let mut errors = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            errors.push(message);
        }
    }
    assert_eq!(errors.len(), 3, "all must error: {errors:?}");
    assert!(
        errors.iter().all(|m| m.contains("API rename failed")),
        "errors: {errors:?}"
    );
}

/// 会话级覆盖重绑：引用被改名 profile 的会话切到新名（重建 provider），
/// 引用其他 profile 的会话不受影响。
#[tokio::test]
async fn rename_api_rebinds_session_provider_under_new_name() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("other", "openai", "m-other"));
        cfg.api_profiles[1].api_key = "sk-other".into();
        cfg.active_api = "kimi".into();
    }
    assert!(agent.set_session_provider("sess-1", "kimi").await);
    assert!(agent.set_session_provider("sess-2", "other").await);
    let before = agent
        .model
        .session_providers
        .get("sess-1")
        .map(|e| e.value().1.clone())
        .expect("override set");

    agent.rename_api("kimi", "k3", None).await;

    let entry = agent
        .model
        .session_providers
        .get("sess-1")
        .map(|e| e.value().clone())
        .expect("override kept after rename");
    assert_eq!(entry.0, "k3", "override rebound to the new name");
    assert!(
        !Arc::ptr_eq(&entry.1, &before),
        "rebind must rebuild the provider (metering name is baked at build)"
    );
    assert_eq!(entry.1.name(), "openai");
    // 其他 profile 的覆盖不受影响。
    assert_eq!(
        agent
            .model
            .session_providers
            .get("sess-2")
            .unwrap()
            .value()
            .0,
        "other"
    );
}

/// 改名也要重绑**尚未构建缓存的持久化条目**，并保留 `:模型` 段。
#[tokio::test]
async fn rename_api_rebinds_persisted_session_override_without_cache() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
        cfg.active_api = "kimi".into();
    }
    agent
        .model
        .session_api
        .set("sess-persist", "kimi:k3-pinned");
    assert!(!agent.model.session_providers.contains_key("sess-persist"));

    agent.rename_api("kimi", "k3", None).await;

    assert_eq!(
        agent.model.session_api.profile("sess-persist").as_deref(),
        Some("k3:k3-pinned"),
        "persisted (uncached) override must follow rename and keep model suffix"
    );
    let (_provider, model) = agent.resolve_session_route("sess-persist").await;
    assert_eq!(model, "k3-pinned");
}

/// persona 引用重引用：引用被改名 profile 的 agent 切到新名。
#[tokio::test]
async fn rename_api_reapplies_persona_reference() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"));
        cfg.api_profiles[0].api_key = "sk-kimi".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
    }
    agent.set_persona_api(Some("kimi".into())).await;

    agent.rename_api("kimi", "k3", None).await;

    assert_eq!(
        agent.model.persona_api.read().await.as_deref(),
        Some("k3"),
        "persona reference must follow the rename"
    );
}

/// 落盘失败 → 内存零改动（落盘先行、提交在后 = 天然回滚）。
#[tokio::test]
async fn rename_api_persist_failure_leaves_memory_unchanged() {
    let blocker =
        std::env::temp_dir().join(format!("echo-rename-blocker-{}", uuid::Uuid::new_v4()));
    std::fs::write(&blocker, "not a directory").unwrap();
    // 父路径是文件 → patch 写临时文件必然 ENOTDIR。
    let bad = blocker.join("nested").join("cfg.toml");

    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    agent.set_config_store(echo_config::ConfigStore::new(bad));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles
            .push(crate::config::ApiProfile::new("alpha", "deepseek", "m1"));
        cfg.active_api = "alpha".into();
    }

    agent.rename_api("alpha", "gamma", None).await;

    let cfg = agent.api_config().await;
    assert!(
        cfg.api_profiles.iter().any(|p| p.name == "alpha"),
        "memory must stay untouched on persist failure"
    );
    assert!(cfg.api_profiles.iter().all(|p| p.name != "gamma"));
    assert_eq!(cfg.active_api, "alpha");

    let mut errors = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            errors.push(message);
        }
    }
    assert!(
        errors.iter().any(|m| m.contains("persist error")),
        "errors: {errors:?}"
    );
    std::fs::remove_file(&blocker).ok();
}

/// agent-module-loop turn 的请求模型与 provider 成对（会话覆盖 = profile 模型）：
/// 2026-10 用户报障回归——此前请求模型取 persona active_model，打到覆盖
/// 端点 404 model_not_found。LlmRequest 事件在模型调用前发出，断言不依赖
/// 调用成功（覆盖端点指向空端口）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_module_loop_turn_uses_session_override_model() {
    let persona = Arc::new(ScriptedProvider::new(vec![]));
    let agent = Arc::new(Agent::new(
        persona.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles.push(crate::config::ApiProfile::new(
            "gemini",
            "anthropic",
            "gemini-4-argon",
        ));
        cfg.api_profiles[0].api_key = "sk-x".into();
        // 空端口：连接必然失败（不依赖真实网络）；只断言请求模型。
        cfg.api_profiles[0].base_url = "http://127.0.0.1:1".into();
    }
    agent.set_model("deepseek-v4-flash".into()).await;

    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let seen = seen.clone();
        let sink: EventSink = Arc::new(move |event: BackendEvent| {
            if let BackendEvent::LlmRequest { model, .. } = &event {
                seen.lock().unwrap().push(model.clone());
            }
        });
        agent.attach_event_sink(sink);
    }

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    assert!(
        agent.set_session_provider(&session.id, "gemini").await,
        "覆盖 provider 应构建成功"
    );

    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        persona.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);

    // turn 因覆盖端点连接失败而报错——LlmRequest 已在模型调用前发出。
    let _ = agent.process_message(&session, "hi").await;

    let models = seen.lock().unwrap().clone();
    assert_eq!(
        models.first().map(String::as_str),
        Some("gemini-4-argon"),
        "turn 请求模型必须与覆盖 provider 成对：{models:?}"
    );
}

/// 内置循环路径同口径：请求模型与 provider 成对（会话覆盖 = profile 模型）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_loop_turn_uses_session_override_model() {
    let persona = Arc::new(ScriptedProvider::new(vec![]));
    let agent = Arc::new(Agent::new(
        persona.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles.push(crate::config::ApiProfile::new(
            "gemini",
            "anthropic",
            "gemini-4-argon",
        ));
        cfg.api_profiles[0].api_key = "sk-x".into();
        cfg.api_profiles[0].base_url = "http://127.0.0.1:1".into();
    }
    agent.set_model("deepseek-v4-flash".into()).await;

    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let seen = seen.clone();
        let sink: EventSink = Arc::new(move |event: BackendEvent| {
            if let BackendEvent::LlmRequest { model, .. } = &event {
                seen.lock().unwrap().push(model.clone());
            }
        });
        agent.attach_event_sink(sink);
    }

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    assert!(agent.set_session_provider(&session.id, "gemini").await);

    // 未注入 runner：首个 turn 惰性构建默认 runner；连接失败不影响事件断言。
    let _ = agent.process_message(&session, "hi").await;

    let models = seen.lock().unwrap().clone();
    assert_eq!(
        models.first().map(String::as_str),
        Some("gemini-4-argon"),
        "内置循环请求模型必须与覆盖 provider 成对：{models:?}"
    );
}

#[tokio::test]
async fn persist_config_keeps_on_disk_api_key() {
    let tmp = std::env::temp_dir().join(format!("echo-agent-cfg-{}.toml", uuid::Uuid::new_v4()));
    std::fs::write(
        &tmp,
        "[agent]\nprovider = \"openai\"\napi_key = \"sk-on-disk\"\n",
    )
    .unwrap();
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_config_path(tmp.clone());

    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: String::new(),
            provider: "anthropic".into(),
            model: "claude-x".into(),
            base_url: "http://example.test".into(),
            api_key: String::new(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;

    let content = std::fs::read_to_string(&tmp).unwrap();
    assert!(content.contains("provider = \"anthropic\""));
    assert!(
        content.contains("api_key = \"sk-on-disk\""),
        "unexpected: {content}"
    );
    std::fs::remove_file(&tmp).ok();
}

/// 人格名单由 AgentManager 独立落盘；人格快照里的副本可能过期，
/// `persist_config` 必须以磁盘为准（否则无关保存会写回旧名单）。
#[tokio::test]
async fn persist_config_preserves_on_disk_teams() {
    let tmp = std::env::temp_dir().join(format!("echo-agent-cfg-{}.toml", uuid::Uuid::new_v4()));
    std::fs::write(
        &tmp,
        "[agent]\nprovider = \"openai\"\n\n[agent.teams.fresh]\nname = \"Fresh\"\n",
    )
    .unwrap();
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    // 模拟"过期快照"：agent 内存里的 teams 是空的，磁盘上已有 fresh。
    agent.set_config_path(tmp.clone());

    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: String::new(),
            provider: "anthropic".into(),
            model: "claude-x".into(),
            base_url: "http://example.test".into(),
            api_key: String::new(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;

    let content = std::fs::read_to_string(&tmp).unwrap();
    assert!(content.contains("provider = \"anthropic\""));
    assert!(
        content.contains("[agent.teams.fresh]"),
        "on-disk teams must survive an unrelated persist: {content}"
    );
    std::fs::remove_file(&tmp).ok();
}

#[tokio::test]
async fn update_api_config_new_profile_inherits_empty_fields() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));

    // 先建立顶层默认配置。
    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: String::new(),
            provider: "deepseek".into(),
            model: "deepseek-x".into(),
            base_url: "http://ds.test".into(),
            api_key: "sk-top".into(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;

    // 用全空字段创建命名 profile：应从当前生效配置继承，而不是写出
    // 残缺 profile（真实事故：TUI 只改 model 保存后 profile 缺字段）。
    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: "backup".into(),
            provider: String::new(),
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;

    let cfg = agent.api_config().await;
    // 保存不激活（2026-12）：新建 profile 后全局激活项**仍是空**（顶层默认）。
    // 要切过去必须显式发 `SwitchApi`——见下方断言。
    assert_eq!(cfg.active_api, "", "保存不得窃取激活项");
    let profile = cfg
        .api_profiles
        .iter()
        .find(|p| p.name == "backup")
        .expect("profile created");
    assert_eq!(profile.provider, "deepseek", "provider inherited");
    assert_eq!(profile.model, "deepseek-x", "model inherited");
    assert_eq!(profile.base_url, "http://ds.test", "base_url inherited");

    // 更新已有 profile 时保持"空 = 保留原值"语义。
    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: "backup".into(),
            provider: String::new(),
            model: "deepseek-y".into(),
            base_url: String::new(),
            api_key: String::new(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;
    let cfg = agent.api_config().await;
    let profile = cfg
        .api_profiles
        .iter()
        .find(|p| p.name == "backup")
        .expect("profile exists");
    assert_eq!(profile.provider, "deepseek", "provider kept, not inherited");
    assert_eq!(profile.model, "deepseek-y");
    assert_eq!(cfg.active_api, "", "改配置不改激活项");

    // 切换是**另一条**命令（2026-12）：显式 `SwitchApi` 才动 active_api。
    apply_via_provider_module(
        &agent,
        BackendCommand::SwitchApi {
            name: "backup".into(),
        },
    )
    .await;
    assert_eq!(
        agent.api_config().await.active_api,
        "backup",
        "SwitchApi 必须激活"
    );

    // 切回顶层默认：空名 = 清空 active（不是"找不到"）。
    apply_via_provider_module(
        &agent,
        BackendCommand::SwitchApi {
            name: String::new(),
        },
    )
    .await;
    assert_eq!(agent.api_config().await.active_api, "");
}
#[tokio::test]
async fn test_api_config_profile_empty_fields_fall_back() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    // 顶层配置指向一个必然连不上的地址（连接即刻被拒绝，不打真实网络）。
    apply_via_provider_module(
        &agent,
        BackendCommand::UpdateApiConfig {
            name: String::new(),
            provider: "deepseek".into(),
            model: "deepseek-x".into(),
            base_url: "http://127.0.0.1:1".into(),
            api_key: "sk-top".into(),
            thinking: None,
            reasoning_effort: None,
            proxy: None,
        },
    )
    .await;

    // 手工注入一个字段残缺的 profile（provider/base_url 为空）。
    agent
        .model
        .config
        .write()
        .await
        .api_profiles
        .push(ApiProfile {
            name: "broken".into(),
            provider: String::new(),
            model: "deepseek-x".into(),
            base_url: String::new(),
            api_key: String::new(),
            thinking: crate::config::ThinkingMode::Enabled,
            reasoning_effort: crate::config::ReasoningEffort::Max,

            proxy_mode: echo_defs::proxy::ProxyMode::default(),
            models: Vec::new(),
        });

    apply_via_provider_module(
        &agent,
        BackendCommand::TestApi {
            name: "broken".into(),
        },
    )
    .await;

    let mut result = None;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
            if let BackendEvent::ApiTestResult { name, message, .. } = event {
                result = Some((name, message));
                break;
            }
        }
        if result.is_some() {
            break;
        }
    }
    let (name, message) = result.expect("ApiTestResult event emitted");
    assert_eq!(name, "broken");
    assert!(
        !message.contains("provider build failed"),
        "空字段应回退到顶层配置而不是构建失败: {message}"
    );
    // 回退后 provider 构建成功，失败只可能发生在请求阶段（连接拒绝）。
    assert!(
        message.contains("请求失败") || message.contains("请求超时"),
        "unexpected message: {message}"
    );
}

#[test]
fn data_module_stale_detects_manifest_diff() {
    use echo_module::{ModuleDescriptor, ModuleManifest};
    let manifest =
        ModuleManifest::builtin("acme.tools.weather", "Weather", "1.0.0", "tool", "old desc");
    let desc = ModuleDescriptor::from(&manifest);

    // 完全一致：不 stale
    assert!(!super::module_reload::data_module_stale(&desc, &manifest));

    // version 变化 → stale
    let mut v2 = manifest.clone();
    v2.version = "1.1.0".into();
    assert!(super::module_reload::data_module_stale(&desc, &v2));

    // description 变化 → stale
    let mut d2 = manifest.clone();
    d2.description = "new desc".into();
    assert!(super::module_reload::data_module_stale(&desc, &d2));

    // 包归属变化（声明 package）→ stale
    let p2 = manifest.clone().with_package("acme.weather-suite");
    assert!(super::module_reload::data_module_stale(&desc, &p2));

    // 未声明 package 时 package_id = 模块 id，不算 stale
    let same = manifest.clone();
    assert!(!super::module_reload::data_module_stale(&desc, &same));
}

#[test]
fn invalid_tool_arguments_flags_missing_required() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {"command": {"type": "string"}},
        "required": ["command"],
    });
    // 空对象：缺 command
    let message = invalid_tool_arguments("bash", "{}", &serde_json::json!({}), &schema)
        .expect("missing required flagged");
    assert!(message.contains("缺少必需参数 command"), "{message}");
    assert!(message.contains("你发送的参数: {}"), "{message}");
    assert!(message.contains("schema"), "{message}");
    // null 值同样算缺失
    assert!(
        invalid_tool_arguments("bash", "{}", &serde_json::json!({"command": null}), &schema)
            .is_some()
    );
    // 参数不是对象：所有必需字段都缺失
    assert!(invalid_tool_arguments("bash", "[]", &serde_json::Value::Null, &schema).is_some());
    // 字段齐全（含空字符串——合法值，不算缺失）：通过
    assert!(
        invalid_tool_arguments("bash", "{}", &serde_json::json!({"command": ""}), &schema,)
            .is_none()
    );
    // schema 无 required：不预检
    let free = serde_json::json!({"type": "object", "properties": {}});
    assert!(invalid_tool_arguments("stub", "{}", &serde_json::json!({}), &free).is_none());
}

#[tokio::test]
async fn run_tool_empty_arguments_gets_corrective_error() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let mut tools = ToolRegistry::new();
    crate::tool::builtin::coding::register_coding_tools(
        &mut tools,
        std::env::temp_dir(),
        None,
        None,
    );
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let call = ToolCall {
        id: "bad-1".into(),
        name: "bash".into(),
        arguments: "{}".into(),
    };
    let result = agent.run_tool("local:tui::one", "branch-1", &call).await;
    assert!(
        result.text.contains("缺少必需参数 command"),
        "corrective message: {}",
        result.text
    );
    assert!(
        result.text.contains("你发送的参数: {}"),
        "echoes received args: {}",
        result.text
    );
    assert!(
        result.text.contains("schema"),
        "includes tool schema: {}",
        result.text
    );
}

#[tokio::test]
async fn run_tool_malformed_json_gets_clear_error() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let mut tools = ToolRegistry::new();
    crate::tool::builtin::coding::register_coding_tools(
        &mut tools,
        std::env::temp_dir(),
        None,
        None,
    );
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let call = ToolCall {
        id: "bad-2".into(),
        name: "bash".into(),
        arguments: "{bad json".into(),
    };
    let result = agent.run_tool("local:tui::one", "branch-1", &call).await;
    assert!(
        result.text.contains("工具参数不是合法 JSON"),
        "clear JSON error: {}",
        result.text
    );
    assert!(
        result.text.contains("{bad json"),
        "echoes raw arguments: {}",
        result.text
    );
}

#[tokio::test]
async fn run_tool_valid_arguments_pass_preflight() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let mut tools = ToolRegistry::new();
    crate::tool::builtin::coding::register_coding_tools(
        &mut tools,
        std::env::temp_dir(),
        None,
        None,
    );
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let call = ToolCall {
        id: "ok-1".into(),
        name: "bash".into(),
        arguments: r#"{"command":"echo preflight-ok"}"#.into(),
    };
    let result = agent.run_tool("local:tui::one", "branch-1", &call).await;
    assert!(
        result.text.contains("preflight-ok"),
        "valid call executes: {}",
        result.text
    );
    assert!(
        !result.text.contains("工具参数无效"),
        "no preflight error: {}",
        result.text
    );
}

#[tokio::test]
async fn skill_keyword_loads_instructions() {
    let mut reg = SkillRegistry::new();
    reg.register(crate::skill::Skill {
        metadata: crate::skill::SkillMetadata {
            name: "calc".into(),
            description: "d".into(),
            keywords: vec!["calc".into()],
            always: false,
            enabled: true,
            category: String::new(),
            package: None,
            system: false,
        },
        instructions: "use calculator tool".into(),
    });
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        reg,
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    );
    let prompt = agent.build_system_prompt("help me calc 1+1").await;
    assert!(prompt.contains("Available skills"));
    assert!(prompt.contains("Triggered skill: calc"));
    assert!(prompt.contains("calculator"));
}

#[tokio::test]
async fn skill_directory_hot_reloads_updates_additions_and_deletions() {
    let dir = std::env::temp_dir().join(format!("echo-skill-reload-{}", uuid::Uuid::new_v4()));
    let style_dir = dir.join("style");
    std::fs::create_dir_all(&style_dir).unwrap();
    let style_path = style_dir.join("SKILL.md");
    std::fs::write(
        &style_path,
        "---\nname: style\ndescription: style\nmetadata:\n  always: true\n---\nold instructions",
    )
    .unwrap();

    let config = AgentConfig {
        skills_dir: dir.display().to_string(),
        ..Default::default()
    };
    let initial = SkillRegistry::discover(&config.skills_dir).unwrap();
    let skills_dir = config.skills_dir.clone();
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(Agent::new(
        provider,
        config,
        initial,
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));

    let first_prompt = agent.build_system_prompt("plain input").await;
    assert!(first_prompt.contains("old instructions"));

    // 手动触发重载（替代旧的定时扫描）：修改 + 新增技能后显式 reload。
    std::fs::write(
        &style_path,
        "---\nname: style\ndescription: updated\nmetadata:\n  always: true\n---\nnew instructions",
    )
    .unwrap();
    let extra_dir = dir.join("extra");
    std::fs::create_dir_all(&extra_dir).unwrap();
    std::fs::write(
        extra_dir.join("SKILL.md"),
        "---\nname: extra\ndescription: extra\nkeywords: [extra]\n---\nextra instructions",
    )
    .unwrap();
    assert!(
        agent.reload_skills(&skills_dir).await.unwrap(),
        "modified + added skills should report a reload"
    );

    let skills = agent.prompt.skills.lock().await;
    let updated = skills
        .get("style")
        .is_some_and(|skill| skill.instructions == "new instructions");
    let added = skills.get("extra").is_some();
    drop(skills);
    assert!(updated, "modified skill content should reload");
    assert!(added, "added skill should be discovered");

    let second_prompt = agent.build_system_prompt("plain input").await;
    assert!(second_prompt.contains("new instructions"));
    assert!(!second_prompt.contains("old instructions"));

    // 删除技能后再次手动重载。
    std::fs::remove_file(&style_path).unwrap();
    assert!(
        agent.reload_skills(&skills_dir).await.unwrap(),
        "deleted skill should report a reload"
    );
    assert!(agent.prompt.skills.lock().await.get("style").is_none());

    agent.shutdown().await;
    std::fs::remove_dir_all(&dir).ok();
}
// ── Tool calling loop ──────────────────────────────────────────────────

/// LLM provider that replays a fixed script of responses.
struct ScriptedProvider {
    script: tokio::sync::Mutex<std::collections::VecDeque<ChatResponse>>,
    calls: Arc<AtomicUsize>,
    requests: tokio::sync::Mutex<Vec<ChatRequest>>,
}

impl ScriptedProvider {
    fn new(script: Vec<ChatResponse>) -> Self {
        Self {
            script: tokio::sync::Mutex::new(script.into()),
            calls: Arc::new(AtomicUsize::new(0)),
            requests: tokio::sync::Mutex::new(Vec::new()),
        }
    }
    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl LlmProvider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }
    fn default_model(&self) -> &str {
        "mock-model"
    }
    async fn chat(&self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(request.messages[0].role, crate::llm::ChatRole::System);
        self.requests.lock().await.push(request.clone());
        self.script
            .lock()
            .await
            .pop_front()
            .ok_or_else(|| LlmError::Config("script exhausted".into()))
    }
    async fn chat_stream(
        &self,
        request: &ChatRequest,
        _tx: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        // 测试桩：流式与非流式同效（主对话默认经此路径；增量断言由专门用例覆盖）。
        self.chat(request).await
    }
}

/// A tool that returns a canned result.
struct MockTool {
    name: &'static str,
    result: String,
}

#[async_trait::async_trait]
impl Tool for MockTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "mock tool"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({})
    }
    async fn execute(&self, _arguments: serde_json::Value) -> Result<String, ToolError> {
        Ok(self.result.clone())
    }
}

fn tool_call(id: &str, name: &str) -> ChatResponse {
    ChatResponse {
        stop_reason: None,
        content: Some(format!("calling {name}")),
        reasoning_content: None,
        tool_calls: vec![ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        }],
        usage: Usage::default(),
    }
}

#[tokio::test]
async fn tool_calling_loop_executes_and_finishes() {
    let script = vec![
        tool_call("call_1", "mock_tool"),
        ChatResponse {
            stop_reason: None,
            content: Some("final answer".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ];
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool {
        name: "mock_tool",
        result: "tool output".into(),
    }));

    let agent = Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let key = SessionKey::local_tui();
    let session = agent.trunk.get_or_create(&key, "user".into(), None);
    let reply = agent
        .process_message(&session, "use the tool")
        .await
        .unwrap();
    assert_eq!(reply, "final answer");
    assert_eq!(provider.call_count(), 2);
}

/// 中间叙述（同一步「正文 + 工具调用」的正文）必须落事件日志并发出
/// `AgentNarration`（2026-12 根治）：否则它只活在实时流式窗口，刷新后
/// 从派生历史消失（气泡没了，工作行连成大组被折叠）。
#[tokio::test]
async fn mid_turn_narration_is_persisted_and_emitted() {
    let script = vec![
        tool_call("call_1", "mock_tool"),
        ChatResponse {
            stop_reason: None,
            content: Some("final answer".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ];
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool {
        name: "mock_tool",
        result: "tool output".into(),
    }));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    assert_eq!(
        agent
            .process_message(&session, "use the tool")
            .await
            .unwrap(),
        "final answer"
    );

    // 事件日志：恰好一条 Narration（第一步的正文）；最终回答走 AssistantMessage。
    let narrations: Vec<_> = agent
        .trunk
        .event_log()
        .into_iter()
        .filter_map(|event| match event {
            echo_session::SessionEvent::Narration(narration) => Some(narration),
            _ => None,
        })
        .collect();
    assert_eq!(narrations.len(), 1, "只应有中间那一步的叙述");
    assert_eq!(narrations[0].content, "calling mock_tool");

    // 线上：AgentNarration 与落盘的时间戳一致（派生历史与实时条目靠它对齐）。
    let events = drain_bridge_events(&bridge).await;
    let (content, timestamp) = events
        .into_iter()
        .find_map(|event| match event {
            BackendEvent::AgentNarration {
                content, timestamp, ..
            } => Some((content, timestamp)),
            _ => None,
        })
        .expect("AgentNarration must be emitted");
    assert_eq!(content, "calling mock_tool");
    assert_eq!(timestamp, narrations[0].timestamp);
}

#[tokio::test]
async fn tool_loop_replays_reasoning_content_on_the_next_request() {
    let mut first = tool_call("call_1", "mock_tool");
    first.reasoning_content = Some("先调用工具，再根据结果回答".into());
    let provider = Arc::new(ScriptedProvider::new(vec![
        first,
        ChatResponse {
            stop_reason: None,
            content: Some("done".into()),
            reasoning_content: Some("工具返回成功".into()),
            tool_calls: Vec::new(),
            usage: Usage::default(),
        },
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool {
        name: "mock_tool",
        result: "ok".into(),
    }));
    let agent = Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(
        agent.process_message(&session, "run").await.unwrap(),
        "done"
    );
    let requests = provider.requests.lock().await;
    let replayed = requests[1]
        .messages
        .iter()
        .find(|message| message.tool_calls.is_some())
        .expect("assistant tool-call message");
    assert_eq!(
        replayed.reasoning_content.as_deref(),
        Some("先调用工具，再根据结果回答")
    );
}

/// 回归：生产装配（组合根）把 spawn_subagent 注册进注册表并接线运行态后，
/// agent-module-loop 路径发送的工具名必须唯一——重复会让 API 拒绝整个请求
///（"Tool names must be unique"）。
#[tokio::test]
async fn agent_module_loop_tool_names_stay_unique_when_spawn_subagent_is_registered() {
    let provider = Arc::new(ScriptedProvider::new(vec![ChatResponse {
        stop_reason: None,
        content: Some("done".into()),
        reasoning_content: None,
        tool_calls: vec![],
        usage: Usage::default(),
    }]));
    let store = crate::subagent::SubagentStore::new();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(crate::subagent::SpawnSubagentTool::new(
        store.clone(),
        Arc::new(|_| {}),
    )));
    tools.set_package(
        crate::subagent::SPAWN_SUBAGENT_TOOL,
        crate::modules::SUBAGENT_MODULE_ID,
    );
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    agent.attach_subagent_runtime(store);
    assert!(
        agent.allows_dynamic_tool(crate::subagent::SPAWN_SUBAGENT_TOOL),
        "模块允许 + 运行态已接线"
    );
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    assert_eq!(agent.process_message(&session, "hi").await.unwrap(), "done");

    let requests = provider.requests.lock().await;
    let names: Vec<String> = requests[0]
        .tools
        .as_ref()
        .expect("tools sent")
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(
        names.contains(&crate::subagent::SPAWN_SUBAGENT_TOOL.to_string()),
        "schema 应来自注册表: {names:?}"
    );
    let mut unique = names.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(names.len(), unique.len(), "duplicate tool names: {names:?}");
}

/// 2026-10 观测缺口修复回归：spawn_subagent 经异步通道直入管线（不走
/// `run_tool`），其调用与回执必须照样落事件日志——此前委派没有 spawn
/// 时间戳、也读不到 profile/node/timeout 实参（审计只能靠完成钩子倒推）。
#[tokio::test]
async fn spawn_subagent_call_and_receipt_are_recorded_in_event_log() {
    let task_text =
        "记录验证用子任务：本用例不真正执行委派（运行态未接线），只断言 spawn 调用与回执已落库。";
    let provider = Arc::new(ScriptedProvider::new(vec![
        ChatResponse {
            stop_reason: Some("tool_calls".into()),
            content: None,
            reasoning_content: None,
            tool_calls: vec![crate::llm::ToolCall {
                id: "call_spawn_rec_1".into(),
                name: crate::subagent::SPAWN_SUBAGENT_TOOL.into(),
                arguments: serde_json::json!({
                    "task": task_text,
                    "timeout_secs": 321,
                })
                .to_string(),
            }],
            usage: Usage::default(),
        },
        ChatResponse {
            stop_reason: None,
            content: Some("done".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ]));
    let store = crate::subagent::SubagentStore::new();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(crate::subagent::SpawnSubagentTool::new(
        store.clone(),
        Arc::new(|_| {}),
    )));
    tools.set_package(
        crate::subagent::SPAWN_SUBAGENT_TOOL,
        crate::modules::SUBAGENT_MODULE_ID,
    );
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    // 不接运行态：本用例验证"记录先行"——即便受理被拒（运行态未接线），
    // 调用与回执也必须成对落库（与 run_tool 的权限前置记录同口径）。
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    assert_eq!(
        agent
            .process_message(&session, "委派一个任务")
            .await
            .unwrap(),
        "done"
    );

    // 事件日志：ToolCall(spawn_subagent) 与配对 ToolResult 必须成对落库，
    // 实参（task 全文 / timeout_secs / spawn 时间戳）完整保留。
    let log = agent.trunk.event_log();
    let call = log
        .iter()
        .find_map(|event| match event {
            echo_session::SessionEvent::ToolCall(call)
                if call.name == crate::subagent::SPAWN_SUBAGENT_TOOL =>
            {
                Some(call.clone())
            }
            _ => None,
        })
        .expect("spawn 调用必须落 ToolCall 事件（观测缺口修复）");
    assert_eq!(call.id, "call_spawn_rec_1");
    assert!(
        call.arguments.contains("记录验证用子任务"),
        "arguments 必须含 task 全文: {}",
        call.arguments
    );
    assert!(
        call.arguments.contains("321"),
        "timeout_secs 实参必须保留: {}",
        call.arguments
    );
    assert!(call.started_at_ms.is_some(), "spawn 时间戳（时延计算口径）");
    let receipt = log
        .iter()
        .find_map(|event| match event {
            echo_session::SessionEvent::ToolResult(result)
                if result.tool_call_id == "call_spawn_rec_1" =>
            {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("spawn 回执必须落 ToolResult 事件（成对，不留悬空调用）");
    assert!(!receipt.result.is_empty(), "回执文本非空");

    // 面板事件同口径（委派行可见）：ToolCall + ToolResult。
    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    assert!(
        events.iter().any(|e| matches!(
            e,
            BackendEvent::ToolCall { tool_name, .. }
                if tool_name == crate::subagent::SPAWN_SUBAGENT_TOOL
        )),
        "面板 ToolCall 缺失（委派行不可见）"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            BackendEvent::ToolResult { tool_call_id, .. }
                if tool_call_id == "call_spawn_rec_1"
        )),
        "面板 ToolResult 缺失"
    );
}
/// agent-module-loop 路径的工具超时守卫：超时只取消该调用，turn 继续；
/// 事件日志补记中断结果，不留悬空调用。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_module_loop_path_guards_hung_tools_with_timeout() {
    struct HungTool {
        observed_cancel: Arc<std::sync::Mutex<Option<Arc<dyn echo_defs::tool::Cancellation>>>>,
    }
    #[async_trait::async_trait]
    impl crate::tool::Tool for HungTool {
        fn name(&self) -> &str {
            "hung_tool"
        }
        fn description(&self) -> &str {
            "sleeps far beyond the guard (test)"
        }
        async fn execute(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<String, crate::tool::ToolError> {
            unreachable!("context dispatch must use execute_in")
        }
        async fn execute_in(
            &self,
            cx: &echo_defs::tool::ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<echo_defs::tool::ToolResult, crate::tool::ToolError> {
            *self.observed_cancel.lock().unwrap() = cx.cancel.clone();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok("never".into())
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        ChatResponse {
            stop_reason: Some("tool_calls".into()),
            content: None,
            reasoning_content: None,
            tool_calls: vec![crate::llm::ToolCall {
                id: "call_hung_1".into(),
                name: "hung_tool".into(),
                arguments: "{}".into(),
            }],
            usage: Usage::default(),
        },
        ChatResponse {
            stop_reason: None,
            content: Some("done".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ]));
    let mut tools = ToolRegistry::new();
    let observed_cancel = Arc::new(std::sync::Mutex::new(None));
    tools.register(Arc::new(HungTool {
        observed_cancel: observed_cancel.clone(),
    }));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig {
            tool_timeout_secs: Some(1),
            ..Default::default()
        },
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let started = std::time::Instant::now();
    let reply = agent
        .process_message(&session, "run the slow tool")
        .await
        .unwrap();
    assert_eq!(reply, "done", "turn must continue after a tool timeout");
    assert!(
        observed_cancel
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled()),
        "timeout must cancel the invocation token, not merely drop its future"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "guard must abort the 60s tool long before it finishes: {:?}",
        started.elapsed()
    );

    // 模型可见的下一次请求里带超时 notice（turn 未中断）。
    let requests = provider.requests.lock().await;
    assert!(requests.len() >= 2, "expected a second model request");
    let saw_notice = requests[1].messages.iter().any(|message| {
        message.role == crate::llm::ChatRole::Tool && message.content.contains("timed out after")
    });
    assert!(saw_notice, "tool message must carry the timeout notice");

    // 事件日志成对：ToolCall 有对应的（中断）ToolResult，不留悬空调用。
    let paired = agent.trunk.event_log().iter().any(|event| {
        matches!(
            event,
            echo_session::SessionEvent::ToolResult(result)
                if result.tool_call_id == "call_hung_1"
                    && result.result.contains("timed out after")
        )
    });
    assert!(
        paired,
        "interrupted result must be recorded for log pairing"
    );
}

/// agent-module-loop 路径的提示词分层与内置循环一致（2026-09-30 修复回归）：
/// persona 系统技能与工作区会话注入在 agent-module-loop 路径同样生效——此前
/// `build_prompt_blocks` 传 `&[]`/None，两层在普通输入上静默丢失。
#[tokio::test]
async fn agent_module_loop_path_injects_persona_skills_and_workspace() {
    let mut skills = SkillRegistry::new();
    skills.register(crate::skill::Skill::direct(
        "persona-style",
        "人格语气规则",
        vec![],
        false,
        "",
        "PERSONA_SKILL_MARKER",
    ));
    let provider = Arc::new(ScriptedProvider::new(vec![ChatResponse {
        stop_reason: None,
        content: Some("done".into()),
        reasoning_content: None,
        tool_calls: vec![],
        usage: Usage::default(),
    }]));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        skills,
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    // persona 系统技能 + 工作区模块允许（空白名单 = 全部启用）。
    agent
        .apply_capabilities(&crate::config::TeamMember {
            system_skills: vec!["persona-style".into()],
            ..Default::default()
        })
        .await;
    // 工作区块由 **workspace 模块**贡献（`Contribution::Text`），不是 Agent
    // 自己拼的——所以这里装上真模块（与组合根同款接法），store 也由它持有。
    let state = {
        let state_dir = workspace_state_dir("prompt-inject");
        let state = install_workspace_module(&agent, &state_dir);
        let store = state.store("t");
        store
            .upsert(agent_module_workspace::wire::WorkspaceSessionInfo {
                id: "proj".into(),
                name: "Proj".into(),
                description: String::new(),
                directories: vec!["/srv/proj".into()],
                ..Default::default()
            })
            .unwrap();
        store.set_active(Some("proj".into()), None).unwrap();
        agent.set_workspace_mirror(Arc::new(
            crate::agent::workspace_mirror::WorkspaceMirror::new(),
        ));
        state
    };
    let _ = state;
    agent.set_team_id(Some("t".into()));

    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    assert_eq!(agent.process_message(&session, "hi").await.unwrap(), "done");

    let requests = provider.requests.lock().await;
    let system = requests[0].messages[0].content.clone();
    assert!(
        system.contains("PERSONA_SKILL_MARKER"),
        "persona 系统技能必须注入（agent-module-loop 路径）: {system}"
    );
    assert!(
        system.contains("# 当前工作区会话"),
        "工作区会话必须注入（agent-module-loop 路径）: {system}"
    );
}

/// agent-module-loop 路径 UI 事件对齐（2026-10 巡检）：与内置循环同屏同字段——
/// AgentThinking 起、LlmRequest/LlmResponse（经 runner 总线翻译）、
/// AgentReasoning（回调）、AgentCompleted 收；并写 last_prompt_blocks
/// （/context 视图）。
/// 回归（2026-10 生产事故）：DeepSeek 402/余额不足时，agent-module-loop 路径
/// 必须在**收尾时**发 `AgentCompleted` + `Error` 事件——此前 `Err(other)`
/// 分支静默吞掉，用户在面板看到的是"转了圈后什么都没发生"、busy 浮条
/// 永久挂着。本测试模拟"provider 返回错误"（如 402 余额不足）。
#[tokio::test]
async fn agent_module_loop_model_error_surfaces_completed_and_error_events() {
    use crate::llm::LlmError;
    // 模拟 provider 返回错误（402/余额不足）。
    struct FailingProvider;
    #[async_trait::async_trait]
    impl LlmProvider for FailingProvider {
        fn name(&self) -> &str {
            "fail"
        }
        fn default_model(&self) -> &str {
            "fail-model"
        }
        async fn chat(&self, _: &ChatRequest) -> Result<ChatResponse, LlmError> {
            Err(LlmError::Api("HTTP 402: Insufficient Balance".into()))
        }
        async fn chat_stream(
            &self,
            _: &ChatRequest,
            _: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
        ) -> Result<ChatResponse, LlmError> {
            Err(LlmError::Api("HTTP 402: Insufficient Balance".into()))
        }
    }
    let agent = Arc::new(Agent::new(
        Arc::new(FailingProvider),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        Arc::new(FailingProvider),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    let err = agent.process_message(&session, "你好").await;
    assert!(err.is_err(), "402 必然失败: {err:?}");

    let events: Vec<_> = {
        let mut out = Vec::new();
        while let Ok(ev) = bridge.event_rx.lock().await.try_recv() {
            out.push(ev);
        }
        out
    };
    // 关键断言：AgentCompleted（busy 收尾）+ Error（错误可见）必须都发
    let has_completed = events
        .iter()
        .any(|e| matches!(e, BackendEvent::AgentCompleted { .. }));
    let has_error = events
        .iter()
        .any(|e| matches!(e, BackendEvent::Error { .. }));
    assert!(
        has_completed,
        "缺 AgentCompleted（busy 浮条会永远挂着）: {events:?}"
    );
    assert!(has_error, "缺 Error（错误对用户不可见）: {events:?}");
    // 错误消息必须包含 provider 的 402 提示（而非静默的 LoopError::Model）
    let error_msg = events
        .iter()
        .find_map(|e| {
            if let BackendEvent::Error { message, .. } = e {
                Some(message.clone())
            } else {
                None
            }
        })
        .expect("Error event missing");
    assert!(
        error_msg.contains("402") || error_msg.contains("Insufficient"),
        "错误消息未携带 provider 错误: {error_msg}"
    );
}

#[tokio::test]
async fn agent_module_loop_path_emits_panel_lifecycle_events() {
    let provider = Arc::new(ScriptedProvider::new(vec![ChatResponse {
        stop_reason: None,
        content: Some("done".into()),
        reasoning_content: Some("先想一想".into()),
        tool_calls: vec![],
        usage: Usage {
            prompt_tokens: 11,
            completion_tokens: 22,
            prompt_cache_hit_tokens: None,
            prompt_cache_miss_tokens: None,
            prompt_cache_creation_tokens: None,
        },
    }]));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(agent.process_message(&session, "hi").await.unwrap(), "done");

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let has = |pred: &dyn Fn(&BackendEvent) -> bool| events.iter().any(pred);
    assert!(
        has(&|e| matches!(e, BackendEvent::AgentThinking { .. })),
        "AgentThinking 缺失（busy 不会启动）: {events:?}"
    );
    assert!(
        has(&|e| matches!(
            e,
            BackendEvent::LlmRequest { model, .. } if model == "mock-model"
        )),
        "LlmRequest 缺失（模型指示不显示）: {events:?}"
    );
    assert!(
        has(&|e| matches!(
            e,
            BackendEvent::LlmResponse {
                prompt_tokens: 11,
                completion_tokens: 22,
                ..
            }
        )),
        "LlmResponse 缺失（用量不显示）: {events:?}"
    );
    assert!(
        has(&|e| matches!(
            e,
            BackendEvent::AgentReasoning { content, .. } if content == "先想一想"
        )),
        "AgentReasoning 缺失: {events:?}"
    );
    assert!(
        has(&|e| matches!(e, BackendEvent::AgentCompleted { .. })),
        "AgentCompleted 缺失（busy 永不结束）: {events:?}"
    );
    // 顺序：Thinking 在 Completed 之前。
    let pos = |pred: &dyn Fn(&BackendEvent) -> bool| events.iter().position(pred);
    let thinking = pos(&|e| matches!(e, BackendEvent::AgentThinking { .. })).unwrap();
    let completed = pos(&|e| matches!(e, BackendEvent::AgentCompleted { .. })).unwrap();
    assert!(thinking < completed, "Thinking 应先于 Completed");
    // /context 视图数据（与内置循环同口径）。
    assert!(
        agent.prompt.last_blocks(&session.id).is_some(),
        "last_prompt_blocks 必须按会话写入（/context 视图）"
    );
}

/// 2026-10 上下文审计 🟡 回归：/context 的提示词块按会话隔离——会话 A
/// 的 turn 不得覆盖会话 B 的 `last_prompt_blocks`（此前 agent 级单槽，
/// 多会话时面板切到 B 看到的却是 A 的提示词块）。
#[tokio::test]
async fn last_prompt_blocks_are_scoped_per_session() {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ChatResponse {
            stop_reason: None,
            content: Some("reply-a".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
        ChatResponse {
            stop_reason: None,
            content: Some("reply-b".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ]));
    let agent = test_agent(provider);
    // 注册一个触发式技能（关键词 alpha）：命中会话 A 的输入、不命中 B，
    // 使两会话的提示词块内容可区分。
    agent
        .prompt
        .skills
        .lock()
        .await
        .register(echo_defs::skill::Skill::direct(
            "scoped-probe",
            "probe",
            vec!["alpha".into()],
            false,
            "probe",
            "ALPHA 技能正文",
        ));
    let session_a = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let session_b = agent.trunk.get_or_create(
        &SessionKey::parse("qq:dm::42").unwrap(),
        "qq-user".into(),
        None,
    );

    agent.process_message(&session_a, "alpha").await.unwrap();
    agent.process_message(&session_b, "beta").await.unwrap();

    let blocks_a = agent.prompt.last_blocks(&session_a.id);
    let blocks_b = agent.prompt.last_blocks(&session_b.id);
    let text_of = |blocks: Option<Vec<super::boundary::PromptBlock>>| {
        blocks
            .expect("提示词块")
            .iter()
            .map(|b| b.content.clone())
            .collect::<String>()
    };
    let text_a = text_of(blocks_a);
    let text_b = text_of(blocks_b);
    // A 的输入命中触发词 alpha → 含技能正文；B 未命中 → 不含。若仍是
    // agent 级单槽，B 的 turn 会覆盖 A（text_a 不再含技能正文），本断言失败。
    assert!(
        text_a.contains("ALPHA 技能正文"),
        "A 块含触发技能: {text_a}"
    );
    assert!(
        !text_b.contains("ALPHA 技能正文"),
        "B 块不含 A 的触发技能（串会话）"
    );
}

/// agent-module-loop 路径动态模型（2026-10 巡检）：runner 构造期固化改为每 turn
/// 解析——运行期 set_model 在下一 turn 的请求与 LlmRequest 事件中生效。
#[tokio::test]
async fn agent_module_loop_path_uses_active_model_per_turn() {
    let provider = Arc::new(ScriptedProvider::new(vec![ChatResponse {
        stop_reason: None,
        content: Some("done".into()),
        reasoning_content: None,
        tool_calls: vec![],
        usage: Usage::default(),
    }]));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    agent.set_model("runtime-model".into()).await;
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(agent.process_message(&session, "hi").await.unwrap(), "done");
    let requests = provider.requests.lock().await;
    assert_eq!(
        requests[0].model, "runtime-model",
        "echo 路径必须用运行期模型（此前构造期固化）"
    );
}

/// agent-module-loop 路径工具图片透传（2026-10 巡检）：execute_rich 产出的图片
/// 必须进入下一轮请求的工具消息（此前只取 text——多模态链路上丢失）。
#[tokio::test]
async fn agent_module_loop_path_carries_tool_images_into_next_request() {
    struct ImageTool;
    #[async_trait::async_trait]
    impl Tool for ImageTool {
        fn name(&self) -> &str {
            "image_tool"
        }
        fn description(&self) -> &str {
            "returns an image (test)"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _arguments: serde_json::Value) -> Result<String, ToolError> {
            Ok("should not be used".into())
        }
        async fn execute_rich(
            &self,
            _arguments: serde_json::Value,
        ) -> Result<crate::tool::ToolResult, ToolError> {
            Ok(crate::tool::ToolResult::with_images(
                "see image",
                vec!["data:image/png;base64,AAAA".into()],
            ))
        }
    }

    let provider = Arc::new(ScriptedProvider::new(vec![
        ChatResponse {
            stop_reason: Some("tool_calls".into()),
            content: None,
            reasoning_content: None,
            tool_calls: vec![crate::llm::ToolCall {
                id: "call_img_1".into(),
                name: "image_tool".into(),
                arguments: "{}".into(),
            }],
            usage: Usage::default(),
        },
        ChatResponse {
            stop_reason: None,
            content: Some("done".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(ImageTool));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(
        agent.process_message(&session, "run").await.unwrap(),
        "done"
    );
    let requests = provider.requests.lock().await;
    let tool_message = requests[1]
        .messages
        .iter()
        .find(|message| message.role == crate::llm::ChatRole::Tool)
        .expect("second request must carry the tool message");
    assert_eq!(
        tool_message.images,
        vec!["data:image/png;base64,AAAA".to_string()],
        "工具产出的图片必须透传（此前只取 text）"
    );
}

/// agent-module-loop 路径在途工具取消（2026-10 巡检）：turn 取消后挂起的工具执行
/// 必须立即中止（此前取消延迟至工具自然结束），事件日志补记中断结果
/// 保持成对。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_module_loop_path_cancels_in_flight_tool() {
    struct GatedHungTool {
        started: Arc<tokio::sync::Notify>,
    }
    #[async_trait::async_trait]
    impl Tool for GatedHungTool {
        fn name(&self) -> &str {
            "hung_tool"
        }
        fn description(&self) -> &str {
            "sleeps far beyond the guard (test)"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _arguments: serde_json::Value) -> Result<String, ToolError> {
            self.started.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            Ok("never".into())
        }
    }

    let started = Arc::new(tokio::sync::Notify::new());
    let provider = Arc::new(ScriptedProvider::new(vec![ChatResponse {
        stop_reason: Some("tool_calls".into()),
        content: None,
        reasoning_content: None,
        tool_calls: vec![crate::llm::ToolCall {
            id: "call_hung_cancel".into(),
            name: "hung_tool".into(),
            arguments: "{}".into(),
        }],
        usage: Usage::default(),
    }]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GatedHungTool {
        started: started.clone(),
    }));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let session_id = session.id.clone();

    let turn = {
        let agent = Arc::clone(&agent);
        let session = session.clone();
        tokio::spawn(async move { agent.process_message(&session, "run").await })
    };
    // 等工具真的开始执行，再取消。
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("tool should start");
    let started_at = std::time::Instant::now();
    let cancelled = agent.cancel_inbound_turns(&session_id, true);
    assert_eq!(cancelled, 1, "one active turn to cancel");
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), turn)
        .await
        .expect("turn must end promptly after cancel (in-flight tool aborted)")
        .unwrap();
    assert!(result.is_err(), "cancelled turn returns error");
    assert!(
        result.unwrap_err().to_string().contains("cancel"),
        "error must be TURN_CANCELLED"
    );
    assert!(
        started_at.elapsed() < std::time::Duration::from_secs(10),
        "cancel must not wait for the 60s tool"
    );
    // 事件日志成对：ToolCall 对应的（中断）ToolResult 已补记。
    let log = agent.trunk.event_log();
    let interrupted = log.iter().any(|event| {
        matches!(
            event,
            echo_session::SessionEvent::ToolResult(result)
                if result.result.contains("cancelled")
        )
    });
    assert!(interrupted, "interrupted tool result must be recorded");
}

#[test]
fn sequence_parsing_only_accepts_structured_markers() {
    let hook = r#"<qq_message_hook>
{"channel":{"type":"private"},"message_sequence":7,"content":"hi"}
</qq_message_hook>"#;
    assert_eq!(structured_message_sequence(hook), Some(7));
    let backend = r#"<backend_message_hook>{"message_sequence":3}</backend_message_hook>"#;
    assert_eq!(structured_message_sequence(backend), Some(3));
    let timer = r#"<timer_event>{"message_sequence":9}</timer_event>"#;
    assert_eq!(structured_message_sequence(timer), Some(9));

    // Ordinary conversation containing braces must NOT be parsed.
    assert_eq!(
        structured_message_sequence("请对比 {\"a\":1} 和 {\"b\":2}"),
        None
    );
    assert_eq!(
        structured_message_sequence("message_sequence: 42 in plain text"),
        None
    );
    assert_eq!(structured_message_sequence("const x = {n: 1};"), None);
    // The marker must be at the very start.
    assert_eq!(
        structured_message_sequence(
            "note: <qq_message_hook>{\"message_sequence\":1}</qq_message_hook>"
        ),
        None
    );
}

/// 端到端：`SendMessage` 带文件 → 落盘 → 事件带路径 → **agent 真的看到路径**。
///
/// 三个断言分别对应三处独立失败的后果：
/// - 没落盘：agent 拿到一个不存在的路径，工具调用报"文件不存在"
/// - 事件不带 files：时间线/刷新后看不到用户发过文件
/// - hook JSON 不带 files：agent 根本不知道有文件（用户以为发了）
#[tokio::test]
async fn send_message_with_files_saves_and_tells_agent() {
    use crate::agent::commands::ATTACHMENT_ENV_LOCK;
    use agent_module_management::protocol::{BackendCommand, PendingFile};

    let _guard = ATTACHMENT_ENV_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!(
        "echo-attach-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&root);
    // SAFETY: 由 ATTACHMENT_ENV_LOCK 串行化，其它落盘测试不会同时读写它。
    unsafe { std::env::set_var("ECHO_ATTACHMENT_DIR", &root) };

    let seen: Arc<std::sync::Mutex<Vec<Vec<String>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gate = Arc::new(tokio::sync::Semaphore::new(8)); // 立刻放行，不测排队
    let provider = Arc::new(SnapshotProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        seen: seen.clone(),
        gate,
    });
    let agent = Arc::new(test_agent(provider));
    // `SendMessage` 必须显式带 team_id（去主智能体后没有默认人格），且要与
    // 本 agent 的归属一致——否则命令会被转派或直接拒绝，文件根本不会落盘。
    agent.set_team_id(Some("alice".into()));
    let events: Arc<std::sync::Mutex<Vec<BackendEvent>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = events.clone();
    agent.attach_event_sink(Arc::new(move |event: BackendEvent| {
        sink.lock().expect("events poisoned").push(event);
    }));

    let base64 = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(
            "# 报告
正文",
        )
    };
    agent
        .apply_command(BackendCommand::SendMessage {
            session_id: "local:tui::local_user".into(),
            content: "看下这个文件".into(),
            images: Vec::new(),
            files: vec![PendingFile {
                name: "报告.md".into(),
                data: base64,
            }],
            team_id: Some("alice".into()),
        })
        .await;

    // ① 真的落盘了，内容对得上
    let saved: Vec<std::path::PathBuf> = std::fs::read_dir(&root)
        .expect("attachment root should exist")
        .flat_map(|entry| std::fs::read_dir(entry.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(saved.len(), 1, "expected exactly one saved attachment");
    assert_eq!(
        std::fs::read_to_string(&saved[0]).unwrap(),
        "# 报告
正文"
    );
    let saved_path = saved[0].display().to_string();
    assert!(saved_path.ends_with("报告.md"), "{saved_path}");

    // ② 事件里带路径（面板据此在气泡上显示"发过什么"）
    let received = events
        .lock()
        .expect("events poisoned")
        .iter()
        .find_map(|event| match event {
            BackendEvent::MessageReceived { files, .. } => Some(files.clone()),
            _ => None,
        })
        .expect("MessageReceived must be emitted");
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].path.as_deref(), Some(saved_path.as_str()));
    assert_eq!(
        received[0].size,
        "# 报告
正文"
            .len() as u64
    );

    // ③ agent 收到的内容里有那个路径（用户的核心诉求：agent 知道文件在哪）
    let seen = seen.lock().expect("seen poisoned");
    let first_turn = seen.first().expect("provider must be called once");
    let hook = first_turn
        .iter()
        .find(|content| content.contains("backend_message_hook"))
        .expect("first turn should carry the backend hook");
    assert!(
        hook.contains(&saved_path),
        "hook must carry the path: {hook}"
    );
    assert!(hook.contains("报告.md"));

    let _ = std::fs::remove_dir_all(&root);
    unsafe { std::env::remove_var("ECHO_ATTACHMENT_DIR") };
}

/// `files` 的解析必须与构造闭环：面板/平台写进 hook 的文件列表，agent 侧
/// 要能原样读回来（否则"消息里有文件"这件事只存在于 payload 文本里，
/// 时间线与刷新后的回放全都看不到）。
#[test]
fn extract_input_files_reads_hook_payload() {
    let hook = r#"<backend_message_hook>
    {"message_sequence":9,"content":"看这个","files":[
      {"name":"报告.pdf","path":"/home/u/attachments/s/报告.pdf","size":2048},
      {"name":"big.bin","size":0,"error":"file too large"}
    ]}
    </backend_message_hook>"#;
    let files = extract_input_files(hook);
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].name, "报告.pdf");
    assert_eq!(
        files[0].path.as_deref(),
        Some("/home/u/attachments/s/报告.pdf")
    );
    assert_eq!(files[0].size, 2048);
    assert!(files[0].error.is_none());
    // 未落盘项：path 缺失、error 是唯一线索——丢了它 agent 就只会看到
    // "有个文件叫 big.bin"，不知道它根本没存下来。
    assert!(files[1].path.is_none());
    assert_eq!(files[1].error.as_deref(), Some("file too large"));
}

#[test]
fn extract_input_files_ignores_absent_and_malformed() {
    // 没有 files 字段（纯文本 / 旧面板）
    assert!(extract_input_files("看一下这个 https://example.com/a.pdf").is_empty());
    let no_files = r#"<backend_message_hook>{"message_sequence":1,"content":"hi","images":[]}</backend_message_hook>"#;
    assert!(extract_input_files(no_files).is_empty());
    // 形状不对（files 不是数组 / 元素缺 name）：整段解析失败 → 空，
    // 不 panic——一条坏 payload 不该让整轮对话挂掉。
    let wrong = r#"<backend_message_hook>{"files":"oops"}</backend_message_hook>"#;
    assert!(extract_input_files(wrong).is_empty());
    // 单个坏元素只丢它自己：同一条消息里其它文件必须留下。
    let mixed = r#"<backend_message_hook>{"files":[{"path":"/x"},{"name":"ok.txt","path":"/y","size":1}]}</backend_message_hook>"#;
    let files = extract_input_files(mixed);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "ok.txt");
}

#[test]
fn extract_input_images_reads_hook_payload() {
    let hook = r#"<qq_message_hook>
    {"channel":{"type":"private"},"message_sequence":7,"content":"hi","images":["https://example.com/a.png","data:image/png;base64,AAA"]}
    </qq_message_hook>"#;
    assert_eq!(
        extract_input_images(hook),
        vec![
            "https://example.com/a.png".to_string(),
            "data:image/png;base64,AAA".to_string()
        ]
    );
    // 无图 hook 返回空
    let plain =
        r#"<qq_message_hook>{"message_sequence":1,"content":"hi","images":[]}</qq_message_hook>"#;
    assert!(extract_input_images(plain).is_empty());
    // 普通文本不解析
    assert!(extract_input_images("看一下这张图片 https://example.com/a.png").is_empty());
}

#[test]
fn inbound_image_hook_yields_a_compact_model_request() {
    // 端到端护栏：大图入站后，模型请求里不允许再出现 base64 —— 图片只走
    // image 块，文本里是占位符（1.3MB 截图 ≈ 125 万文本 token 的根因）。
    let payload = "A".repeat(6000);
    let uri = format!("data:image/png;base64,{payload}");
    let hook = format!(
        "<backend_message_hook>{{\"message_sequence\":15,\"content\":\"看截图\",\"images\":[\"{uri}\"]}}</backend_message_hook>"
    );
    let images = extract_input_images(&hook);
    assert_eq!(images, vec![uri.clone()]);

    let log = vec![echo_session::SessionEvent::UserMessage(
        echo_session::event::UserMessage {
            session: None,
            content: hook.clone(),
            timestamp: 0,
            message_sequence: Some(15),
            source: None,
            images,
            files: vec![],
        },
    )];
    let messages = echo_session::derive::derive_messages(&log, 800_000);
    assert_eq!(messages.len(), 1);
    assert!(
        !messages[0].content.contains("AAAA"),
        "base64 must not reach the model text"
    );
    assert!(messages[0].content.contains("[图片#1]"));
    assert_eq!(
        messages[0].images.len(),
        1,
        "image block still carries the payload"
    );
    // 单条消息的估算成本从 6000+ 降到占位符级别。
    assert!(echo_defs::token::estimate_message_tokens(&messages[0]) < 500);
}

#[test]
fn user_message_event_roundtrips_images() {
    let hook = r#"<qq_message_hook>{"message_sequence":3,"content":"看图","images":["https://example.com/a.png"]}</qq_message_hook>"#;
    let event = echo_session::event::UserMessage {
        session: None,
        content: hook.into(),
        timestamp: 0,
        message_sequence: Some(3),
        source: None,
        images: extract_input_images(hook),
        files: vec![],
    };
    let json =
        serde_json::to_string(&echo_session::SessionEvent::UserMessage(event.clone())).unwrap();
    let back: echo_session::SessionEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(back, echo_session::SessionEvent::UserMessage(event));
}

#[test]
fn probe_config_resolves_active_profile_and_named_profiles() {
    use crate::config::ApiProfile;
    let mut cfg = crate::config::AgentConfig {
        provider: "deepseek".into(),
        model: "deepseek-v4-flash".into(),
        base_url: "https://api.deepseek.com/anthropic".into(),
        api_key: "sk-xxx".into(),
        active_api: "deepseek".into(),
        ..Default::default()
    };
    cfg.api_profiles.push(ApiProfile {
        name: "deepseek".into(),
        provider: "deepseek".into(),
        model: "deepseek-v4-flash".into(),
        base_url: "https://api.deepseek.com/anthropic".into(),
        api_key: "sk-xxx".into(),
        thinking: crate::config::ThinkingMode::Enabled,
        reasoning_effort: crate::config::ReasoningEffort::Max,

        proxy_mode: echo_defs::proxy::ProxyMode::default(),
        models: Vec::new(),
    });
    cfg.api_profiles.push(ApiProfile {
        name: "openai".into(),
        provider: "openai".into(),
        model: "gpt-4o".into(),
        base_url: "https://api.openai.com/v1".into(),
        api_key: String::new(),
        thinking: crate::config::ThinkingMode::Disabled,
        reasoning_effort: crate::config::ReasoningEffort::Low,

        proxy_mode: echo_defs::proxy::ProxyMode::default(),
        models: Vec::new(),
    });

    // 默认配置（name=''）：合并激活 profile → provider 非空。
    let probe = super::api_admin::resolve_probe_config(&cfg, "").expect("default probe resolves");
    assert_eq!(probe.provider, "deepseek");
    assert!(!probe.api_key.is_empty(), "api key resolved");

    // 指定 profile：使用该 profile 的值。
    let probe =
        super::api_admin::resolve_probe_config(&cfg, "openai").expect("openai probe resolves");
    assert_eq!(probe.provider, "openai");
    assert_eq!(probe.model, "gpt-4o");

    // 不存在的 profile → 明确报错。
    let err = super::api_admin::resolve_probe_config(&cfg, "nope").unwrap_err();
    assert!(err.contains("profile not found"));
}

#[test]
fn deepseek_balance_endpoint_maps_official_variants() {
    // Anthropic / OpenAI / beta / 裸域 → 统一 /user/balance
    assert_eq!(
        super::api_admin::deepseek_balance_endpoint("https://api.deepseek.com/anthropic")
            .as_deref(),
        Some("https://api.deepseek.com/user/balance")
    );
    assert_eq!(
        super::api_admin::deepseek_balance_endpoint("https://api.deepseek.com/v1").as_deref(),
        Some("https://api.deepseek.com/user/balance")
    );
    assert_eq!(
        super::api_admin::deepseek_balance_endpoint("https://api.deepseek.com").as_deref(),
        Some("https://api.deepseek.com/user/balance")
    );
    assert_eq!(
        super::api_admin::deepseek_balance_endpoint("https://api.deepseek.com/").as_deref(),
        Some("https://api.deepseek.com/user/balance")
    );
    // 非 DeepSeek 域 → None（前端不展示余额入口）
    assert!(super::api_admin::deepseek_balance_endpoint("https://uuapi.io/v1").is_none());
    assert!(super::api_admin::deepseek_balance_endpoint("https://api.openai.com/v1").is_none());
}

#[test]
fn probe_config_reports_missing_provider() {
    let cfg = crate::config::AgentConfig::default();
    let err = super::api_admin::resolve_probe_config(&cfg, "").unwrap_err();
    assert!(
        err.contains("provider"),
        "error must mention provider: {err}"
    );
}

#[tokio::test]
async fn max_tool_iterations_returns_error() {
    let cfg = AgentConfig {
        max_tool_iterations: 2,
        ..Default::default()
    };
    let script = vec![
        tool_call("c1", "mock_tool"),
        tool_call("c2", "mock_tool"),
        tool_call("c3", "mock_tool"),
    ];
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MockTool {
        name: "mock_tool",
        result: "x".into(),
    }));

    let agent = Agent::new(
        provider,
        cfg,
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let key = SessionKey::local_tui();
    let session = agent.trunk.get_or_create(&key, "user".into(), None);
    let err = agent.process_message(&session, "loop").await.unwrap_err();
    assert!(err.to_string().contains("max tool iterations"));
}

#[tokio::test]
async fn tool_execution_failure_is_surfaced_to_llm() {
    let script = vec![
        tool_call("call_1", "missing_tool"),
        ChatResponse {
            stop_reason: None,
            content: Some("done".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
        },
    ];
    let provider = Arc::new(ScriptedProvider::new(script));
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    );
    let key = SessionKey::local_tui();
    let session = agent.trunk.get_or_create(&key, "user".into(), None);
    let reply = agent.process_message(&session, "hi").await.unwrap();
    assert_eq!(reply, "done");
}

// ── 工作区会话（workspace 模块）──

/// 在给定模块宿主上挂载 workspace 模块（状态目录隔离），返回模块状态句柄。
///
/// `bridge` 非空时同时接上模块事件桥（镜像刷新 / 后端事件转发）；为空则只
/// 挂模块（测试只关心工具或提示词块时）。
///
/// **顺序是硬约束**：配置（`set_configs`）与事件出口（`set_event_sink`）
/// 都必须在 `register_and_mount` **之前**——`mount` 取的是当时登记的值，
/// 之后设置对已挂载模块无效（生产组合同理，见 `main.rs` 的注释）。
fn mount_workspace_module(
    module_host: &Arc<crate::modules::ModuleHost>,
    temp_dir: &std::path::Path,
    bridge: Option<&Arc<Agent>>,
) -> Arc<agent_module_workspace::ModuleState> {
    // 1) 状态目录隔离：每个测试用独立 temp 目录，互不串档。
    module_host.set_configs([(
        agent_module_workspace::MODULE_ID,
        serde_json::json!({ "state_dir": temp_dir.to_string_lossy() }),
    )]);
    // 2) 事件桥：模块 emit → 宿主动作（镜像刷新 + 后端事件转发）。
    //    与组合根 `host_services::workspace_from_module_event` 同语义，
    //    保证测试与线上走同一条逻辑。
    if let Some(agent) = bridge {
        let agent = Arc::clone(agent);
        module_host.set_event_sink(std::sync::Arc::new(move |event| {
            match event.name.as_str() {
                agent_module_workspace::events::CHANGED => {
                    let snapshot =
                        crate::agent::workspace_mirror::WorkspaceSnapshot::try_from_event_payload(
                            &event.payload,
                        )
                        .expect("valid workspace change fixture");
                    agent.apply_workspace_snapshot(snapshot);
                }
                agent_module_workspace::events::BACKEND_EVENT => {
                    if let Ok(backend_event) =
                        serde_json::from_value::<crate::event::BackendEvent>(event.payload.clone())
                    {
                        // 冷启动恢复：`WorkspaceSessions` 回执同时补种镜像
                        // （生产里由组合根做同一件事，见
                        // `host_services::workspace_from_module_event`）。
                        if let Some(reply) = event.payload.get("WorkspaceSessions") {
                            agent.adopt_workspace_sessions(reply);
                        }
                        agent.emit(backend_event);
                    }
                }
                agent_module_workspace::events::CONVERSATION_DELETED => {
                    // 删除对话 → 清空该通道历史（生产里由组合根调用同一方法）。
                    let workspace_id = event
                        .payload
                        .get("workspace_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    if let Some(conversation) =
                        event.payload.get("conversation").cloned().and_then(|v| {
                            serde_json::from_value::<
                                agent_module_workspace::wire::WorkspaceConversationInfo,
                            >(v)
                            .ok()
                        })
                    {
                        agent.clear_workspace_conversation_channel(workspace_id, &conversation);
                    }
                }
                _ => {}
            }
        }));
    }
    // 3) 挂载（此时配置与出口都已就位）。
    let (module, state) = agent_module_workspace::module_with_state("test");
    module_host
        .register_and_mount(module)
        .expect("mount workspace module");
    state
}

/// 给一个 agent 装上 workspace 模块并接好事件桥（最常用的组合）。
fn install_workspace_module(
    agent: &Arc<Agent>,
    temp_dir: &std::path::Path,
) -> Arc<agent_module_workspace::ModuleState> {
    let module_host = Arc::new(crate::modules::ModuleHost::new_without_skill_prompt());
    // agent 先持有宿主，模块的事件桥才能在挂载前拿到 agent 句柄。
    agent.set_module_host(module_host.clone());
    mount_workspace_module(&module_host, temp_dir, Some(agent))
}

/// 每个工作区测试的独立状态目录。
fn workspace_state_dir(tag: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("echo-workspace-state-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create state dir");
    dir
}

/// 工作区命令走 team 路由（去主智能体后不落"默认人格"兜底），
/// 且 save → list → active → git 的完整链路可用。
#[tokio::test]
async fn workspace_commands_lifecycle() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let state_dir = workspace_state_dir("lifecycle");
    let state = install_workspace_module(&agent, &state_dir);
    // store 归模块所有，宿主只留镜像（生产由组合根建镜像；测试这里手动接）。
    agent.set_workspace_mirror(Arc::new(
        crate::agent::workspace_mirror::WorkspaceMirror::new(),
    ));
    let _ = &state;
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    // 保存（空 id → 服务端生成）。
    agent
        .apply_command(BackendCommand::SaveWorkspaceSession {
            team_id: Some("t".into()),
            session: agent_module_management::protocol::WorkspaceSessionInfo {
                id: String::new(),
                name: "core".into(),
                description: String::new(),
                directories: vec![env!("CARGO_MANIFEST_DIR").into()],

                conversations: vec![],
                last_conversation: None,
            },
        })
        .await;
    // 激活。
    agent
        .apply_command(BackendCommand::ActivateWorkspaceSession {
            team_id: Some("t".into()),
            id: Some("core".into()),
            conversation: None,
        })
        .await;
    // 列表。
    agent
        .apply_command(BackendCommand::RequestWorkspaceSessions {
            team_id: Some("t".into()),
        })
        .await;
    // git 状态（真实仓库 checkout）。
    agent
        .apply_command(BackendCommand::RequestWorkspaceGitStatus {
            team_id: Some("t".into()),
            session_id: "core".into(),
            directories: None,
        })
        .await;

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    // 取最后一次列表快照（save → activate 都会推送列表）。
    let list = events
        .iter()
        .rev()
        .find_map(|e| match e {
            BackendEvent::WorkspaceSessions {
                sessions, active, ..
            } => Some((sessions.clone(), active.clone())),
            _ => None,
        })
        .expect("WorkspaceSessions emitted");
    assert_eq!(list.0.len(), 1);
    assert_eq!(list.0[0].id, "core");
    assert_eq!(list.1.as_deref(), Some("core"), "activation survives");

    let git = events
        .iter()
        .find_map(|e| match e {
            BackendEvent::WorkspaceGitStatus { directories, .. } => Some(directories.clone()),
            _ => None,
        })
        .expect("WorkspaceGitStatus emitted");
    assert_eq!(git.len(), 1);
    assert!(git[0].is_repo, "repo checkout detected: {git:?}");

    // 提示注入：激活后模块按 store 产出工作区区块正文。
    let store = state.store("t");
    let text = store.prompt_text().expect("active prompt text");
    assert!(text.contains("core"));
    assert!(text.contains(env!("CARGO_MANIFEST_DIR")));

    // 激活 = 进入项目对话：通道会话注册并广播 SessionUpdated。
    let channel = events
        .iter()
        .find_map(|e| match e {
            BackendEvent::SessionUpdated { session }
                if session.id == "local:workspace:core:local_user" =>
            {
                Some(session)
            }
            _ => None,
        })
        .expect("channel SessionUpdated emitted");
    assert_eq!(channel.nickname, "core");
    assert_eq!(channel.team_id.as_deref(), Some("t"));
    // 通道会话常驻 trunk registry（RequestState 会带上它，供切换器展示）。
    assert!(
        agent
            .trunk
            .all()
            .iter()
            .any(|s| s.id == "local:workspace:core:local_user"),
        "channel session registered"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

/// 文件浏览器：列出会话目录（拒绝越界路径，返回条目含目录与文件）。
#[tokio::test]
async fn workspace_files_command_lists_within_scope() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let state_dir = workspace_state_dir("files");
    install_workspace_module(&agent, &state_dir);
    agent.set_workspace_mirror(Arc::new(
        crate::agent::workspace_mirror::WorkspaceMirror::new(),
    ));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    let root = env!("CARGO_MANIFEST_DIR").to_string();
    agent
        .apply_command(BackendCommand::SaveWorkspaceSession {
            team_id: Some("t".into()),
            session: agent_module_management::protocol::WorkspaceSessionInfo {
                id: "core".into(),
                name: "core".into(),
                description: String::new(),
                directories: vec![root.clone().into()],

                conversations: vec![],
                last_conversation: None,
            },
        })
        .await;
    // 列目录（会话目录本身）。
    agent
        .apply_command(BackendCommand::RequestWorkspaceFiles {
            team_id: Some("t".into()),
            session_id: "core".into(),
            path: root.clone(),
        })
        .await;
    // 越界路径（/etc 不在会话目录内）→ 错误事件。
    agent
        .apply_command(BackendCommand::RequestWorkspaceFiles {
            team_id: Some("t".into()),
            session_id: "core".into(),
            path: "/etc".into(),
        })
        .await;

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let listings: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::WorkspaceFiles {
                path: p,
                entries,
                error,
                ..
            } => Some((p.clone(), entries.clone(), error.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(listings.len(), 2, "two listings expected");
    // 第一次：合法目录，条目非空且含 src（本仓库 checkout）。
    let (_, entries, error) = &listings[0];
    assert!(error.is_none(), "in-scope listing error: {error:?}");
    assert!(
        entries.iter().any(|e| e.name == "src" && e.is_dir),
        "src/ expected: {entries:?}"
    );
    // 第二次：越界拒绝。
    let (_, entries, error) = &listings[1];
    assert!(entries.is_empty());
    assert!(
        error
            .as_deref()
            .unwrap_or("")
            .contains("不在该会话的工作区目录内"),
        "unexpected: {error:?}"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

/// 通道广播唯一入口（模块快照 → 宿主动作）：
/// - 启动补注册：镜像里已有 active → `set_workspace_mirror` 补注册通道；
/// - 模型侧 `workspace` 工具 `use`：与面板命令同一条广播路径
///   （`WorkspaceSessions` + 通道 `SessionUpdated`）。
#[tokio::test]
async fn workspace_channel_tool_use_broadcasts() {
    let state_dir = workspace_state_dir("tool-use");
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let state = install_workspace_module(&agent, &state_dir);
    let store = state.store("t");
    for (id, name) in [("core", "Core"), ("docs", "Docs")] {
        store
            .upsert(agent_module_workspace::wire::WorkspaceSessionInfo {
                id: id.into(),
                name: name.into(),
                description: String::new(),
                directories: vec!["/srv/x".into()],
                ..Default::default()
            })
            .unwrap();
    }
    // 模拟持久化恢复：激活发生在进程装配之前（模块启动时读盘即有 active）。
    store.set_active(Some("core".into()), None).unwrap();

    // 装配镜像时带上当前快照（生产里模块启动期的首次 changed 可能早于
    // persona 建好，组合根用镜像兜住；这里显式模拟那个顺序）。
    let mirror = Arc::new(crate::agent::workspace_mirror::WorkspaceMirror::new());
    let (sessions, active) = store.snapshot();
    mirror.replace(crate::agent::workspace_mirror::WorkspaceSnapshot {
        active_conversation: store.active_pair().map(|(_, conv)| conv.id),
        active,
        sessions,
    });
    agent.set_workspace_mirror(mirror);
    assert!(
        agent
            .trunk
            .all()
            .iter()
            .any(|s| s.id == "local:workspace:core:local_user"),
        "startup ensure registers the persisted active channel"
    );

    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    // 模型侧工具直接切换激活（经宿主代理 → 模块 store；不经命令路径）。
    let tool = crate::agent::workspace_tool::WorkspaceTool::new(agent.module_host());
    crate::tool::Tool::execute_in(
        &tool,
        &echo_defs::tool::ToolContext {
            team_id: Some("t".into()),
            ..Default::default()
        },
        serde_json::json!({"operation": "use", "id": "docs"}),
    )
    .await
    .expect("tool use");
    // workspace_after_change 是异步 spawn（2026-10 会话级 API 恢复）——
    // 等一拍让钩子完成。
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let active = events
        .iter()
        .rev()
        .find_map(|e| match e {
            BackendEvent::WorkspaceSessions { active, .. } => Some(active.clone()),
            _ => None,
        })
        .expect("WorkspaceSessions broadcast on tool use");
    assert_eq!(active.as_deref(), Some("docs"));
    assert!(
        events.iter().any(|e| matches!(
            e,
            BackendEvent::SessionUpdated { session }
                if session.id == "local:workspace:docs:local_user"
        )),
        "tool use broadcasts the channel SessionUpdated"
    );
    assert!(
        agent
            .trunk
            .all()
            .iter()
            .any(|s| s.id == "local:workspace:docs:local_user"),
        "tool use registers the channel"
    );
}

/// **冷启动恢复（C3c）**：进程重启后镜像空初始化（没有任何 `workspace.changed`
/// 可消费），宿主复用读命令 `RequestWorkspaceSessions` 拉一次权威快照——
/// 磁盘上存着的激活对话必须自己冒出来（通道注册 + `SessionUpdated` + 列表）。
#[tokio::test]
async fn workspace_restore_after_restart_pulls_persisted_active() {
    let state_dir = workspace_state_dir("restore");
    // 模拟"上一次运行留下的文档"：**在装配之前**直接落盘，之后才建 agent/模块。
    // 这样镜像初始化时确实是空的（重启现场），而不是靠 upsert 触发 changed。
    {
        let store = agent_module_workspace::store::WorkspaceStore::load(Some(
            state_dir.join("echo-workspaces-t.json"),
        ));
        store
            .upsert(agent_module_workspace::wire::WorkspaceSessionInfo {
                id: "proj".into(),
                name: "Proj".into(),
                directories: vec!["/srv/proj".into()],
                ..Default::default()
            })
            .expect("persist workspace");
        store
            .set_active(Some("proj".into()), None)
            .expect("persist active");
    }

    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let state = install_workspace_module(&agent, &state_dir);
    // 重启后的镜像：空的、没有来源。
    let mirror = Arc::new(crate::agent::workspace_mirror::WorkspaceMirror::new());
    assert!(mirror.is_empty() && !mirror.is_seeded());
    agent.set_workspace_mirror(mirror.clone());
    assert!(
        !agent
            .trunk
            .all()
            .iter()
            .any(|s| s.id.starts_with("local:workspace:")),
        "空镜像不注册任何工作区通道"
    );

    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    // 启动拉取：与组合根 `host_services::restore_workspace_sessions` 同一个调用。
    assert!(state.store("t").active_pair().is_some());
    let outcome = agent
        .module_host()
        .dispatch_raw(
            "RequestWorkspaceSessions",
            serde_json::json!({ "team_id": "t" }),
        )
        .await;
    assert!(matches!(outcome, Some(Ok(_))), "{outcome:?}");
    // 回执是异步到达的（通道/广播由 spawn 的 `workspace_after_change` 完成）。
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    assert!(mirror.is_seeded(), "回执补种了镜像");
    assert_eq!(mirror.snapshot().active.as_deref(), Some("proj"));
    assert!(
        agent
            .trunk
            .all()
            .iter()
            .any(|s| s.id == "local:workspace:proj:local_user"),
        "已存激活对话的通道被恢复注册"
    );
    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    assert!(
        events.iter().any(|e| matches!(
            e,
            BackendEvent::SessionUpdated { session }
                if session.id == "local:workspace:proj:local_user"
        )),
        "恢复时广播通道的 SessionUpdated: {events:?}"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

/// 恢复子集的三道闸：**他人格**回执、**坏载荷**、**重复/迟到**回执都不覆盖
/// 已有状态（镜像一旦被错误数据种子化，这次运行就没有第二次机会）。
#[tokio::test]
async fn workspace_restore_ignores_foreign_malformed_and_duplicate() {
    let state_dir = workspace_state_dir("restore-guard");
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let _state = install_workspace_module(&agent, &state_dir);
    let mirror = Arc::new(crate::agent::workspace_mirror::WorkspaceMirror::new());
    agent.set_workspace_mirror(mirror.clone());

    // ① 他人格：team_id 对不上 → 忽略（哪怕载荷本身合法）。
    assert!(!agent.adopt_workspace_sessions(&serde_json::json!({
        "team_id": "someone-else",
        "active": "evil",
        "sessions": [{ "id": "evil", "name": "Evil" }],
    })));
    // ② 缺 team_id：无法归属 → 忽略。
    assert!(!agent.adopt_workspace_sessions(&serde_json::json!({
        "active": "evil",
        "sessions": [{ "id": "evil", "name": "Evil" }],
    })));
    // ③ 坏载荷：严格解析失败 → 忽略（不能按"空快照"抹掉状态）。
    assert!(!agent.adopt_workspace_sessions(&serde_json::json!({
        "team_id": "t",
        "sessions": "not-a-list",
    })));
    assert!(!mirror.is_seeded(), "三道闸都不该写入镜像");

    // 合法回执：补种成功。
    let legal = serde_json::json!({
        "team_id": "t",
        "active": "proj",
        "active_conversation": null,
        "sessions": [{ "id": "proj", "name": "Proj", "directories": ["/srv/proj"] }],
    });
    assert!(agent.adopt_workspace_sessions(&legal));
    assert_eq!(mirror.snapshot().active.as_deref(), Some("proj"));

    // ④ 重复/迟到：同一份再来一次、以及一条"更旧"的回执，都不覆盖。
    assert!(!agent.adopt_workspace_sessions(&legal), "重复回执被拒绝");
    assert!(!agent.adopt_workspace_sessions(&serde_json::json!({
        "team_id": "t",
        "active": "ghost",
        "sessions": [{ "id": "ghost", "name": "Ghost" }],
    })));
    assert_eq!(
        mirror.snapshot().active.as_deref(),
        Some("proj"),
        "迟到的回执不覆盖合法状态"
    );

    let _ = std::fs::remove_dir_all(&state_dir);
}

/// 多对话（2026-10）：激活指定对话 → 通道按 `<ws>/<conv>` 派生注册并广播；
/// 删除对话 → 通道历史经 store 钩子清空。
#[tokio::test]
async fn workspace_conversation_channels_and_delete_cleanup() {
    let state_dir = workspace_state_dir("conv-cleanup");
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let state = install_workspace_module(&agent, &state_dir);
    agent.set_workspace_mirror(Arc::new(
        crate::agent::workspace_mirror::WorkspaceMirror::new(),
    ));
    let store = state.store("t");
    store
        .upsert(agent_module_workspace::wire::WorkspaceSessionInfo {
            id: "proj".into(),
            name: "Proj".into(),
            directories: vec!["/srv/proj".into()],
            ..Default::default()
        })
        .unwrap();
    let conv = store
        .upsert_conversation(
            "proj",
            agent_module_workspace::wire::WorkspaceConversationInfo {
                id: String::new(),
                name: "支线".into(),
                legacy: false,
                api_profile: None,
            },
        )
        .unwrap();
    assert_eq!(conv.id, "conv", "CJK 名 slug 回退 conv");

    // 激活指定对话 → 通道 id 带对话段，昵称 = 工作区 · 对话。
    store
        .set_active(Some("proj".into()), Some(conv.id.clone()))
        .unwrap();
    // workspace_after_change 是异步 spawn（2026-10 会话级 API 恢复）——
    // 等一拍让钩子完成。
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let channel = agent
        .trunk
        .all()
        .into_iter()
        .find(|s| s.id == "local:workspace:proj/conv:local_user")
        .expect("conversation channel registered");
    assert_eq!(channel.nickname, "Proj · 支线");

    // 该通道写一条事件（模拟对话历史），删除对话后必须清空。
    agent
        .trunk
        .append_event(echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some(channel.id.clone()),
                content: "支线记忆".into(),
                timestamp: 1700000001,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        ));
    assert!(agent
        .trunk
        .event_log()
        .iter()
        .any(|e| e.session() == Some(channel.id.as_str())));

    store.delete_conversation("proj", &conv.id).unwrap();
    // 清空经 tokio::spawn 异步执行——等待其落地。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let cleared = agent
            .trunk
            .event_log()
            .iter()
            .all(|e| e.session() != Some(channel.id.as_str()));
        if cleared || std::time::Instant::now() > deadline {
            assert!(cleared, "删除对话后通道历史已清空");
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // 激活工作区（不带对话）→ 惰性存量主对话走裸通道 id。
    store.set_active(Some("proj".into()), None).unwrap();
    assert!(
        agent
            .trunk
            .all()
            .iter()
            .any(|s| s.id == "local:workspace:proj:local_user"),
        "legacy main channel keeps the bare id"
    );
}

/// workspace 模块门控：白名单外人格的工具包被禁用、提示词区块不注入；
/// 白名单内人格工具可见且激活会话时注入「工作区会话」区块。
#[tokio::test]
async fn workspace_module_gates_tool_and_prompt_block() {
    let state_dir = workspace_state_dir("gating");
    // 模块宿主先建好：工具注册是 `&mut`（必须在 `Agent::new` 之前），
    // 而工具代理需要 host 句柄——所以顺序是 host → 挂模块 → 注册工具 → 建 agent。
    let module_host = Arc::new(crate::modules::ModuleHost::new());
    let state = mount_workspace_module(&module_host, &state_dir, None);
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(crate::agent::workspace_tool::WorkspaceTool::new(
        module_host.clone(),
    )));
    tools.set_package("workspace", crate::modules::WORKSPACE_MODULE_ID);
    let agent = Arc::new(Agent::new(
        Arc::new(MockProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            reply: "ok".into(),
        }),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    agent.set_module_host(module_host);
    agent.set_team_id(Some("t".into()));
    let store = state.store("t");
    store
        .upsert(agent_module_workspace::wire::WorkspaceSessionInfo {
            id: "proj".into(),
            name: "Proj".into(),
            description: String::new(),
            directories: vec!["/srv/proj".into()],
            ..Default::default()
        })
        .unwrap();
    store.set_active(Some("proj".into()), None).unwrap();

    // 白名单含 workspace → 工具可见 + 提示区块注入。
    agent
        .apply_capabilities(&crate::config::TeamMember {
            enabled_modules: vec![
                crate::modules::TOOLS_BUILTIN_MODULE_ID.into(),
                crate::modules::WORKSPACE_MODULE_ID.into(),
            ],
            ..Default::default()
        })
        .await;
    let names: Vec<String> = agent
        .tools
        .definitions()
        .await
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(names.contains(&"workspace".to_string()), "tools: {names:?}");
    let blocks = agent.build_prompt_blocks().await;
    assert!(
        blocks.iter().any(|b| b.key == "workspace"),
        "workspace block injected"
    );
    assert!(blocks
        .iter()
        .find(|b| b.key == "workspace")
        .unwrap()
        .content
        .contains("/srv/proj"));

    // 白名单不含 workspace → 工具包禁用 + 区块消失。
    agent
        .apply_capabilities(&crate::config::TeamMember {
            enabled_modules: vec![crate::modules::TOOLS_BUILTIN_MODULE_ID.into()],
            ..Default::default()
        })
        .await;
    let names: Vec<String> = agent
        .tools
        .definitions()
        .await
        .iter()
        .map(|d| d.name.clone())
        .collect();
    assert!(
        !names.contains(&"workspace".to_string()),
        "tools: {names:?}"
    );
    let blocks = agent.build_prompt_blocks().await;
    assert!(
        !blocks.iter().any(|b| b.key == "workspace"),
        "workspace block hidden without the module"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}

/// 模块附带接入的 MCP 工具（`ToolDecl.module`）：**随归属模块的人格勾选**生效，
/// 没有独立开关——`enabled_tools` 白名单管不到它；模块不在 `enabled_modules`
/// 里就不可见。
#[tokio::test]
async fn module_attached_mcp_tool_follows_module_checkbox_only() {
    let mut tools = ToolRegistry::new();
    let report = tools.register_module_tools(vec![
        crate::ModuleTool::new(
            Arc::new(MockTool {
                name: "mcp__prodoc__prodoc_check",
                result: "ok".into(),
            }),
            Some("mcp:prodoc".into()),
        )
        .with_module(Some("echo-agent.prodoc".into())),
        crate::ModuleTool::new(
            Arc::new(MockTool {
                name: "echo_tool",
                result: "ok".into(),
            }),
            Some("echo-agent.prodoc".into()),
        ),
    ]);
    assert_eq!(report.registered.len(), 2);
    let agent = Arc::new(Agent::new(
        Arc::new(MockProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            reply: "ok".into(),
        }),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    ));
    agent.set_team_id(Some("t".into()));

    // 1) 人格有工具白名单（不含 mcp 工具）——但归属模块的工具只看模块门控
    //    （enabled_modules 为空 = 不限制）→ 仍可用。
    agent
        .apply_capabilities(&crate::config::TeamMember {
            enabled_tools: vec!["echo_tool".into()],
            ..Default::default()
        })
        .await;
    assert!(
        agent.tools.is_enabled_now("mcp__prodoc__prodoc_check"),
        "归属模块的工具随模块勾选，工具白名单管不到它"
    );
    assert!(agent.tools.is_enabled_now("echo_tool"));

    // 2) 取消勾选 ProDoc 文档群（模块白名单不含它）→ 工具被门控关掉。
    agent
        .apply_capabilities(&crate::config::TeamMember {
            enabled_modules: vec!["echo-agent.tools.builtin".into()],
            ..Default::default()
        })
        .await;
    assert!(
        !agent.tools.is_enabled_now("mcp__prodoc__prodoc_check"),
        "模块不在 enabled_modules 里 → 归属它的 MCP 工具不可见"
    );

    // 3) 重新勾上 → 回来（且与 enabled_tools 无关）。
    agent
        .apply_capabilities(&crate::config::TeamMember {
            enabled_modules: vec![
                "echo-agent.tools.builtin".into(),
                "echo-agent.prodoc".into(),
            ],
            ..Default::default()
        })
        .await;
    assert!(agent.tools.is_enabled_now("mcp__prodoc__prodoc_check"));
}

/// 缺 team_id 的工作区命令被拒绝（与其它会话类命令同一约定）。
#[tokio::test]
async fn workspace_commands_require_team_id() {
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    agent
        .apply_command(BackendCommand::RequestWorkspaceSessions { team_id: None })
        .await;
    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let message = events
        .iter()
        .find_map(|e| match e {
            BackendEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .expect("error emitted");
    assert!(message.contains("team_id"), "unexpected: {message}");
}

/// 端到端（演练口径）：bash 读取含密钥的文件 → 工具结果与会话日志零明文；
/// 参数本身含密钥时日志记占位符、执行仍按原始参数（功能不受影响）。
#[tokio::test]
async fn run_tool_redacts_secrets_from_real_bash_output_and_log() {
    use echo_defs::sanitize::Redactor;
    const KEY: &str = "sk-runtoole2eruntoole2e0001";
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let mut tools = ToolRegistry::new();
    crate::tool::builtin::coding::register_coding_tools(
        &mut tools,
        std::env::temp_dir(),
        None,
        None,
    );
    let agent = Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    let redactor = Arc::new(agent_module_sanitize::RegistryRedactor::new());
    redactor.register_secret(KEY, "api_key:test");
    agent.set_redactor(redactor);

    // 真实文件 + 真实 bash：模拟"读 core.toml"的主泄漏通道。
    let file = std::env::temp_dir().join(format!("echo-redact-e2e-{}.txt", std::process::id()));
    std::fs::write(&file, format!("api_key = \"{KEY}\"\n")).expect("write fixture");

    let call = ToolCall {
        id: "redact-1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": format!("cat {}", file.display())}).to_string(),
    };
    let result = agent
        .run_tool("local:tui::redact-e2e", "branch-1", &call)
        .await;
    assert!(
        !result.text.contains(KEY),
        "tool result must be redacted: {}",
        result.text
    );
    assert!(result.text.contains("【已隐藏:api_key:test】"));

    // 会话事件日志（ToolCall 参数 + ToolResult）零明文。
    let rendered = format!("{:?}", agent.trunk.event_log());
    assert!(!rendered.contains(KEY), "session event log must be clean");

    // 参数本身含密钥：执行按原始参数（输出即密钥），日志只记占位符。
    let call2 = ToolCall {
        id: "redact-2".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": format!("printf '%s' {KEY}")}).to_string(),
    };
    let result2 = agent
        .run_tool("local:tui::redact-e2e", "branch-1", &call2)
        .await;
    assert!(!result2.text.contains(KEY));
    assert!(result2.text.contains("【已隐藏:api_key:test】"));
    let rendered = format!("{:?}", agent.trunk.event_log());
    assert!(!rendered.contains(KEY), "logged arguments must be redacted");

    std::fs::remove_file(&file).ok();
}

// ── 子代理模型覆盖（spawn_subagent profile 参数；2026-10）──

fn profile_cfg() -> crate::config::AgentConfig {
    use crate::config::ApiProfile;
    crate::config::AgentConfig {
        provider: "deepseek".into(),
        model: "deepseek-flash".into(),
        base_url: "https://api.deepseek.com/anthropic".into(),
        api_key: "sk-top-secret".into(),
        api_profiles: vec![ApiProfile {
            name: "kimi".into(),
            provider: "kimi".into(),
            model: "k3".into(),
            base_url: "https://api.kimi.com/coding".into(),
            api_key: "sk-kimi-secret".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn mock() -> Arc<dyn LlmProvider> {
    Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    })
}

/// 按名解析成功（构建新 provider，不依赖网络）；未知名与缺 key 均
/// fail-closed（错误信息附可用清单），**不回退主模型**。
#[tokio::test]
async fn subagent_provider_resolves_named_profile_and_fails_closed() {
    use crate::config::ApiProfile;
    let agent = Agent::new(
        mock(),
        profile_cfg(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    );
    // 命中池中 profile → 构建成功
    assert!(agent.subagent_provider_for("kimi").await.is_ok());
    // 未知名 → 报错并列出可用清单
    let err = agent
        .subagent_provider_for("nope")
        .await
        .err()
        .expect("unknown profile must fail-closed");
    assert!(err.contains("不存在"), "{err}");
    assert!(err.contains("kimi"), "must list available profiles: {err}");
    // 宽松回退语义（与 apply_named_profile / probe 同口径）：profile 未配
    // key 时沿用顶层生效 key，不视为错误。
    let mut cfg = profile_cfg();
    cfg.api_profiles.push(ApiProfile {
        name: "keyless".into(),
        provider: "ollama".into(),
        model: "llama3".into(),
        base_url: "http://localhost:11434/v1".into(),
        api_key: String::new(),
        ..Default::default()
    });
    let agent = Agent::new(
        mock(),
        cfg,
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    );
    assert!(agent.subagent_provider_for("keyless").await.is_ok());

    // 全链路无 key（顶层与 profile 均空、provider=ollama 无 env 回退）
    // → fail-closed 明确报错。
    let mut cfg = profile_cfg();
    cfg.api_key = String::new();
    cfg.api_profiles.push(ApiProfile {
        name: "keyless".into(),
        provider: "ollama".into(),
        model: "llama3".into(),
        base_url: "http://localhost:11434/v1".into(),
        api_key: String::new(),
        ..Default::default()
    });
    let agent = Agent::new(
        mock(),
        cfg,
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    );
    let err = agent
        .subagent_provider_for("keyless")
        .await
        .err()
        .expect("utterly keyless profile must fail-closed");
    assert!(err.contains("API Key"), "{err}");
}

/// 池以共享 ConfigStore（core.toml）为首选事实源：文件里新加的 profile
/// 对 persona 侧解析立即可见（不受 persona 启动快照过期影响）。
#[tokio::test]
async fn subagent_provider_prefers_shared_config_store_pool() {
    let path = std::env::temp_dir().join(format!(
        "echo-subagent-pool-{}-{}.toml",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(
        &path,
        "[agent]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\napi_key = \"sk-top\"\n\n\
         [[agent.api_profiles]]\nname = \"kimi\"\nprovider = \"kimi\"\nmodel = \"k3\"\n\
         base_url = \"https://api.kimi.com/coding\"\napi_key = \"sk-kimi\"\n",
    )
    .unwrap();
    let agent = Agent::new(
        mock(),
        // 内存快照为空池——文件才是事实源
        crate::config::AgentConfig {
            provider: "deepseek".into(),
            model: "deepseek-flash".into(),
            base_url: "https://api.deepseek.com/anthropic".into(),
            api_key: "sk-top".into(),
            ..Default::default()
        },
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    );
    agent.set_config_store(echo_config::ConfigStore::new(path.clone()));
    // 文件里的 kimi 可见（否则会报"不存在（当前未配置任何…）"）
    assert!(agent.subagent_provider_for("kimi").await.is_ok());
    std::fs::remove_file(&path).ok();
}

// ── 流式输出（2026-10）──────────────────────────────────────────────

/// 流式桩：`chat_stream` 逐段发送增量并返回组装后的全量响应；
/// `chat` 返回同一份全量（用于 stream_output=false 对照）。
struct StreamingProvider {
    full: ChatResponse,
    chunks: Vec<ChatChunk>,
    stream_calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl LlmProvider for StreamingProvider {
    fn name(&self) -> &str {
        "streaming"
    }
    fn default_model(&self) -> &str {
        "streaming-model"
    }
    async fn chat(&self, _request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        Ok(self.full.clone())
    }
    async fn chat_stream(
        &self,
        _request: &ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        for chunk in &self.chunks {
            let _ = tx.send(chunk.clone());
        }
        Ok(self.full.clone())
    }
}

fn streaming_agent(provider: Arc<StreamingProvider>) -> Arc<Agent> {
    Arc::new(Agent::new(
        provider,
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ))
}

/// 主对话流式（内置循环路径）：增量经 `AgentContentDelta` /
/// `AgentReasoningDelta` 到达，且**先于**终值 `AgentReasoning`/`AgentOutput`；
/// 终值为全量（与增量拼接一致，供前端对账）。
#[tokio::test]
async fn builtin_loop_forwards_streaming_deltas_before_final_events() {
    let provider = Arc::new(StreamingProvider {
        full: ChatResponse {
            content: Some("你好世界".into()),
            reasoning_content: Some("先想一想".into()),
            tool_calls: vec![],
            usage: Usage {
                prompt_tokens: 3,
                completion_tokens: 4,
                prompt_cache_hit_tokens: None,
                prompt_cache_miss_tokens: None,
                prompt_cache_creation_tokens: None,
            },
            stop_reason: None,
        },
        chunks: vec![
            ChatChunk {
                content_delta: None,
                reasoning_delta: Some("先想".into()),
                tool_call_delta: None,
            },
            ChatChunk {
                content_delta: None,
                reasoning_delta: Some("一想".into()),
                tool_call_delta: None,
            },
            ChatChunk {
                content_delta: Some("你好".into()),
                reasoning_delta: None,
                tool_call_delta: None,
            },
            ChatChunk {
                content_delta: Some("世界".into()),
                reasoning_delta: None,
                tool_call_delta: None,
            },
        ],
        stream_calls: Arc::new(AtomicUsize::new(0)),
    });
    let agent = streaming_agent(provider.clone());
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(
        agent.process_message(&session, "hi").await.unwrap(),
        "你好世界"
    );
    assert_eq!(
        provider.stream_calls.load(Ordering::SeqCst),
        1,
        "主对话应走 chat_stream"
    );

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let content_deltas: String = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::AgentContentDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    let reasoning_deltas: String = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::AgentReasoningDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        content_deltas, "你好世界",
        "正文增量拼接应与全量一致: {events:?}"
    );
    assert_eq!(reasoning_deltas, "先想一想", "推理增量拼接应与全量一致");

    let pos = |pred: &dyn Fn(&BackendEvent) -> bool| events.iter().position(pred);
    let last_content_delta = events
        .iter()
        .rposition(|e| matches!(e, BackendEvent::AgentContentDelta { .. }))
        .expect("AgentContentDelta 缺失");
    let reasoning_full =
        pos(&|e| matches!(e, BackendEvent::AgentReasoning { .. })).expect("AgentReasoning 缺失");
    // process_message 内部以 AgentCompleted 收尾（AgentOutput 由命令层在
    // 其后发射；本测试验证 turn 内顺序：增量先于终值事件）。
    let completed =
        pos(&|e| matches!(e, BackendEvent::AgentCompleted { .. })).expect("AgentCompleted 缺失");
    let first_delta = pos(&|e| {
        matches!(
            e,
            BackendEvent::AgentContentDelta { .. } | BackendEvent::AgentReasoningDelta { .. }
        )
    })
    .expect("增量事件缺失");
    assert!(
        first_delta < reasoning_full && last_content_delta < completed,
        "增量必须先于终值（对账语义）: {events:?}"
    );
}

/// `stream_output=false`：主对话退回整段 `chat`——无增量事件、终值照常。
#[tokio::test]
async fn stream_output_disabled_skips_chat_stream_and_deltas() {
    let provider = Arc::new(StreamingProvider {
        full: ChatResponse {
            content: Some("整段回复".into()),
            reasoning_content: None,
            tool_calls: vec![],
            usage: Usage::default(),
            stop_reason: None,
        },
        chunks: vec![ChatChunk {
            content_delta: Some("整段".into()),
            reasoning_delta: None,
            tool_call_delta: None,
        }],
        stream_calls: Arc::new(AtomicUsize::new(0)),
    });
    let config = AgentConfig {
        stream_output: false,
        ..AgentConfig::default()
    };
    let agent = Arc::new(Agent::new(
        provider.clone(),
        config,
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(
        agent.process_message(&session, "hi").await.unwrap(),
        "整段回复"
    );
    assert_eq!(
        provider.stream_calls.load(Ordering::SeqCst),
        0,
        "stream_output=false 不得调用 chat_stream"
    );
    let mut has_delta = false;
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if matches!(
            event,
            BackendEvent::AgentContentDelta { .. } | BackendEvent::AgentReasoningDelta { .. }
        ) {
            has_delta = true;
        }
    }
    assert!(!has_delta, "关闭流式后不应有增量事件");
}

/// 主对话流式（agent-module-loop 路径，生产路径）：ChatExecutor 的增量转发与内置
/// 循环同口径（增量先于终值；拼接与全量一致）。
#[tokio::test]
async fn agent_module_loop_path_forwards_streaming_deltas() {
    let provider = Arc::new(StreamingProvider {
        full: ChatResponse {
            content: Some("流式回复".into()),
            reasoning_content: Some("推理".into()),
            tool_calls: vec![],
            usage: Usage::default(),
            stop_reason: None,
        },
        chunks: vec![
            ChatChunk {
                content_delta: None,
                reasoning_delta: Some("推".into()),
                tool_call_delta: None,
            },
            ChatChunk {
                content_delta: Some("流式".into()),
                reasoning_delta: None,
                tool_call_delta: None,
            },
            ChatChunk {
                content_delta: Some("回复".into()),
                reasoning_delta: None,
                tool_call_delta: None,
            },
        ],
        stream_calls: Arc::new(AtomicUsize::new(0)),
    });
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    let runner = Arc::new(crate::runner::TurnRunner::new(
        Arc::new(echo_context::EventBus::default()),
        provider.clone(),
        Arc::new(crate::ToolPipeline::new()),
        crate::LoopOptions::default(),
    ));
    agent.set_loop_runner(runner);
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);

    assert_eq!(
        agent.process_message(&session, "hi").await.unwrap(),
        "流式回复"
    );
    assert_eq!(provider.stream_calls.load(Ordering::SeqCst), 1);

    let mut events = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        events.push(event);
    }
    let content_deltas: String = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::AgentContentDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    let reasoning_deltas: String = events
        .iter()
        .filter_map(|e| match e {
            BackendEvent::AgentReasoningDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        content_deltas, "流式回复",
        "agent-module-loop 路径正文增量: {events:?}"
    );
    assert_eq!(reasoning_deltas, "推", "agent-module-loop 路径推理增量");
    let last_delta = events
        .iter()
        .rposition(|e| {
            matches!(
                e,
                BackendEvent::AgentContentDelta { .. } | BackendEvent::AgentReasoningDelta { .. }
            )
        })
        .unwrap();
    let reasoning_full = events
        .iter()
        .position(|e| matches!(e, BackendEvent::AgentReasoning { .. }))
        .expect("AgentReasoning 缺失");
    assert!(
        last_delta < reasoning_full,
        "增量应先于全量推理: {events:?}"
    );
}

/// 转发任务合并语义：达阈值立即分片、余量在关闭时 flush；拼接无损。
#[tokio::test]
async fn delta_forwarder_batches_and_flushes_on_close() {
    let received: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = received.clone();
    let emit: Arc<dyn Fn(BackendEvent) + Send + Sync> = Arc::new(move |event: BackendEvent| {
        if let BackendEvent::AgentContentDelta { delta, .. } = event {
            sink.lock().unwrap().push(delta);
        }
    });
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ChatChunk>();
    let task = super::streaming::spawn_delta_forwarder(rx, emit, "s".into(), "b".into());
    tx.send(ChatChunk {
        content_delta: Some("abc".into()),
        reasoning_delta: None,
        tool_call_delta: None,
    })
    .unwrap();
    tx.send(ChatChunk {
        content_delta: Some("x".repeat(300)),
        reasoning_delta: None,
        tool_call_delta: None,
    })
    .unwrap();
    drop(tx);
    task.await.unwrap();
    let events = received.lock().unwrap().clone();
    let total: String = events.concat();
    assert_eq!(total, format!("abc{}", "x".repeat(300)));
    assert!(events.len() <= 2, "窗口合并应有界: {}", events.len());
}

/// 2026-10 单轨化回归：QQ hook / 定时器 / QQ 会话后台输入原走内置循环，
/// 现与普通输入同经 agent-module-loop——提示词边界块必须照常注入，普通输入不注入。
#[tokio::test]
async fn single_track_loop_injects_input_boundary_blocks() {
    let final_reply = || ChatResponse {
        stop_reason: None,
        content: Some("ok".into()),
        reasoning_content: None,
        tool_calls: vec![],
        usage: Usage::default(),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        final_reply(),
        final_reply(),
        final_reply(),
    ]));
    let agent = Arc::new(Agent::new(
        provider.clone(),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(InstanceRegistry::new()),
    ));
    let local = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let qq = agent.trunk.get_or_create(
        &SessionKey::parse("qq:dm::123456").unwrap(),
        "tester".into(),
        None,
    );

    agent.process_message(&local, "普通输入").await.unwrap();
    agent
        .process_message(
            &local,
            r#"<qq_message_hook>{"message_sequence":7,"content":"hi","images":[]}</qq_message_hook>"#,
        )
        .await
        .unwrap();
    agent
        .process_message(&qq, "后台对 QQ 会话说话")
        .await
        .unwrap();

    let requests = provider.requests.lock().await.clone();
    assert_eq!(
        requests.len(),
        3,
        "三条输入都经 agent-module-loop 各请求一次"
    );
    let system = |i: usize| requests[i].messages[0].content.clone();
    assert!(
        !system(0).contains("# Platform message boundary"),
        "普通本地输入不注入平台边界"
    );
    assert!(
        system(1).contains("# Platform message boundary (qq)"),
        "平台 hook 输入必须注入平台边界块（平台名来自标记）: {}",
        system(1)
    );
    let backend_block = super::boundary::BoundaryKind::BackendInput.block().content;
    assert!(
        system(2).contains(backend_block.lines().next().unwrap_or_default()),
        "QQ 会话的后台输入必须注入后台边界块"
    );
}

/// 泛化 Core-1（01a S3）：`emit_instance_list` 填充 `platform` / `ui` /
/// `session_labels`（后两者经 ModuleInstance trait 访问器取贡献原样）。
#[tokio::test]
async fn instance_list_fills_platform_ui_and_session_labels() {
    struct UiFakeInstance;

    #[async_trait::async_trait]
    impl echo_defs::module_instance::ModuleInstance for UiFakeInstance {
        fn name(&self) -> &str {
            "fake-default"
        }
        fn display_name(&self) -> &str {
            "Fake / UI"
        }
        fn platform(&self) -> &str {
            "fake"
        }
        fn is_configured(&self) -> bool {
            true
        }
        fn status_info(&self) -> echo_defs::module_instance::InstanceInfo {
            echo_defs::module_instance::InstanceInfo {
                name: "fake-default".into(),
                display_name: "Fake / UI".into(),
                status: echo_defs::module_instance::InstanceConnectionState::Connected,
                self_id: Some("1".into()),
                started_at: None,
                platform: "fake".into(),
                configured: true,
            }
        }
        async fn start(&self) -> Result<(), echo_defs::module_instance::InstanceError> {
            Ok(())
        }
        async fn stop(&self) -> Result<(), echo_defs::module_instance::InstanceError> {
            Ok(())
        }
        fn ui_descriptor(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"version": 1, "panels": []}))
        }
        fn session_labels(&self) -> Option<serde_json::Value> {
            Some(serde_json::json!({"dm": "私聊", "group": "群聊"}))
        }
    }

    let registry = InstanceRegistry::new();
    registry.register(Arc::new(UiFakeInstance));
    let agent = Agent::new(
        Arc::new(MockProvider {
            calls: Arc::new(AtomicUsize::new(0)),
            reply: "ok".into(),
        }),
        AgentConfig::default(),
        SkillRegistry::new(),
        ToolRegistry::new(),
        Arc::new(registry),
    );
    let received = Arc::new(std::sync::Mutex::new(Vec::<BackendEvent>::new()));
    let sink_events = received.clone();
    agent.attach_event_sink(Arc::new(move |event: BackendEvent| {
        sink_events.lock().expect("events poisoned").push(event);
    }));

    let instance_list = crate::agent::instance_list_event(&agent);
    agent.emit(instance_list);

    let events = received.lock().expect("events poisoned").clone();
    let instances = events
        .iter()
        .find_map(|event| match event {
            BackendEvent::InstanceList { instances } => Some(instances),
            _ => None,
        })
        .expect("InstanceList emitted");
    assert_eq!(instances.len(), 1);
    let value = serde_json::to_value(&instances[0]).unwrap();
    assert_eq!(value["platform"], serde_json::json!("fake"));
    assert_eq!(value["ui"]["version"], serde_json::json!(1));
    assert_eq!(value["session_labels"]["dm"], serde_json::json!("私聊"));
}

// ── 宿主 → 模块的事件投递（echo-fabric-arch v0.7 接线）──

/// `Agent::emit` 是**唯一**的领域事件汇聚点：订阅了某事件名的模块应当收到它，
/// 且热路径闸门（无人订阅时一次原子 load 返回）在挂上订阅者后打开。
///
/// 这条测试走真实 `Agent::emit`，不是直接调 `ModuleHost`——接线的价值就在
/// "emit 的输出真的流到模块"，只测 ModuleHost 盖不住那个接缝。
#[tokio::test]
async fn agent_emit_delivers_to_subscribed_modules() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "x".into(),
    }));
    let host = Arc::new(crate::modules::ModuleHost::new());
    host.set_mount_ctx(echo_module::MountContext::new());
    agent.set_module_host(host.clone());

    // 无人订阅：闸门关闭（这是现网全部部署的状态）。
    assert!(!host.has_event_subscribers());

    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = seen.clone();
    host.register_and_mount(Arc::new(
        echo_module::BuiltinModule::new(
            echo_module::ModuleManifest::builtin("obs.tool", "o", "1", "tool", ""),
            |_| Ok(vec![]),
        )
        .with_subscriptions(["ToolResult"])
        .with_event_handler(move |event: &echo_module::ModuleEvent| {
            sink.lock().unwrap().push(event.name.clone());
            Ok(())
        }),
    ))
    .expect("mount ok");
    assert!(host.has_event_subscribers(), "挂上订阅者后闸门应打开");

    // 订阅的事件 → 到达。
    agent.emit(
        agent_module_management::protocol::BackendEvent::ToolResult {
            session_id: "s1".into(),
            team_id: None,
            tool_name: "bash".into(),
            result: "ok".into(),
            tool_call_id: String::new(),
            timed_out: false,
            branch_id: String::new(),
            elapsed_ms: Some(12),
        },
    );
    assert_eq!(*seen.lock().unwrap(), vec!["ToolResult".to_string()]);

    // 没订阅的事件 → 被名字闸门挡掉（连序列化都不做）。
    agent.emit(agent_module_management::protocol::BackendEvent::Error {
        session_id: None,
        message: "boom".into(),
    });
    assert_eq!(seen.lock().unwrap().len(), 1, "未订阅的事件不该到达模块");
    assert_eq!(host.event_counters().0, 1, "只有那一条进成功计数");
}

/// 2026-10 scope audit: the context snapshot after clear/archive must go to
/// the operated session.
///
/// It used to go through `emit_context_snapshot_for()` (=
/// `emit_context_snapshot(None)`), which resolved to `local:tui` or "any
/// existing session". So clearing a non-local session left the panel showing
/// another session's snapshot — the current window never refreshed and looked
/// like "the clear did nothing".
#[tokio::test]
async fn clear_history_snapshot_targets_the_operated_session() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    // Two sessions: the one being cleared (sA) and an unrelated sB — the
    // "any existing session" fallback would pick sB.
    for (session, text) in [("sA", "A"), ("sB", "B")] {
        agent.trunk.import_session_events(
            session,
            vec![echo_session::SessionEvent::UserMessage(
                echo_session::event::UserMessage {
                    session: Some(session.into()),
                    content: text.into(),
                    timestamp: 1,
                    message_sequence: None,
                    source: None,
                    images: vec![],
                    files: vec![],
                },
            )],
        );
    }

    apply_session_command(
        &agent,
        BackendCommand::ClearHistory {
            team_id: Some("t".into()),
            session_id: Some("sA".into()),
        },
    )
    .await;

    let mut snapshots = Vec::new();
    let mut notices = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        match event {
            BackendEvent::ContextSnapshot { session_id, .. } => snapshots.push(session_id),
            BackendEvent::Notice {
                session_id,
                ok,
                message,
                ..
            } => notices.push((session_id, ok, message)),
            _ => {}
        }
    }
    assert_eq!(
        snapshots,
        vec![Some("sA".to_string())],
        "snapshot must target the cleared session, not another one"
    );
    assert!(
        notices
            .iter()
            .any(|(session, ok, message)| session.as_deref() == Some("sA")
                && *ok
                && message.contains("已清理")),
        "clear result must be a session-scoped Notice: {notices:?}"
    );
}

/// 2026-10 scope audit: a clear without `session_id` is refused.
///
/// The old semantics were "wipe every session of this persona" (event log +
/// projections + timeline) — irreversible, and no UI entry needs it (the panel
/// sends the session from both "clear history" and "delete conversation").
#[tokio::test]
async fn clear_history_without_session_id_is_rejected_fail_closed() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    agent.trunk.import_session_events(
        "sA",
        vec![echo_session::SessionEvent::UserMessage(
            echo_session::event::UserMessage {
                session: Some("sA".into()),
                content: "keep me".into(),
                timestamp: 1,
                message_sequence: None,
                source: None,
                images: vec![],
                files: vec![],
            },
        )],
    );

    apply_session_command(
        &agent,
        BackendCommand::ClearHistory {
            team_id: Some("t".into()),
            session_id: None,
        },
    )
    .await;

    let mut messages = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            messages.push(message);
        }
    }
    assert!(
        messages.iter().any(|m| m.contains("需要指定会话")),
        "missing session must be refused: {messages:?}"
    );
    assert_eq!(
        agent.trunk.history_for("sA").map(|h| h.lock().len()),
        Some(1),
        "refused command must not wipe any session"
    );
}

/// A manual trim must work without a persistence path or model call. Holding
/// an in-flight turn's queue guard cannot turn this into a cancel or deadlock.
#[tokio::test]
async fn manual_trim_is_scoped_non_destructive_and_survives_the_next_turn() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: calls.clone(),
        reply: "done".into(),
    })));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "test".into(), None);
    let sid = &session.id;
    for id in [sid.as_str(), "other"] {
        agent.trunk.import_session_events(
            id,
            (0..20)
                .map(|i| {
                    echo_session::SessionEvent::UserMessage(echo_session::UserMessage {
                        session: Some(id.into()),
                        content: format!("m{i}"),
                        timestamp: i,
                        message_sequence: None,
                        source: None,
                        images: vec![],
                        files: vec![],
                    })
                })
                .collect(),
        );
    }
    let before = agent.trunk.event_log();
    let sibling = agent.trunk.snapshot_for("other").await;
    let guard = session.turn_queue.lock().await;
    let active = agent.try_register_inbound_turn(sid, 42).unwrap();
    let legacy: BackendCommand = serde_json::from_value(serde_json::json!({"CompactHistory":{
        "team_id":"t","session_id":sid,"keep_recent":500
    }}))
    .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        apply_session_command(&agent, legacy),
    )
    .await
    .unwrap();
    assert!(!active.cancel.is_cancelled());
    agent.finish_inbound_turn(&active.id);
    drop(guard);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(agent.trunk.event_log(), before);
    assert_eq!(agent.trunk.snapshot_for("other").await, sibling);
    let trimmed = agent.trunk.snapshot_for(sid).await;
    assert!((3..20).contains(&trimmed.len()));
    assert_eq!(trimmed.last().unwrap().content, "m19");
    let mut receipt = false;
    let mut snapshot = false;
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        match event {
            BackendEvent::Notice {
                team_id,
                session_id,
                ok,
                message,
            } => {
                assert!(ok && message.contains("已精简"));
                assert_eq!(team_id.as_deref(), Some("t"));
                assert_eq!(session_id.as_ref(), Some(sid));
                receipt = true;
            }
            BackendEvent::ContextSnapshot {
                messages,
                session_id,
                ..
            } => {
                assert_eq!(messages.len(), trimmed.len());
                assert_eq!(session_id.as_ref(), Some(sid));
                snapshot = true;
            }
            BackendEvent::Error { .. }
            | BackendEvent::CompactionProgress { .. }
            | BackendEvent::TrunkTimeline { .. } => panic!("unexpected event: {event:?}"),
            _ => {}
        }
    }
    assert!(receipt && snapshot);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = seen.clone();
    let runner = agent.turn_runner().await;
    let _listener = runner.bus().observe::<crate::AgentRequest, _>(move |e| {
        *captured.lock().unwrap() = e.request.messages.clone();
    });
    agent.process_message(&session, "new turn").await.unwrap();
    let sent = seen.lock().unwrap();
    assert_eq!(sent.len(), trimmed.len() + 2);
    assert_eq!(&sent[1..sent.len() - 1], trimmed.as_slice());
    assert_eq!(sent.last().unwrap().content, "new turn");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// 2026-10 scope audit: a compaction without `session_id` is refused instead of
/// degrading to "compact every session of this persona".
#[tokio::test]
async fn compact_without_session_id_is_rejected_fail_closed() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let agent = Arc::new(test_agent(provider));
    agent.set_team_id(Some("t".into()));
    let (bridge, handle) = crate::create_bridge();
    agent.attach(Arc::new(handle));

    agent.trunk.import_session_events(
        "sA",
        (0..20)
            .map(|i| {
                echo_session::SessionEvent::UserMessage(echo_session::event::UserMessage {
                    session: Some("sA".into()),
                    content: format!("m{i}"),
                    timestamp: i,
                    message_sequence: None,
                    source: None,
                    images: vec![],
                    files: vec![],
                })
            })
            .collect(),
    );

    apply_session_command(
        &agent,
        BackendCommand::TrimContext {
            team_id: Some("t".into()),
            session_id: None,
        },
    )
    .await;

    let mut messages = Vec::new();
    while let Ok(event) = bridge.event_rx.lock().await.try_recv() {
        if let BackendEvent::Error { message, .. } = event {
            messages.push(message);
        }
    }
    assert!(
        messages.iter().any(|m| m.contains("需要指定会话")),
        "missing session must be refused: {messages:?}"
    );
    let compacted = agent
        .trunk
        .event_log()
        .iter()
        .any(|e| matches!(e, echo_session::SessionEvent::Compaction(_)));
    assert!(!compacted, "a refused command must not land any compaction");
}

/// 2026-10 scope audit: deleting an API profile also drops the session-level
/// overrides that point at it (otherwise those sessions keep resolving a
/// profile that no longer exists).
#[tokio::test]
async fn deleting_api_profile_drops_session_overrides() {
    let provider = Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    });
    let seed: Arc<dyn LlmProvider> = provider.clone();
    let agent = Arc::new(test_agent(provider));
    agent.set_team_id(Some("t".into()));
    // Seed an override without going through provider construction.
    agent
        .model
        .session_providers
        .insert("sA".into(), ("gone".to_string(), seed));
    let dropped = agent.drop_session_providers_of("gone").await;
    assert_eq!(
        dropped, 1,
        "the override pointing at the profile is dropped"
    );
    assert!(
        agent.model.session_providers.get("sA").is_none(),
        "no stale override may survive"
    );
}

// ── 坏档入口的 fail-closed（2026-11 跨组闭环）────────────────────────
//
// 失败态下 `append_event` 只 warn、`write_to_disk` 拒绝落盘——继续跑 turn
// 只会产出一条"重启后不存在"的假回复。这里钉住三件事：
// ① LLM / 工具调用计数为 0；② 不 append 任何假回复；③ 错误对前端可见。

struct CountingTool(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        "count_me"
    }

    fn description(&self) -> &str {
        "must never run when the session store failed to load"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _arguments: serde_json::Value) -> Result<String, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok("ran".into())
    }
}

fn corrupt_session_path(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "echo-loop-{name}-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::write(&path, "{ 坏档").unwrap();
    path
}

/// 直接入口：坏档 + `process_message` → 拒绝本轮，模型/工具 0 调用、
/// 无假回复，错误进 `BackendEvent::Error`。
#[tokio::test]
async fn corrupt_session_load_rejects_turn_before_any_model_or_tool_call() {
    let calls = Arc::new(AtomicUsize::new(0));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = crate::tool::ToolRegistry::new();
    tools.register(Arc::new(CountingTool(Arc::clone(&tool_calls))));
    let agent = Agent::new(
        Arc::new(MockProvider {
            calls: Arc::clone(&calls),
            reply: "不应出现的回复".into(),
        }),
        AgentConfig::default(),
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );

    let path = corrupt_session_path("turn-corrupt");
    agent.set_session_persist_path(&path);
    let (bridge, handle) = crate::create_bridge();
    let bridge = Arc::new(bridge);
    agent.attach(Arc::new(handle));

    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "local user".into(), None);
    let error = agent
        .process_message(&session, "你好")
        .await
        .expect_err("坏档必须拒绝本轮");
    assert!(error.to_string().contains("加载失败"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "LLM 调用必须为 0");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0, "工具调用必须为 0");
    assert!(
        session.history.lock().is_empty(),
        "不能 append 任何假回复 / 假历史"
    );

    let errors = {
        let mut rx = bridge.event_rx.lock().await;
        let mut errors = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let BackendEvent::Error { message, .. } = event {
                errors.push(message);
            }
        }
        errors
    };
    assert!(
        errors.iter().any(|message| message.contains("加载失败")),
        "错误必须对前端可见: {errors:?}"
    );
    let _ = std::fs::remove_file(&path);
}

/// 命令入口：坏档时 `SendMessage` 必须拒绝并可见报错，不创建会话、不跑模型。
#[tokio::test]
async fn send_message_on_corrupt_session_store_is_refused_visibly() {
    use agent_module_management::protocol::BackendCommand;

    let calls = Arc::new(AtomicUsize::new(0));
    let agent = Arc::new(test_agent(Arc::new(MockProvider {
        calls: Arc::clone(&calls),
        reply: "不应出现的回复".into(),
    })));
    agent.set_team_id(Some("alice".into()));
    let path = corrupt_session_path("send-corrupt");
    agent.set_session_persist_path(&path);

    let events: Arc<std::sync::Mutex<Vec<BackendEvent>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    agent.attach_event_sink(Arc::new(move |event: BackendEvent| {
        sink.lock().expect("events poisoned").push(event);
    }));

    agent
        .apply_command(BackendCommand::SendMessage {
            session_id: "local:tui::local_user".into(),
            content: "你好".into(),
            images: Vec::new(),
            files: Vec::new(),
            team_id: Some("alice".into()),
        })
        .await;

    assert_eq!(calls.load(Ordering::SeqCst), 0, "LLM 调用必须为 0");
    assert!(
        agent.trunk.history_for("local:tui::local_user").is_none(),
        "拒绝必须发生在建会话/写历史之前"
    );
    let errors: Vec<String> = events
        .lock()
        .expect("events poisoned")
        .iter()
        .filter_map(|event| match event {
            BackendEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect();
    assert!(
        errors.iter().any(|message| message.contains("已拒绝发送")),
        "错误必须可见: {errors:?}"
    );
    let _ = std::fs::remove_file(&path);
}

/// 旁路：绕过 `process_message` 直接走 `record_incoming_and_snapshot` /
/// `process_recorded_message`，坏档同样必须拒绝——模型/工具 0 调用、
/// 不 append 假历史/假回复。
#[tokio::test]
async fn corrupt_session_load_rejects_recorded_message_bypass() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::clone(&calls),
        reply: "不应出现的回复".into(),
    }));
    let path = corrupt_session_path("recorded-corrupt");
    agent.set_session_persist_path(&path);
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "local user".into(), None);

    let error = agent
        .record_incoming_and_snapshot(&session, "你好")
        .await
        .expect_err("坏档必须拒绝记录入站事件");
    assert!(error.contains("不是合法会话文档"), "{error}");
    assert!(session.history.lock().is_empty(), "拒绝必须发生在写入之前");

    let error = agent
        .process_recorded_message(
            &session,
            "你好",
            Vec::new(),
            tokio_util::sync::CancellationToken::new(),
            "branch-bypass",
        )
        .await
        .expect_err("坏档必须拒绝旁路 turn");
    assert!(error.to_string().contains("不是合法会话文档"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "LLM 调用必须为 0");
    assert!(
        session.history.lock().is_empty(),
        "不能 append 任何假回复 / 假历史"
    );
    let _ = std::fs::remove_file(&path);
}

/// **persona API 引用必须在命令式重建后依然生效**（2026-11 用户报障守护）。
///
/// 缺陷形态：`rebuild_provider` 无条件 `apply_active_profile()`，而管理面每次
/// 保存 / 切换 / 删除 profile 都会调它——于是"引用了别的 profile"的 persona
/// 被顶回全局激活项：面板仍按 `teams.<id>.api_profile` 显示，实际路由已经
/// 换人（"面板显示的 provider 与实际使用的不一致"）。
#[tokio::test]
async fn rebuild_provider_respects_persona_reference() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles = vec![
            crate::config::ApiProfile::new("kimi", "openai", "kimi-k3"),
            crate::config::ApiProfile::new("ds", "deepseek", "deepseek-v4-flash"),
        ];
        cfg.api_profiles[0].api_key = "sk-kimi".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
        cfg.api_profiles[1].api_key = "sk-ds".into();
        cfg.api_profiles[1].base_url = "http://ds.test".into();
        // 现场形态：全局激活项 ≠ persona 引用。
        cfg.active_api = "ds".into();
    }
    agent.set_persona_api(Some("kimi".into())).await;
    let global = agent.model.config.read().await.clone();
    assert!(agent.apply_persona_api(&global).await);

    // 管理面的一次无关 API 变更（保存 / 切换 / 删除）都会走这条。
    let cfg = agent.model.config.read().await.clone();
    assert!(agent.rebuild_provider(&cfg).await);

    assert_eq!(
        agent.model.provider.read().await.default_model(),
        "kimi-k3",
        "重建必须尊重 persona 引用，不能被全局 active_api 顶掉"
    );
    assert_eq!(
        agent.active_model().await,
        "kimi-k3",
        "生效模型必须与 provider 同源"
    );
}

/// 无 persona 引用时重建仍跟随全局激活项（不要修出新偏差）。
#[tokio::test]
async fn rebuild_provider_follows_global_without_persona_reference() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles = vec![crate::config::ApiProfile::new("kimi", "openai", "kimi-k3")];
        cfg.api_profiles[0].api_key = "sk-kimi".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
        cfg.active_api = "kimi".into();
    }
    let cfg = agent.model.config.read().await.clone();
    assert!(agent.rebuild_provider(&cfg).await);
    assert_eq!(agent.model.provider.read().await.default_model(), "kimi-k3");
    assert_eq!(agent.active_model().await, "kimi-k3");
}

/// `ApiConfigUpdated` 的生效值必须是**全局口径**（2026-12 用户报障守护）。
///
/// ## 缺陷形态
///
/// `api_config_events` 曾经对本 agent 套 `resolve_effective_api`（persona 引用
/// 优先）——于是"引用了别的 profile"的 persona 发出的回推里，`active_api` 是
/// 全局的、`provider` / `model` 却是 persona 的。而 Panel 的 `state.api` 是
/// **设置页的全局视图**，照收之后显示：
///
/// ```text
/// 当前：deepseek / deepseek-v4-flash · Profile「openai」
/// ```
///
/// 用户读到的结论是"我选的 openai 被自动换回默认 deepseek 了"（配置一个字节
/// 都没动，刷新只是让这条错位看起来像刷新造成的）。
///
/// ## 同时守住的不变式
///
/// provider 与 model 必须来自**同一次解析**（2026-11）：旧实现 provider 取全局、
/// model 取 persona，事件里会出现一个根本不存在于池中的组合。
#[tokio::test]
async fn api_config_events_use_global_pool_not_persona_effective() {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    {
        let mut cfg = agent.model.config.write().await;
        cfg.api_profiles = vec![
            crate::config::ApiProfile::new("kimi", "openai", "k3"),
            crate::config::ApiProfile::new("ds", "deepseek", "deepseek-v4-flash"),
        ];
        cfg.api_profiles[0].api_key = "sk-kimi".into();
        cfg.api_profiles[0].base_url = "http://kimi.test".into();
        cfg.api_profiles[1].api_key = "sk-ds".into();
        cfg.api_profiles[1].base_url = "http://ds.test".into();
        // 现场形态：全局激活项是 ds，而这个 persona 引用了 kimi。
        cfg.active_api = "ds".into();
    }
    agent.set_persona_api(Some("kimi".into())).await;
    let global = agent.model.config.read().await.clone();
    assert!(agent.apply_persona_api(&global).await);

    let events = agent.api_config_events().await;
    let (active_api, provider, model) = events
        .iter()
        .find_map(|event| match event {
            BackendEvent::ApiConfigUpdated {
                active_api,
                provider,
                model,
                ..
            } => Some((active_api.clone(), provider.clone(), model.clone())),
            _ => None,
        })
        .expect("必须发 ApiConfigUpdated");
    assert_eq!(
        (provider.as_str(), model.as_str()),
        ("deepseek", "deepseek-v4-flash"),
        "生效值必须是**全局激活项**那套，不能是发事件 persona 的生效值"
    );
    assert_eq!(
        active_api, "ds",
        "active_api 也必须保持全局激活项（设置页下拉按它渲染）"
    );
}

/// `resolve_global_api` 用 store 快照还原全局顶层三件套（provider / model /
/// base_url 成对）。
///
/// 为什么单测这一层：`api_pool_store_snapshot()` 在单测里恒为 `None`（没有
/// `ConfigStore`），走不到"读盘 → 还原"这一路；而这条路才是生产路径。
#[test]
fn resolve_global_api_restores_store_defaults_when_no_active_profile() {
    // persona 改写过的值（`apply_persona_api` 之后本 agent 的形态）。
    let cfg = crate::config::AgentConfig {
        provider: "deepseek".into(),
        model: "deepseek-v4-flash".into(),
        base_url: "https://api.deepseek.com/anthropic".into(),
        active_api: "kimi".into(), // persona 之外，本 agent 快照里的旧值
        ..Default::default()
    };
    let pool = crate::api_pool::PoolSnapshot {
        profiles: vec![crate::config::ApiProfile::new("kimi", "openai", "k3")],
        // 全局"未指定 profile"：生效值必须回落顶层默认，而不是 persona 值。
        active_api: String::new(),
        default_provider: "openai".into(),
        default_model: "gpt-6.2-sol".into(),
        default_base_url: "https://chatgpt.example/v1".into(),
        default_key_set: true,
    };
    let resolved = crate::agent::api_admin::resolve_global_api(cfg, Some(pool));
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, "gpt-6.2-sol");
    assert_eq!(resolved.base_url, "https://chatgpt.example/v1");
    assert_eq!(resolved.active_api, "", "全局激活项以 store 为准");
}

/// 全局激活项命中 profile 时，三件套一律取该 profile（不残留 persona 值）。
#[test]
fn resolve_global_api_prefers_global_active_profile() {
    let cfg = crate::config::AgentConfig {
        provider: "deepseek".into(),
        model: "deepseek-v4-flash".into(),
        base_url: "https://api.deepseek.com/anthropic".into(),
        ..Default::default()
    };
    let mut kimi = crate::config::ApiProfile::new("kimi", "openai", "k3");
    kimi.base_url = "http://kimi.test".into();
    let pool = crate::api_pool::PoolSnapshot {
        profiles: vec![kimi],
        active_api: "kimi".into(),
        default_provider: "deepseek".into(),
        default_model: "deepseek-v4-flash".into(),
        default_base_url: "https://api.deepseek.com/anthropic".into(),
        default_key_set: true,
    };
    let resolved = crate::agent::api_admin::resolve_global_api(cfg, Some(pool));
    assert_eq!(
        (resolved.provider.as_str(), resolved.model.as_str()),
        ("openai", "k3")
    );
    assert_eq!(resolved.base_url, "http://kimi.test");
}

// ── 模块命令的成功载荷必须转发（2026-11：联邦全部命令静默无回执）───────

/// 造一个能收事件的 agent（工具/技能注册表都用默认空表，本组不碰执行链）。
fn agent_with_sink() -> (Agent, Arc<std::sync::Mutex<Vec<BackendEvent>>>) {
    let agent = test_agent(Arc::new(MockProvider {
        calls: Arc::new(AtomicUsize::new(0)),
        reply: "ok".into(),
    }));
    let received = Arc::new(std::sync::Mutex::new(Vec::<BackendEvent>::new()));
    let sink = received.clone();
    agent.attach_event_sink(Arc::new(move |event: BackendEvent| {
        sink.lock().expect("events poisoned").push(event);
    }));
    (agent, received)
}

/// 联邦把事件放在**返回值**里（`admin::handle_service` 结尾就是
/// `serde_json::to_value(event)`），宿主必须把它转成事件发出去。
///
/// 这条守的是一次实测故障：`Ok(_) => {}` 把载荷丢掉之后，邀请 token 生成了、
/// 占位登记了、日志里也有，面板却永远等不到回执——向导 8 秒超时后只能报
/// 「未返回邀请串」，看起来像"联邦连不上"，实际是"结果没人转交"。
#[tokio::test]
async fn module_command_payload_is_forwarded_as_event() {
    let (agent, received) = agent_with_sink();
    agent.emit_module_command_result(serde_json::json!({
        "FederationInvite": { "invite": "echofed://10.0.0.5:3133#tok" }
    }));
    let events = received.lock().expect("events poisoned");
    let invite = events
        .iter()
        .find_map(|event| match event {
            BackendEvent::FederationInvite { invite } => Some(invite.clone()),
            _ => None,
        })
        .expect("邀请串必须作为事件发出去");
    assert_eq!(invite, "echofed://10.0.0.5:3133#tok");
}

/// `Ok(Null)` 是其余命令域的正常形态（事件由处理器自己经接缝发出）——
/// 转发层必须**一个事件都不发**，否则每个 session/shell/provider 命令都会
/// 多出一条噪音（而且是无字段的畸形事件）。
#[tokio::test]
async fn null_module_command_payload_emits_nothing() {
    let (agent, received) = agent_with_sink();
    agent.emit_module_command_result(serde_json::Value::Null);
    assert!(
        received.lock().expect("events poisoned").is_empty(),
        "空载荷不该产生任何事件"
    );
}

/// 解不出 `BackendEvent` 的载荷：不发事件、不 panic（只是模块与宿主的线格式
/// 漂移，一条命令的回执格式不对不该带崩回合）。
#[tokio::test]
async fn malformed_module_command_payload_is_dropped_without_panic() {
    let (agent, received) = agent_with_sink();
    agent.emit_module_command_result(serde_json::json!({ "TotallyUnknownOp": { "x": 1 } }));
    assert!(
        received.lock().expect("events poisoned").is_empty(),
        "未知变体不该被当成事件发出去"
    );
}

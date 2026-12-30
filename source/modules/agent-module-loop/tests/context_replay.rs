//! End-to-end scripted replay. No network, user data or disk history.
use agent_module_loop::agent::session_query::SessionQueryRegistry;
use agent_module_loop::context::{BudgetMode, RouteLimits};
use agent_module_loop::{Agent, AgentConfig, SkillRegistry, ToolRegistry, TurnRunner};
use agent_module_tools::session::ReadToolResult;
use echo_context::{EventBus, WaterfallDecision};
use echo_defs::module_instance::InstanceRegistry;
use echo_defs::token::estimate_request_tokens;
use echo_defs::{
    ChatChunk, ChatRequest, ChatResponse, ChatRole, LlmError, LlmProvider, Tool, ToolCall,
    ToolError,
};
use echo_session::SessionKey;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

struct Fixture(Arc<AtomicUsize>);
#[async_trait::async_trait]
impl Tool for Fixture {
    fn name(&self) -> &str {
        "sample"
    }
    fn description(&self) -> &str {
        "scripted tool"
    }
    async fn execute(&self, _: Value) -> Result<String, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(format!("headers\n{}\nexit code: 0", "甲".repeat(5000)))
    }
}

#[derive(Default)]
struct Replay {
    steps: usize,
    requests: Mutex<Vec<ChatRequest>>,
}
#[async_trait::async_trait]
impl LlmProvider for Replay {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn chat(&self, r: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let mut log = self.requests.lock().unwrap();
        let i = log.len();
        log.push(r.clone());
        let mut response = ChatResponse::empty();
        if i < self.steps {
            response.tool_calls.push(ToolCall {
                id: format!("result-{i}"),
                name: "sample".into(),
                arguments: "{}".into(),
            });
        } else if i == self.steps && self.steps > 0 {
            // Exercise the same budget on a max_tokens continuation.
            response.content = Some("partial".into());
            response.stop_reason = Some("max_tokens".into());
        } else {
            response.content = Some("done".into());
        }
        Ok(response)
    }
    async fn chat_stream(
        &self,
        r: &ChatRequest,
        _: tokio::sync::mpsc::UnboundedSender<ChatChunk>,
    ) -> Result<ChatResponse, LlmError> {
        self.chat(r).await
    }
}
fn build(mode: BudgetMode, stream: bool, steps: usize) -> (Agent, Arc<Replay>, Arc<AtomicUsize>) {
    let mut config = AgentConfig {
        provider: "mock".into(),
        stream_output: stream,
        max_tool_iterations: steps + 4,
        ..Default::default()
    };
    config.context.budget_mode = mode;
    config.context.tool_result_folding = true;
    config.context.routes.insert(
        "mock:test".into(),
        RouteLimits {
            window: Some(8192),
            input: None,
            output: Some(1024),
        },
    );
    let replay = Arc::new(Replay {
        steps,
        ..Default::default()
    });
    let registry = Arc::new(SessionQueryRegistry::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Fixture(calls.clone())));
    tools.register(Arc::new(ReadToolResult::new(registry.clone())));
    let agent = Agent::new(
        replay.clone(),
        config,
        SkillRegistry::new(),
        tools,
        Arc::new(InstanceRegistry::new()),
    );
    agent.set_team_id(Some("test".into()));
    registry.register("test", &agent.trunk);
    (agent, replay, calls)
}

#[tokio::test]
async fn thirty_steps_and_continuation_are_bounded_and_do_not_reexecute() {
    for stream in [false, true] {
        let mut totals = Vec::new();
        for mode in [BudgetMode::Off, BudgetMode::Observe, BudgetMode::Enforce] {
            let (agent, replay, calls) = build(mode, stream, 30);
            let session = agent
                .trunk
                .get_or_create(&SessionKey::local_tui(), "user".into(), None);
            assert_eq!(
                agent
                    .process_message(&session, "must keep this input")
                    .await
                    .unwrap(),
                "done"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 30);
            let log = std::mem::take(&mut *replay.requests.lock().unwrap());
            assert_eq!(log.len(), 32);
            totals.push(log.iter().map(estimate_request_tokens).sum::<usize>());
            for request in &log {
                if mode == BudgetMode::Enforce {
                    assert!(estimate_request_tokens(request) <= 8192 - 1024 - 512);
                    assert_eq!(request.max_tokens, Some(1024));
                } else {
                    assert_eq!(request.max_tokens, None);
                }
                assert!(request
                    .messages
                    .iter()
                    .any(|m| m.content == "must keep this input"));
                let mut pending = std::collections::HashSet::new();
                for m in &request.messages {
                    if m.role == ChatRole::Tool {
                        assert!(pending.remove(m.tool_call_id.as_ref().unwrap()));
                    } else {
                        assert!(pending.is_empty());
                        for call in m.tool_calls.iter().flatten() {
                            pending.insert(&call.id);
                        }
                    }
                }
                assert!(pending.is_empty());
            }
            if mode == BudgetMode::Enforce {
                let folded = &log[1].messages.last().unwrap().content;
                assert!(folded.starts_with("headers") && folded.ends_with("exit code: 0"));
                let reference = folded
                    .split("ref=\"")
                    .nth(1)
                    .unwrap()
                    .split('"')
                    .next()
                    .unwrap();
                let cx = echo_defs::tool::ToolContext {
                    team_id: Some("test".into()),
                    session_id: session.id.clone(),
                    ..Default::default()
                };
                let page = agent
                    .tools
                    .execute_rich_in(
                        &cx,
                        "read_tool_result",
                        json!({"ref":reference,"offset":2000,"limit":20}),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&page.text).unwrap()["text"],
                    "甲".repeat(20)
                );
                // The next turn is reconstructed from raw events, not a copy
                // of this turn. Neither repeated calls nor a reload of history
                // may cause an unbounded request.
                assert_eq!(
                    agent
                        .process_message(&session, "second turn")
                        .await
                        .unwrap(),
                    "done"
                );
                let log = replay.requests.lock().unwrap();
                assert!(log.iter().all(|r| estimate_request_tokens(r) <= 6656));
                assert!(log[0]
                    .messages
                    .iter()
                    .any(|m| m.content.contains("重复结果")));
                assert_eq!(calls.load(Ordering::SeqCst), 60);
            }
        }
        eprintln!("replay stream={stream}: input estimates off/observe/enforce {totals:?}");
        assert_eq!(totals[0], totals[1]);
        assert!(totals[2] * 10 < totals[0] * 7);
    }
}

#[tokio::test]
async fn refuses_oversized_input_without_sending_a_truncated_user_message() {
    let (agent, replay, _) = build(BudgetMode::Enforce, false, 0);
    agent.trunk.set_memory_limit_tokens(200);
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let input = format!("{}末尾硬约束", "甲".repeat(201));
    let err = agent.process_message(&session, &input).await.unwrap_err();
    assert!(err.to_string().contains("context_overflow"));
    assert!(replay.requests.lock().unwrap().is_empty());
    assert_eq!(agent.trunk.context_source(&session.id)[0].content, input);
}

#[tokio::test]
async fn final_gate_catches_oversized_schema_after_waterfall() {
    let (agent, replay, _) = build(BudgetMode::Enforce, true, 0);
    let bus = Arc::new(EventBus::default());
    let _hook = bus.subscribe::<agent_module_loop::AgentRequest, _>(|evt, _| {
        evt.request.tools.as_mut().unwrap()[0].description = "甲".repeat(8192);
        WaterfallDecision::ShortCircuit
    });
    agent.set_loop_runner(Arc::new(TurnRunner::new(
        bus,
        replay.clone(),
        Arc::new(agent_module_loop::ToolPipeline::new()),
        Default::default(),
    )));
    let session = agent
        .trunk
        .get_or_create(&SessionKey::local_tui(), "user".into(), None);
    let err = agent.process_message(&session, "small").await.unwrap_err();
    assert!(err.to_string().contains("context_overflow"));
    assert!(replay.requests.lock().unwrap().is_empty());
}

#[test]
fn replay_different_inputs_and_windows() {
    use agent_module_loop::context::RequestPolicy;
    use echo_defs::ChatMessage;
    for window in [8192usize, 32768, 128000, 1000000] {
        let policy = RequestPolicy {
            mode: BudgetMode::Enforce,
            route: "mock:test".into(),
            model: "test".into(),
            limits: RouteLimits {
                window: Some(window),
                input: None,
                output: Some(1024),
            },
            history_limit: 800000,
            folding: false,
            store: None,
        };
        let input = window - 1024 - (window - 1024).div_ceil(20).max(512);
        let mut sample_count = 0;
        for variant in 0..6 {
            for kind in 0..5 {
                let mut messages = vec![ChatMessage::system("固定规则")];
                let mut user = ChatMessage::user(format!("requirement {variant} — 保留末尾约束"));
                if kind == 4 {
                    user.images
                        .push("https://example.invalid/fixture.png".into());
                }
                messages.push(user.clone());
                for step in 0..(if kind == 0 { 0 } else { 10 }) {
                    let id = format!("{variant}-{kind}-{step}");
                    let (name, body) = match kind {
                        1 => (
                            "search_code",
                            format!(
                                "{id} src/fixture.rs:42: {}",
                                "fn example() {}\n".repeat(200 + variant)
                            ),
                        ),
                        2 => (
                            "edit_file",
                            format!("{id} changed: {}", "@@ -1 +1 @@\n".repeat(140 + variant)),
                        ),
                        3 => (
                            "test",
                            format!("{id} {} ERROR {variant}", "日志".repeat(600 + variant)),
                        ),
                        _ => ("vision", format!("{id} {}", "看图".repeat(350 + variant))),
                    };
                    messages.push(ChatMessage::assistant_with_tool_calls(
                        "",
                        None,
                        vec![ToolCall {
                            id: id.clone(),
                            name: name.into(),
                            arguments: "{}".into(),
                        }],
                    ));
                    messages.push(ChatMessage::tool(body, id));
                }
                let mut req = ChatRequest {
                    model: "test".into(),
                    messages,
                    tools: None,
                    temperature: None,
                    max_tokens: None,
                };
                let original = req.messages.clone();
                policy.prepare("s", &mut req, true).unwrap();
                policy.validate(&mut req).unwrap();
                assert!(estimate_request_tokens(&req) <= input);
                assert_eq!(req.messages[1], user);
                assert_eq!(req.messages.last(), original.last());
                if kind == 0 {
                    assert_eq!(req.messages, original);
                }
                for group in req.messages[2..].chunks(2) {
                    assert_eq!(group.len(), 2);
                    assert_eq!(
                        group[0].tool_calls.as_ref().unwrap()[0].id,
                        group[1].tool_call_id.as_ref().unwrap().as_str()
                    );
                }
                sample_count += 1;
            }
        }
        assert_eq!(sample_count, 30);
    }
}

#[test]
fn explicit_limits_and_unknown_window_roundtrip() {
    use agent_module_loop::context::RequestPolicy;
    let cfg: AgentConfig = toml::from_str(
        r#"
        [context]
        budget_mode="enforce"
        tool_result_folding=true
        [context.routes."demo:m:8b"]
        input=2048
        output=700
    "#,
    )
    .unwrap();
    let saved = toml::to_string(&cfg).unwrap();
    assert_eq!(
        toml::from_str::<AgentConfig>(&saved).unwrap().context,
        cfg.context
    );
    assert_eq!(
        AgentConfig::default().context.budget_mode,
        BudgetMode::Observe
    );
    let mut policy = RequestPolicy {
        mode: cfg.context.budget_mode,
        route: "demo:m:8b".into(),
        model: "m:8b".into(),
        limits: cfg.context.routes["demo:m:8b"],
        history_limit: 10000,
        folding: true,
        store: None,
    };
    let mut req = ChatRequest {
        model: policy.model.clone(),
        messages: vec![echo_defs::ChatMessage::user("甲".repeat(1532))],
        tools: None,
        temperature: None,
        max_tokens: Some(999),
    };
    policy.validate(&mut req).unwrap();
    assert_eq!(req.max_tokens, Some(700));
    req.messages[0].content.push('乙');
    assert!(policy.validate(&mut req).is_err());
    policy.limits = RouteLimits::default();
    req.max_tokens = None;
    policy.validate(&mut req).unwrap();
    assert_eq!(req.max_tokens, None);
    req.model = "other".into();
    assert!(policy
        .validate(&mut req)
        .unwrap_err()
        .contains("context_route_changed"));
}

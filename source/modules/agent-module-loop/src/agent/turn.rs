//! Turn 驱动（harness 侧）：把一条已登记的输入交给 agent-module-loop `TurnRunner`
//! 执行，并负责提示词构建、工具执行器（超时 / 取消 / visible_reply）、
//! 流式转发与 runner 生命周期事件 → Panel 事件的翻译。
//!
//! 2026-10 架构评审：从 `agent/mod.rs` 抽出，并删除并行存在的内置循环
//! （单轨化，见 `document/core/agent-loop.md`）。

use anyhow::{anyhow, Result};

use super::boundary::BoundaryKind;
use super::streaming::spawn_delta_forwarder;
use super::tool_dispatch::tool_timeout_notice;
use super::{structured_message_sequence, Agent, TURN_CANCELLED};
use crate::event::BackendEvent;
use crate::llm::{ChatMessage, ChatRequest};
use crate::session::Session;

/// 按内容标记（而非会话平台）判定输入边界：平台会话也可能收到后台 / TUI
/// 输入（无 hook），那类输入必须在后台作答、绝不推送到平台。
///
/// **框架不认识任何平台名**：平台由标记本身（`<X_message_hook>`）带出来，
/// 「是否平台会话」用 [`SessionKey::is_local`] 判断（`local` 是宿主自己的
/// 平台标识）。
pub(super) fn input_boundary(session: &Session, content: &str) -> Option<BoundaryKind> {
    if let Some(platform) = crate::input_marker::platform_hook_of(content) {
        Some(BoundaryKind::PlatformHook {
            platform: platform.to_string(),
        })
    } else if content.contains(crate::input_marker::TIMER_EVENT_OPEN) {
        Some(BoundaryKind::Timer)
    } else if !session.session_key.is_local() {
        Some(BoundaryKind::BackendInput)
    } else {
        None
    }
}

impl Agent {
    /// 当前 turn 驱动：组合根注入的共享 runner；未注入（单元测试 / 独立
    /// 嵌入）时按本 agent 的 provider 与配置惰性构建一个默认 runner 并缓存。
    pub(super) async fn turn_runner(&self) -> std::sync::Arc<crate::TurnRunner> {
        if let Some(runner) = self.turns.runner.read().await.clone() {
            return runner;
        }
        let mut slot = self.turns.runner.write().await;
        if let Some(runner) = slot.clone() {
            return runner;
        }
        let (max_tool_iterations, max_tokens) = {
            let cfg = self.model.config.read().await;
            (cfg.max_tool_iterations.max(1), cfg.effective_max_tokens())
        };
        let runner = std::sync::Arc::new(crate::TurnRunner::new(
            std::sync::Arc::new(echo_context::EventBus::default()),
            self.model.provider.read().await.clone(),
            std::sync::Arc::new(crate::ToolPipeline::new()),
            crate::LoopOptions {
                max_tool_iterations,
                max_tokens,
            },
        ));
        *slot = Some(runner.clone());
        runner
    }

    /// 驱动一轮 turn（**唯一循环实现**：agent-module-loop `TurnRunner`）。
    ///
    /// 2026-10 架构评审单轨化：此前普通输入走 agent-module-loop、QQ hook / 定时器 /
    /// QQ 会话走内置循环（两套 ~300 行的同构循环，靠"逐项同口径"注释维持
    /// 一致，已多次漂移）。内置循环对边界输入的唯一差异是提示词边界块
    /// （[`BoundaryKind`]），现由本函数统一注入；其余语义（截断续写、超时
    /// 守卫、取消、visible_reply、图片透传、流式）本就由 runner + 本函数的
    /// executor 承担。
    ///
    /// `history_snapshot` 由调用方提供时以点切快照为基准，不重复读取。
    ///
    /// 承担的 harness 职责：
    /// - **UI 事件**：`AgentThinking` 起、`LlmRequest`/`LlmResponse`（经 runner
    ///   总线翻译）、`AgentReasoning`（回调）、`AgentCompleted` 收；
    /// - **/context 视图**：写 `last_prompt_blocks`；
    /// - **动态模型/provider**：每 turn 解析并绑定；运行期切换下一轮生效；
    /// - **在途取消**：模型请求与工具执行均与 turn 取消竞速；
    /// - **工具产出**：图片透传（`ToolOutcome`）、成功 `send_*` 触发
    ///   visible_reply 抑制；
    /// - **超时守卫**：`tool_guard_timeout` + 共享 notice（超时只中止该工具）。
    pub(super) async fn process_message_inner(
        &self,
        session: &Session,
        content: &str,
        history_snapshot: Option<Vec<ChatMessage>>,
        turn_cancel: tokio_util::sync::CancellationToken,
        visible_reply: Option<tokio::sync::watch::Sender<bool>>,
        branch_id: &str,
    ) -> Result<String> {
        let runner = self.turn_runner().await;
        let queued_at = std::time::Instant::now();
        let message_sequence = structured_message_sequence(content);
        let session_id = session.id.clone();
        tracing::info!(
            session = %session_id,
            branch_id = %branch_id,
            message_sequence = message_sequence.unwrap_or_default(),
            "agent turn started"
        );
        self.emit(BackendEvent::AgentThinking {
            session_id: session_id.clone(),
            team_id: None,
        });
        // 系统提示词（分层）：base（persona
        // system_prompt 覆盖值）→ 全局 system 技能 → persona 系统技能
        // （capabilities.system_skills）→ … → 工作区会话注入 → 输入边界。
        let boundary = input_boundary(session, content);
        let (base, module_blocks) = {
            let base = self.model.config.read().await.system_prompt.clone();
            // 按**本次 turn 的会话**收集模块文本块（2026-10 多窗口修复）：
            // 上下文里带着 session_id，模块据此决定给自己那一份内容。
            self.refresh_prompt_contributions(&session_id, content)
                .await;
            let module_blocks = self.collect_module_text_blocks(&session_id, content).await;
            (base, module_blocks)
        };
        let blocks = crate::agent::prompt::build_prompt_blocks(
            &base,
            boundary,
            &module_blocks,
            self.prompt.contributed_blocks(),
        )
        .await;
        let system_prompt = crate::agent::prompt::join_prompt_blocks(&blocks);
        // `/context` 视图：保存最近一次提示词块（按会话记录，多会话互不覆盖）。
        self.prompt.remember(&session_id, blocks);
        let history = history_snapshot.unwrap_or_else(|| session.history.lock().clone());
        // 工具 schema：注册表是唯一真源。编排工具
        // （spawn_subagent）同样由注册表提供（组合根装配时注册），这里不得
        // 再追加同名定义——重复工具名会让 API 拒绝整个请求
        // （"Tool names must be unique"）。
        let tools = (*self.tools.definitions().await).clone();

        // 一整轮只解析一次完整路由（Provider + 模型）。此前模型在 turn 开始
        // 解析、Provider 却每 step 重读——用户执行工具期间切模型会让同一轮里
        // 的后续步骤出现「新 Provider + 旧模型」错配。本轮内固定使用这一次解析。
        let (turn_provider, model, session_profile) = self.resolve_budget_route(&session_id).await;
        let persona = self.persona_api().await;
        let (policy, turn_output) = {
            let cfg = self.model.config.read().await;
            let persona_ref = persona.as_deref().filter(|name| {
                let (profile, _) = crate::config::parse_ref(name);
                cfg.api_profiles.iter().any(|p| p.name == profile)
            });
            let profile = session_profile
                .as_deref()
                .or(persona_ref)
                .unwrap_or(&cfg.active_api);
            let (name, _) = crate::config::parse_ref(profile);
            let name = if name.is_empty() {
                &cfg.provider
            } else {
                &name
            };
            let route = format!("{name}:{model}");
            let mut limits = cfg.context.routes.get(&route).copied().unwrap_or_default();
            // The persona window is not proof of another profile's capacity.
            if session_profile.is_none() {
                if let Some(w) = cfg.context_window_tokens.filter(|w| *w > 0) {
                    limits.window = Some(limits.window.filter(|n| *n > 0).unwrap_or(w).min(w));
                }
            }
            (
                crate::context::RequestPolicy {
                    mode: cfg.context.budget_mode,
                    route,
                    model: model.clone(),
                    limits,
                    history_limit: self.trunk.memory_limit_tokens(),
                    folding: cfg.context.tool_result_folding,
                    store: Some(&self.trunk),
                },
                cfg.effective_max_tokens(),
            )
        };
        let enforce = policy.enforcing();

        // 推理回调（引用式，生命周期 = run 调用作用域）。
        let reasoning_cb = |sid: String, text: String| {
            self.emit_reasoning(&sid, branch_id, &Some(text));
        };
        // 中间叙述回调（与推理同构，生命周期 = run 调用作用域）：
        // 同一步里「正文 + 工具调用」的正文——落事件日志 + 发 AgentNarration。
        let narration_cb = |sid: String, text: String| {
            self.emit_narration(&sid, branch_id, &text);
        };

        // ── 模型往返观测（2026-10-19 审计缺口修复）──
        // 每步落一条 `ModelStep` 事件：step_index / 模型 / token /
        // 请求→响应耗时 / 本步工具调用 id。此前日志只有逐个 ToolCall，
        // "一条响应里几个工具"只能靠时间戳间隔猜（审计实测 95% 的响应
        // 被判定为单调用轮，无法区分"模型只发一个"与"框架丢弃并行"）。
        //
        // 时钟在同 turn 的 AgentRequest 观察者里刷新，在 ModelResponse 里
        // 读差值——两者都是 emit_sync、顺序固定（见 agent-module-loop runner）。
        let step_clock: std::sync::Arc<std::sync::Mutex<std::time::Instant>> =
            std::sync::Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        let step_seq = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // ── 生命周期事件翻译（2026-10 巡检）──
        // 订阅 runner 的事件总线，把 turn/step 事件转发为 Panel 事件
        // 。订阅按 session_id 过滤——runner 可被
        // 多会话并发共享；Disposer 随本作用域保管，函数返回即注销。
        let emit_handle = self.emit_handle();
        let _subscriptions = {
            let bus = runner.bus().clone();
            let mut disposers: Vec<echo_context::Disposer> = Vec::new();
            {
                let emit = emit_handle.clone();
                let sid = session_id.clone();
                let turn = branch_id.to_string();
                let clock = std::sync::Arc::clone(&step_clock);
                disposers.push(bus.observe::<crate::AgentRequest, _>(move |evt| {
                    // session + turn 双过滤：并行模式同会话并发分支时
                    // 各 turn 的订阅互不串收（2026-10 巡检）。
                    if evt.session_id == sid && evt.turn_id.as_deref() == Some(turn.as_str()) {
                        // 模型请求发出：记下时刻，供本步 ModelStep 算往返耗时。
                        if let Ok(mut slot) = clock.lock() {
                            *slot = std::time::Instant::now();
                        }
                        emit(BackendEvent::LlmRequest {
                            session_id: evt.session_id.clone(),
                            model: evt.request.model.clone(),
                        });
                    }
                }));
            }
            {
                let emit = emit_handle.clone();
                let sid = session_id.clone();
                let turn = branch_id.to_string();
                let clock = std::sync::Arc::clone(&step_clock);
                let seq = std::sync::Arc::clone(&step_seq);
                let trunk = self.trunk.clone();
                disposers.push(bus.observe::<crate::ModelResponse, _>(move |evt| {
                    if evt.session_id == sid && evt.turn_id.as_deref() == Some(turn.as_str()) {
                        // 本步往返耗时（请求发出 → 响应到达）。
                        let elapsed_ms = clock
                            .lock()
                            .ok()
                            .map(|since| since.elapsed().as_millis() as u64);
                        // 步号自增：`StepStart` 没有 turn_id（并发分支无法
                        // 归因），故用本 turn 自己的计数，口径与 runner 的
                        // step_index 一致（每步一次 ModelResponse）。
                        let step_index = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        // 落 durable 事件（模型不可见 / 不进时间线 / 不进
                        // 压缩转录）：审计据此算"每轮打包了几个工具"、每步
                        // 的 token 与延迟（2026-10-19 审计缺口）。
                        trunk.append_event(echo_session::SessionEvent::ModelStep(
                            echo_session::event::ModelStepEvent {
                                step_index,
                                model: evt.model.clone(),
                                prompt_tokens: evt.prompt_tokens,
                                completion_tokens: evt.completion_tokens,
                                tool_call_ids: evt
                                    .tool_calls
                                    .iter()
                                    .map(|call| call.id.clone())
                                    .collect(),
                                turn: evt.turn_id.clone(),
                                elapsed_ms,
                                started_at_ms: chrono::Utc::now().timestamp_millis(),
                                session: Some(evt.session_id.clone()),
                            },
                        ));
                        emit(BackendEvent::LlmResponse {
                            session_id: evt.session_id.clone(),
                            model: evt.model.clone(),
                            prompt_tokens: evt.prompt_tokens,
                            completion_tokens: evt.completion_tokens,
                        });
                    }
                }));
            }
            disposers
        };

        // 动态 chat 出口（2026-10 巡检）：每 step 解析**当前** provider 与
        // 预算（persona API 切换即时生效）；参数转 owned、future 仅借 self。
        //
        // 流式接线（2026-10）：主对话 turn 经 `chat_stream` + 增量转发
        // （`AgentContentDelta` / `AgentReasoningDelta`，~40ms 合并批）；
        // `stream_output=false` 时退回整段 `chat`。每 step 一个转发任务，
        // 返回前 flush 收尾（增量先于后续事件到达）。
        let stream_emitter = self.emit_handle();
        let stream_session = session_id.clone();
        let stream_branch = branch_id.to_string();
        let chat_executor: crate::ChatExecutor<'_> = &|mut request: ChatRequest| {
            let this = self;
            let emitter = stream_emitter.clone();
            let sid = stream_session.clone();
            let bid = stream_branch.clone();
            let provider = std::sync::Arc::clone(&turn_provider);
            Box::pin(async move {
                // In enforce mode the final check already reserved this exact
                // output budget. Never overwrite it after admission.
                if !enforce {
                    request.max_tokens = this.model.config.read().await.effective_max_tokens();
                }
                if !this.model.config.read().await.stream_output {
                    return provider.chat(&request).await;
                }
                let (delta_tx, delta_rx) = tokio::sync::mpsc::unbounded_channel();
                let forwarder = spawn_delta_forwarder(delta_rx, emitter, sid, bid);
                let result = provider.chat_stream(&request, delta_tx).await;
                let _ = forwarder.await;
                result
            })
        };

        // 工具执行器（异步版）：超时守卫（`tool_guard_timeout`）
        // + turn 取消竞速（在途工具可立即中止）+ visible_reply 抑制。
        // run_tool 内部已发 ToolCall/ToolResult 事件并写事件日志；被 drop 的
        // future 已记录 ToolCall 事件，补记中断结果保持事件日志成对。
        // 取消令牌的克隆副本（executor 闭包持有其引用；原令牌稍后 move 进
        // runner.run，#[E0505] 的规避——两者语义一致，同源取消）。
        let cancel_for_tools = turn_cancel.clone();
        let executor: crate::ToolExecutor<'_> =
            &|sid: &str, _branch: &str, call: &crate::llm::ToolCall| {
                let this = self;
                let call = call.clone();
                let sid = sid.to_string();
                let branch = branch_id.to_string();
                let cancel = cancel_for_tools.clone();
                let visible = visible_reply.clone();
                Box::pin(async move {
                    // 工具开始执行时刻（中断补记 elapsed_ms 用；语义 = 开始到中断判定）。
                    let tool_started = std::time::Instant::now();
                    let guard = this.tool_guard_timeout(&call).await;
                    // 每次调用一个 child token：超时不取消整个 turn，但必须让
                    // 已把取消信号接进内部任务的工具（如 checklist）停止排队写。
                    let invocation_cancel = cancel.child_token();
                    tokio::select! {
                        result = tokio::time::timeout(
                            guard,
                            this.run_tool_with_cancel(
                                &sid,
                                &branch,
                                &call,
                                Some(invocation_cancel.clone()),
                            ),
                        ) => {
                            match result {
                                Ok(tool_result) => {
                                    // 成功的 send_* 即该分支的可见回复：抑制
                                    // 并行的临时等待回复。
                                    let failed =
                                        tool_result.text.trim_start().starts_with("error:");
                                    if !failed
                                        && this.tools_produce_visible_output(&call.name).await
                                    {
                                        if let Some(visible) = &visible {
                                            let _ = visible.send(true);
                                        }
                                    }
                                    crate::ToolOutcome::with_images(
                                        tool_result.text.clone(),
                                        tool_result.images.clone(),
                                    )
                                }
                                Err(_) => {
                                    invocation_cancel.cancel();
                                    let text = tool_timeout_notice(&call.name, guard.as_secs());
                                    this.record_interrupted_tool_result(
                                        &sid,
                                        &branch,
                                        &call,
                                        &text,
                                        true,
                                        tool_started.elapsed().as_millis() as u64,
                                    );
                                    crate::ToolOutcome::text(text)
                                }
                            }
                        }
                        _ = cancel.cancelled() => {
                            this.record_interrupted_tool_result(
                                &sid,
                                &branch,
                                &call,
                                "error: tool execution cancelled",
                                false,
                                tool_started.elapsed().as_millis() as u64,
                            );
                            crate::ToolOutcome::text("error: tool execution cancelled")
                        }
                    }
                })
            };

        let result = {
            // 编排工具**没有独立通道**（2026-11 S7）。
            //
            // 此前 `spawn_subagent` 走一条并行路径（`is_async_tool` +
            // `execute_async`），与注册表路径各自实现了一遍"记 ToolCall / 记
            // ToolResult / 受理"——两份逻辑，只因为它的执行体要拿会话、分支和
            // 取消信号，而这些当时只能靠宿主按工具名猜。
            //
            // 现在工具自己声明（`Tool::execute_in` + `ToolContext`）：它就是注册表
            // 里的一个普通工具，事件日志、脱敏、超时全部由同一条执行链负责。
            let extras = crate::runner::RunExtras {
                tools: Some(tools),
                policy: Some(&policy),
                turn_output: Some(turn_output),
                on_reasoning: Some(&reasoning_cb),
                on_narration: Some(&narration_cb),
                model: Some(model),
                chat: Some(chat_executor),
                turn_id: Some(branch_id.to_string()),
                // 每 turn 读配置：运行期调整 max_tool_iterations 下一 turn 生效。
                max_iterations: Some(self.model.config.read().await.max_tool_iterations.max(1)),
            };
            runner
                .run(
                    &session_id,
                    content.to_string(),
                    system_prompt,
                    history,
                    turn_cancel,
                    executor,
                    extras,
                )
                .await
        };

        match result {
            Ok(reply) => {
                // turn 完成：busy 收尾。
                self.emit(BackendEvent::AgentCompleted {
                    session_id: session_id.clone(),
                });
                tracing::info!(
                    session = %session_id,
                    branch_id = %branch_id,
                    message_sequence = message_sequence.unwrap_or_default(),
                    elapsed_ms = queued_at.elapsed().as_millis() as u64,
                    "agent turn completed"
                );
                Ok(reply)
            }
            Err(crate::runner::LoopError::Cancelled) => Err(anyhow!(TURN_CANCELLED)),
            Err(other) => {
                // 模型错误（含 provider 返回的 402/余额不足）：发
                // AgentCompleted 收尾 busy 状态 + 把错误事件给
                // 前端（否则用户在面板上看到的是"转了圈后什么都没发生"，
                // 且持续挂着"正在思考"的活动浮条）。
                self.emit(BackendEvent::AgentCompleted {
                    session_id: session_id.clone(),
                });
                self.emit(BackendEvent::Error {
                    session_id: Some(session_id.clone()),
                    message: other.to_string(),
                });
                tracing::warn!(
                    session = %session_id,
                    branch_id = %branch_id,
                    %other,
                    elapsed_ms = queued_at.elapsed().as_millis() as u64,
                    "agent turn failed"
                );
                Err(anyhow!(other.to_string()))
            }
        }
    }
}

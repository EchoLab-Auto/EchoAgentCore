//! Per-request, deterministic budget policy for the main tool loop. No provider
//! calls or changes to the durable conversation are made by this module.
use crate::TrunkStore;
use echo_defs::message::{ChatMessage, ChatRequest, ChatRole, DEFAULT_MAX_TOKENS};
use echo_defs::token::{estimate_tokens, request_breakdown};
use echo_session::window::WindowCursor;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BudgetMode {
    Off,
    #[default]
    Observe,
    Enforce,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    pub budget_mode: BudgetMode,
    pub tool_result_folding: bool,
    /// Exact `profile:model` keys (or `provider:model` without a profile).
    pub routes: BTreeMap<String, RouteLimits>,
}

impl ContextConfig {
    pub(crate) fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RouteLimits {
    /// Shared input and completion window. Zero/absent means unknown.
    pub window: Option<usize>,
    /// Independent input cap, not charged for completion twice.
    pub input: Option<usize>,
    pub output: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct Allowance {
    input: Option<usize>,
    output: Option<u32>,
    safety: usize,
}

impl RouteLimits {
    fn allowance(self, requested: Option<u32>) -> Allowance {
        let window = self.window.filter(|w| *w > 0);
        let mut output = requested.filter(|o| *o > 0);
        // For shared windows replace the implicit (possibly 128K) provider
        // default with an explicit bounded value. Never raise an explicit cap.
        if let Some(w) = window {
            let default = (w / 4).clamp(1, DEFAULT_MAX_TOKENS as usize) as u32;
            output = Some(output.unwrap_or(default));
        }
        if let Some(cap) = self.output.filter(|o| *o > 0) {
            output = Some(output.unwrap_or(cap).min(cap));
        }
        let raw = window
            .map(|w| w.saturating_sub(output.unwrap_or_default() as usize))
            .into_iter()
            .chain(self.input.filter(|n| *n > 0))
            .min();
        let safety = raw.map_or(0, |n| n.div_ceil(20).max(512));
        Allowance {
            input: raw.map(|n| n.saturating_sub(safety)),
            output,
            safety,
        }
    }
}

/// A turn-bound snapshot. The optional store enables history cursors and
/// authentic tool result refs. Standalone runners still enforce the same cap.
pub struct RequestPolicy<'a> {
    pub mode: BudgetMode,
    pub route: String,
    pub model: String,
    pub limits: RouteLimits,
    pub history_limit: usize,
    pub folding: bool,
    pub store: Option<&'a TrunkStore>,
}

impl RequestPolicy<'_> {
    pub fn enforcing(&self) -> bool {
        self.mode == BudgetMode::Enforce
    }

    /// `initial` is true only for the complete, pre-trim admission snapshot.
    /// Subsequent requests already start at that cursor. Never apply it twice.
    pub fn prepare(
        &self,
        session: &str,
        req: &mut ChatRequest,
        initial: bool,
    ) -> Result<(), String> {
        if !self.enforcing() {
            return Ok(());
        }
        let budget = self.limits.allowance(req.max_tokens);
        if req.model != self.model {
            return Err("context_route_changed: 请求模型与本轮预算不一致".into());
        }
        req.max_tokens = budget.output;
        let before = request_breakdown(req);
        let fixed = before.system.saturating_add(before.tools);
        let available = budget.input.map_or(self.history_limit, |n| {
            n.saturating_sub(fixed).min(self.history_limit)
        });
        if self.folding
            && req
                .tools
                .iter()
                .flatten()
                .any(|tool| tool.name == "read_tool_result")
        {
            if let Some(store) = self.store {
                let cap = (budget.input.unwrap_or(self.history_limit) / 10)
                    .min(4096)
                    .min(available / 2);
                fold_results(store, session, &mut req.messages, cap);
            }
        }
        if let Some(store) = self.store.filter(|_| initial) {
            store.select_context(
                session,
                &self.route,
                self.history_limit,
                available,
                &mut req.messages,
            );
        } else {
            WindowCursor::default().select(&mut req.messages, available);
        }
        // Only materialize images in the chosen suffix. The earlier estimate
        // charged local media refs as URLs; recalculate after hydration.
        if req.messages.iter().any(|m| {
            m.images
                .iter()
                .any(|i| echo_defs::media_store::is_media_ref(i))
        }) {
            echo_defs::media_store::inline_media_refs_in_messages(&mut req.messages);
            WindowCursor::default().select(&mut req.messages, available);
        }
        tracing::debug!(model=%req.model, before=before.total, "context selected");
        Ok(())
    }

    /// Never select a second suffix here. A listener can append a user-role
    /// notice; treating that as a turn boundary could evict the actual input.
    pub fn validate(&self, req: &mut ChatRequest) -> Result<(), String> {
        if self.mode == BudgetMode::Off {
            return Ok(());
        }
        let budget = self.limits.allowance(req.max_tokens);
        if !self.enforcing() {
            // No repeated scan of long messages if debug telemetry is disabled.
            tracing::debug!(model=%req.model, estimated=?request_breakdown(req), proposed_input_limit=?budget.input, output=?req.max_tokens, safety=budget.safety, "context budget observation");
            return Ok(());
        }
        if req.model != self.model {
            return Err("context_route_changed: 请求模型与本轮预算不一致".into());
        }
        req.max_tokens = budget.output;
        echo_defs::media_store::inline_media_refs_in_messages(&mut req.messages);
        let after = request_breakdown(req);
        // Count system images as input too. This is intentionally conservative
        // for the history cap: no image can escape the final input check.
        let history = after.total.saturating_sub(after.system + after.tools);
        if history > self.history_limit || budget.input.is_some_and(|n| after.total > n || n == 0) {
            return Err(format!("context_overflow: 受保护的用户输入、最近工具组与固定提示无法容纳（输入估算 {}，模型输入额度 {}，历史 {history}/{}，工具定义 {}，系统 {}，图片 {}，输出预留 {}）。请缩小输入、工具集或切换大窗口模型。",
                after.total,budget.input.map_or_else(||"未知".into(),|n|n.to_string()),self.history_limit,after.tools,after.system,after.images,budget.output.unwrap_or_default()));
        }
        tracing::debug!(model=%req.model, estimated=?after,input_limit=?budget.input, output=?budget.output, safety=budget.safety,"context budget applied");
        Ok(())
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
    let refs = store.result_references(session, &candidates);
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

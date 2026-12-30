//! Per-request, deterministic budget policy for the main tool loop. No provider
//! calls or changes to the durable conversation are made by this module.
use crate::TrunkStore;
use echo_defs::message::{ChatRequest, DEFAULT_MAX_TOKENS};
use echo_defs::token::request_breakdown;
use echo_session::window::WindowCursor;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextConfig {
    // A read-only compatibility key. No runtime path can disable budgeting.
    #[serde(
        rename = "budget_mode",
        skip_serializing,
        deserialize_with = "legacy_mode"
    )]
    legacy_mode: (),
    pub tool_result_folding: bool,
    /// Exact `profile:model` keys (or `provider:model` without a profile).
    pub routes: BTreeMap<String, RouteLimits>,
}

fn legacy_mode<'de, D: serde::Deserializer<'de>>(de: D) -> Result<(), D::Error> {
    match String::deserialize(de)?.as_str() {
        "off" | "observe" | "enforce" => Ok(()),
        _ => Err(serde::de::Error::custom("invalid legacy budget_mode")),
    }
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            legacy_mode: (),
            tool_result_folding: true,
            routes: BTreeMap::new(),
        }
    }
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
    pub route: String,
    pub model: String,
    pub limits: RouteLimits,
    pub history_limit: usize,
    pub folding: bool,
    pub store: Option<&'a TrunkStore>,
}

impl RequestPolicy<'_> {
    /// `initial` is true only for the complete, pre-trim admission snapshot.
    /// Subsequent requests already start at that cursor. Never apply it twice.
    pub fn prepare(
        &self,
        session: &str,
        req: &mut ChatRequest,
        initial: bool,
    ) -> Result<(), String> {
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
        let may_fold = self.folding
            && req
                .tools
                .iter()
                .flatten()
                .any(|tool| tool.name == "read_tool_result");
        if let Some(store) = self.store {
            let folding = may_fold.then_some(budget.input.unwrap_or(self.history_limit));
            store.select_context(
                session,
                initial.then_some(self.route.as_str()),
                available,
                folding,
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
        let budget = self.limits.allowance(req.max_tokens);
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

//! Shared policy enums used across capabilities and the frontend protocol.

use serde::{Deserialize, Serialize};

/// Whether model thinking/reasoning is enabled for DeepSeek-compatible APIs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum ThinkingMode {
    #[default]
    Enabled,
    Disabled,
}

impl ThinkingMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

/// 推理强度：跨供应商的**统一档梯**（从低到高）。
///
/// `none < minimal < low < medium < high < max`
///
/// 各通道把它映射成自己的取值：OpenAI 系（`openai` / `openai-chatgpt`）
/// 透传前五档并把最高档 `max` 传给 `xhigh`；Anthropic 系认 `low` / `medium` /
/// `high` / `max`（`none` / `minimal` 按最低档 low 发，真的"不思考"用
/// `ThinkingMode::Disabled` 表达）。
///
/// 哪些通道吃哪几档由 `agent-module-provider-llm::channels` 的能力表下发
/// （`reasoning_options`），Panel 只按表渲染——不要在这里假设"所有通道都认全部档"。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub enum ReasoningEffort {
    /// 关闭推理（OpenAI 的 `none` 档；`thinking` 开关之外的另一条路）。
    None,
    /// 最低限度的推理（OpenAI 的 `minimal` 档）。
    Minimal,
    Low,
    /// 中档——OpenAI / Anthropic 都有；DeepSeek 三档里没有。
    Medium,
    High,
    #[default]
    Max,
}

impl ReasoningEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

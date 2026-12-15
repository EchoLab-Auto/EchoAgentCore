//! LLM provider 接缝 —— 宿主 glue（实现已外迁）。
//!
//! 解耦计划 Phase 3 ①：provider 工厂、计量与脱敏装饰器的**实现**已迁至独立
//! crate [`agent_module_provider_llm`]（只依赖定义层）。本模块只做两件宿主
//! 侧的事，除此之外不承载任何 provider 逻辑：
//!
//! 1. **配置投影**：把 [`AgentConfig`] 的子集映射成 `ProviderConfig`
//!    （配置文件的形状——profiles / teams / pricing——不进模块）；
//! 2. **指标出口**：[`MetricsStore`] 实现 [`UsageRecorder`]，供计量装饰器
//!    上报 token 用量（存储形状与成本估算留在宿主）。
//!
//! 公开路径与函数签名保持原样（`echo_agent::llm::create_provider` 等），
//! 既有调用点零改动。

pub use agent_module_provider_llm::{kimi_base_url, ProviderConfig, ProxyResolver, UsageRecorder};
pub use echo_defs::llm::{LlmError, LlmProvider};
pub use echo_defs::message::{
    ChatChunk, ChatMessage, ChatRequest, ChatResponse, ChatRole, ToolCall, ToolCallDelta, Usage,
};
pub use echo_defs::token::{
    estimate_history_tokens, estimate_message_tokens, estimate_tokens, truncate,
    truncate_message_to_tokens, truncate_text_to_tokens,
};
pub use echo_defs::tool::ToolDefinition;

use std::sync::Arc;

use crate::config::AgentConfig;
use crate::metrics::MetricsStore;

/// 把 `AgentConfig` 投影成模块侧的 provider 配置（只取 provider 相关字段）。
///
/// `pub(crate)`：除了建 provider，"列模型"（`Agent::refresh_api_models`）也要
/// 这份投影——两处各拼一遍迟早会漏一个字段（`thinking` 漏掉就是 DeepSeek
/// 思考模式静默失效的那类故障）。
pub(crate) fn project(cfg: &AgentConfig) -> ProviderConfig {
    ProviderConfig {
        provider: cfg.provider.clone(),
        base_url: cfg.base_url.clone(),
        model: cfg.model.clone(),
        api_key: cfg.api_key.clone(),
        thinking: cfg.thinking,
        reasoning_effort: cfg.reasoning_effort,
        prompt_cache: cfg.prompt_cache,
        // 运行期注入（见 `AgentConfig::proxy_url`）：组合根在构造 agent 前
        // 从 `echo-agent.host.proxy` 写进来，这里只负责透传。
        proxy_url: cfg.proxy_url.clone(),
        proxy_mode: cfg.proxy_mode,
    }
}

/// 按配置构建 provider（Phase 3 ① 之后为宿主 glue + 模块实现）。
///
/// base_url 以 `/anthropic` 结尾时自动走 Anthropic Messages 客户端，
/// 即使 provider 名为 openai/deepseek——判定逻辑在模块 crate 内。
pub fn create_provider(cfg: &AgentConfig) -> Result<Box<dyn LlmProvider>, LlmError> {
    create_provider_with_lookup(cfg, None)
}

/// 同 [`create_provider`]，但带上出口代理的**实时**来源。
///
/// 宿主侧一律走这个入口（`Agent::build_provider`）：`AgentConfig::proxy_url`
/// 是装配那一刻的快照，而代理模块的 mount 晚于 agent 构造，快照在冷启动时
/// **必然**为空——ChatGPT 通道会退化成直连并报 403 地区拒绝。
///
/// `lookup` 为 `None` 时行为与 [`create_provider`] 完全一致（单测 / 无模块）。
pub fn create_provider_with_lookup(
    cfg: &AgentConfig,
    lookup: Option<ProxyResolver>,
) -> Result<Box<dyn LlmProvider>, LlmError> {
    agent_module_provider_llm::create_provider_with(&project(cfg), lookup)
}

/// 用计量装饰器包装 provider（token 用量记录；余额/用量图表数据源）。
///
/// 外壳与脱敏装饰器同一装配点：禁止裸装配（见 `agent/gating.rs`）。
pub fn wrap_metering(
    inner: Arc<dyn LlmProvider>,
    store: Arc<MetricsStore>,
    profile: String,
) -> Arc<dyn LlmProvider> {
    agent_module_provider_llm::wrap_metering(inner, store, profile)
}

/// 用脱敏器包装 provider（LLM 请求出口的敏感信息卡口）。
pub use agent_module_provider_llm::wrap_redacting;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ReasoningEffort, ThinkingMode};

    fn cfg(provider: &str, base_url: &str) -> AgentConfig {
        AgentConfig {
            provider: provider.into(),
            base_url: base_url.into(),
            model: "test-model".into(),
            api_key: "test-key".into(),
            ..Default::default()
        }
    }

    /// 投影是**逐字段拷贝**，不漏思考模式/推理强度（否则 DeepSeek 思考
    /// 会在外迁后静默失效）。
    #[test]
    fn projection_carries_reasoning_fields() {
        let mut c = cfg("deepseek", "https://api.deepseek.com");
        c.thinking = ThinkingMode::Disabled;
        c.reasoning_effort = ReasoningEffort::High;
        let p = project(&c);
        assert_eq!(p.provider, "deepseek");
        assert_eq!(p.base_url, "https://api.deepseek.com");
        assert_eq!(p.model, "test-model");
        assert_eq!(p.api_key, "test-key");
        assert_eq!(p.thinking, ThinkingMode::Disabled);
        assert_eq!(p.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn create_provider_routes_by_endpoint_through_glue() {
        assert_eq!(
            create_provider(&cfg("deepseek", "https://api.deepseek.com/anthropic"))
                .unwrap()
                .name(),
            "anthropic"
        );
        assert_eq!(
            create_provider(&cfg("deepseek", "https://api.deepseek.com"))
                .unwrap()
                .name(),
            "openai"
        );
    }

    #[test]
    fn empty_provider_reports_actionable_config_error() {
        let err = match create_provider(&cfg("", "")) {
            Ok(_) => panic!("empty provider must be a config error"),
            Err(err) => err,
        };
        assert!(format!("{err}").contains("no LLM provider configured"));
    }

    /// 指标存储经 trait 出口记录（外迁后计量仍落到同一 JSONL 语义）。
    #[test]
    fn metrics_store_implements_usage_recorder() {
        let dir = std::env::temp_dir().join(format!(
            "echo-agent-llm-shim-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store: Arc<dyn UsageRecorder> = Arc::new(MetricsStore::new(&dir));
        store.record_usage("profile-a", "model-a", 10, 5, 2, true);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

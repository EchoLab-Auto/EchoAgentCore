//! 供应商配置的宿主适配层。只接收值，不持有 Agent、锁或存储句柄。
use crate::api_pool::PoolSnapshot;
use crate::config::AgentConfig;
use crate::event::BackendEvent;
use agent_module_provider_llm::api_admin::{self as admin_api, ApiSnapshot};

/// `ApiConfigUpdated` / `ApiProfilesUpdated` 的**全局口径**：把"某个 agent 的
/// 配置快照"还原成"这台 Core 的全局供应商配置"。
///
/// ## 为什么必须还原（2026-12 用户报障）
///
/// 这两个事件由**任意人格**发出（会话级 API 变更、persona 配置保存、切换
/// provider 都走到 `emit_api_config`），而 `AgentConfig` 的顶层 API 字段在
/// `apply_persona_api` / `rebuild_provider` 之后装的是**该 persona 的生效值**。
/// 直接把这份快照塞进事件会得到"没有归属标识、数值属于某个人格"的一帧，而
/// Panel 的 `state.api` 是**设置页的全局视图**：
///
/// ```text
/// 用户设置页选中 Profile「openai」
///   → 在 base 会话里改一次 API（base 的 persona_api = "deepseek"）
///   → base 发出的 ApiConfigUpdated: active_api=openai, provider=deepseek
///   → 设置页显示「当前：deepseek / deepseek-v4-flash · Profile「openai」」
///   → 用户结论："刷新就自动切回默认 deepseek 了"（其实配置一个字节都没动）
/// ```
///
/// 实测同一台 Core 上两种视角并存：`RequestState` 快照（根 agent，无 persona
/// 引用）给的是正确的全局值，而 persona 触发的回推给的是 persona 值——同一
/// 事件类型两种语义，面板无从分辨。
///
/// ## 口径
///
/// ```text
/// 池        ← store 快照（core.toml，唯一真值）
/// 全局激活项 ← store 快照
/// 顶层默认   ← store 快照（provider / model / base_url 三个一起）
/// 生效值    ← 上面三项经 apply_active_profile 解析（**不套 persona 引用**）
/// ```
///
/// persona 的生效值**不需要**这个事件表达：Panel 已按 `会话覆盖 → teams.<id>
/// .api_profile → 全局 active_api → 顶层默认` 自己解析（`web/src/session-api.ts`）。
/// 两处各说一遍，正是 2026-11 那次"面板显示的 provider 与实际不一致"的病根。
///
/// 未接线（单测 / 启动早期，`pool` 为 `None`）时回退本 agent 快照——那是唯一
/// 拿得到的值，且此时也没有第二个视角可以打架。
pub(crate) fn resolve_global_api(mut cfg: AgentConfig, pool: Option<PoolSnapshot>) -> AgentConfig {
    if let Some(pool) = pool {
        cfg.api_profiles = pool.profiles;
        cfg.active_api = pool.active_api;
        // 顶层默认三件套：persona 改写过本 agent 的这几个字段，必须用磁盘真值
        // 还原，否则"全局激活项为空 → 回落顶层默认"这条路又把 persona 值漏出来。
        if !pool.default_provider.is_empty() {
            cfg.provider = pool.default_provider;
        }
        if !pool.default_model.is_empty() {
            cfg.model = pool.default_model;
        }
        if !pool.default_base_url.is_empty() {
            cfg.base_url = pool.default_base_url;
        }
    }
    // 全局激活项命中就用它（provider / model / base_url / key 同源）；
    // 未命中或池为空时保留顶层默认。
    cfg.apply_active_profile();
    cfg
}

/// 仅生成全局设置事件；宿主随后追加跨人格的会话覆盖。
pub(super) fn global_events(cfg: AgentConfig, pool: Option<PoolSnapshot>) -> Vec<BackendEvent> {
    let mut resolved = resolve_global_api(cfg.clone(), pool);
    resolved.system_prompt = cfg.system_prompt;
    admin_api::api_config_events(&api_snapshot_of(&resolved), &resolved.model)
}

/// 宿主配置 → 模块认识的窄视图（模块不依赖 `AgentConfig`）。
pub(crate) fn api_snapshot_of(config: &AgentConfig) -> ApiSnapshot {
    ApiSnapshot {
        provider: config.provider.clone(),
        model: config.model.clone(),
        models: config.models.clone(),
        base_url: config.base_url.clone(),
        api_key: config.api_key.clone(),
        thinking: config.thinking,
        reasoning_effort: config.reasoning_effort,
        api_profiles: config.api_profiles.clone(),
        active_api: config.active_api.clone(),
        system_prompt: config.system_prompt.clone(),
    }
}

/// Build the config snapshot used for a connectivity probe.
///
/// `name` empty → active (top-level) config with the active profile merged
/// in; otherwise the named profile's non-empty values override the current
/// effective config. Returns an error string when the profile does not exist
/// or the resolved config has no provider.
pub(crate) fn resolve_probe_config(
    config: &AgentConfig,
    name: &str,
) -> Result<AgentConfig, String> {
    let snapshot = api_snapshot_of(config);
    let probe = admin_api::resolve_probe_config(&snapshot, name)?;
    let mut out = config.clone();
    apply_runtime_fields(&mut out, probe);
    Ok(out)
}

/// 管理回写比探针多接收池与激活项。提示词仅供事件读取，不接受反向覆盖。
pub(super) fn config_from_snapshot(
    mut base: AgentConfig,
    mut snapshot: ApiSnapshot,
) -> AgentConfig {
    base.api_profiles = std::mem::take(&mut snapshot.api_profiles);
    base.active_api = std::mem::take(&mut snapshot.active_api);
    apply_runtime_fields(&mut base, snapshot);
    base
}

fn apply_runtime_fields(out: &mut AgentConfig, probe: ApiSnapshot) {
    out.provider = probe.provider;
    out.model = probe.model;
    out.models = probe.models;
    out.base_url = probe.base_url;
    out.api_key = probe.api_key;
    out.thinking = probe.thinking;
    out.reasoning_effort = probe.reasoning_effort;
}

#[cfg(test)]
mod tests;

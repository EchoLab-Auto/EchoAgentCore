use super::*;
use crate::config::{ApiProfile, ReasoningEffort, ThinkingMode};

#[test]
fn admin_replaces_pool_but_cannot_write_prompt_or_host_limits() {
    let base = AgentConfig {
        system_prompt: "host".into(),
        max_tokens: 347,
        ..Default::default()
    };
    let snapshot = api_snapshot_of(&AgentConfig {
        provider: "mock".into(),
        model: "chosen".into(),
        models: vec!["available".into()],
        base_url: "https://example.invalid".into(),
        api_key: "fake-key".into(),
        thinking: ThinkingMode::Disabled,
        reasoning_effort: ReasoningEffort::High,
        active_api: "new".into(),
        api_profiles: vec![ApiProfile::new("new", "mock", "chosen")],
        system_prompt: "display only".into(),
        ..Default::default()
    });
    assert_eq!(snapshot.system_prompt, "display only");
    let out = config_from_snapshot(base, snapshot);
    assert_eq!(out.provider, "mock");
    assert_eq!(out.model, "chosen");
    assert_eq!(out.models, ["available"]);
    assert_eq!(out.base_url, "https://example.invalid");
    assert_eq!(out.api_key, "fake-key");
    assert_eq!(out.thinking, ThinkingMode::Disabled);
    assert_eq!(out.reasoning_effort, ReasoningEffort::High);
    assert_eq!(out.active_api, "new");
    assert_eq!(out.api_profiles[0].name, "new");
    assert_eq!(out.system_prompt, "host");
    assert_eq!(out.max_tokens, 347);
}

#[test]
fn probe_model_override_is_local_and_inherits_empty_key() {
    let cfg = AgentConfig {
        api_key: "fake-key".into(),
        active_api: "main".into(),
        api_profiles: vec![
            ApiProfile::new("main", "a", "first"),
            ApiProfile::new("other", "b", "second"),
        ],
        system_prompt: "host".into(),
        ..Default::default()
    };
    let out = resolve_probe_config(&cfg, "other:temporary").unwrap();
    assert_eq!(out.provider, "b");
    assert_eq!(out.model, "temporary");
    assert_eq!(out.api_key, "fake-key");
    assert_eq!(out.active_api, "main");
    assert_eq!(out.api_profiles[1].model, "second");
    assert_eq!(out.system_prompt, "host");
}

#[test]
fn settings_events_show_global_profile_before_pool_not_persona() {
    let cfg = AgentConfig {
        provider: "persona".into(),
        api_key: "fake-key".into(),
        system_prompt: "host".into(),
        ..Default::default()
    };
    let pool = PoolSnapshot {
        profiles: vec![ApiProfile::new("shared", "global", "selected")],
        active_api: "shared".into(),
        default_provider: "fallback".into(),
        default_model: "default".into(),
        default_base_url: "https://example.invalid".into(),
        default_key_set: true,
    };
    let events = global_events(cfg, Some(pool));
    let [BackendEvent::ApiConfigUpdated {
        provider,
        model,
        system_prompt,
        ..
    }, BackendEvent::ApiProfilesUpdated {
        active_api,
        profiles,
    }] = events.as_slice()
    else {
        panic!("expected settings then profiles")
    };
    assert_eq!(provider, "global");
    assert_eq!(model, "selected");
    assert_eq!(system_prompt, "host");
    assert_eq!(active_api, "shared");
    assert_eq!(profiles[0].name, "shared");
}

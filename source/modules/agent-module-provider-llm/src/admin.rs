//! 供应商池**管理策略**：增删改 / 激活 / 改名，纯数据操作。
//!
//! ## 为什么归本模块
//!
//! provider 工厂在这里，**provider 池的管理规则**也该在这里：空字段从当前
//! 生效配置继承、空 key = 保留原值、删掉激活项要回落到顶层默认、改名要连带
//! 改 `active_api`。这些规则此前散在宿主 `agent/api_admin.rs`（1,208 行）
//! 里，与"持久化 / 重建 provider / 广播"混在一起。
//!
//! 拆开后：**规则在这里**（纯函数，输入输出都是 `ApiProfile`），宿主只做
//! 三件事——读 `AgentConfig` → 调这里 → 写回并落盘 / 重建 / 广播。
//!
//! ## 为什么是"就地编辑一个视图"而不是"返回新配置"
//!
//! 宿主的 `AgentConfig` 有 30+ 字段，其中只有 5 个参与池管理。要求模块认识
//! 整个 `AgentConfig` 会把宿主类型带进模块（全模块化 S3 的失败模式）。
//! [`PoolState`] 是**借用视图**：只暴露参与规则的那几项，改完宿主自己知道
//! 怎么把结果搬回配置。
//!
//! ## 一条硬规则
//!
//! **每个入口都返回 [`PoolEffect`] 列表**（宿主据此决定要不要重建 provider /
//! 落盘 / 广播）。规则层不直接产生副作用——它只说"改成了什么，需要什么"。

use echo_defs::api_profile::{parse_ref, ApiProfile, ReasoningEffort, ThinkingMode};

/// 池管理能用到的**当前生效默认值**（顶层 `[agent]` 的那几项）。
///
/// 新建 profile 时空字段从这里继承：残缺 profile 单独做 `TestApi` 时必然
/// "provider build failed"，且极易误导用户以为 LLM 整体不可用。
#[derive(Debug, Clone, Default)]
pub struct PoolDefaults {
    /// 顶层 `[agent].provider`。
    pub provider: String,
    /// 顶层 `[agent].model`。
    pub model: String,
    /// 顶层 `[agent].base_url`。
    pub base_url: String,
    /// 顶层 `[agent].api_key`（新建 profile 不继承它——密钥必须显式给）。
    pub api_key: String,
    /// 顶层思考模式。
    pub thinking: ThinkingMode,
    /// 顶层推理强度。
    pub reasoning_effort: ReasoningEffort,
    /// 顶层默认的代理模式（新建 profile 时继承它）。
    pub proxy_mode: echo_defs::proxy::ProxyMode,
}

impl PoolDefaults {
    /// 顶层默认是否已有可用密钥（只回布尔，绝不回显）。
    pub fn key_set(&self) -> bool {
        !self.api_key.trim().is_empty()
    }
}

/// 池的**借用视图**：只有参与管理规则的那几项。
pub struct PoolState<'a> {
    /// 供应商池（`[agent].api_profiles`）。
    pub profiles: &'a mut Vec<ApiProfile>,
    /// 全局激活的 profile 名（空 = 顶层默认）。
    pub active_api: &'a mut String,
}

/// 一条池编辑**要求的副作用**（由宿主执行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolEffect {
    /// 配置变了：重建 provider（名字/端点/密钥都在构建时烘焙）。
    RebuildProvider,
    /// 落盘（`core.toml`）。
    Persist,
    /// 回推 `ApiConfigUpdated` + `ApiProfilesUpdated`（面板刷新）。
    BroadcastApiConfig,
    /// 回推 `TeamsList`（改名影响了 persona 引用）。
    BroadcastTeams,
    /// 给用户的一行回执。
    Notice(String),
}

/// 一次 upsert 的输入（与 `BackendCommand::UpdateApiConfig` 同形）。
#[derive(Debug, Clone, Default)]
pub struct UpsertInput {
    /// 空 = 改**顶层默认**配置；非空 = 指定 profile。
    pub name: String,
    /// 服务商种类（空 = 新建时继承、更新时保留）。
    pub provider: String,
    /// 模型名（同上）。
    pub model: String,
    /// 端点（同上）。
    pub base_url: String,
    /// 空 = 保留原值（"不改密钥"与"清空密钥"不是同一件事）。
    pub api_key: String,
    /// `None` = 不改。
    pub thinking: Option<ThinkingMode>,
    /// `None` = 不改。
    pub reasoning_effort: Option<ReasoningEffort>,
    /// `None` = 不改（三态里没有"未设置"，所以必须靠外层 `Option` 表达"这次不动"）。
    pub proxy: Option<echo_defs::proxy::ProxyMode>,
}

impl UpsertInput {
    /// 这条输入实际改到的东西（回执文案用）。
    pub fn target(&self) -> &str {
        if self.name.is_empty() {
            "<default>"
        } else {
            &self.name
        }
    }
}

/// 三条规则（逐条对应一次历史修复）：
///
/// 1. **新建时空字段从当前生效配置继承**——否则写出残缺 profile，`TestApi`
///    必然失败且误导用户；
/// 2. **更新时"空 = 保留原值"**——`api_key` 留空表示"不改密钥"，不是清空；
/// 3. **保存不改变激活项**（2026-12 用户要求）——"改配置"与"切到某个配置"
///    是两件事。此前靠 `UpdateApiConfig` 顺手激活，于是「只想改个 base_url」
///    会把正在用的通道换掉，且面板没有任何显式入口能切回去。现在切换只走
///    [`switch`]（面板的「全局默认激活」下拉）。
pub fn upsert(
    state: &mut PoolState<'_>,
    defaults: &PoolDefaults,
    input: UpsertInput,
) -> Vec<PoolEffect> {
    let target = input.target().to_string();
    let keep_key = input.api_key.is_empty();
    if input.name.is_empty() {
        return vec![PoolEffect::Notice(format!(
            "default API {}（detail 由宿主填）",
            if keep_key { "updated" } else { "replaced" }
        ))];
    }
    // 新建（池里没有这个名字）：空字段继承当前生效配置。
    let is_new = !state.profiles.iter().any(|p| p.name == input.name);
    let (provider, model, base_url) = if is_new {
        (
            if input.provider.is_empty() {
                defaults.provider.clone()
            } else {
                input.provider.clone()
            },
            if input.model.is_empty() {
                defaults.model.clone()
            } else {
                input.model.clone()
            },
            if input.base_url.is_empty() {
                defaults.base_url.clone()
            } else {
                input.base_url.clone()
            },
        )
    } else {
        (
            input.provider.clone(),
            input.model.clone(),
            input.base_url.clone(),
        )
    };
    let profile = match state.profiles.iter_mut().find(|p| p.name == input.name) {
        Some(profile) => profile,
        None => {
            state.profiles.push(ApiProfile::new(
                input.name.clone(),
                provider.clone(),
                model.clone(),
            ));
            let index = state.profiles.len() - 1;
            &mut state.profiles[index]
        }
    };
    if !provider.is_empty() {
        profile.provider = provider;
    }
    if !model.is_empty() {
        // 走 `select_model` 而不是直接赋值：手填的模型要自动进 `models` 清单，
        // 否则界面下拉会因为"当前值不在选项里"显示成空（看起来像配置丢了）。
        profile.select_model(&model);
    }
    if !base_url.is_empty() {
        profile.base_url = base_url;
    }
    if !keep_key {
        profile.api_key = input.api_key;
    }
    if let Some(thinking) = input.thinking {
        profile.thinking = thinking;
    }
    if let Some(effort) = input.reasoning_effort {
        profile.reasoning_effort = effort;
    }
    if let Some(proxy) = input.proxy {
        profile.proxy_mode = proxy;
    }
    // 不碰 `active_api`：保存 ≠ 切换（见函数头规则 3）。
    //
    // `RebuildProvider` 仍然照发：编到的可能就是当前激活项（或某个人格引用的
    // profile），宿主按解析结果重建是幂等的；编的不是它时重建出来的仍是同一份，
    // 代价只有一次对象构造。
    vec![
        PoolEffect::RebuildProvider,
        PoolEffect::Persist,
        PoolEffect::BroadcastApiConfig,
        PoolEffect::Notice(format!("API saved: {target}")),
    ]
}

/// 改**顶层默认**配置（`name` 为空的那条路径）。
///
/// 与 [`upsert`] 分开是因为语义不同：这里不去动 `active_api`——"改默认"与
/// "切到某个 profile"是两件事，清了 active 会让下次请求落到一个用户没选过
/// 的配置上。
pub fn update_defaults(defaults: &mut PoolDefaults, input: &UpsertInput) -> Vec<PoolEffect> {
    let keep_key = input.api_key.is_empty();
    if !input.provider.is_empty() {
        defaults.provider = input.provider.clone();
    }
    if !input.model.is_empty() {
        defaults.model = input.model.clone();
    }
    if !input.base_url.is_empty() {
        defaults.base_url = input.base_url.clone();
    }
    if !keep_key {
        defaults.api_key = input.api_key.clone();
    }
    if let Some(thinking) = input.thinking {
        defaults.thinking = thinking;
    }
    if let Some(effort) = input.reasoning_effort {
        defaults.reasoning_effort = effort;
    }
    if let Some(proxy) = input.proxy {
        defaults.proxy_mode = proxy;
    }
    vec![
        PoolEffect::RebuildProvider,
        PoolEffect::Persist,
        PoolEffect::BroadcastApiConfig,
        PoolEffect::Notice(format!(
            "default API updated: {} / {}",
            defaults.provider, defaults.model
        )),
    ]
}

/// 切换到某个 profile（空 = 回到顶层默认）。
///
/// 找不到就**明确报错**（不是静默回到默认）——用户点了不存在的配置，回执
/// 必须说清楚。
pub fn switch(state: &mut PoolState<'_>, reference: &str) -> Result<Vec<PoolEffect>, String> {
    // 引用可以带 `:模型`（`kimi:k3`）：激活的仍是 `kimi` 这条供应商配置，
    // `:模型` 只是**这次生效的模型覆盖**——原样存进 `active_api`，解析在
    // `AgentConfig::apply_active_profile` 里做（与 persona 引用同一口径）。
    let (name, model) = parse_ref(reference);
    if name.is_empty() {
        state.active_api.clear();
    } else if state.profiles.iter().any(|p| p.name == name) {
        *state.active_api = match model {
            Some(model) => format!("{name}:{model}"),
            None => name.clone(),
        };
    } else {
        return Err(format!("API config not found: {name}"));
    }
    let label = if name.is_empty() {
        "default config".to_string()
    } else {
        reference.trim().to_string()
    };
    Ok(vec![
        PoolEffect::RebuildProvider,
        PoolEffect::Persist,
        PoolEffect::BroadcastApiConfig,
        PoolEffect::Notice(format!("switched to API: {label}")),
    ])
}

/// 删除一个 profile：若删的是激活项，`active_api` 清空（回落到顶层默认）。
///
/// 返回 `Ok(None)` = 池里本来就没有（宿主据此回"not found"，且**不**落盘、
/// **不**重建 provider——零写入）。
pub fn delete(state: &mut PoolState<'_>, name: &str) -> Vec<PoolEffect> {
    // 传 `kimi:k3` 也按供应商 `kimi` 删（模型是配置下的维度，不是配置本身）。
    let name = parse_ref(name).0;
    let before = state.profiles.len();
    state.profiles.retain(|profile| profile.name != name);
    if state.profiles.len() == before {
        return vec![PoolEffect::Notice(format!("API config not found: {name}"))];
    }
    if parse_ref(state.active_api).0 == name {
        state.active_api.clear();
    }
    vec![
        PoolEffect::RebuildProvider,
        PoolEffect::Persist,
        PoolEffect::BroadcastApiConfig,
        PoolEffect::Notice(format!("deleted API config: {name}")),
    ]
}

/// 改名计划（在克隆上算好，宿主落盘成功后才提交）。
#[derive(Debug, Clone)]
pub struct RenamePlan {
    /// 改后的 profile 列表（调用方直接替换）。
    pub profiles: Vec<ApiProfile>,
    /// 改后的 `active_api`。
    pub active_api: String,
    /// 是否影响了激活项（宿主据此判断要不要重绑会话覆盖）。
    pub active_changed: bool,
}

/// 校验新名字：非空、≤128 字符、无控制字符。
///
/// 为什么在模块里：它是**池的命名规则**，与"面板怎么展示"无关。宿主只负责
/// 把错误变成回执。
pub fn validate_profile_name(name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("API rename failed: new name is empty".into());
    }
    if trimmed.chars().count() > 128 || trimmed.chars().any(char::is_control) {
        return Err(
            "API rename failed: new name must be ≤128 chars without control characters".into(),
        );
    }
    Ok(())
}

/// 把一次「列出可用模型」的结果写回某条配置的清单。
///
/// 返回 `None` = 池里没有这条配置（宿主据此回一条 "not found"，且不落盘）。
///
/// ## 为什么不走 `upsert`
///
/// `upsert` 的语义是"用户在表单里保存配置"——它有空字段继承、密钥保留那一
/// 整套规则。刷新模型是**另一个动作**：它只改 `models` 清单，绝不该动
/// provider / base_url / key，也不该因为"没传模型"而把当前模型清掉。
/// 把两件事塞进同一个入口，迟早会有人写错其中一半。
///
/// 规则：**替换**清单（[`ApiProfile::replace_models`]）——以上游这次返回的为准，
/// 上游已下线的旧项清掉（2026-12 用户要求：旧名字留在清单里只会让人选到之后
/// 报 HTTP 400 / 404）。当前选中的模型字段不动，界面会把它单独标成「不在清单里」。
pub fn record_models(
    state: &mut PoolState<'_>,
    name: &str,
    models: Vec<String>,
) -> Option<Vec<PoolEffect>> {
    let (name, _) = parse_ref(name);
    let profile = state.profiles.iter_mut().find(|p| p.name == name)?;
    profile.replace_models(models);
    Some(vec![
        PoolEffect::Persist,
        PoolEffect::BroadcastApiConfig,
        // 不重建 provider：模型清单是**候选项**，不是当前生效的配置。
        PoolEffect::Notice(format!(
            "model list refreshed: {} ({} models)",
            profile.name,
            profile.models.len()
        )),
    ])
}

/// 计算改名后的池状态（**不改入参**）。
///
/// 一致性要求（2026-10）：先在克隆上算全新状态 → 宿主单次落盘（失败即中止，
/// 内存从未提交 = 天然回滚）→ 提交内存 → 运行时传播。所以这里只**算**，
/// 不提交。
pub fn plan_rename(state: &PoolState<'_>, from: &str, to: &str) -> Result<RenamePlan, String> {
    validate_profile_name(to)?;
    let to = to.trim();
    // `from` 精确匹配（不 trim——历史遗留含空白的名也要能被改名）。
    if from.is_empty() || !state.profiles.iter().any(|profile| profile.name == from) {
        return Err(format!("API config not found: {from}"));
    }
    if from == to {
        return Ok(RenamePlan {
            profiles: state.profiles.clone(),
            active_api: state.active_api.clone(),
            active_changed: false,
        });
    }
    if state.profiles.iter().any(|profile| profile.name == to) {
        return Err(format!("API rename failed: {to} already exists"));
    }
    let mut profiles = state.profiles.clone();
    for profile in profiles.iter_mut() {
        if profile.name == from {
            profile.name = to.to_string();
        }
    }
    // `active_api` 可能带 `:模型`（`kimi:k3`）——比较按供应商名，改后保留模型段。
    let (active_name, active_model) = parse_ref(state.active_api);
    let active_changed = active_name == from;
    let active_api = if active_changed {
        match active_model {
            Some(model) => format!("{to}:{model}"),
            None => to.to_string(),
        }
    } else {
        state.active_api.clone()
    };
    Ok(RenamePlan {
        profiles,
        active_api,
        active_changed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> PoolDefaults {
        PoolDefaults {
            provider: "deepseek".into(),
            model: "deepseek-flash".into(),
            base_url: "https://api.deepseek.com".into(),
            api_key: "sk-default".into(),
            ..Default::default()
        }
    }

    fn pool(profiles: Vec<ApiProfile>, active: &str) -> (Vec<ApiProfile>, String) {
        (profiles, active.to_string())
    }

    fn state<'a>(profiles: &'a mut Vec<ApiProfile>, active: &'a mut String) -> PoolState<'a> {
        PoolState {
            profiles,
            active_api: active,
        }
    }

    /// 手填的模型自动进清单（否则下拉会把当前值显示成空）。
    #[test]
    fn upsert_adopts_the_model_into_the_list() {
        let (mut profiles, mut active) = pool(vec![], "");
        let effects = upsert(
            &mut state(&mut profiles, &mut active),
            &defaults(),
            UpsertInput {
                name: "kimi".into(),
                provider: "kimi".into(),
                model: "k3".into(),
                ..Default::default()
            },
        );
        assert!(effects.contains(&PoolEffect::Persist));
        assert_eq!(profiles[0].model, "k3");
        assert_eq!(
            profiles[0].models,
            vec!["k3".to_string()],
            "保存的模型必须同时成为清单成员"
        );
    }

    /// `switch` 接受 `供应商:模型`，原样存进 `active_api`（模型级激活）。
    #[test]
    fn switch_accepts_model_level_reference() {
        let mut profiles = vec![ApiProfile::new("kimi", "kimi", "k3")];
        let mut active = String::new();
        switch(&mut state(&mut profiles, &mut active), "kimi:k3-turbo").expect("命中");
        assert_eq!(active, "kimi:k3-turbo", "引用原样保留，解析交给生效口径");
    }

    /// 引用里的模型段不影响"配置存不存在"的判定。
    #[test]
    fn switch_validates_the_supplier_not_the_model() {
        let mut profiles = vec![ApiProfile::new("kimi", "kimi", "k3")];
        let mut active = String::new();
        switch(&mut state(&mut profiles, &mut active), "gone:k3").expect_err("没有这条供应商配置");
    }

    /// `record_models` 只改清单：不动当前模型、不动密钥、不发重建。
    #[test]
    fn record_models_only_touches_the_list() {
        let mut profiles = vec![ApiProfile {
            name: "kimi".into(),
            provider: "kimi".into(),
            model: "k3".into(),
            api_key: "sk-secret".into(),
            models: vec!["k3".into()],
            ..Default::default()
        }];
        let mut active = String::new();
        let effects = record_models(
            &mut state(&mut profiles, &mut active),
            "kimi",
            vec!["k3-turbo".into(), "k3".into()],
        )
        .expect("命中");

        assert!(
            !effects.contains(&PoolEffect::RebuildProvider),
            "清单不是生效配置"
        );
        assert!(effects.contains(&PoolEffect::Persist));
        assert_eq!(profiles[0].model, "k3", "刷新清单不得改变当前模型");
        assert_eq!(profiles[0].api_key, "sk-secret", "更不得动密钥");
        assert_eq!(profiles[0].models.len(), 2, "上游新项已写入");
    }

    /// 刷新是**替换**：上游这次没给的旧项必须清掉（2026-12 用户要求）。
    #[test]
    fn record_models_drops_stale_entries() {
        let mut profiles = vec![ApiProfile {
            name: "opencode go".into(),
            provider: "opencode-go".into(),
            model: "deepseek-v4.1-flash".into(),
            models: vec!["deepseek-flash".into(), "deepseek-v4.1-flash".into()],
            ..Default::default()
        }];
        let mut active = String::new();
        record_models(
            &mut state(&mut profiles, &mut active),
            "opencode go",
            vec!["deepseek-v4.1-flash".into()],
        )
        .expect("命中");
        assert_eq!(
            profiles[0].models,
            vec!["deepseek-v4.1-flash".to_string()],
            "上游已不提供的 deepseek-flash 不得留在清单里"
        );
        assert_eq!(
            profiles[0].model, "deepseek-v4.1-flash",
            "当前模型字段不因刷新改变"
        );
    }

    /// 未知名字回 `None`（宿主据此回 not found 且**不落盘**）。
    #[test]
    fn record_models_reports_unknown_names() {
        let mut profiles = vec![ApiProfile::new("kimi", "kimi", "k3")];
        let mut active = String::new();
        assert!(record_models(&mut state(&mut profiles, &mut active), "gone", vec![]).is_none());
    }

    /// 改名后 `active_api` 里的 `:模型` 段要保留，只有供应商名被换掉。
    #[test]
    fn rename_keeps_the_model_segment_of_active_reference() {
        let mut profiles = vec![ApiProfile::new("kimi", "kimi", "k3")];
        let mut active = "kimi:k3-turbo".to_string();
        let plan = plan_rename(&state(&mut profiles, &mut active), "kimi", "kimi2").expect("plan");
        assert_eq!(plan.active_api, "kimi2:k3-turbo");
    }

    /// 新建 profile 时空字段**从当前生效配置继承**（防残缺 profile）。
    #[test]
    fn new_profile_inherits_defaults_for_empty_fields() {
        let (mut profiles, mut active) = pool(vec![], "");
        let effects = upsert(
            &mut state(&mut profiles, &mut active),
            &defaults(),
            UpsertInput {
                name: "work".into(),
                ..Default::default()
            },
        );
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].provider, "deepseek", "空 provider 要继承");
        assert_eq!(profiles[0].model, "deepseek-flash", "空 model 要继承");
        assert_eq!(profiles[0].base_url, "https://api.deepseek.com");
        assert!(effects.contains(&PoolEffect::RebuildProvider));
        assert!(effects.contains(&PoolEffect::Persist));
    }

    /// 保存**不**窃取激活项（2026-12）：新建时激活保持空（= 顶层默认），
    /// 更新时激活保持原值——两件事分别由 [`upsert`] 与 [`switch`] 承担。
    #[test]
    fn saving_a_profile_never_changes_the_active_pointer() {
        let mut existing = ApiProfile::new("work", "openai", "gpt-x");
        existing.api_key = "sk-old".into();
        let (mut profiles, mut active) = pool(vec![existing], "other");
        upsert(
            &mut state(&mut profiles, &mut active),
            &defaults(),
            UpsertInput {
                name: "work".into(),
                model: "gpt-y".into(),
                ..Default::default()
            },
        );
        assert_eq!(active, "other", "更新已有 profile 不得改激活项");

        // 新建路径同样不激活。
        upsert(
            &mut state(&mut profiles, &mut active),
            &defaults(),
            UpsertInput {
                name: "fresh".into(),
                ..Default::default()
            },
        );
        assert_eq!(active, "other", "新建 profile 不得改激活项");
        assert!(profiles.iter().any(|p| p.name == "fresh"));
    }

    /// 更新时不继承（空字段 = 保留该 profile 原值）。
    #[test]
    fn updating_keeps_existing_values_and_empty_key_preserves_secret() {
        let mut existing = ApiProfile::new("work", "openai", "gpt-x");
        existing.api_key = "sk-old".into();
        let (mut profiles, mut active) = pool(vec![existing], "work");
        upsert(
            &mut state(&mut profiles, &mut active),
            &defaults(),
            UpsertInput {
                name: "work".into(),
                model: "gpt-y".into(),
                api_key: String::new(),
                ..Default::default()
            },
        );
        assert_eq!(
            profiles[0].provider, "openai",
            "空 provider 不该被默认值覆盖"
        );
        assert_eq!(profiles[0].model, "gpt-y");
        assert_eq!(profiles[0].api_key, "sk-old", "空 key = 不改密钥");
    }

    /// 非空 key 会替换（"清空密钥"只能靠显式删除 profile）。
    #[test]
    fn non_empty_key_replaces_the_secret() {
        let mut existing = ApiProfile::new("work", "openai", "gpt-x");
        existing.api_key = "sk-old".into();
        let (mut profiles, mut active) = pool(vec![existing], "work");
        upsert(
            &mut state(&mut profiles, &mut active),
            &defaults(),
            UpsertInput {
                name: "work".into(),
                api_key: "sk-new".into(),
                ..Default::default()
            },
        );
        assert_eq!(profiles[0].api_key, "sk-new");
    }

    /// 切到不存在的 profile：**明确报错**（不是静默回默认）。
    #[test]
    fn switching_to_unknown_profile_is_an_error() {
        let (mut profiles, mut active) = pool(vec![], "");
        let error = switch(&mut state(&mut profiles, &mut active), "ghost").unwrap_err();
        assert!(error.contains("not found"), "{error}");
    }

    /// 空名 = 回顶层默认（清空 active）。
    #[test]
    fn switching_to_empty_clears_active() {
        let (mut profiles, mut active) = pool(vec![ApiProfile::new("work", "p", "m")], "work");
        switch(&mut state(&mut profiles, &mut active), "").expect("回到默认");
        assert!(active.is_empty());
    }

    /// 删激活项：active 清空（回落顶层默认）。
    #[test]
    fn deleting_the_active_profile_clears_active() {
        let (mut profiles, mut active) = pool(vec![ApiProfile::new("work", "p", "m")], "work");
        delete(&mut state(&mut profiles, &mut active), "work");
        assert!(profiles.is_empty());
        assert!(active.is_empty(), "删掉激活项必须回落默认");
    }

    /// 删不存在的：只回回执，**不**落盘、**不**重建 provider（零写入）。
    #[test]
    fn deleting_an_unknown_profile_has_no_side_effects() {
        let (mut profiles, mut active) = pool(vec![], "");
        let effects = delete(&mut state(&mut profiles, &mut active), "ghost");
        assert_eq!(
            effects,
            vec![PoolEffect::Notice("API config not found: ghost".into())]
        );
    }

    /// 改名：连带改 active，且不改入参（克隆上算）。
    #[test]
    fn plan_rename_rewrites_the_active_pointer_on_a_clone() {
        let (mut profiles, mut active) = pool(vec![ApiProfile::new("old", "p", "m")], "old");
        let plan = plan_rename(&state(&mut profiles, &mut active), "old", "new").expect("可改名");
        assert_eq!(plan.profiles[0].name, "new");
        assert_eq!(plan.active_api, "new");
        assert!(plan.active_changed);
        // 入参未被改（落盘成功后才提交）。
        assert_eq!(profiles[0].name, "old");
        assert_eq!(active, "old");
    }

    /// 改名冲突 / 源不存在 / 非法名字：三种都明确报错。
    #[test]
    fn plan_rename_rejects_conflicts_and_bad_names() {
        let (mut profiles, mut active) = pool(
            vec![
                ApiProfile::new("a", "p", "m"),
                ApiProfile::new("b", "p", "m"),
            ],
            "a",
        );
        let st = state(&mut profiles, &mut active);
        assert!(plan_rename(&st, "a", "b")
            .unwrap_err()
            .contains("already exists"));
        assert!(plan_rename(&st, "ghost", "c")
            .unwrap_err()
            .contains("not found"));
        assert!(plan_rename(&st, "a", "").is_err(), "空名必须被拒");
        let long = "x".repeat(129);
        assert!(plan_rename(&st, "a", &long).is_err(), "超长名必须被拒");
    }

    /// 名字里的控制字符被拒（防日志/面板注入）。
    #[test]
    fn validate_name_rejects_control_characters() {
        assert!(validate_profile_name("ok-name").is_ok());
        assert!(validate_profile_name("bad\nname").is_err());
    }
}

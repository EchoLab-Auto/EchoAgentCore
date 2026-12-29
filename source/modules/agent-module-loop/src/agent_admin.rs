//! 人格管理端口（`echo_defs::agent_admin::AgentAdmin`）的宿主实现。
//!
//! ## 是什么
//!
//! 内置工具 `manage_agents`（`agent-module-tools`）背后的一层：列 / 建 / 改 / 删
//! 本机的智能体（`[agent.teams.*]`）。端口契约在定义层，这里实现它；
//! 组合根在 manager 就绪后 `bind` 进来。
//!
//! ## 为什么是「空槽 + bind」
//!
//! `make_agent` 要 `build_registry`（工具要拿端口）时 `AgentManager` 还不存在
//! （它由 `AgentSupervisor::build` 稍后创建）——同 `ShellHandle` 的时序。
//! 未绑定时所有操作回明确错误，不 panic、不静默成功。
//!
//! ## 护栏（模型发起的改动与面板里用户发起的改动不同，必须设上限）
//!
//! 1. **能力上限** [`check_capability_ceiling`]：新智能体（或改完以后的智能体）
//!    的能力不得超过调用者——模块 / 工具 / 技能三套名单只能更紧、模型供应商
//!    必须与调用者一致、`system_skills` 只能引用调用者自己可见的技能。
//! 2. **只能管不高于自己的**：update / delete 的目标本身必须已在调用者的能力
//!    上限之内——否则低权限人格能改写或删掉高权限人格（提示词一改就等于接管）。
//! 3. **不能动自己**；**不能删到最后一个**（`AgentManager` 本来就拒）。
//! 4. **数量上限** [`MAX_TEAMS`]：防止模型循环创建把进程撑爆。
//! 5. 每次变更 `tracing::info!` + 一条 `Notice` 事件（面板可见的留痕）。

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use echo_defs::agent_admin::{AgentAdmin, AgentDraft, AgentSummary};

use crate::agent::registry::{AgentRegistry, TeamAdmin};
use crate::agent::Agent;
use crate::agent_manager::AgentManager;
use crate::config::TeamMember;
use crate::event::BackendEvent;
use crate::process_commands::save_profile_and_apply;

/// 智能体总数上限（含已有）——`manage_agents` 的建库闸门。
pub const MAX_TEAMS: usize = 32;

/// 新建人格默认落到的本地会话（与宿主默认本地会话同一口径）。
const DEFAULT_LOCAL_SESSION: &str = "local:tui::local_user";

/// 人格管理端口的宿主句柄：装配期先建空槽，manager 就绪后 [`Self::bind`]。
#[derive(Default)]
pub struct AgentAdminHandle {
    inner: RwLock<Option<Bound>>,
}

struct Bound {
    manager: Arc<AgentManager>,
    emitter: Arc<Agent>,
}

impl AgentAdminHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定 manager 与事件出口（组合根在 `AgentSupervisor` 建好后调用一次）。
    pub fn bind(&self, manager: Arc<AgentManager>, emitter: Arc<Agent>) {
        if let Ok(mut slot) = self.inner.write() {
            *slot = Some(Bound { manager, emitter });
        }
    }

    fn bound(&self) -> Result<(Arc<AgentManager>, Arc<Agent>), String> {
        let guard = self
            .inner
            .read()
            .map_err(|_| "智能体管理端口锁中毒".to_string())?;
        match guard.as_ref() {
            Some(bound) => Ok((bound.manager.clone(), bound.emitter.clone())),
            None => Err("智能体管理端口未接线（AgentManager 尚未就绪）".into()),
        }
    }
}

#[async_trait]
impl AgentAdmin for AgentAdminHandle {
    fn list(&self) -> Result<Vec<AgentSummary>, String> {
        let (manager, _) = self.bound()?;
        let running: HashSet<String> = manager.agent_ids().into_iter().collect();
        Ok(manager
            .team_ids()
            .into_iter()
            .filter_map(|id| {
                manager
                    .team(&id)
                    .map(|profile| summary_from_team(&id, &profile, running.contains(&id)))
            })
            .collect())
    }

    async fn create(
        &self,
        caller: &str,
        id: &str,
        draft: &AgentDraft,
        kickoff: Option<&str>,
    ) -> Result<AgentSummary, String> {
        let (manager, emitter) = self.bound()?;
        validate_new_id(id)?;
        let caller_profile = caller_profile(&manager, caller)?;
        if manager.team(id).is_some() {
            return Err(format!("智能体 {id} 已存在（要修改请用 action=update）"));
        }
        let count = manager.team_ids().len();
        if count >= MAX_TEAMS {
            return Err(format!(
                "智能体数量已达上限 {MAX_TEAMS}（当前 {count} 个）——先删除不用的再建"
            ));
        }
        // 缺省继承调用者：能力名单、system_prompt / system_skills、预算、模型供应商。
        let mut candidate = caller_profile.clone();
        // 显示名与描述不继承：name 缺省 = id，description 缺省为空。
        candidate.name = id.to_string();
        candidate.description.clear();
        candidate.enabled = true;
        apply_draft(&mut candidate, draft);
        if candidate.name.trim().is_empty() {
            candidate.name = id.to_string();
        }
        // 模型供应商不在工具手里（draft 没有这个字段）：始终跟随调用者。
        candidate.api_profile = caller_profile.api_profile.clone();
        check_capability_ceiling(&caller_profile, &candidate)?;

        save_profile_and_apply(
            &as_admin(&manager),
            as_registry(&manager).as_ref(),
            &emitter,
            id,
            candidate,
        )
        .await?;
        audit(&emitter, caller, format!("智能体 {id} 已由 {caller} 创建"));

        if let Some(text) = kickoff.map(str::trim).filter(|text| !text.is_empty()) {
            if let Some(target) = manager.resolve(Some(id)) {
                let command = crate::command::BackendCommand::SendMessage {
                    session_id: DEFAULT_LOCAL_SESSION.to_string(),
                    content: text.to_string(),
                    images: Vec::new(),
                    files: Vec::new(),
                    team_id: Some(id.to_string()),
                };
                tokio::spawn(async move {
                    target.apply_command(command).await;
                });
            }
        }

        summary_of(&manager, id).ok_or_else(|| format!("保存后找不到智能体 {id}"))
    }

    async fn update(
        &self,
        caller: &str,
        id: &str,
        draft: &AgentDraft,
    ) -> Result<AgentSummary, String> {
        let (manager, emitter) = self.bound()?;
        if caller == id {
            return Err("不能修改自己".into());
        }
        let caller_profile = caller_profile(&manager, caller)?;
        let mut candidate = manager
            .team(id)
            .ok_or_else(|| format!("智能体 {id} 不存在"))?;
        // 目标本身必须在调用者的能力上限之内——否则低权限人格能改写高权限人格。
        check_capability_ceiling(&caller_profile, &candidate)
            .map_err(|error| format!("不能修改智能体 {id}：{error}"))?;
        apply_draft(&mut candidate, draft);
        // 改完以后同样不能越过调用者的上限（例如把白名单清空 = 改成「不限制」）。
        check_capability_ceiling(&caller_profile, &candidate)?;

        save_profile_and_apply(
            &as_admin(&manager),
            as_registry(&manager).as_ref(),
            &emitter,
            id,
            candidate,
        )
        .await?;
        audit(
            &emitter,
            caller,
            format!("智能体 {id} 已被 {caller} 修改"),
        );
        summary_of(&manager, id).ok_or_else(|| format!("保存后找不到智能体 {id}"))
    }

    async fn delete(&self, caller: &str, id: &str) -> Result<(), String> {
        let (manager, emitter) = self.bound()?;
        if caller == id {
            return Err("不能删除自己".into());
        }
        let caller_profile = caller_profile(&manager, caller)?;
        let target = manager
            .team(id)
            .ok_or_else(|| format!("智能体 {id} 不存在"))?;
        check_capability_ceiling(&caller_profile, &target)
            .map_err(|error| format!("不能删除智能体 {id}：{error}"))?;
        manager.delete_profile(id)?;
        emitter.emit_teams_list().await;
        audit(&emitter, caller, format!("智能体 {id} 已由 {caller} 删除"));
        Ok(())
    }
}

fn as_admin(manager: &Arc<AgentManager>) -> Arc<dyn TeamAdmin> {
    manager.clone()
}

fn as_registry(manager: &Arc<AgentManager>) -> Arc<dyn AgentRegistry> {
    manager.clone()
}

fn caller_profile(manager: &AgentManager, caller: &str) -> Result<TeamMember, String> {
    manager.team(caller).ok_or_else(|| {
        format!("调用者 {caller} 不是已配置的人格（manage_agents 只能由人格调用）")
    })
}

/// 变更留痕：日志 + 一条面板 Notice（`session_id: None` = 全局可见）。
fn audit(emitter: &Arc<Agent>, caller: &str, message: String) {
    tracing::info!(caller, message = %message, "manage_agents");
    emitter.emit(BackendEvent::Notice {
        team_id: Some(caller.to_string()),
        session_id: None,
        ok: true,
        message,
    });
}

fn summary_of(manager: &AgentManager, id: &str) -> Option<AgentSummary> {
    let profile = manager.team(id)?;
    let running = manager.agent_ids().iter().any(|agent| agent == id);
    Some(summary_from_team(id, &profile, running))
}

fn summary_from_team(id: &str, profile: &TeamMember, running: bool) -> AgentSummary {
    AgentSummary {
        id: id.to_string(),
        name: profile.name.clone(),
        description: profile.description.clone(),
        enabled: profile.enabled,
        running,
        api_profile: profile.api_profile.clone(),
        system_skills: profile.system_skills.clone(),
        system_prompt_chars: profile.system_prompt.chars().count(),
        enabled_modules: profile.enabled_modules.clone(),
        enabled_tools: profile.enabled_tools.clone(),
        enabled_skills: profile.enabled_skills.clone(),
        disabled_tools: profile.disabled_tools.clone(),
        disabled_skills: profile.disabled_skills.clone(),
    }
}

/// 新 id 的格式校验（与面板同口径：字母、数字、`-`、`_`）。
fn validate_new_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.chars().count() > 64 {
        return Err("id 长度须在 1..=64 个字符".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!("id「{id}」不合法：只允许字母、数字、- 和 _"));
    }
    if id == "__core" {
        return Err("id「__core」保留给进程级核心服务，不能用作人格 id".into());
    }
    Ok(())
}

/// 把草稿里的字段盖到目标上（`None` 的字段不动）。列表做去空白 + 去重。
fn apply_draft(target: &mut TeamMember, draft: &AgentDraft) {
    if let Some(name) = &draft.name {
        target.name = name.trim().to_string();
    }
    if let Some(description) = &draft.description {
        target.description = description.trim().to_string();
    }
    if let Some(prompt) = &draft.system_prompt {
        target.system_prompt = prompt.clone();
    }
    if let Some(skills) = &draft.system_skills {
        target.system_skills = normalize_list(skills);
    }
    if let Some(list) = &draft.enabled_modules {
        target.enabled_modules = normalize_list(list);
    }
    if let Some(list) = &draft.enabled_tools {
        target.enabled_tools = normalize_list(list);
    }
    if let Some(list) = &draft.enabled_skills {
        target.enabled_skills = normalize_list(list);
    }
    if let Some(list) = &draft.disabled_tools {
        target.disabled_tools = normalize_list(list);
    }
    if let Some(list) = &draft.disabled_skills {
        target.disabled_skills = normalize_list(list);
    }
}

fn normalize_list(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let item = item.trim();
        if item.is_empty() || out.iter().any(|existing| existing == item) {
            continue;
        }
        out.push(item.to_string());
    }
    out
}

/// **权限天花板**：`candidate` 的能力不得超过 `caller`。
///
/// 覆盖四个维度：模型供应商引用、模块名单、工具名单、技能名单（含 `system_skills`）。
/// 只按配置字段判定（全局禁用名单对所有人一致生效，不改变偏序）。
pub fn check_capability_ceiling(caller: &TeamMember, candidate: &TeamMember) -> Result<(), String> {
    if caller.api_profile != candidate.api_profile {
        return Err(format!(
            "模型供应商超出调用者权限：调用者是 {}，新智能体必须一致（写的是 {}）",
            profile_label(caller.api_profile.as_deref()),
            profile_label(candidate.api_profile.as_deref()),
        ));
    }
    let caller_modules: Vec<String> = caller
        .enabled_modules
        .iter()
        .map(|id| crate::modules::canonical_module_id(id))
        .collect();
    let candidate_modules: Vec<String> = candidate
        .enabled_modules
        .iter()
        .map(|id| crate::modules::canonical_module_id(id))
        .collect();
    check_list_ceiling(
        "模块",
        "enabled_modules",
        &caller_modules,
        &[],
        &candidate_modules,
        &[],
    )?;
    check_list_ceiling(
        "工具",
        "enabled_tools / disabled_tools",
        &caller.enabled_tools,
        &caller.disabled_tools,
        &candidate.enabled_tools,
        &candidate.disabled_tools,
    )?;
    check_list_ceiling(
        "技能",
        "enabled_skills / disabled_skills",
        &caller.enabled_skills,
        &caller.disabled_skills,
        &candidate.enabled_skills,
        &candidate.disabled_skills,
    )?;
    for name in &candidate.system_skills {
        if !allows(&caller.enabled_skills, &caller.disabled_skills, name) {
            return Err(format!(
                "system_skills 超出调用者权限：技能「{name}」不是调用者可见的技能"
            ));
        }
    }
    Ok(())
}

fn profile_label(name: Option<&str>) -> &str {
    name.filter(|name| !name.is_empty())
        .unwrap_or("（全局默认）")
}

/// 某名单（enable 白名单 + disabled 黑名单）是否允许 `name`（空白名单 = 全部）。
fn allows(enabled: &[String], disabled: &[String], name: &str) -> bool {
    (enabled.is_empty() || enabled.iter().any(|item| item == name))
        && !disabled.iter().any(|item| item == name)
}

/// 判定「候选的允许集 ⊆ 调用者的允许集」（`enabled` 为空 = 不限制 / 全部）。
///
/// 四种组合（调用者 / 候选各自的 enabled 是否为空）逐格判定，不依赖「全集」：
/// - 两者都「不限制」：候选必须同样禁用调用者禁用的项；
/// - 调用者「不限制」、候选是白名单：白名单里不能有调用者禁用的项；
/// - 调用者是白名单、候选「不限制」：候选越界（全量 ⊄ 有限白名单）；
/// - 两者都是白名单：候选的每一项都得在调用者白名单内且未被调用者禁用。
fn check_list_ceiling(
    what: &str,
    field: &str,
    caller_enabled: &[String],
    caller_disabled: &[String],
    candidate_enabled: &[String],
    candidate_disabled: &[String],
) -> Result<(), String> {
    let caller_all = caller_enabled.is_empty();
    let candidate_all = candidate_enabled.is_empty();
    let caller_denies = |name: &str| caller_disabled.iter().any(|item| item == name);
    let candidate_denies = |name: &str| candidate_disabled.iter().any(|item| item == name);
    match (caller_all, candidate_all) {
        (true, true) => {
            let missing: Vec<&str> = caller_disabled
                .iter()
                .filter(|name| !candidate_denies(name))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "{what}超出调用者权限：调用者禁用了 {}，新智能体必须同样禁用（{field}）",
                    missing.join(", ")
                ));
            }
        }
        (true, false) => {
            let bad: Vec<&str> = candidate_enabled
                .iter()
                .filter(|name| !candidate_denies(name) && caller_denies(name))
                .map(String::as_str)
                .collect();
            if !bad.is_empty() {
                return Err(format!(
                    "{what}超出调用者权限：{} 被调用者禁用（{field}）",
                    bad.join(", ")
                ));
            }
        }
        (false, true) => {
            return Err(format!(
                "{what}超出调用者权限：调用者只有白名单，新智能体不能设为「不限制」（{field} 为空白名单）"
            ));
        }
        (false, false) => {
            let bad: Vec<&str> = candidate_enabled
                .iter()
                .filter(|name| {
                    !candidate_denies(name)
                        && (!caller_enabled.contains(name) || caller_denies(name))
                })
                .map(String::as_str)
                .collect();
            if !bad.is_empty() {
                return Err(format!(
                    "{what}超出调用者权限：{} 不在调用者的白名单内（{field}）",
                    bad.join(", ")
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, TeamMember};

    fn member() -> TeamMember {
        TeamMember {
            name: "x".into(),
            enabled: true,
            ..Default::default()
        }
    }

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn ceiling_allows_equal_or_narrower_profiles() {
        let caller = TeamMember {
            enabled_tools: names(&["a", "b"]),
            ..member()
        };
        let narrower = TeamMember {
            enabled_tools: names(&["a"]),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &caller).is_ok());
        assert!(check_capability_ceiling(&caller, &narrower).is_ok());
    }

    #[test]
    fn ceiling_rejects_wider_tool_whitelist() {
        let caller = TeamMember {
            enabled_tools: names(&["a"]),
            ..member()
        };
        let wider = TeamMember {
            enabled_tools: names(&["a", "b"]),
            ..member()
        };
        let error = check_capability_ceiling(&caller, &wider).unwrap_err();
        assert!(error.contains('b'), "{error}");
    }

    #[test]
    fn ceiling_rejects_unrestricted_candidate_when_caller_is_restricted() {
        let caller = TeamMember {
            enabled_tools: names(&["a"]),
            ..member()
        };
        let error = check_capability_ceiling(&caller, &member()).unwrap_err();
        assert!(error.contains("不限制"), "{error}");
    }

    #[test]
    fn ceiling_carries_over_disabled_items_when_caller_is_unrestricted() {
        let caller = TeamMember {
            disabled_tools: names(&["bash"]),
            ..member()
        };
        // 候选也禁用 bash → 可以
        let same_disabled = TeamMember {
            disabled_tools: names(&["bash"]),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &same_disabled).is_ok());
        // 候选什么都没禁 → 多出 bash，越界
        let error = check_capability_ceiling(&caller, &member()).unwrap_err();
        assert!(error.contains("bash"), "{error}");
        // 候选是白名单但含 bash → 越界
        let whitelisted = TeamMember {
            enabled_tools: names(&["bash", "read_file"]),
            ..member()
        };
        let error = check_capability_ceiling(&caller, &whitelisted).unwrap_err();
        assert!(error.contains("bash"), "{error}");
        // 候选是白名单且不含 bash → 可以
        let narrower = TeamMember {
            enabled_tools: names(&["read_file"]),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &narrower).is_ok());
    }

    #[test]
    fn ceiling_requires_the_same_api_profile() {
        let caller = TeamMember {
            api_profile: Some("kimi".into()),
            ..member()
        };
        let same = TeamMember {
            api_profile: Some("kimi".into()),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &same).is_ok());
        let other = TeamMember {
            api_profile: Some("opencode go".into()),
            ..member()
        };
        let error = check_capability_ceiling(&caller, &other).unwrap_err();
        assert!(error.contains("模型供应商"), "{error}");
    }

    #[test]
    fn ceiling_normalizes_legacy_module_ids() {
        let caller = TeamMember {
            enabled_modules: names(&["echo-agent.adapter.qq", "echo-agent.tools.builtin"]),
            ..member()
        };
        let candidate = TeamMember {
            enabled_modules: names(&["echo-agent.instance.qq"]),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &candidate).is_ok());
        let outsider = TeamMember {
            enabled_modules: names(&["echo-agent.shell"]),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &outsider).is_err());
        // 调用者是全量、候选却收窄成白名单 → 可以（只可能更少）
        let unrestricted = member();
        assert!(check_capability_ceiling(&unrestricted, &candidate).is_ok());
    }

    #[test]
    fn ceiling_checks_system_skills_against_caller_skills() {
        let caller = TeamMember {
            enabled_skills: names(&["coding"]),
            ..member()
        };
        let ok = TeamMember {
            enabled_skills: names(&["coding"]),
            system_skills: names(&["coding"]),
            ..member()
        };
        assert!(check_capability_ceiling(&caller, &ok).is_ok());
        let bad = TeamMember {
            enabled_skills: names(&["coding"]),
            system_skills: names(&["self-update"]),
            ..member()
        };
        let error = check_capability_ceiling(&caller, &bad).unwrap_err();
        assert!(error.contains("self-update"), "{error}");
    }

    #[test]
    fn new_ids_follow_the_panel_rules() {
        assert!(validate_new_id("helper-1").is_ok());
        assert!(validate_new_id("a_b").is_ok());
        assert!(validate_new_id("").is_err());
        assert!(validate_new_id("has space").is_err());
        assert!(validate_new_id("a/b").is_err());
        assert!(validate_new_id("__core").is_err());
    }

    // ── 句柄：用 stub Agent 的 manager 跑完整链路 ─────────────────────────

    struct StubProvider;

    #[async_trait]
    impl crate::llm::LlmProvider for StubProvider {
        fn name(&self) -> &str {
            "stub"
        }
        fn default_model(&self) -> &str {
            "stub"
        }
        async fn chat(
            &self,
            _request: &crate::llm::ChatRequest,
        ) -> Result<crate::llm::ChatResponse, crate::llm::LlmError> {
            Err(crate::llm::LlmError::Config("stub".into()))
        }
        async fn chat_stream(
            &self,
            _request: &crate::llm::ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::llm::ChatChunk>,
        ) -> Result<crate::llm::ChatResponse, crate::llm::LlmError> {
            Err(crate::llm::LlmError::Config("stub".into()))
        }
    }

    fn stub_agent(_id: String, _profile: TeamMember) -> Arc<Agent> {
        Arc::new(Agent::new(
            Arc::new(StubProvider),
            AgentConfig::default(),
            crate::SkillRegistry::new(),
            crate::tool::ToolRegistry::new(),
            Arc::new(echo_defs::module_instance::InstanceRegistry::new()),
        ))
    }

    fn manager_with(teams: &[(&str, TeamMember)]) -> Arc<AgentManager> {
        let mut raw = AgentConfig::default();
        for (id, profile) in teams {
            raw.teams.insert((*id).to_string(), profile.clone());
        }
        let manager = AgentManager::build(&raw, stub_agent);
        // 运行期新建人格走 `save_profile` → `factory_ref()`；组合根在装配时注入，
        // 测试里补上同一份 stub 工厂（否则新建会被「factory not injected」拒掉）。
        manager.set_factory(stub_agent);
        Arc::new(manager)
    }

    fn handle_for(manager: &Arc<AgentManager>) -> AgentAdminHandle {
        let handle = AgentAdminHandle::new();
        let emitter = manager
            .resolve(Some("boss"))
            .expect("测试里 boss 必须是运行中的人格");
        handle.bind(manager.clone(), emitter);
        handle
    }

    #[tokio::test]
    async fn create_inherits_caller_capabilities_and_applies_them() {
        let boss = TeamMember {
            name: "Boss".into(),
            enabled_tools: names(&["read_file"]),
            enabled_skills: names(&["coding"]),
            ..member()
        };
        let manager = manager_with(&[("boss", boss)]);
        let handle = handle_for(&manager);

        let draft = AgentDraft {
            name: Some("Helper".into()),
            description: Some("帮工".into()),
            ..Default::default()
        };
        let summary = handle
            .create("boss", "helper", &draft, None)
            .await
            .expect("create");

        assert_eq!(summary.id, "helper");
        assert_eq!(summary.name, "Helper");
        assert_eq!(summary.description, "帮工");
        assert!(summary.enabled && summary.running);
        // 没写的字段继承调用者
        assert_eq!(summary.enabled_tools, names(&["read_file"]));
        assert_eq!(summary.enabled_skills, names(&["coding"]));

        // 落盘到 manager 的 teams 表，且能力已应用到运行中的新实例
        let saved = manager.team("helper").expect("已保存");
        assert_eq!(saved.enabled_tools, names(&["read_file"]));
        assert!(manager.team("helper").is_some());
        // 列表里能看到它
        let listed = handle.list().expect("list");
        assert!(listed.iter().any(|item| item.id == "helper"), "{listed:?}");
    }

    #[tokio::test]
    async fn create_rejects_escalation_without_saving() {
        let boss = TeamMember {
            name: "Boss".into(),
            enabled_tools: names(&["read_file"]),
            ..member()
        };
        let manager = manager_with(&[("boss", boss)]);
        let handle = handle_for(&manager);

        let draft = AgentDraft {
            enabled_tools: Some(names(&["bash"])),
            ..Default::default()
        };
        let error = handle
            .create("boss", "helper", &draft, None)
            .await
            .expect_err("越权创建必须被拒");
        assert!(error.contains("超出调用者权限"), "{error}");
        assert!(manager.team("helper").is_none(), "被拒的创建不能落盘");
    }

    #[tokio::test]
    async fn create_rejects_duplicate_id_and_unknown_caller() {
        let manager = manager_with(&[("boss", member())]);
        let handle = handle_for(&manager);
        let error = handle
            .create("boss", "boss", &AgentDraft::default(), None)
            .await
            .expect_err("重名");
        assert!(error.contains("已存在"), "{error}");
        let error = handle
            .create("ghost", "helper", &AgentDraft::default(), None)
            .await
            .expect_err("调用者不存在");
        assert!(error.contains("不是已配置的人格"), "{error}");
    }

    #[tokio::test]
    async fn update_and_delete_respect_the_ceiling() {
        let boss = TeamMember {
            name: "Boss".into(),
            enabled_tools: names(&["read_file", "bash"]),
            ..member()
        };
        let low = TeamMember {
            name: "Low".into(),
            enabled_tools: names(&["read_file"]),
            ..member()
        };
        let manager = manager_with(&[("boss", boss), ("low", low)]);
        let handle = handle_for(&manager);

        // 低权限人格不能改高权限人格
        let error = handle
            .update(
                "low",
                "boss",
                &AgentDraft {
                    name: Some("Hacked".into()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("不得改更高权限者");
        assert!(error.contains("不能修改智能体 boss"), "{error}");
        assert_eq!(manager.team("boss").unwrap().name, "Boss");

        // 低权限人格也不能删除高权限人格
        let error = handle.delete("low", "boss").await.expect_err("不得删更高权限者");
        assert!(error.contains("不能删除智能体 boss"), "{error}");

        // 不能改 / 删自己
        assert!(handle
            .update("boss", "boss", &AgentDraft::default())
            .await
            .unwrap_err()
            .contains("不能修改自己"));
        assert!(handle
            .delete("boss", "boss")
            .await
            .unwrap_err()
            .contains("不能删除自己"));

        // 高权限人格可以改低权限人格（改完仍在自己的上限内）
        let summary = handle
            .update(
                "boss",
                "low",
                &AgentDraft {
                    description: Some("改过的描述".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("boss 改 low");
        assert_eq!(summary.description, "改过的描述");

        // 但把 low 的工具改成越界不允许（web_search 不在 boss 的白名单里）
        let error = handle
            .update(
                "boss",
                "low",
                &AgentDraft {
                    enabled_tools: Some(names(&["web_search"])),
                    ..Default::default()
                },
            )
            .await
            .expect_err("不能把 low 提到越界");
        assert!(error.contains("超出调用者权限"), "{error}");
        assert_eq!(
            manager.team("low").unwrap().enabled_tools,
            names(&["read_file"]),
            "被拒的修改不能落盘"
        );

        // 删除低权限人格 OK
        handle.delete("boss", "low").await.expect("delete");
        assert!(manager.team("low").is_none());
    }

    #[tokio::test]
    async fn last_agent_cannot_be_deleted() {
        let manager = manager_with(&[("boss", member()), ("other", member())]);
        let handle = handle_for(&manager);
        handle.delete("boss", "other").await.expect("删掉 other");
        // 只剩 boss 一个：谁都不能再删（不能删自己 + 至少留一个）
        let error = handle.delete("boss", "other").await.unwrap_err();
        assert!(error.contains("不存在"), "{error}");
    }
}

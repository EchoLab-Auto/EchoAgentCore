//! 技能模块命令域的**宿主能力实现**。
//!
//! `agent-module-skills` 的 `SkillsCommandHandler` 不认识 `Agent`——它只认识
//! [`SkillsCommandHost`] 这条宿主接缝。本模块就是它的实现。
//!
//! ## 为什么这些留在宿主（而文件格式 / 列表投影搬走了）
//!
//! | 能力 | 宿主才知道的原因 |
//! |---|---|
//! | `skills_dir()` / `skill_dirs()` | 写目录与出厂目录来自 `[agent]` 配置（宿主的配置类型） |
//! | `persist_enabled()` | 启停要持久化 `disabled_skills` + 全局策略 + 逐人格重算 |
//! | `attach_prompt_pipeline()` | 通用提示词/名单控制接口挂在宿主 `Agent` 上 |
//! | `contributed_skills()` | 外部模块贡献的技能从模块运行时读，只有宿主摸得到 |
//! | `emit()` | 面板事件出口（team 标注 / 事件总线 / 进程汇聚点） |
//!
//! 反过来：**SKILL.md 的 frontmatter 长什么样、目录名校验、列表投影、
//! `.sources.json`、git 子进程**——全在模块里。那些才是能力本体。

use std::sync::Arc;

use agent_module_management::protocol::BackendEvent;
use agent_module_skills::commands::SkillsCommandHost;

use crate::agent::registry::AgentRegistry;
use crate::agent::Agent;

/// 宿主适配器：把宿主接缝接到执行该命令的 `Agent` 上。
///
/// `registry` 是**弱引用**（同 `Agent` 对 `AgentManager` 的做法）：`Agent`
/// 强持有它、它弱持有兄弟人格的查询面，不成环。启停的逐人格重算靠它。
pub struct AgentSkillsCommandHost {
    origin: Arc<Agent>,
    registry: Option<Arc<dyn AgentRegistry>>,
}

impl AgentSkillsCommandHost {
    pub fn new(origin: Arc<Agent>) -> Self {
        let registry = origin.registry();
        Self { origin, registry }
    }
}

impl SkillsCommandHost for AgentSkillsCommandHost {
    fn skills_dir(&self) -> String {
        self.origin
            .model
            .config
            .try_read()
            .map(|c| c.skills_dir.clone())
            .unwrap_or_default()
    }
    fn skill_dirs(&self) -> Vec<String> {
        self.origin
            .model
            .config
            .try_read()
            .map(|c| c.skills_dirs.clone())
            .unwrap_or_default()
    }
    fn persist_enabled(
        &self,
        name: String,
        enabled: bool,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let origin = self.origin.clone();
        let registry = self.registry.clone();
        Box::pin(async move {
            let snapshot = {
                let mut config = origin.model.config.write().await;
                config.disabled_skills.retain(|n| n != &name);
                if !enabled {
                    config.disabled_skills.push(name.clone());
                }
                config.clone()
            };
            origin.persist_config(&snapshot).await;
            if let Some(policy) = origin.global_policy() {
                policy.set_skill_enabled(&name, enabled);
            }
            if let Some(registry) = registry {
                for running in registry.all() {
                    running.agent.apply_capabilities(&running.profile).await;
                }
            }
        })
    }
    fn attach_prompt_pipeline(
        &self,
        refresher: echo_defs::prompt::SharedPromptRefresher,
        controller: Arc<dyn echo_defs::prompt::NamedCapabilityController>,
    ) {
        self.origin.attach_prompt_pipeline(refresher, controller);
    }
    fn emit(&self, event: BackendEvent) {
        self.origin.emit(event);
    }
    fn contributed_skills(&self) -> Vec<(String, Vec<agent_module_skills::Skill>)> {
        // 走根作用域而不是 `self`：技能贡献来自**进程级**模块（qq / subagent
        // / prodoc），而本适配器是 per-persona 的——每个人格的技能表都要看到
        // 同一份贡献。根作用域的 `Ctx` 沿父链找服务，人格作用域只是它的子。
        //
        // 服务缺席是常态而不是错误：没配 `modules.toml` 的部署根本没有外部
        // 模块，此时技能表只来自文件目录（原行为）。
        self.origin
            .module_host()
            .root_scope()
            .and_then(|scope| {
                scope
                    .ctx()
                    .service(&agent_module_skills::host_keys::SKILL_CONTRIBUTION_SOURCE)
            })
            .map(|source| source.contributed_skills())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 目录与表句柄都直接来自 agent（同一份，不是副本）。
    #[tokio::test]
    async fn host_exposes_the_persona_registry_and_directory() {
        let agent = Arc::new(crate::agent::Agent::new(
            Arc::new(crate::agent::tests::MockProvider {
                calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                reply: String::new(),
            }),
            crate::config::AgentConfig::default(),
            crate::SkillRegistry::new(),
            crate::tool::ToolRegistry::new(),
            Arc::new(echo_defs::module_instance::InstanceRegistry::new()),
        ));
        let expected_dir = agent.model.config.try_read().unwrap().skills_dir.clone();
        let host = AgentSkillsCommandHost::new(agent.clone());
        assert_eq!(host.skills_dir(), expected_dir);
        assert_eq!(
            host.skill_dirs(),
            agent.model.config.try_read().unwrap().skills_dirs
        );
    }

}

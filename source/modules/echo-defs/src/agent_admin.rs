//! 人格（Agent）管理端口 —— 「让 agent 管理 agent」所用的定义层接缝。
//!
//! 谁在用：
//! - 内置工具 `manage_agents`（`agent-module-tools`）只认这一层的词汇
//!   （list / create / update / delete）；
//! - 实现在宿主：`agent-module-loop::agent_admin::AgentAdminHandle`，由组合根
//!   经 `ToolsHostCtx::agent_admin` 注入；未接线时该工具不注册。
//!
//! 为什么单独一层：工具实现（模块层）与 `AgentManager`（宿主）互不依赖，与
//! [`crate::session_query`] 同一模式。
//!
//! **护栏不在这一层**：定义层只放数据形状与接口。权限上限（新智能体不得
//! 超过调用者）由实现方判定——那要读 `TeamMember` 与模块 id 归一规则，
//! 是宿主的词汇。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// 一个人格的可读摘要（`list` 的条目，也是 create / update 的回执）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 配置态（`teams.<id>.enabled`）。
    pub enabled: bool,
    /// 运行态：是否有一个活着的实例。
    pub running: bool,
    /// 模型供应商引用（`None` = 跟随全局默认）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_profile: Option<String>,
    /// 作为系统提示词正文引用的技能名。
    #[serde(default)]
    pub system_skills: Vec<String>,
    /// 系统提示词字数（列表里不塞正文——那只会白占上下文）。
    #[serde(default)]
    pub system_prompt_chars: usize,
    /// 能力白名单（空 = 不限制）与黑名单。与配置同义。
    #[serde(default)]
    pub enabled_modules: Vec<String>,
    #[serde(default)]
    pub enabled_tools: Vec<String>,
    #[serde(default)]
    pub enabled_skills: Vec<String>,
    #[serde(default)]
    pub disabled_tools: Vec<String>,
    #[serde(default)]
    pub disabled_skills: Vec<String>,
}

/// 创建 / 修改一个人格的字段补丁。
///
/// 每个字段 `None` = 「这次没给」：
/// - 创建：继承调用者的同名字段（`name` 例外，缺省 = id）；
/// - 修改：保持目标智能体的原值。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentDraft {
    pub name: Option<String>,
    pub description: Option<String>,
    pub system_prompt: Option<String>,
    pub system_skills: Option<Vec<String>>,
    pub enabled_modules: Option<Vec<String>>,
    pub enabled_tools: Option<Vec<String>>,
    pub enabled_skills: Option<Vec<String>>,
    pub disabled_tools: Option<Vec<String>>,
    pub disabled_skills: Option<Vec<String>>,
}

/// 人格管理面（宿主实现，工具消费）。
///
/// `caller` 是**发起调用的人格 id**，由宿主执行链（`ToolContext.team_id`）传入，
/// 绝不从工具参数里读——参数是模型可控面。
#[async_trait]
pub trait AgentAdmin: Send + Sync {
    /// 列出全部人格（含已禁用的）。实现方按 id 排序。
    fn list(&self) -> Result<Vec<AgentSummary>, String>;

    /// 新建一个人格（`id` 必须尚不存在）。`kickoff` 非空 = 建完立刻向它的默认
    /// 本地会话投一条消息（后台执行，回复落在它自己的会话里）。
    async fn create(
        &self,
        caller: &str,
        id: &str,
        draft: &AgentDraft,
        kickoff: Option<&str>,
    ) -> Result<AgentSummary, String>;

    /// 修改一个已有的人格（`draft` 里 `None` 的字段保持原值）。
    async fn update(
        &self,
        caller: &str,
        id: &str,
        draft: &AgentDraft,
    ) -> Result<AgentSummary, String>;

    /// 删除一个人格。
    async fn delete(&self, caller: &str, id: &str) -> Result<(), String>;
}

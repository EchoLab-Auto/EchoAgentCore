//! `manage_agents` 工具：让模型查看 / 新建 / 修改 / 删除本机的智能体（人格）。
//!
//! 语义与护栏全在宿主端口 [`AgentAdmin`] 后面（权限上限、不能动自己、数量上限…），
//! 这里只做参数解析与把结果文本交给模型。
//!
//! 调用者身份取自 [`ToolContext::team_id`]（执行链注入，**不是**工具参数）：
//! 无人格归属的调用（核心服务代理 / 远程调用）直接拒绝。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{Tool, ToolError, ToolResult};
use echo_defs::agent_admin::{AgentAdmin, AgentDraft, AgentSummary};
use echo_defs::tool::ToolContext;

/// `manage_agents` 工具本体。
pub struct ManageAgentsTool {
    admin: Arc<dyn AgentAdmin>,
}

impl ManageAgentsTool {
    pub fn new(admin: Arc<dyn AgentAdmin>) -> Self {
        Self { admin }
    }
}

#[async_trait]
impl Tool for ManageAgentsTool {
    fn name(&self) -> &str {
        "manage_agents"
    }

    fn description(&self) -> &str {
        "查看 / 新建 / 修改 / 删除本机的智能体（人格）。\n\
         action=list：列出全部智能体（含调用者自己的 id、能力名单与运行状态），返回 JSON。\n\
         action=create：新建智能体，id 必填（字母、数字、-、_）；system_prompt / system_skills 与能力名单可选，\
         **没写的字段继承调用者自己**；name 缺省 = id；建完即启用。可带 kickoff（建完立刻发给它的第一条消息，异步）。\n\
         action=update：修改已有智能体，id 必填；只改给出的字段，没给的保持原值。\n\
         action=delete：删除智能体，id 必填。\n\
         能力名单（与配置同义；空数组 = 不限制 / 全部可用）：enabled_modules 模块白名单\
         （如 echo-agent.tools.builtin、echo-agent.skills.dir、echo-agent.shell、echo-agent.workspace、echo-agent.subagent）、\
         enabled_tools / enabled_skills 白名单、disabled_tools / disabled_skills 黑名单（在白名单之后剔除）。\n\
         护栏：新智能体的权限不能超过调用者自己（名单只能更紧，模型供应商必须一致，\
         system_skills 只能用调用者可见的技能）；不能修改或删除权限高于自己的智能体；不能改或删自己；\
         智能体总数上限 32；不能删除最后一个。每次变更写日志并在面板留一条提示。"
    }

    fn parameters(&self) -> Value {
        let string_list = |desc: &str| {
            json!({
                "type": "array",
                "items": {"type": "string"},
                "description": desc
            })
        };
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "create", "update", "delete"],
                    "description": "操作类型"
                },
                "id": {
                    "type": "string",
                    "description": "目标智能体 id（create 时是新 id，只允许字母、数字、-、_）；update / delete 必填"
                },
                "name": {"type": "string", "description": "显示名（create 缺省 = id）"},
                "description": {"type": "string", "description": "一句话说明"},
                "system_prompt": {"type": "string", "description": "系统提示词"},
                "system_skills": string_list("系统提示词取自哪些技能（非空时优先于 system_prompt）"),
                "enabled_modules": string_list("模块白名单；空数组 = 不限制"),
                "enabled_tools": string_list("工具白名单；空数组 = 不限制"),
                "enabled_skills": string_list("技能白名单；空数组 = 不限制"),
                "disabled_tools": string_list("工具黑名单（在白名单之后剔除）"),
                "disabled_skills": string_list("技能黑名单"),
                "kickoff": {
                    "type": "string",
                    "description": "仅 create：创建后立刻发给新智能体默认本地会话的第一条消息（后台执行）"
                }
            },
            "required": ["action"]
        })
    }

    async fn execute(&self, _arguments: Value) -> Result<String, ToolError> {
        Err(ToolError::Execution(
            "manage_agents 需要人格上下文（不能在无归属的调用里使用）".into(),
        ))
    }

    async fn execute_in(
        &self,
        cx: &ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        let caller = cx
            .team_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                ToolError::Execution("manage_agents 需要人格上下文（当前调用没有归属人格）".into())
            })?;
        let action = match arguments.get("action").and_then(Value::as_str) {
            Some(action) => action,
            None => {
                return Err(ToolError::InvalidArguments(
                    "缺少 action（list / create / update / delete）".into(),
                ))
            }
        };
        match action {
            "list" => {
                let agents = self.admin.list().map_err(ToolError::Execution)?;
                let payload = json!({ "you": caller, "agents": agents });
                Ok(ToolResult::text(payload.to_string()))
            }
            "create" => {
                let id = required_id(&arguments, action)?;
                let draft = draft_of(&arguments)?;
                let kickoff = optional_text(&arguments, "kickoff")?;
                let summary = self
                    .admin
                    .create(caller, &id, &draft, kickoff.as_deref())
                    .await
                    .map_err(ToolError::Execution)?;
                Ok(ToolResult::text(summary_text(&summary)?))
            }
            "update" => {
                let id = required_id(&arguments, action)?;
                let draft = draft_of(&arguments)?;
                let summary = self
                    .admin
                    .update(caller, &id, &draft)
                    .await
                    .map_err(ToolError::Execution)?;
                Ok(ToolResult::text(summary_text(&summary)?))
            }
            "delete" => {
                let id = required_id(&arguments, action)?;
                self.admin
                    .delete(caller, &id)
                    .await
                    .map_err(ToolError::Execution)?;
                Ok(ToolResult::text(format!("已删除智能体 {id}")))
            }
            other => Err(ToolError::InvalidArguments(format!(
                "未知 action「{other}」；可选 list / create / update / delete"
            ))),
        }
    }
}

fn required_id(arguments: &Value, action: &str) -> Result<String, ToolError> {
    match arguments.get("id").and_then(Value::as_str).map(str::trim) {
        Some(id) if !id.is_empty() => Ok(id.to_string()),
        _ => Err(ToolError::InvalidArguments(format!(
            "action={action} 需要非空的 id"
        ))),
    }
}

fn optional_text(arguments: &Value, key: &str) -> Result<Option<String>, ToolError> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(ToolError::InvalidArguments(format!(
            "{key} 必须是字符串（收到 {other}）"
        ))),
    }
}

/// 把工具参数里的字段读成 [`AgentDraft`]（未知字段忽略：action / id / kickoff 不在这里）。
fn draft_of(arguments: &Value) -> Result<AgentDraft, ToolError> {
    serde_json::from_value(arguments.clone())
        .map_err(|e| ToolError::InvalidArguments(format!("字段类型无效：{e}")))
}

fn summary_text(summary: &AgentSummary) -> Result<String, ToolError> {
    serde_json::to_string(summary).map_err(|e| ToolError::Execution(format!("序列化失败：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeAdmin {
        calls: Mutex<Vec<String>>,
        last_draft: Mutex<Option<AgentDraft>>,
        last_kickoff: Mutex<Option<String>>,
    }

    fn summary(id: &str) -> AgentSummary {
        AgentSummary {
            id: id.to_string(),
            name: id.to_string(),
            description: String::new(),
            enabled: true,
            running: true,
            api_profile: None,
            system_skills: Vec::new(),
            system_prompt_chars: 0,
            enabled_modules: Vec::new(),
            enabled_tools: Vec::new(),
            enabled_skills: Vec::new(),
            disabled_tools: Vec::new(),
            disabled_skills: Vec::new(),
        }
    }

    #[async_trait]
    impl AgentAdmin for FakeAdmin {
        fn list(&self) -> Result<Vec<AgentSummary>, String> {
            self.calls.lock().unwrap().push("list".into());
            Ok(vec![summary("alice")])
        }

        async fn create(
            &self,
            caller: &str,
            id: &str,
            draft: &AgentDraft,
            kickoff: Option<&str>,
        ) -> Result<AgentSummary, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("create:{caller}:{id}"));
            *self.last_draft.lock().unwrap() = Some(draft.clone());
            *self.last_kickoff.lock().unwrap() = kickoff.map(str::to_string);
            Ok(summary(id))
        }

        async fn update(
            &self,
            caller: &str,
            id: &str,
            draft: &AgentDraft,
        ) -> Result<AgentSummary, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("update:{caller}:{id}"));
            *self.last_draft.lock().unwrap() = Some(draft.clone());
            Ok(summary(id))
        }

        async fn delete(&self, caller: &str, id: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("delete:{caller}:{id}"));
            Ok(())
        }
    }

    fn tool_with(admin: Arc<FakeAdmin>) -> ManageAgentsTool {
        ManageAgentsTool::new(admin)
    }

    fn cx(team: Option<&str>) -> ToolContext {
        ToolContext {
            session_id: "s1".into(),
            team_id: team.map(str::to_string),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn list_reports_caller_and_agents() {
        let admin = Arc::new(FakeAdmin::default());
        let tool = tool_with(admin.clone());
        let out = tool
            .execute_in(&cx(Some("alice")), json!({"action": "list"}))
            .await
            .unwrap();
        assert!(out.text.contains("\"you\":\"alice\""), "{}", out.text);
        assert!(out.text.contains("\"id\":\"alice\""), "{}", out.text);
        assert_eq!(*admin.calls.lock().unwrap(), vec!["list".to_string()]);
    }

    #[tokio::test]
    async fn create_uses_context_caller_not_an_argument() {
        let admin = Arc::new(FakeAdmin::default());
        let tool = tool_with(admin.clone());
        // 模型塞一个 caller / team_id 参数：必须被忽略（身份只来自执行上下文）
        let out = tool
            .execute_in(
                &cx(Some("alice")),
                json!({
                    "action": "create",
                    "id": "helper",
                    "name": "Helper",
                    "enabled_tools": ["read_file"],
                    "kickoff": "先介绍一下你自己",
                    "caller": "mallory",
                    "team_id": "mallory"
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            *admin.calls.lock().unwrap(),
            vec!["create:alice:helper".to_string()]
        );
        let draft = admin.last_draft.lock().unwrap().clone().unwrap();
        assert_eq!(draft.name.as_deref(), Some("Helper"));
        assert_eq!(
            draft.enabled_tools.as_deref(),
            Some(&["read_file".to_string()][..])
        );
        assert_eq!(
            admin.last_kickoff.lock().unwrap().as_deref(),
            Some("先介绍一下你自己")
        );
        assert!(out.text.contains("\"id\":\"helper\""), "{}", out.text);
    }

    #[tokio::test]
    async fn without_persona_context_is_rejected() {
        let admin = Arc::new(FakeAdmin::default());
        let tool = tool_with(admin.clone());
        let err = tool
            .execute_in(&cx(None), json!({"action": "list"}))
            .await
            .expect_err("无人格上下文必须拒绝");
        assert!(matches!(err, ToolError::Execution(_)), "{err}");
        // 直接 execute（无上下文入口）同样拒绝
        let err = tool.execute(json!({"action": "list"})).await.expect_err("拒绝");
        assert!(matches!(err, ToolError::Execution(_)), "{err}");
        assert!(admin.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unknown_action_and_missing_id_are_invalid_arguments() {
        let admin = Arc::new(FakeAdmin::default());
        let tool = tool_with(admin.clone());
        let err = tool
            .execute_in(&cx(Some("alice")), json!({"action": "destroy"}))
            .await
            .expect_err("未知 action");
        assert!(matches!(err, ToolError::InvalidArguments(_)), "{err}");
        for action in ["create", "update", "delete"] {
            let err = tool
                .execute_in(&cx(Some("alice")), json!({"action": action}))
                .await
                .expect_err("缺 id");
            assert!(matches!(err, ToolError::InvalidArguments(_)), "{action}: {err}");
        }
        assert!(admin.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn wrong_field_type_is_invalid_arguments() {
        let admin = Arc::new(FakeAdmin::default());
        let tool = tool_with(admin.clone());
        let err = tool
            .execute_in(
                &cx(Some("alice")),
                json!({"action": "update", "id": "x", "enabled_tools": "bash"}),
            )
            .await
            .expect_err("类型不对");
        assert!(matches!(err, ToolError::InvalidArguments(_)), "{err}");
        assert!(admin.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn update_and_delete_forward_caller_and_id() {
        let admin = Arc::new(FakeAdmin::default());
        let tool = tool_with(admin.clone());
        tool.execute_in(
            &cx(Some("alice")),
            json!({"action": "update", "id": "bob", "description": "新描述"}),
        )
        .await
        .unwrap();
        tool.execute_in(&cx(Some("alice")), json!({"action": "delete", "id": "bob"}))
            .await
            .unwrap();
        assert_eq!(
            *admin.calls.lock().unwrap(),
            vec![
                "update:alice:bob".to_string(),
                "delete:alice:bob".to_string()
            ]
        );
        let draft = admin.last_draft.lock().unwrap().clone().unwrap();
        assert_eq!(draft.description.as_deref(), Some("新描述"));
    }
}

//! Agent-facing, read-only session context and execution-audit tools.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{Tool, ToolError, ToolResult};
use echo_defs::session_query::{SessionQuery, SessionQueryView};
use echo_defs::tool::ToolContext;

const MAX_LIMIT: usize = 200;

fn limit(arguments: &Value) -> usize {
    arguments
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(50)
        .clamp(1, MAX_LIMIT)
}

pub struct ListSessionsTool {
    query: Arc<dyn SessionQuery>,
}

impl ListSessionsTool {
    pub fn new(query: Arc<dyn SessionQuery>) -> Self {
        Self { query }
    }
}

#[async_trait]
impl Tool for ListSessionsTool {
    fn name(&self) -> &str {
        "list_sessions"
    }
    fn description(&self) -> &str {
        "列出当前人格的历史会话及最近消息。只读；结果按最近活跃排序，支持 limit（默认50，最大200）。"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"limit":{"type":"integer","minimum":1,"maximum":MAX_LIMIT}}})
    }
    async fn execute(&self, _arguments: Value) -> Result<String, ToolError> {
        Err(ToolError::Execution("list_sessions 需要会话上下文".into()))
    }
    async fn execute_in(
        &self,
        cx: &ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        let value = self
            .query
            .list_sessions(cx.team_id.as_deref(), limit(&arguments))
            .map_err(ToolError::Execution)?;
        Ok(ToolResult::text(value.to_string()))
    }
}

pub struct ReadSessionTool {
    query: Arc<dyn SessionQuery>,
}

impl ReadSessionTool {
    pub fn new(query: Arc<dyn SessionQuery>) -> Self {
        Self { query }
    }
}

#[async_trait]
impl Tool for ReadSessionTool {
    fn name(&self) -> &str {
        "read_session"
    }
    fn description(&self) -> &str {
        "只读查看历史会话。view=model 返回已裁剪会话历史（非在途请求）；view=audit 返回消息、工具调用/耗时及模型步骤/token/耗时。默认当前会话；limit 默认50、最大200；工具结果正文默认不返回，需 include_tool_results=true；查询类结果不展开，总返回约限 4096 tokens。"
    }
    fn parameters(&self) -> Value {
        json!({
            "type":"object",
            "properties":{
                "session_id":{"type":"string","description":"目标会话；缺省为当前会话"},
                "view":{"type":"string","enum":["model","audit"],"default":"audit"},
                "limit":{"type":"integer","minimum":1,"maximum":MAX_LIMIT},
                "include_tool_results":{"type":"boolean","default":false}
            }
        })
    }
    async fn execute(&self, _arguments: Value) -> Result<String, ToolError> {
        Err(ToolError::Execution("read_session 需要会话上下文".into()))
    }
    async fn execute_in(
        &self,
        cx: &ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        let session_id = arguments
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .unwrap_or(&cx.session_id);
        if session_id.is_empty() {
            return Err(ToolError::InvalidArguments(
                "缺少 session_id，且调用上下文没有当前会话".into(),
            ));
        }
        let view = match arguments
            .get("view")
            .and_then(Value::as_str)
            .unwrap_or("audit")
        {
            "model" => SessionQueryView::Model,
            "audit" => SessionQueryView::Audit,
            other => {
                return Err(ToolError::InvalidArguments(format!(
                    "未知 view: {other}；仅支持 model / audit"
                )))
            }
        };
        let include_tool_results = arguments
            .get("include_tool_results")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let value = self
            .query
            .read_session(
                cx.team_id.as_deref(),
                session_id,
                view,
                limit(&arguments),
                include_tool_results,
            )
            .map_err(ToolError::Execution)?;
        Ok(ToolResult::text(value.to_string()))
    }
}

/// Result refs are issued only for a logged, already redacted result.
pub struct ReadToolResult {
    query: Arc<dyn SessionQuery>,
}

impl ReadToolResult {
    pub fn new(query: Arc<dyn SessionQuery>) -> Self {
        Self { query }
    }
}

#[async_trait]
impl Tool for ReadToolResult {
    fn name(&self) -> &str {
        "read_tool_result"
    }
    fn description(&self) -> &str {
        "按折叠结果的 ref 读取当前会话中的脱敏原文。offset/limit 按字符，默认 2000，最多 8000；按 next_offset 续读。历史被清理或替换后引用可能失效。"
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "ref":{"type":"string","minLength":1,"maxLength":64},
            "offset":{"type":"integer","minimum":0},
            "limit":{"type":"integer","minimum":1,"maximum":8000}
        },"required":["ref"],"additionalProperties":false})
    }
    async fn execute(&self, _: Value) -> Result<String, ToolError> {
        Err(ToolError::Execution(
            "read_tool_result 需要会话上下文".into(),
        ))
    }
    async fn execute_in(&self, cx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        if cx.peer.is_some() || cx.session_id.is_empty() || cx.is_cancelled() {
            return Err(ToolError::Execution("结果不可用或已失效".into()));
        }
        let invalid =
            || ToolError::InvalidArguments("只允许 ref、非负 offset 和 1..=8000 的 limit".into());
        if args
            .as_object()
            .ok_or_else(invalid)?
            .keys()
            .any(|k| !matches!(k.as_str(), "ref" | "offset" | "limit"))
        {
            return Err(invalid());
        }
        let reference = args["ref"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .ok_or_else(invalid)?;
        let number = |field: &str, default: usize| match args.get(field) {
            None => Ok(default),
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(invalid),
        };
        let limit = number("limit", 2000)?;
        if !(1..=8000).contains(&limit) {
            return Err(invalid());
        }
        let page = self
            .query
            .read_tool_result(
                cx.team_id.as_deref(),
                &cx.session_id,
                reference,
                number("offset", 0)?,
                limit,
            )
            .map_err(ToolError::Execution)?;
        Ok(ToolResult::text(page.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeQuery {
        last_team: Mutex<Option<String>>,
        last_limit: Mutex<usize>,
    }
    impl SessionQuery for FakeQuery {
        fn list_sessions(&self, team_id: Option<&str>, limit: usize) -> Result<Value, String> {
            *self.last_team.lock().unwrap() = team_id.map(str::to_string);
            *self.last_limit.lock().unwrap() = limit;
            Ok(json!({"sessions":[]}))
        }
        fn read_session(
            &self,
            team_id: Option<&str>,
            session_id: &str,
            view: SessionQueryView,
            limit: usize,
            _include: bool,
        ) -> Result<Value, String> {
            *self.last_team.lock().unwrap() = team_id.map(str::to_string);
            *self.last_limit.lock().unwrap() = limit;
            Ok(json!({"session_id":session_id,"view":format!("{view:?}")}))
        }
    }

    #[tokio::test]
    async fn result_lookup_requires_local_session_and_valid_page() {
        let tool = ReadToolResult::new(Arc::new(FakeQuery::default()));
        let mut cx = ToolContext {
            session_id: "s".into(),
            ..Default::default()
        };
        for args in [
            json!({"ref":"r","session_id":"other"}),
            json!({"ref":"r","limit":0}),
            json!({"ref":"r","offset":-1}),
        ] {
            assert!(matches!(
                tool.execute_in(&cx, args).await,
                Err(ToolError::InvalidArguments(_))
            ));
        }
        cx.peer = Some("remote".into());
        assert!(tool
            .execute_in(&cx, json!({"ref":"r"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("失效"));
    }

    #[tokio::test]
    async fn tools_use_calling_persona_and_current_session_by_default() {
        let query = Arc::new(FakeQuery::default());
        let tool = ReadSessionTool::new(query.clone());
        let cx = ToolContext {
            session_id: "s1".into(),
            team_id: Some("alice".into()),
            ..Default::default()
        };
        let result = tool.execute_in(&cx, json!({"limit":500})).await.unwrap();
        assert!(result.text.contains("s1"));
        assert_eq!(query.last_team.lock().unwrap().as_deref(), Some("alice"));
        assert_eq!(*query.last_limit.lock().unwrap(), MAX_LIMIT);
    }

    #[tokio::test]
    async fn list_is_read_only_and_scoped_to_the_calling_persona() {
        let query = Arc::new(FakeQuery::default());
        let tool = ListSessionsTool::new(query.clone());
        let cx = ToolContext {
            team_id: Some("bob".into()),
            ..Default::default()
        };
        tool.execute_in(&cx, json!({})).await.unwrap();
        assert_eq!(query.last_team.lock().unwrap().as_deref(), Some("bob"));
    }
}

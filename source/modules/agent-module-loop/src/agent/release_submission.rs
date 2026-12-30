//! 只从管理泵的凭证分支进入，普通聊天和智能体 kickoff 没有写配置的能力。
use super::{Agent, BackendCommand, BackendEvent};
use crate::session::SessionKey;
use std::{collections::BTreeMap, sync::Arc};

const INVALID: &str = "发布令牌未保存：请在本地会话中确认提交单个 GitHub 令牌";

fn local_session(sid: &str) -> bool {
    SessionKey::parse(sid).is_some_and(|key| {
        key.is_local()
            && key.to_session_id() == sid
            && key.user_id == "local_user"
            && matches!(key.scope.as_str(), "workspace" | "tui")
    })
}

impl Agent {
    pub(crate) async fn submit_release_secret(
        self: &Arc<Self>,
        values: &BTreeMap<String, String>,
    ) -> Result<(), &'static str> {
        let field = |name: &str| values.get(name).map(String::as_str).ok_or(INVALID);
        let team = field("team_id")?;
        let sid = field("session_id")?;
        let input = field("content")?;
        if values.len() != 3
            || !local_session(sid)
            || team.is_empty()
            || team.starts_with("node://")
            || input.len() > 16384
            || input.contains("【已隐藏:")
        {
            return Err(INVALID);
        }
        let agent = self
            .registry()
            .and_then(|r| r.resolve(team))
            .ok_or(INVALID)?;
        if agent.team_id().as_deref() != Some(team) || agent.redactor().is_none() {
            return Err(INVALID);
        }
        let secrets = &agent.instrumentation.release_secrets;
        let masked = secrets.stage(sid, input).ok_or(INVALID)?;
        let (_, tail) = masked
            .split_once("【已隐藏:github-release:")
            .ok_or(INVALID)?;
        let (id, _) = tail.split_once('】').ok_or(INVALID)?;
        let result = secrets.configure(sid, id);
        let status = match result {
            Ok(()) => "GitHub 发布令牌已写入本机配置，未验证远端权限",
            Err(reason) => reason,
        };
        agent.emit(BackendEvent::Notice {
            team_id: Some(team.into()),
            session_id: Some(sid.into()),
            ok: result.is_ok(),
            message: status.into(),
        });
        // 只投递已消费的占位符。凭证命令返回时不等待模型，也不将输入带入后台任务。
        let command = BackendCommand::SendMessage {
            session_id: sid.into(),
            team_id: Some(team.into()),
            content: format!("{masked}\n（{status}）"),
            images: vec![],
            files: vec![],
        };
        tokio::spawn(async move {
            agent.apply_command(command).await;
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn release_submission_only_accepts_canonical_local_sessions() {
        use super::local_session;
        assert!(local_session("local:tui::local_user"));
        assert!(local_session("local:workspace:demo:local_user"));
        for s in [
            "bad",
            "user_1",
            "node://remote/local:tui::local_user",
            "qq:group:1:local_user",
            "local:tui::other",
        ] {
            assert!(!local_session(s));
        }
    }
}

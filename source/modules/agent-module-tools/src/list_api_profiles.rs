//! `list_api_profiles` 工具：列出可用的模型供应商（API profiles）。
//!
//! 面向模型：委派子代理（`spawn_subagent` 的 `profile` 参数）或需要了解
//! "有哪些模型可用"时先查这里——返回名称 / 服务商 / 模型 / 端点 / 密钥
//! 就绪状态；模型选择规范见 `model-profiles` 技能。
//!
//! 数据源：共享 `ConfigStore`（core.toml 的 `[agent]`——全局供应商池与管理面
//! 顶层默认的持久化事实源；见 [`agent_module_provider_llm::api_pool`] 模块文档）。输出**绝不含
//! 明文密钥**，仅布尔"是否已配置"。

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{Tool, ToolError};
use echo_defs::api_profile::{parse_pool, parse_ref, PoolSnapshot};

pub struct ListApiProfilesTool {
    store: echo_config::ConfigStore,
}

impl ListApiProfilesTool {
    pub fn new(store: echo_config::ConfigStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for ListApiProfilesTool {
    fn name(&self) -> &str {
        "list_api_profiles"
    }

    fn description(&self) -> &str {
        "列出可用的模型供应商：名称 / 服务商 / 当前模型 / 可用模型清单 / 端点 / API Key 就绪状态。\
         用于为 spawn_subagent 的 `profile` 参数挑选目标（可写 `供应商:模型` 临时指定模型；\
         模型选择规范见 model-profiles 技能）。无参数。"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(&self, _arguments: Value) -> Result<String, ToolError> {
        // 解析器在定义层（吃已解析的文档），读文件是本地的事——
        // 于是"读配置并投影给模型"不需要认识 provider 模块（S12）。
        let snapshot = if self.store.path().exists() {
            let document = self
                .store
                .read()
                .map_err(|e| ToolError::Execution(format!("读取配置失败: {e}")))?;
            parse_pool(&toml::Value::Table(document)).map_err(ToolError::Execution)?
        } else {
            PoolSnapshot::default()
        };
        Ok(render(&snapshot))
    }
}

/// 空值显示为「（继承默认）」——profile 的空字段在解析时回退上一级配置。
fn dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "（继承默认）"
    } else {
        value
    }
}

fn render(snapshot: &PoolSnapshot) -> String {
    let mut out = String::new();
    if snapshot.profiles.is_empty() {
        out.push_str("当前未配置任何供应商（供应商池为空）——可在 Panel「API 设置」添加。\n");
    } else {
        out.push_str(&format!(
            "可用供应商（共 {} 个；每个供应商下可换模型）：\n",
            snapshot.profiles.len()
        ));
        let (active_name, active_model) = parse_ref(&snapshot.active_api);
        for (i, p) in snapshot.profiles.iter().enumerate() {
            // 全局激活按**供应商**判（`active_api` 可能带 `:模型` 段）。
            let active = if !active_name.is_empty() && active_name == p.name {
                "（全局激活）"
            } else {
                ""
            };
            out.push_str(&format!(
                "{}. {}{} — provider={}, 当前模型={}, 可用模型 {} 个；API Key {}；端点 {}\n",
                i + 1,
                p.name,
                active,
                dash(&p.provider),
                dash(&p.model),
                p.models.len(),
                if p.api_key.trim().is_empty() {
                    "⚠ 未配置"
                } else {
                    "✓ 已配置"
                },
                dash(&p.base_url),
            ));
            // 清单只在**不为空**时展开：几十个模型的供应商全列出来会把工具
            // 输出撑成一张长表，而模型只在委派时需要挑（挑的时候按名字填就行）。
            if !p.models.is_empty() {
                let listed: Vec<&str> = p.models.iter().map(|m| m.as_str()).take(12).collect();
                out.push_str(&format!("     模型：{}", listed.join(", ")));
                if p.models.len() > listed.len() {
                    out.push_str(&format!(" …（另有 {} 个）", p.models.len() - listed.len()));
                }
                out.push('\n');
            }
        }
        // 全局激活若指定到了模型级，把这条**隐藏的第二段**说出来——否则用户
        // 会以为"我的 model 配置没生效"。
        if let Some(model) = active_model.filter(|m| !m.is_empty()) {
            out.push_str(&format!("全局激活指定到模型级：{active_name}:{model}\n"));
        }
    }
    out.push_str(&format!(
        "\n顶层默认（未选供应商时生效）：provider={}, model={}, API Key {}\n",
        dash(&snapshot.default_provider),
        dash(&snapshot.default_model),
        if snapshot.default_key_set {
            "✓ 已配置"
        } else {
            "⚠ 未配置"
        },
    ));
    out.push_str(
        "用法：spawn_subagent 的 `profile` 参数可填上面任一**供应商名**；\
         想让该子任务用别的模型就写成 `供应商:模型`（如 `kimi:k3`），不改变主 agent；\
         不填 = 继承当前 agent 模型。模型选择规范见 model-profiles 技能。\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(content: &str) -> String {
        let path = std::env::temp_dir().join(format!(
            "echo-list-profiles-{}-{}.toml",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, content).unwrap();
        let tool = ListApiProfilesTool::new(echo_config::ConfigStore::new(path.clone()));
        let result = tool.execute(json!({})).await.expect("execute");
        let _ = std::fs::remove_file(&path);
        result
    }

    #[tokio::test]
    async fn lists_profiles_flags_and_defaults_without_secrets() {
        let out = run(
            "[agent]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\napi_key = \"sk-top-secret\"\nactive_api = \"deepseek\"\n\n\
             [[agent.api_profiles]]\nname = \"deepseek\"\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\napi_key = \"sk-a-secret\"\n\n\
             [[agent.api_profiles]]\nname = \"kimi\"\nprovider = \"kimi\"\nmodel = \"k3\"\nbase_url = \"https://api.kimi.com/coding\"\n",
        )
        .await;
        assert!(out.contains("共 2 个"), "{out}");
        assert!(out.contains("deepseek（全局激活）"), "{out}");
        assert!(out.contains("kimi"), "{out}");
        assert!(out.contains("当前模型=k3"), "{out}");
        assert!(out.contains("https://api.kimi.com/coding"), "{out}");
        // kimi 未配 key → 告警
        assert!(out.contains("⚠ 未配置"), "{out}");
        assert!(out.contains("顶层默认"), "{out}");
        assert!(out.contains("spawn_subagent"), "{out}");
        // 绝不回显密钥
        assert!(!out.contains("sk-top-secret"), "{out}");
        assert!(!out.contains("sk-a-secret"), "{out}");
    }

    #[tokio::test]
    async fn empty_pool_is_reported_with_guidance() {
        let out = run("[agent]\nprovider = \"deepseek\"\nmodel = \"deepseek-flash\"\n").await;
        assert!(out.contains("未配置任何供应商"), "{out}");
        assert!(out.contains("Panel「API 设置」"), "{out}");
    }

    /// 有清单时展开模型名（委派要挑模型的时候看得见）。
    #[tokio::test]
    async fn lists_model_names_when_known() {
        let out = run("[agent]\nprovider = \"deepseek\"\nmodel = \"m\"\n\n\
             [[agent.api_profiles]]\nname = \"kimi\"\nprovider = \"kimi\"\nmodel = \"k3\"\n\
             models = [\"k3\", \"k3-turbo\"]\n")
        .await;
        assert!(out.contains("可用模型 2 个"), "{out}");
        assert!(out.contains("模型：k3, k3-turbo"), "{out}");
    }

    /// 全局激活指定到模型级（`供应商:模型`）时，激活标记仍落在供应商上，
    /// 并且那条覆盖要**显式说出来**（否则用户以为模型配置没生效）。
    #[tokio::test]
    async fn model_level_activation_keeps_provider_flag_and_is_explained() {
        let out = run(
            "[agent]\nprovider = \"deepseek\"\nmodel = \"m\"\nactive_api = \"kimi:k3-turbo\"\n\n\
             [[agent.api_profiles]]\nname = \"kimi\"\nprovider = \"kimi\"\nmodel = \"k3\"\n",
        )
        .await;
        assert!(out.contains("kimi（全局激活）"), "{out}");
        assert!(out.contains("kimi:k3-turbo"), "{out}");
    }

    #[tokio::test]
    async fn unreadable_config_reports_error() {
        let dir = std::env::temp_dir().join(format!(
            "echo-list-profiles-bad-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("core.toml");
        std::fs::write(&path, "not = valid = toml\n").unwrap();
        let tool = ListApiProfilesTool::new(echo_config::ConfigStore::new(path));
        assert!(tool.execute(json!({})).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! EchoAgent 的进程外模块领域契约。
//!
//! `echo-fabric-arch` 只搬运 `Contribution::Custom`，不认识工具、聊天平台或
//! 模块实例。这里保存宿主侧的分类名与 DTO，把领域词汇限制在适配层。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use echo_defs::capability::{CapabilityDecl, SkillDecl, ToolDecl};
/// 统一能力分类（定义层常量，此处 re-export 供适配层消费者引用）。
pub use echo_defs::capability::CAPABILITY_KIND;
use echo_module_host::api::Contribution;

/// 独立远程工具的自定义贡献分类。
///
/// **已弃用**：新模块请发 [`CAPABILITY_KIND`]（一个贡献装全部工具与技能）。
/// 过渡期照旧解码，见 [`decls_from_custom`]。
pub use echo_defs::capability::TOOL_KIND;
/// 聊天平台实例的自定义贡献分类。
pub const INSTANCE_KIND: &str = "echo-agent.instance";
/// 外部模块贡献技能（SKILL.md 能力包）的自定义贡献分类。
///
/// **已弃用**：同 [`TOOL_KIND`]，新模块发 [`CAPABILITY_KIND`]。
pub use echo_defs::capability::SKILL_KIND;

fn default_category() -> String {
    "module".to_string()
}

/// 面向模型的工具声明；作为 `Custom.payload` 的 DTO。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolContribution {
    /// 工具名（也是 `Custom.name`）。
    /// 实例名（也是 `Custom.name`）。
    pub name: String,
    /// 给模型与人读的工具说明。
    pub description: String,
    #[serde(default)]
    /// 参数 JSON Schema。
    pub parameters: Value,
    #[serde(default = "default_category")]
    /// 工具展示分类。
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 自声明超时提示（秒）。
    pub timeout_hint_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 所属包 id（面板分组）。
    pub package: Option<String>,
    #[serde(default)]
    /// 调用成功是否直接产生平台可见回复。
    pub visible_reply: bool,
}

impl ToolContribution {
    /// 编码成框架的领域中立贡献（旧分类；新模块用
    /// [`capability_contribution`] 一次装全部能力）。
    pub fn into_custom(self) -> Contribution {
        Contribution::Custom {
            kind: TOOL_KIND.to_string(),
            name: self.name.clone(),
            payload: serde_json::to_value(self).expect("tool contribution is serializable"),
        }
    }
}

impl From<ToolDecl> for ToolContribution {
    fn from(decl: ToolDecl) -> Self {
        Self {
            name: decl.name,
            description: decl.description,
            parameters: decl.parameters,
            category: decl.category,
            timeout_hint_secs: decl.timeout_hint_secs,
            package: decl.package,
            visible_reply: decl.visible_reply,
        }
    }
}

impl From<ToolContribution> for ToolDecl {
    fn from(contribution: ToolContribution) -> Self {
        Self {
            name: contribution.name,
            description: contribution.description,
            parameters: contribution.parameters,
            category: contribution.category,
            package: contribution.package,
            timeout_hint_secs: contribution.timeout_hint_secs,
            visible_reply: contribution.visible_reply,
        }
    }
}

/// 模块实例能力位；缺省全 false，宿主按此 fail-closed。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceCapabilities {
    #[serde(default)]
    /// 支持发送文本。
    pub send_text: bool,
    #[serde(default)]
    /// 支持发送媒体。
    pub send_media: bool,
    #[serde(default)]
    /// 支持群目录查询。
    pub groups: bool,
    #[serde(default)]
    /// 支持好友目录查询。
    pub friends: bool,
    #[serde(default)]
    /// 支持门控管理。
    pub gating: bool,
    #[serde(default)]
    /// 支持登录管理。
    pub login: bool,
}

/// 模块实例声明；作为 `Custom.payload` 的 DTO。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstanceContribution {
    /// 实例名（也是 `Custom.name`）。
    pub name: String,
    /// 平台标识。
    pub platform: String,
    /// 展示名。
    pub display_name: String,
    #[serde(default)]
    /// 实例支持的能力位。
    pub capabilities: InstanceCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 配置 JSON Schema。
    pub config_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 宿主透传给 Panel 的 UI 描述符。
    pub ui: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 会话分组的显示标签。
    pub session_labels: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// 实例贡献给模型的工具声明。
    pub tools: Vec<ToolContribution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// 实例贡献给提示词的技能声明（2026-12 能力统一）。
    ///
    /// 此前实例模块能交工具、交不了技能：技能只有"模块级贡献"一条路。真实的
    /// 缺口很具体——QQ 那类模块带的操作知识（发图/撤回/群管理的踩坑）是**平台
    /// 语义**，而它只在实例里，于是那些知识只能写进模块仓的 README，进不了
    /// 模型的提示词。
    pub skills: Vec<SkillDecl>,
}

impl InstanceContribution {
    /// 编码成框架的领域中立贡献。实例 op 以 `name:<op>` 寻址。
    pub fn into_custom(self) -> Contribution {
        Contribution::Custom {
            kind: INSTANCE_KIND.to_string(),
            name: self.name.clone(),
            payload: serde_json::to_value(self).expect("instance contribution is serializable"),
        }
    }
}

/// 模块线协议中的通道类型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChannelType {
    /// 私聊。
    Dm,
    /// 群聊。
    Group {
        /// 群 / 频道 id。
        group_id: String,
    },
}

/// 模块入站消息 DTO；由适配层转换为 `echo_defs::chat::IncomingMessage`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IncomingMessage {
    #[serde(alias = "adapter")]
    /// 归属模块实例名；旧字段 `adapter` 兼容。
    pub instance: String,
    /// 平台标识。
    pub platform: String,
    /// 发送者 id。
    pub user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 发送者显示名。
    pub user_name: Option<String>,
    /// 来源通道。
    pub channel: ChannelType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 群 / 频道显示名。
    pub group_name: Option<String>,
    #[serde(default)]
    /// 文本内容。
    pub content: String,
    #[serde(default)]
    /// 消息时间戳。
    pub timestamp: i64,
    #[serde(default)]
    /// 是否 @ 当前账号。
    pub at_me: bool,
    #[serde(default)]
    /// 平台附加上下文。
    pub metadata: Value,
    #[serde(default)]
    /// 入站图片引用。
    pub images: Vec<String>,
    #[serde(default)]
    /// 入站文件描述；由宿主适配为领域类型。
    pub files: Vec<Value>,
}

/// 外部模块贡献的**技能**（SKILL.md 形态的能力包）。
///
/// 与 [`ToolContribution`] 同构：模块在自己的 `Register` 里上报，宿主侧
/// 转成 `echo_defs::skill::Skill` 注册进技能表。能力随**提供它的模块**走，
/// 而不是堆在 core 的 `skills/` 目录里——QQ 的两个技能归 QQ 模块，
/// subagent 的归 subagent 模块，prodoc 的归 prodoc 模块。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillContribution {
    /// 技能名（也是 `Custom.name`，同时是 `SkillMetadata::name`）。
    pub name: String,
    #[serde(default)]
    /// Tier-1 一句话说明（进系统提示词清单）。
    pub description: String,
    #[serde(default)]
    /// 触发词：消息命中任一即加载完整指令。
    pub keywords: Vec<String>,
    #[serde(default)]
    /// 是否每个会话都注入（身份/铁律类技能）。
    pub always: bool,
    #[serde(default)]
    /// 系统提示词技能：内容进 base 区而不是技能区。
    pub system: bool,
    #[serde(default)]
    /// 面板分组标签。
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 所属包 id（模块 id 或跨类型包标签）。包级门控按它聚合技能。
    pub package: Option<String>,
    /// **SKILL.md 全文**（含可选 frontmatter）。
    ///
    /// 传正文而不是目录路径：模块装在哪个路径是本机事实，联邦/跨机部署时
    /// 宿主根本读不到。技能内容随模块二进制一起走，模块发版即技能发版。
    pub body: String,
}

impl SkillContribution {
    /// 编码成框架的领域中立贡献。
    pub fn into_custom(self) -> Contribution {
        Contribution::Custom {
            kind: SKILL_KIND.to_string(),
            name: self.name.clone(),
            payload: serde_json::to_value(self).expect("skill contribution is serializable"),
        }
    }
}

impl From<SkillDecl> for SkillContribution {
    fn from(decl: SkillDecl) -> Self {
        Self {
            name: decl.name,
            description: decl.description,
            keywords: decl.keywords,
            always: decl.always,
            system: decl.system,
            category: decl.category,
            package: decl.package,
            body: decl.body,
        }
    }
}

impl From<SkillContribution> for SkillDecl {
    fn from(contribution: SkillContribution) -> Self {
        Self {
            name: contribution.name,
            description: contribution.description,
            keywords: contribution.keywords,
            always: contribution.always,
            system: contribution.system,
            category: contribution.category,
            package: contribution.package,
            body: contribution.body,
        }
    }
}

/// 解码一条自定义工具贡献；不属于本分类或 DTO 不合法时不认领。
pub fn tool_from_custom(contribution: &Contribution) -> Option<ToolContribution> {
    let Contribution::Custom { kind, payload, .. } = contribution else {
        return None;
    };
    (kind == TOOL_KIND)
        .then(|| serde_json::from_value(payload.clone()).ok())
        .flatten()
}

/// 解码一条自定义技能贡献；不属于本分类或 DTO 不合法时不认领。
///
/// `Custom.name` 必须与 `payload.name` 一致（同实例贡献的纪律）：名字是
/// **技能表的键**，两个字段各说各话会让「面板上看到的技能」与「提示词里
/// 注入的技能」错位，且这种错位只在触发时才发现。
pub fn skill_from_custom(contribution: &Contribution) -> Option<SkillContribution> {
    let Contribution::Custom {
        kind,
        payload,
        name,
        ..
    } = contribution
    else {
        return None;
    };
    if kind != SKILL_KIND {
        return None;
    }
    let skill: SkillContribution = serde_json::from_value(payload.clone()).ok()?;
    (name.is_empty() || *name == skill.name).then_some(skill)
}

/// 解一条贡献里的**能力声明**（工具 / 技能），三种分类都认。
///
/// | 分类 | 解出 |
/// | --- | --- |
/// | [`CAPABILITY_KIND`] | 载荷里的全部条目（工具 + 技能混装） |
/// | [`TOOL_KIND`] | 一条工具声明（旧） |
/// | [`SKILL_KIND`] | 一条技能声明（旧） |
///
/// **这是"模块创建工具和技能"的唯一解码入口**：消费侧不必再分别调
/// [`tool_from_custom`] / [`skill_from_custom`]，也不必知道模块发的是新分类
/// 还是旧的。`None` = 这条贡献不是能力（实例 / 命令 / 文本块），跳过即可。
///
/// 解码失败**不返回 `None`**——那是"不是我的贡献"的语义，会让一个坏载荷被
/// 静默当成无关贡献。坏载荷返回 `Some(Err(..))`，由调用方记 warn 并跳过。
pub fn decls_from_custom(contribution: &Contribution) -> Option<Result<Vec<CapabilityDecl>, String>> {
    let Contribution::Custom { kind, payload, .. } = contribution else {
        return None;
    };
    if kind == CAPABILITY_KIND {
        return Some(echo_defs::capability::decode(payload));
    }
    echo_defs::capability::decode_legacy(kind, payload).map(|decl| Ok(vec![decl]))
}

/// 把一批能力声明编码成一条 [`CAPABILITY_KIND`] 贡献。
///
/// `name` 用第一条能力的名字（`Custom.name` 是协议层的寻址提示；一个贡献装
/// 多条能力时它没有唯一答案，取首个是"有胜于无"的最小承诺）。
pub fn capability_contribution(decls: &[CapabilityDecl]) -> Contribution {
    let name = decls
        .first()
        .map(|decl| match decl {
            CapabilityDecl::Tool(tool) => tool.name.clone(),
            CapabilityDecl::Skill(skill) => skill.name.clone(),
        })
        .unwrap_or_default();
    Contribution::Custom {
        kind: CAPABILITY_KIND.to_string(),
        name,
        payload: echo_defs::capability::encode(decls),
    }
}

/// 解码一条自定义模块实例贡献。
pub fn instance_from_custom(contribution: &Contribution) -> Option<InstanceContribution> {
    let Contribution::Custom {
        kind,
        payload,
        name,
        ..
    } = contribution
    else {
        return None;
    };
    if kind != INSTANCE_KIND {
        return None;
    }
    let instance: InstanceContribution = serde_json::from_value(payload.clone()).ok()?;
    // name 是框架的 op 寻址入口，payload.name 是领域身份；不一致会被路由到
    // 错误的实例，必须拒绝而不是静默采用其中一个。
    (name.is_empty() || *name == instance.name).then_some(instance)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **第 1 批验收**：一条新分类贡献同时解出工具与技能。
    ///
    /// 这是"统一 module 创建 tool 和 skill 的方法"的可执行定义——之前工具与
    /// 技能是两个分类、两个解码函数、两份 DTO。
    #[test]
    fn one_capability_contribution_yields_both_tools_and_skills() {
        let decls = vec![
            CapabilityDecl::Tool(
                ToolDecl::new("echo", "回显").with_package("demo").with_timeout_hint(5),
            ),
            CapabilityDecl::Skill(SkillDecl::new("正文", "demo-skill")),
        ];
        let contribution = capability_contribution(&decls);
        assert_eq!(contribution.custom_kind(), Some(CAPABILITY_KIND));
        let decoded = decls_from_custom(&contribution)
            .expect("新分类必须由统一入口认领")
            .expect("载荷合法");
        assert_eq!(decoded, decls);
    }

    /// **兼容验收**：旧的两条分类照旧由同一个入口解出各自的声明。
    #[test]
    fn legacy_categories_still_decode_through_the_same_entry() {
        let tool = ToolContribution {
            name: "sum".into(),
            description: "求和".into(),
            parameters: serde_json::json!({"type": "object"}),
            category: default_category(),
            timeout_hint_secs: Some(9),
            package: Some("demo".into()),
            visible_reply: true,
        };
        let decoded = decls_from_custom(&tool.clone().into_custom())
            .expect("旧工具分类必须被认领")
            .expect("载荷合法");
        assert_eq!(decoded, vec![CapabilityDecl::Tool(ToolDecl::from(tool))]);

        let skill = SkillContribution {
            name: "demo-skill".into(),
            description: "演示".into(),
            keywords: vec!["demo".into()],
            always: true,
            system: false,
            category: "doc".into(),
            package: Some("demo".into()),
            body: "正文".into(),
        };
        let decoded = decls_from_custom(&skill.clone().into_custom())
            .expect("旧技能分类必须被认领")
            .expect("载荷合法");
        assert_eq!(
            decoded,
            vec![CapabilityDecl::Skill(SkillDecl::from(skill))]
        );
    }

    /// 非能力贡献（实例）不被认领；坏载荷不被当成"不是我的"。
    #[test]
    fn non_capability_contributions_are_left_alone() {
        let instance = Contribution::Custom {
            kind: INSTANCE_KIND.into(),
            name: "qq".into(),
            payload: serde_json::json!({"name": "qq"}),
        };
        assert!(decls_from_custom(&instance).is_none());

        let broken = Contribution::Custom {
            kind: CAPABILITY_KIND.into(),
            name: "x".into(),
            payload: serde_json::json!({"capabilities": [{"capability": "tool"}]}),
        };
        assert!(
            decls_from_custom(&broken).expect("是本分类").is_err(),
            "坏载荷必须报错，不能静默当成无关贡献"
        );
    }

    /// 实例贡献可以交技能了，且**旧载荷（没有 skills 字段）照旧解出空表**。
    ///
    /// 兼容方向是单向的：新宿主必须能读旧模块的贡献（部署里外部模块不会
    /// 跟宿主同时升级），反之不成立。
    #[test]
    fn instance_contribution_carries_skills_and_stays_backward_compatible() {
        let legacy = Contribution::Custom {
            kind: INSTANCE_KIND.into(),
            name: "qq".into(),
            payload: serde_json::json!({
                "name": "qq",
                "platform": "qq",
                "display_name": "QQ",
                "tools": []
            }),
        };
        let decoded = instance_from_custom(&legacy).expect("旧载荷必须能解");
        assert!(decoded.skills.is_empty(), "没有 skills 字段 = 没有实例技能");

        let with_skill = InstanceContribution {
            name: "qq".into(),
            platform: "qq".into(),
            display_name: "QQ".into(),
            capabilities: InstanceCapabilities::default(),
            config_schema: None,
            ui: None,
            session_labels: None,
            tools: vec![],
            skills: vec![SkillDecl::new("正文", "qq-transport")],
        };
        let round = instance_from_custom(&with_skill.clone().into_custom()).expect("往返");
        assert_eq!(round, with_skill);
    }

    /// 新旧 DTO 双向转换不掉字段（兼容窗口靠它）。
    #[test]
    fn dto_conversions_are_lossless() {
        let decl = ToolDecl::new("t", "说明")
            .with_parameters(serde_json::json!({"type": "object"}))
            .with_package("p")
            .with_timeout_hint(7)
            .with_visible_reply()
            .with_category("mod");
        assert_eq!(ToolDecl::from(ToolContribution::from(decl.clone())), decl);

        let skill = SkillDecl::new("正文", "s")
            .with_description("说明")
            .with_keywords(["a", "b"])
            .with_category("doc")
            .with_package("p")
            .always()
            .system();
        assert_eq!(
            SkillDecl::from(SkillContribution::from(skill.clone())),
            skill
        );
    }

    #[test]
    fn custom_wire_contains_no_framework_domain_variants() {
        let tool = ToolContribution {
            name: "sum".into(),
            description: "sum".into(),
            parameters: serde_json::json!({"type": "object"}),
            category: default_category(),
            timeout_hint_secs: None,
            package: None,
            visible_reply: false,
        };
        let contribution = tool.clone().into_custom();
        assert_eq!(contribution.target_name(), Some("sum"));
        assert_eq!(contribution.custom_kind(), Some(TOOL_KIND));
        assert_eq!(tool_from_custom(&contribution), Some(tool));
    }

    #[test]
    fn instance_identity_must_agree_with_invoke_target() {
        let instance = InstanceContribution {
            name: "qq".into(),
            platform: "qq".into(),
            display_name: "QQ".into(),
            capabilities: InstanceCapabilities::default(),
            config_schema: None,
            ui: None,
            session_labels: None,
            tools: vec![],
            skills: vec![],
        };
        let Contribution::Custom { payload, .. } = instance.clone().into_custom() else {
            unreachable!()
        };
        let mismatched = Contribution::Custom {
            kind: INSTANCE_KIND.into(),
            name: "other".into(),
            payload,
        };
        assert!(instance_from_custom(&mismatched).is_none());
        assert_eq!(
            instance_from_custom(&instance.clone().into_custom()),
            Some(instance)
        );
    }
}

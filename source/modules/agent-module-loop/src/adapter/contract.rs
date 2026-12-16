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

/// 聊天平台实例的自定义贡献分类。
pub const INSTANCE_KIND: &str = "echo-agent.instance";

/// 面向模型的工具声明。
///
/// **是定义层类型的别名，不是副本**（2026-12 能力统一收尾）。此前这里有一份
/// 与 `echo_defs::capability::ToolDecl` 逐字段相同的结构，两份 DTO 各带一套
/// serde 默认值——线上形状靠人肉同步。别名让"宿主怎么读"与"模块怎么写"在
/// 编译期就是同一个类型。
pub type ToolContribution = ToolDecl;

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
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    /// **方法 → 能力位名**的声明（模块自己说「这个方法要哪个能力位」）。
    ///
    /// 能力位名即上面几个 bool 字段名（`gating` / `login` / `groups` /
    /// `friends` / `send_text` / `send_media`）。未声明的方法不受能力位门控
    /// （放行）；声明了但对应能力位是 false → 拒绝；能力位名不认识 → 拒绝
    /// （fail-closed）。
    ///
    /// 此前宿主把这份对应关系写死在代码里（一张「门控方法名 / 登录方法名 /
    /// 目录方法名」的表）——那是平台词汇。现在模块自报，宿主只查表。
    pub method_capabilities: std::collections::BTreeMap<String, String>,
}

impl InstanceCapabilities {
    /// 某个方法在本实例上是否被能力位允许（未声明 = 放行）。
    pub fn allows(&self, method: &str) -> bool {
        match self.method_capabilities.get(method).map(String::as_str) {
            None => true,
            Some("gating") => self.gating,
            Some("login") => self.login,
            Some("groups") => self.groups,
            Some("friends") => self.friends,
            Some("send_text") => self.send_text,
            Some("send_media") => self.send_media,
            Some(_) => false,
        }
    }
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
    /// 缺口很具体——实例模块带的操作知识（发图/撤回/群管理的踩坑）是**平台
    /// 语义**，而它只在实例里，于是那些知识只能写进模块仓的 README，进不了
    /// 模型的提示词。
    pub skills: Vec<SkillDecl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 归属人格建议（模块自报，可选）。
    ///
    /// 实例没在 `[instances.<platform>.instances]` 里登记（例如由 `modules.toml`
    /// 启动的模块贡献的实例）时，宿主用它决定归属人格；没填才落到平台默认人格。
    /// 没有这条时，任何一个模块实例都只能挤到「默认人格」上——而默认人格是
    /// 「启用了该平台模块的人格里的第一个」，模块作者无从选择。
    pub persona: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// 跨实例共享写入的方法名（模块自报）：这些方法改的是同一平台的共享配置，
    /// 宿主在写成功后对同平台其它实例做一次 best-effort 对齐。
    ///
    /// 空 = 每实例独立（不广播）。方法名是模块自己的词汇。
    pub shared_write_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    /// 工具参数里承载**本机文件路径**的键名（模块自报）：出站闸门按它检查
    /// 参数值是否落在受保护目录。空 = 不检查文件参数。
    pub outbound_file_keys: Vec<String>,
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
/// 同样是定义层类型的别名（见 [`ToolContribution`] 的说明）。正文是权威、
/// 其余字段只在正文缺 frontmatter 时补位——合并规则归技能模块的解析器。
pub type SkillContribution = SkillDecl;

/// 解一条贡献里的**能力声明**（工具 / 技能）。
///
/// 这是"模块创建工具和技能"的唯一解码入口。`None` = 这条贡献不是能力
/// （实例 / 命令 / 文本块），跳过即可。
///
/// 解码失败**不返回 `None`**——那是"不是我的贡献"的语义，会让一个坏载荷被
/// 静默当成无关贡献。坏载荷返回 `Some(Err(..))`，由调用方记 warn 并跳过。
///
/// 旧分类（`echo-agent.tool` / `echo-agent.skill`）**已删除**：不再解码。调用方
/// 对 `None` 可再问一句 `deprecated_kind_hint`，把版本错配变成一条点名模块的
/// warn。
pub fn decls_from_custom(
    contribution: &Contribution,
) -> Option<Result<Vec<CapabilityDecl>, String>> {
    let Contribution::Custom { kind, payload, .. } = contribution else {
        return None;
    };
    (kind == CAPABILITY_KIND).then(|| echo_defs::capability::decode(payload))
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
            persona: None,
            shared_write_methods: vec!["set_gate_mode".into()],
            outbound_file_keys: vec!["file_path".into()],
        };
        let round = instance_from_custom(&with_skill.clone().into_custom()).expect("往返");
        assert_eq!(round, with_skill);
    }

    /// 线上载荷的形状钉死：一个自定义贡献装能力数组，分类是统一个。
    ///
    /// 这条曾经断言"旧分类 + 平面对象"，现在断言新形状——线上契约的每一次
    /// 变化都该在这里留下痕迹，而不是靠下游模块升级时才发现。
    #[test]
    fn custom_wire_carries_a_capability_array() {
        let contribution = capability_contribution(&[
            CapabilityDecl::Tool(ToolDecl::new("sum", "求和")),
            CapabilityDecl::Skill(SkillDecl::new("正文", "demo")),
        ]);
        assert_eq!(contribution.custom_kind(), Some(CAPABILITY_KIND));
        assert_eq!(contribution.target_name(), Some("sum"));
        let Contribution::Custom { payload, .. } = &contribution else {
            unreachable!()
        };
        assert!(
            payload.get("capabilities").and_then(|v| v.as_array()).is_some(),
            "载荷必须是能力数组：{payload}"
        );
    }

    /// **删除的验收**：旧分类不再被解码，但仍被认得（供调用方记 warn）。
    ///
    /// 两条断言缺一不可：只测"解不出"会让版本错配完全静默；只测"认得"会让
    /// 删除变成没删。
    #[test]
    fn legacy_kinds_are_gone_but_still_recognisable() {
        for kind in ["echo-agent.tool", "echo-agent.skill"] {
            let legacy = Contribution::Custom {
                kind: kind.into(),
                name: "sum".into(),
                payload: serde_json::json!({"name": "sum", "description": "求和"}),
            };
            assert!(
                decls_from_custom(&legacy).is_none(),
                "{kind} 不能再被当成能力"
            );
            assert!(
                echo_defs::capability::deprecated_kind_hint(kind).is_some(),
                "{kind} 必须仍能被认出来（否则版本错配静默）"
            );
        }
    }

    /// 方法 → 能力位由**模块自报**：宿主只查表。
    /// 未声明的方法放行；声明的按能力位判；不认识的位名 fail-closed。
    #[test]
    fn method_capabilities_are_declared_by_the_module() {
        let caps = InstanceCapabilities {
            gating: true,
            login: false,
            method_capabilities: [
                ("set_gate_mode".to_string(), "gating".to_string()),
                ("login_qrcode".to_string(), "login".to_string()),
                ("weird".to_string(), "no_such_capability".to_string()),
            ]
            .into_iter()
            .collect(),
            ..InstanceCapabilities::default()
        };
        assert!(caps.allows("set_gate_mode"), "声明 gating 且能力位为 true → 放行");
        assert!(!caps.allows("login_qrcode"), "声明 login 但能力位为 false → 拒");
        assert!(caps.allows("any_other_method"), "未声明的方法不受门控");
        assert!(!caps.allows("weird"), "不认识的能力位名 → fail-closed");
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
            persona: None,
            shared_write_methods: vec![],
            outbound_file_keys: vec![],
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

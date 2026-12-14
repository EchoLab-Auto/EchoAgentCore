//! 模块能力声明——工具与技能共用的一张表。
//!
//! 一个模块「能对外给什么」在框架里有两种东西：给模型调用的**工具**，和给
//! 模型读的**技能正文**。它们此前各走各的路：
//!
//! | 形态 | 工具怎么写 | 技能怎么写 |
//! | --- | --- | --- |
//! | 进程内模块 | 造一个 `ToolRegistry` 交给宿主取（每加一类模块复制一套 provider trait + 服务键 + resolve） | `mount` 里经 [`SKILL_REGISTRAR`](crate::skill::SKILL_REGISTRAR) 交正文 |
//! | 进程外模块 | `Contribution::Custom { kind: "echo-agent.tool" }`（模块各自手搓 JSON） | `kind: "echo-agent.skill"` |
//! | 平台实例 | `InstanceContribution.tools`（第三份近似 DTO `ToolSpec`） | 没有这条路 |
//!
//! 于是同一件事有四种形状、三处分类名字面量，外部模块只能抄一份 DTO 到自己
//! 仓里（QQ 模块就是逐字段抄的）。本模块把**声明**收敛成一份可序列化的词汇：
//!
//! - [`ToolDecl`]：工具的元数据（名字 / 说明 / 参数 schema / 包标签 / 超时 / 可见输出）；
//! - [`SkillDecl`]：技能正文 + 兜底名；
//! - [`CapabilityDecl`]：两者之一，跨进程交换的载荷单位；
//! - [`CapabilityRegistrar`]：同进程的登记接缝（`owner` 整体替换 + 撤销）；
//! - [`CAPABILITY_KIND`]：进程外模块一个贡献装全部能力的分类名。
//!
//! ## 只统一"声明"，不统一"执行"
//!
//! 这是本设计最要紧的一条边界。执行路径三种形态本来就不同，且不该相同：
//!
//! - 进程内工具是 `Arc<dyn Tool>`（同地址空间，直接调）；
//! - 进程外工具按名字寻址（`handle.invoke(name, …)`，跨进程）；
//! - 实例工具按 `invoke_custom(name, …)` 路由到具体实例。
//!
//! 强行把执行也做成一种形状，要么给可序列化的 DTO 塞函数指针（塞不进），要么
//! 把三种寻址语义压成一个"通用 invoker"（每个调用点再多一层判断）。声明归一
//! 已经拿到全部收益：面板按包启停、persona 门控、模型可见的工具表，读的都是
//! 声明。
//!
//! ## 兼容
//!
//! 旧分类（[`TOOL_KIND`] / [`SKILL_KIND`]）在过渡期照旧解码，见
//! [`decode_legacy`]。新模块请发 [`CAPABILITY_KIND`]——一次登记同时给出工具与
//! 技能，且不必自己造 DTO。

use std::sync::Arc;

use echo_context::ServiceKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::registry::ToolRegistry;
use crate::tool::Tool;

/// 统一能力分类：一个 `Contribution::Custom` 装该模块的**全部**能力。
///
/// 载荷形状见 [`encode`]：`{"capabilities": [ {"capability": "tool", …}, … ]}`。
pub const CAPABILITY_KIND: &str = "echo-agent.capability";

/// 旧分类：一条工具声明。
///
/// **过渡期保留**：已有外部模块（MCP 客户端模块、QQ 适配器等）仍按它上报。
/// 新代码用 [`CAPABILITY_KIND`]，一个贡献装全部能力。
pub const TOOL_KIND: &str = "echo-agent.tool";

/// 旧分类：一条技能声明。
///
/// 同 [`TOOL_KIND`]：过渡期保留，新代码用 [`CAPABILITY_KIND`]。
pub const SKILL_KIND: &str = "echo-agent.skill";

/// 工具展示分类的缺省值（面板「模块」分组）。
///
/// 与历史 `ToolContribution` 的缺省一致：外部模块的工具默认归「模块」，
/// 内置工具自己声明 `builtin`。
fn default_category() -> String {
    "module".to_string()
}

/// 一条工具声明：模型看得到、面板管得住的那部分元数据。
///
/// 这份结构是 [`crate::tool::Tool`] 的**可序列化投影**——每个字段都对应
/// trait 上一个方法，但执行入口（`execute` / `execute_in`）不在这里：它由
/// 归属形态决定（见模块文档「只统一声明，不统一执行」）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDecl {
    /// 工具名（模型看到的注册名；进程外模块同时也是 `invoke` 的地址）。
    pub name: String,
    /// 给模型与人读的说明。
    pub description: String,
    #[serde(default)]
    /// 参数 JSON Schema；缺省是空对象（= 无参数）。
    pub parameters: Value,
    #[serde(default = "default_category")]
    /// 面板展示分类。
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 所属包 id（面板按包批量勾选；`None` = 模块 id）。
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 自声明超时（秒）；宿主外圈守卫按 `max(配置, hint + 宽限)` 放宽。
    pub timeout_hint_secs: Option<u64>,
    #[serde(default)]
    /// 成功调用是否即产生**平台可见输出**（抑制「临时等待回复」用）。
    pub visible_reply: bool,
}

impl ToolDecl {
    /// 只给名字与说明的最小声明（参数 schema 为空）。
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            category: default_category(),
            package: None,
            timeout_hint_secs: None,
            visible_reply: false,
        }
    }

    /// 带参数 schema。
    pub fn with_parameters(mut self, parameters: Value) -> Self {
        self.parameters = parameters;
        self
    }

    /// 打上包标签（面板按包启停 / persona 门控的粒度）。
    pub fn with_package(mut self, package: impl Into<String>) -> Self {
        self.package = Some(package.into());
        self
    }

    /// 自声明超时。
    pub fn with_timeout_hint(mut self, seconds: u64) -> Self {
        self.timeout_hint_secs = Some(seconds);
        self
    }

    /// 标记「成功即产生平台可见输出」。
    pub fn with_visible_reply(mut self) -> Self {
        self.visible_reply = true;
        self
    }

    /// 换个展示分类。
    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = category.into();
        self
    }

    /// 从 `impl Tool` 的元数据生成声明（同进程模块把 trait 对象交给宿主时的
    /// 伴生声明）。
    ///
    /// 参数 schema 由调用方给（`Tool::parameters` 需要 `&self`，但 trait 对象
    /// 已经能自己回答——这里留参数是为了让 `Arc<dyn Tool>` 的调用点少一次
    /// 反向查询）。
    pub fn of_tool(tool: &dyn Tool, parameters: Value) -> Self {
        Self {
            name: tool.name().to_string(),
            description: tool.description().to_string(),
            parameters,
            category: tool.category().to_string(),
            package: None,
            timeout_hint_secs: None,
            visible_reply: tool.produces_visible_output(),
        }
    }
}

/// 一条技能声明：SKILL.md 正文 + frontmatter 缺失时的兜底名。
///
/// 交**正文**而不是路径：模块装在哪个目录是本机事实，联邦 / 跨机部署时宿主
/// 根本读不到。正文随模块二进制走，模块发版即技能发版。
///
/// 解析（frontmatter / 关键词 / `system:` 标记）归技能模块的领域知识，本层
/// 只认词汇——这也是为什么这里没有解析函数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDecl {
    /// 技能名（同时是 frontmatter 缺 `name:` 时的兜底名）。
    pub name: String,
    #[serde(default)]
    /// Tier-1 一句话说明（正文没写 frontmatter 时补位）。
    pub description: String,
    #[serde(default)]
    /// 触发词（正文没写 frontmatter 时补位）。
    pub keywords: Vec<String>,
    #[serde(default)]
    /// 每个会话都注入（身份 / 铁律类技能）。
    pub always: bool,
    #[serde(default)]
    /// 系统提示词技能：内容进 base 区而不是技能区。
    pub system: bool,
    #[serde(default)]
    /// 面板分组标签。
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// 所属包 id（包级门控按它聚合技能）。
    pub package: Option<String>,
    /// **SKILL.md 全文**（含可选 frontmatter）。
    pub body: String,
}

impl SkillDecl {
    /// 正文 + 兜底名（其余镜像字段取缺省）。
    ///
    /// 镜像字段（`description` / `keywords` / `always` / `system`）存在的原因
    /// 只有一个：正文没写 frontmatter 的模块也要能表达这些声明。**正文是
    /// 权威**，镜像只在正文缺省处补位——合并规则归技能模块的解析器。
    pub fn new(body: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            keywords: Vec::new(),
            always: false,
            system: false,
            category: String::new(),
            package: None,
            body: body.into(),
        }
    }

    /// 补一句话说明。
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// 补触发词。
    pub fn with_keywords<I, S>(mut self, keywords: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.keywords = keywords.into_iter().map(Into::into).collect();
        self
    }

    /// 打上包标签。
    pub fn with_package(mut self, package: impl Into<String>) -> Self {
        self.package = Some(package.into());
        self
    }

    /// 面板分组标签。
    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = category.into();
        self
    }

    /// 每个会话都注入。
    pub fn always(mut self) -> Self {
        self.always = true;
        self
    }

    /// 进系统提示词 base 区。
    pub fn system(mut self) -> Self {
        self.system = true;
        self
    }
}

/// 一条能力声明（跨进程交换的单位，可序列化）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "capability", rename_all = "snake_case")]
pub enum CapabilityDecl {
    /// 工具声明。
    Tool(ToolDecl),
    /// 技能声明。
    Skill(SkillDecl),
}

/// 一次登记的载荷单位。
///
/// 与 [`CapabilityDecl`] 的差别只在一处：[`Capability::Implemented`] 带执行体，
/// 因此**不可序列化**、只在同进程有效。进程外模块用 `Declared`（执行由它按
/// 名字承接）；内置模块想交一个自足的工具就交 `Implemented`。
#[derive(Clone)]
pub enum Capability {
    /// 只有声明；执行由模块按 `name` 承接（跨进程 / 实例寻址）。
    Declared(CapabilityDecl),
    /// 声明与执行一并交出（同进程内置模块）。
    Implemented(Arc<dyn Tool>),
}

impl Capability {
    /// 声明型工具。
    pub fn tool(decl: ToolDecl) -> Self {
        Self::Declared(CapabilityDecl::Tool(decl))
    }

    /// 声明型技能。
    pub fn skill(decl: SkillDecl) -> Self {
        Self::Declared(CapabilityDecl::Skill(decl))
    }

    /// 实现型工具（同进程）。
    pub fn implemented<T: Tool + 'static>(tool: T) -> Self {
        Self::Implemented(Arc::new(tool))
    }

    /// 实现型工具（已有 `Arc`）。
    pub fn implemented_arc(tool: Arc<dyn Tool>) -> Self {
        Self::Implemented(tool)
    }

    /// 名字：工具名 / 技能兜底名（日志与面板展示用）。
    pub fn name(&self) -> &str {
        match self {
            Self::Declared(CapabilityDecl::Tool(decl)) => &decl.name,
            Self::Declared(CapabilityDecl::Skill(decl)) => &decl.name,
            Self::Implemented(tool) => tool.name(),
        }
    }

    /// 纯声明视图（`Implemented` 生成伴生声明；技能原样返回）。
    ///
    /// 消费侧（面板 / 门控 / 工具表）只读声明，这个视图让它们不必分支。
    /// 实现型工具的 `parameters` 由 trait 自己回答。
    pub fn as_decl(&self) -> CapabilityDecl {
        match self {
            Self::Declared(decl) => decl.clone(),
            Self::Implemented(tool) => {
                CapabilityDecl::Tool(ToolDecl::of_tool(tool.as_ref(), tool.parameters()))
            }
        }
    }
}

impl std::fmt::Debug for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Declared(decl) => f.debug_tuple("Declared").field(decl).finish(),
            Self::Implemented(tool) => f
                .debug_struct("Implemented")
                .field("name", &tool.name())
                .finish(),
        }
    }
}

/// 能力登记接缝：模块在自己的 `mount` 里把能力交出去。
///
/// ## 为什么是"推"而不是"拉"
///
/// 拉模型的后果是明确的：宿主得持有一张"谁提供什么"的清单，清单不看挂载
/// 状态，于是**模块被禁用、能力还在**——提示词里教着一个本部署没有的工具。
/// 推模型下没挂载就没有能力，卸载时 [`CapabilityRegistrar::unregister`] 撤销，
/// 归属与生存期都由模块说话。
///
/// ## 替换语义
///
/// [`CapabilityRegistrar::register`] 按 `owner` **整体替换**：模块重启后上报
/// 的是它当前的完整能力集，上一轮有、这一轮没有的必须消失——追加会让已下线
/// 的工具永远留在工具表里。
///
/// ## 键名为什么在定义层
///
/// 提供方是能力聚合模块（技能 / 工具目录），消费方是任意能力型模块。键与
/// trait 同住定义层，两侧只引用 [`CAPABILITY_REGISTRAR`]，谁都不写第二份字面
/// 量——键名漂移的表现是"注册静默失效"，只有一份才防得住。
pub trait CapabilityRegistrar: Send + Sync {
    /// 用 `owner`（模块 id）**整体替换**它贡献的能力集。
    ///
    /// 解析 / 装配失败的条目跳过并记 warn（一个坏声明不该让整批消失），
    /// 只有"整体不可用"才返回 `Err`。
    fn register(&self, owner: &str, capabilities: &[Capability]) -> Result<(), String>;

    /// 撤销某个 `owner` 的全部能力（模块卸载 / 被禁用时由 disposer 调用）。
    ///
    /// 不存在的 `owner` 是空操作——卸载路径可以无脑调用。
    fn unregister(&self, owner: &str);
}

/// 服务键：能力登记接缝（提供方 = 能力聚合模块，消费方 = 任意能力型模块）。
///
/// 与 [`CapabilityRegistrar`] 同住定义层：两侧都引用这一个常量。
pub static CAPABILITY_REGISTRAR: ServiceKey<Arc<dyn CapabilityRegistrar>> =
    ServiceKey::new("echo-agent.host.capability_registrar");

// ── 进程内工具集：同一套"交出来"的纪律 ──────────────────────────────────

/// 进程内工具集：端口进，配好的工具箱出。
///
/// ## 为什么还需要它（已经有了 registrar）
///
/// 进程外模块的工具执行在**它自己的进程**里，宿主只需要一份声明（按名字
/// `invoke` 就行）。进程内模块不一样：工具的执行体就在同一地址空间，宿主必须
/// 真的拿到 `Arc<dyn Tool>`。
///
/// 而内置工具集的构造依赖 **persona 级端口**（实例表 / 工作区根 / 配置存储 /
/// 联邦出口 / Shell 句柄），这些端口在模块 `mount` 期还不存在——`mount` 是
/// 进程级，persona 是运行期。所以进程内模块交出的是**构造契约**（本 trait），
/// 宿主在 persona 装配期调用它并递上端口。
///
/// ## 与技能侧的关系
///
/// | 进程内模块交出 | 形态 | 谁调用 |
/// | --- | --- | --- |
/// | 技能正文 | 数据（`SkillDecl`） | registrar 立即收下 |
/// | 工具集 | 契约（`ToolSet<Ctx>`） | 宿主人格装配时 `registry(&cx)` |
///
/// 两者都在**模块的 `mount`** 里交出去，都由 `owner` 归属、都随卸载撤销——
/// 这是"统一"的实际含义。形状不同是因为一个能立刻收下、一个必须等到有端口。
pub trait ToolSet<Ctx>: Send + Sync {
    /// 用宿主递来的端口造一份工具注册表。
    ///
    /// 实现方**自己**给工具打包标签（`ToolRegistry::set_package`）：哪些工具
    /// 属于这个包是模块的知识，宿主不该持清单。
    fn registry(&self, cx: &Ctx) -> ToolRegistry;
}

/// 工具集的服务键。`name` 用完整键名（约定 `echo-agent.toolset.<短名>`）。
///
/// 键必须由**模块和宿主编译期共享的同一个常量**生成，所以 `name` 是
/// `&'static str`：接口名属于静态契约，不属于运行期数据。
pub fn tool_set_key<Ctx>(name: &'static str) -> ServiceKey<Arc<dyn ToolSet<Ctx>>> {
    ServiceKey::new(name)
}

/// 登记一份工具集（模块 `mount` 里一行）。
///
/// 返回的 [`Disposer`](crate::Disposer) 交给 mounts 的清理列表：模块卸载时
/// 键被撤掉，宿主的解析随之返回 `None`——与技能侧 `unregister` 同一个生存期
/// 纪律。
pub fn provide_tool_set<Ctx, T>(
    ctx: &Arc<echo_context::Ctx>,
    name: &'static str,
) -> Result<crate::Disposer, String>
where
    Ctx: 'static,
    T: ToolSet<Ctx> + Default + 'static,
{
    ctx.provide(
        &tool_set_key::<Ctx>(name),
        Arc::new(T::default()) as Arc<dyn ToolSet<Ctx>>,
    )
    .map_err(|error| error.to_string())
}

/// 解析一份工具集；`None` = 模块未挂载（禁用了 / 还没挂上）。
///
/// 调用方的降级口径由它自己决定：宿主当前的做法是**直接构造同一实现**
/// （`make_agent` 早于模块挂载，这条路径必须能用）。
pub fn resolve_tool_set<Ctx: 'static>(
    ctx: &echo_context::Ctx,
    name: &'static str,
) -> Option<Arc<dyn ToolSet<Ctx>>> {
    ctx.service(&tool_set_key::<Ctx>(name))
}

/// `Custom.payload` 的键：能力数组。
pub const PAYLOAD_CAPABILITIES: &str = "capabilities";

/// 把一批声明编码成 `[`CAPABILITY_KIND`]` 的载荷。
///
/// 包一层 `{"capabilities": [...]}` 而不是裸数组：协议要能加字段（将来加
/// 版本号、来源标签）而不破坏旧解析。
pub fn encode(decls: &[CapabilityDecl]) -> Value {
    serde_json::json!({ PAYLOAD_CAPABILITIES: decls })
}

/// 解一条 [`CAPABILITY_KIND`] 载荷。
///
/// 宽容度刻意留了两档，因为"少一个字段"和"形状完全不同"是两类故障：
///
/// - 没有 `capabilities` 键、但看起来像单条声明 → 当成数组里的一项解析
///   （历史载荷与手搓 JSON 的常见形状）；
/// - 其余不合法 → `Err`，由调用方记 warn 并跳过**这一条**贡献。
pub fn decode(payload: &Value) -> Result<Vec<CapabilityDecl>, String> {
    let items: Vec<Value> = match payload.get(PAYLOAD_CAPABILITIES) {
        Some(Value::Array(items)) => items.clone(),
        Some(other) => vec![other.clone()],
        None => vec![payload.clone()],
    };
    if items.is_empty() {
        return Ok(Vec::new());
    }
    items
        .into_iter()
        .map(|item| {
            serde_json::from_value::<CapabilityDecl>(item.clone()).map_err(|error| {
                format!("能力声明不合法（{error}）：{}", truncate(&item))
            })
        })
        .collect()
}

/// 解一条**旧分类**载荷（[`TOOL_KIND`] / [`SKILL_KIND`]）。
///
/// 旧载荷是"一条声明 = 一个贡献"，形状与 [`CapabilityDecl`] 的内层一致，只是
/// 没有 `capability` 判别键——所以这里按 `kind` 补上再交给 [`decode`]。
///
/// 过渡期用。旧分类不受 [`CAPABILITY_KIND`] 的"一贡献多能力"影响：一个贡献
/// 只解一条。
pub fn decode_legacy(kind: &str, payload: &Value) -> Option<CapabilityDecl> {
    let item = match kind {
        TOOL_KIND => {
            let mut object = payload.as_object()?.clone();
            object.insert("capability".into(), Value::String("tool".into()));
            Value::Object(object)
        }
        SKILL_KIND => {
            let mut object = payload.as_object()?.clone();
            object.insert("capability".into(), Value::String("skill".into()));
            Value::Object(object)
        }
        _ => return None,
    };
    serde_json::from_value(item).ok()
}

/// 错误信息里引用载荷时的截断（避免把整个 schema 塞进日志）。
fn truncate(value: &Value) -> String {
    let text = value.to_string();
    let mut out: String = text.chars().take(160).collect();
    if text.chars().count() > 160 {
        out.push('…');
    }
    out
}

impl CapabilityDecl {
    /// 工具视图（不是工具就是 `None`）。
    pub fn as_tool(&self) -> Option<&ToolDecl> {
        match self {
            Self::Tool(decl) => Some(decl),
            Self::Skill(_) => None,
        }
    }

    /// 技能视图（不是技能就是 `None`）。
    pub fn as_skill(&self) -> Option<&SkillDecl> {
        match self {
            Self::Skill(decl) => Some(decl),
            Self::Tool(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个工具加一个技能能装进同一条贡献——这就是统一的核心收益。
    #[test]
    fn one_contribution_carries_tools_and_skills() {
        let decls = vec![
            CapabilityDecl::Tool(
                ToolDecl::new("echo", "回显")
                    .with_package("pkg.a")
                    .with_timeout_hint(30),
            ),
            CapabilityDecl::Skill(SkillDecl::new("---\nname: s\n---\n正文", "s")),
        ];
        let payload = encode(&decls);
        assert_eq!(decode(&payload).unwrap(), decls);
    }

    /// 旧工具载荷必须能被新 DTO 直接吃下——这是兼容窗口的地基。
    #[test]
    fn tool_decl_matches_legacy_payload_shape() {
        let legacy = serde_json::json!({
            "name": "send_private_msg",
            "description": "发私聊",
            "parameters": {"type": "object"},
            "category": "module",
            "package": "qq",
            "timeout_hint_secs": 20,
            "visible_reply": true
        });
        assert_eq!(
            decode_legacy(TOOL_KIND, &legacy),
            Some(CapabilityDecl::Tool(ToolDecl {
                name: "send_private_msg".into(),
                description: "发私聊".into(),
                parameters: serde_json::json!({"type": "object"}),
                category: "module".into(),
                package: Some("qq".into()),
                timeout_hint_secs: Some(20),
                visible_reply: true,
            }))
        );
    }

    /// 旧技能载荷逐字段落进新声明（含冗余镜像字段——它们在正文没写
    /// frontmatter 时补位，丢了就是行为回退）。
    #[test]
    fn skill_decl_matches_legacy_payload_shape() {
        let legacy = serde_json::json!({
            "name": "prodoc-format",
            "description": "文档格式",
            "keywords": ["prodoc", "文档"],
            "always": true,
            "system": false,
            "category": "doc",
            "package": "echo-agent.prodoc",
            "body": "正文"
        });
        assert_eq!(
            decode_legacy(SKILL_KIND, &legacy),
            Some(CapabilityDecl::Skill(
                SkillDecl::new("正文", "prodoc-format")
                    .with_description("文档格式")
                    .with_keywords(["prodoc", "文档"])
                    .with_category("doc")
                    .with_package("echo-agent.prodoc")
                    .always()
            ))
        );
    }

    /// 缺省字段的工具声明要能解（手搓 JSON 常见：只给名字、说明、schema）。
    #[test]
    fn minimal_tool_decl_defaults_are_filled() {
        let payload = serde_json::json!({
            "capabilities": [{
                "capability": "tool",
                "name": "read",
                "description": "读"
            }]
        });
        let decls = decode(&payload).unwrap();
        assert_eq!(decls.len(), 1);
        let tool = decls[0].as_tool().unwrap();
        assert_eq!(tool.name, "read");
        assert_eq!(tool.category, "module");
        assert_eq!(tool.package, None);
        assert!(!tool.visible_reply);
    }

    #[test]
    fn unknown_kind_is_not_claimed() {
        assert!(decode_legacy("echo-agent.instance", &serde_json::json!({})).is_none());
    }

    /// 空能力集是合法的（模块声明了分类但这一轮没有能力）。
    #[test]
    fn empty_capability_list_is_valid() {
        assert_eq!(decode(&serde_json::json!({"capabilities": []})).unwrap(), vec![]);
    }

    /// 坏声明要报错，但错误文本不能把整个 schema 抖出来。
    #[test]
    fn malformed_item_reports_without_dumping_everything() {
        let payload = serde_json::json!({"capabilities": [{"capability": "tool"}]});
        let error = decode(&payload).unwrap_err();
        assert!(error.contains("能力声明不合法"), "{error}");
        assert!(error.chars().count() < 400, "错误信息过长：{error}");
    }

    /// 实现型工具的伴生声明与 trait 自己的回答一致（消费侧只读声明）。
    #[test]
    fn implemented_tool_exposes_its_own_declaration() {
        use crate::tool::{ToolError, ToolResult};
        use async_trait::async_trait;

        struct Echo;
        #[async_trait]
        impl Tool for Echo {
            fn name(&self) -> &str {
                "echo"
            }
            fn description(&self) -> &str {
                "回显"
            }
            fn parameters(&self) -> Value {
                serde_json::json!({"type": "object", "properties": {"t": {"type": "string"}}})
            }
            fn produces_visible_output(&self) -> bool {
                true
            }
            async fn execute(&self, _arguments: Value) -> Result<String, ToolError> {
                Ok(String::new())
            }
            async fn execute_rich(&self, _arguments: Value) -> Result<ToolResult, ToolError> {
                Ok(ToolResult::text(String::new()))
            }
        }

        let capability = Capability::implemented(Echo);
        assert_eq!(capability.name(), "echo");
        let CapabilityDecl::Tool(decl) = capability.as_decl() else {
            panic!("实现型工具必须给出工具声明");
        };
        assert_eq!(decl.name, "echo");
        assert_eq!(decl.description, "回显");
        assert!(decl.visible_reply);
        assert_eq!(decl.parameters["properties"]["t"]["type"], "string");
    }
}

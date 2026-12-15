//! LLM 供应商配置的**定义层词汇**（`ApiProfile`）。
//!
//! ## 为什么在定义层
//!
//! "一个具名供应商配置"（名字 / 服务商 / 端点 / key / 模型清单 / 当前模型 /
//! 思考模式）是**跨边界词汇**：它写在 `core.toml` 的 `[agent.api_profiles]`、
//! 由管理面增删改、被 provider 模块消费、被 `list_api_profiles` 工具投影给
//! 模型、被 subagent 的 `profile` 参数解析。此前它住在 `echo-agent::config`——
//! 于是 `agent-module-provider-llm`（provider 工厂的实现方）无法独立读它，
//! API 管理面那一整块（1,208 行）也就搬不出宿主（全模块化 S3 的先决条件）。
//!
//! 定义层是这个词汇的正确位置：它不含任何行为，也不引用宿主类型。
//! `ProviderConfig`（provider 模块里的构建参数）与它是**投影关系**而不是同一
//! 件事——前者是"建 provider 要什么"，后者是"用户在配置里写了什么"（多了
//! `name`，少了 provider 侧的默认推导）。
//!
//! ## 一条配置 = 一个供应商，不是一个模型（2026-12 重构）
//!
//! 此前 `model` 与 `provider` 是平级且同等地位的字段，语义上是"一条配置绑定
//! 一个模型"。用户想换模型就得复制整条配置（连带密钥、端点、代理设置），于是
//! 池里堆满只差一个模型名的近似条目，`active_api` 成了"我在用哪条配置"而不是
//! "我在用哪个供应商"。
//!
//! 现在的分层：
//!
//! ```text
//! ApiProfile                    ← 供应商（连接 + 凭据 + 策略）
//!   ├─ provider / base_url / api_key / proxy_mode / thinking / reasoning_effort
//!   ├─ models: Vec<String>      ← 这家能用哪些模型（拉取或手填）
//!   └─ model: String            ← 这一家当前选中的那个
//! ```
//!
//! `model` 保留原字段名与位置，因此**老配置一个字节都不用改**：没有 `models`
//! 数组时清单为空，第一次「刷新模型列表」或手填后自动填充。
//!
//! 需要"同一供应商下不同 agent 用不同模型"时，引用写成 `供应商:模型`
//! （[`parse_ref`]），无需再复制配置。

use serde::{Deserialize, Serialize};

pub use crate::mode::{ReasoningEffort, ThinkingMode};

/// 一个具名**供应商**配置：描述"怎么接到这家"，外加可选模型清单与当前选中项。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ApiProfile {
    /// 配置名，如 "openai-main" / "deepseek"。
    pub name: String,
    /// 供应商种类（`openai` / `deepseek` / `anthropic` / `ollama` / …）——
    /// 决定走哪个协议客户端、哪些字段有效、能不能列模型。
    pub provider: String,
    /// **当前选中**的模型（这一家此刻用哪个）。
    ///
    /// 字段名与位置沿用旧版，是为了让老配置零迁移；语义从"这条配置唯一的
    /// 模型"变成"这家当前选中的模型"。
    pub model: String,
    /// 该供应商**可用的模型清单**（拉取或手填，顺序即渲染顺序）。
    ///
    /// 空 = 还没拉过、也没手填过——此时 `model` 仍是唯一可知的选项，界面
    /// 退化为文本输入。这条"空清单不虚构内容"的规则保证了离线部署与不支持
    /// 列表接口的网关不会看到一份编造的模型表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// API base url（空 = 按 provider 取缺省端点）。
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    /// DeepSeek thinking mode. Defaults to enabled for old profiles.
    #[serde(default)]
    pub thinking: ThinkingMode,
    /// DeepSeek reasoning effort. Defaults to max for old profiles.
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    /// 这一家要不要走出口代理（三态，默认 `auto` = 只有 ChatGPT 通道走）。
    ///
    /// 放在 profile 级而不是全局：同一个部署里经常要"DeepSeek 直连、某个
    /// 境外网关走代理"。全局开关做不到这件事，而按 provider 名硬编码规则
    /// 又只能覆盖写代码时想到的那些名字。
    #[serde(default)]
    pub proxy_mode: crate::proxy::ProxyMode,
}

impl ApiProfile {
    pub fn new(
        name: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            provider: provider.into(),
            model: model.into(),
            models: Vec::new(),
            base_url: String::new(),
            api_key: String::new(),
            thinking: ThinkingMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            proxy_mode: crate::proxy::ProxyMode::default(),
        }
    }

    /// 是否已配置密钥（**只回布尔**——工具输出与状态投影都不得回显明文）。
    pub fn key_set(&self) -> bool {
        !self.api_key.is_empty()
    }

    /// 把"当前模型"同步进清单（手填的模型自动成为清单成员）。
    ///
    /// 为什么必须做：用户可以直接敲一个上游列表里没有的模型名（自建网关、
    /// 私有部署、刚上线还没进列表的型号）。这种输入是合法的，但如果不入清单，
    /// 界面下拉会因为"当前值不在选项里"而显示成空——看起来像配置丢了。
    ///
    /// **追加到末尾**而不是插到最前：切换模型不该让清单顺序跳动，否则下拉
    /// 每次打开都是另一种排列，用户找不到上次点的那一项。
    pub fn adopt_current_model(&mut self) {
        let model = self.model.trim().to_string();
        if model.is_empty() {
            return;
        }
        if !self.models.iter().any(|m| m == &model) {
            self.models.push(model);
        }
    }

    /// 当前模型是否已在清单里（界面据此决定"要不要单独补一项当前值"）。
    pub fn lists_model(&self) -> bool {
        let model = self.model.trim();
        !model.is_empty() && self.models.iter().any(|m| m == model)
    }

    /// 切换当前模型（不做上游校验：清单可能过期，硬拦会把用户锁死）。
    ///
    /// 空 `model` = 不变更（调用方"只改别的字段"时的既成语义）。
    pub fn select_model(&mut self, model: &str) {
        let model = model.trim();
        if model.is_empty() {
            return;
        }
        self.model = model.to_string();
        self.adopt_current_model();
    }

    /// 合并一次**拉取结果**进清单。
    ///
    /// 规则（顺序即优先级）：
    /// 1. 上游返回的顺序原样保留——那是它推荐的排列；
    /// 2. 其余既有的手填项追加在后面（用户自己加的要留着，否则下次还得再敲）；
    /// 3. 当前选中的模型若两边都没有，**也要留下来**（配置不能因为一次刷新就
    ///    失效：上游临时抽风返回半张表时，正在用的模型不该消失）。
    pub fn merge_models(&mut self, fetched: Vec<String>) {
        fn push(list: &mut Vec<String>, item: &str) {
            let item = item.trim();
            if !item.is_empty() && !list.iter().any(|m| m == item) {
                list.push(item.to_string());
            }
        }
        let mut merged: Vec<String> = Vec::new();
        for model in fetched {
            push(&mut merged, &model);
        }
        for old in std::mem::take(&mut self.models) {
            push(&mut merged, &old);
        }
        let current = self.model.clone();
        push(&mut merged, &current);
        self.models = merged;
    }

    /// 配置名 + 当前模型的可读描述（事件 / 工具 / 日志共用一种写法）。
    pub fn label(&self) -> String {
        if self.model.trim().is_empty() {
            self.name.clone()
        } else {
            format!("{}:{}", self.name, self.model)
        }
    }
}

/// 解析 `供应商[:模型]` 引用，拆成 `(配置名, 可选模型名)`。
///
/// ## 为什么要这一层
///
/// persona 的 `api_profile`、会话级覆盖、`spawn_subagent` 的 `profile` 参数
/// 都只接受一个字符串。加上模型维度后，最省事的做法是"再建一条配置"——正是
/// 这次重构要消灭的复制粘贴。所以引用本身长出第二段：
///
/// ```text
/// "kimi"        → ("kimi", None)        用这条配置的当前模型
/// "kimi:k3"     → ("kimi", Some("k3"))  临时指定模型，不改配置
/// "kimi:"       → ("kimi", None)        尾部空段等于没写
/// "  kimi  "    → ("kimi", None)        两侧空白照旧忽略
/// ```
///
/// **只在第一个冒号处分割**：模型名里可能带冒号（`llama3:8b` 这类 Ollama
/// 标签），而配置名里不会。
pub fn parse_ref(reference: &str) -> (String, Option<String>) {
    let reference = reference.trim();
    match reference.split_once(':') {
        Some((name, model)) => {
            let model = model.trim();
            (
                name.trim().to_string(),
                (!model.is_empty()).then(|| model.to_string()),
            )
        }
        None => (reference.to_string(), None),
    }
}

/// 供应商池 + 顶层默认的**只读快照**（`list_api_profiles` 输出与子代理
/// profile 解析共用）。
///
/// ## 为什么在定义层（2026-11 S12）
///
/// 它描述的是"用户在配置里写了什么"——与 [`ApiProfile`] 同源。此前它住在
/// `agent-module-provider-llm::api_pool`，于是 `agent-module-tools` 的
/// `list_api_profiles` 工具不得不 `use agent_module_provider_llm::...`：
/// **一个"读配置并投影给模型"的工具，因为一个结构体依赖了 provider 模块**。
///
/// 输出**绝不含明文密钥**：`default_key_set` / `ApiProfile.key_set` 只是
/// 布尔"是否已配置"。
#[derive(Debug, Default, Clone)]
pub struct PoolSnapshot {
    /// 池中全部 profile（原序）。
    pub profiles: Vec<ApiProfile>,
    /// 全局激活 profile 名（`[agent].active_api`；空 = 顶层默认）。
    pub active_api: String,
    /// 顶层默认 provider（无 profile / 未命中的兜底）。
    pub default_provider: String,
    /// 顶层默认 model。
    pub default_model: String,
    /// 顶层默认 base_url。
    ///
    /// 为什么它也进快照（2026-12）：`ApiConfigUpdated` 要还原"这台 Core 的全局
    /// 顶层配置"，而 provider / base_url 是**成对**生效的——只还原 provider 不还原
    /// 端点，事件里就会出现「openai-chatgpt + api.deepseek.com」这种不存在的组合
    /// （本机真实配置里就有这条，Panel 只能照着显示）。
    pub default_base_url: String,
    /// 顶层默认是否已配置 api_key（仅布尔，不回显明文）。
    pub default_key_set: bool,
}

impl PoolSnapshot {
    /// 按引用（`供应商[:模型]`）找到配置，并解析出真正要用的模型名。
    ///
    /// 返回 `None` = 引用悬空（配置被删 / 改名）。模型优先级：
    /// 引用里显式写的 > 配置当前选中的。
    pub fn resolve_ref(&self, reference: &str) -> Option<(&ApiProfile, String)> {
        let (name, picked) = parse_ref(reference);
        let profile = self.profiles.iter().find(|p| p.name == name)?;
        let model = picked.unwrap_or_else(|| profile.model.clone());
        Some((profile, model))
    }
}

/// 从**已解析的配置文档**读取供应商池快照。
///
/// 只吃 `toml::Value` 而不是 `ConfigStore`：读取文件是宿主的活，解析配置形状
/// 是词汇的事。于是消费方（工具模块 / 宿主 / 测试）都能用同一份解析器，
/// 而不必互相依赖。
///
/// - `Ok` = 读到（`[agent]` 段缺失按空池处理——全新部署尚未落盘）；
/// - `Err(message)` = `api_profiles` 存在但形状不对。
pub fn parse_pool(document: &toml::Value) -> Result<PoolSnapshot, String> {
    let agent = document.get("agent");
    let profiles = agent
        .and_then(|agent| agent.get("api_profiles"))
        .cloned()
        .unwrap_or_else(|| toml::Value::Array(Vec::new()))
        .try_into::<Vec<ApiProfile>>()
        .map_err(|e| format!("供应商池解析失败: {e}"))?;
    let get_str = |key: &str| -> String {
        agent
            .and_then(|agent| agent.get(key))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let key_set = |key: &str| -> bool {
        agent
            .and_then(|agent| agent.get(key))
            .and_then(|v| v.as_str())
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    };
    Ok(PoolSnapshot {
        profiles,
        active_api: get_str("active_api"),
        default_provider: get_str("provider"),
        default_model: get_str("model"),
        default_base_url: get_str("base_url"),
        default_key_set: key_set("api_key"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 缺省反序列化：老配置里没有 thinking / reasoning_effort / models 时取默认，
    /// 不是报错（`#[serde(default)]` 是配置兼容性的关键）。
    #[test]
    fn missing_optional_fields_fall_back_to_defaults() {
        let parsed: ApiProfile = toml::from_str(
            r#"name = "a"
provider = "openai"
model = "m"
"#,
        )
        .expect("老配置必须能解析");
        assert_eq!(parsed.name, "a");
        assert!(parsed.base_url.is_empty());
        assert!(
            parsed.models.is_empty(),
            "没有 models 键 = 空清单，不是报错"
        );
        assert!(!parsed.key_set());
        assert_eq!(parsed.thinking, ThinkingMode::default());
    }

    /// `key_set` 只看是否非空，不泄露内容。
    #[test]
    fn key_set_is_a_boolean_not_the_key() {
        let mut profile = ApiProfile::new("a", "openai", "m");
        assert!(!profile.key_set());
        profile.api_key = "sk-secret".into();
        assert!(profile.key_set());
    }

    /// 老配置序列化后再读回来必须一模一样（`skip_serializing_if` 不能弄丢字段）。
    #[test]
    fn round_trips_without_models_key() {
        let profile = ApiProfile::new("a", "openai", "m");
        let text = toml::to_string(&profile).expect("serialize");
        assert!(!text.contains("models"), "空清单不落盘：{text}");
        let back: ApiProfile = toml::from_str(&text).expect("deserialize");
        assert_eq!(back.name, "a");
        assert_eq!(back.model, "m");
        assert!(back.models.is_empty());
    }

    /// 空模型名 = 不变更（"只改别的字段"不能把当前模型清掉）。
    #[test]
    fn select_model_ignores_empty() {
        let mut profile = ApiProfile::new("a", "openai", "keep");
        profile.select_model("   ");
        assert_eq!(profile.model, "keep");
    }

    /// 手填模型自动入清单，且不重复；顺序稳定（切换不重排清单）。
    #[test]
    fn select_model_adopts_into_list_once() {
        let mut profile = ApiProfile::new("a", "openai", "");
        profile.select_model("m1");
        profile.select_model("m2");
        profile.select_model("m1");
        assert_eq!(profile.model, "m1");
        assert_eq!(
            profile.models,
            vec!["m1".to_string(), "m2".to_string()],
            "切换当前模型不得重排清单"
        );
        assert!(profile.lists_model());
    }

    /// 拉取结果合并：上游顺序在前、手填项保留、当前项兜底。
    #[test]
    fn merge_models_keeps_fetched_order_current_and_manual() {
        let mut profile = ApiProfile::new("a", "openai", "current");
        profile.models = vec!["manual".into(), "current".into()];
        profile.merge_models(vec!["up-1".into(), "up-2".into(), "manual".into()]);
        assert_eq!(
            profile.models,
            vec![
                "up-1".to_string(),
                "up-2".to_string(),
                "manual".to_string(),
                "current".to_string(),
            ],
            "上游顺序在前、手填项保留、当前项（上游没给）补在末尾"
        );
    }

    /// 上游返回里没有当前模型时，它也必须留下（不能因为刷新就丢掉配置）。
    #[test]
    fn merge_models_keeps_current_when_upstream_drops_it() {
        let mut profile = ApiProfile::new("a", "openai", "in-use");
        profile.merge_models(vec!["other".into()]);
        assert_eq!(
            profile.models,
            vec!["other".to_string(), "in-use".to_string()]
        );
    }

    /// 上游重复项只留一次，空串丢掉。
    #[test]
    fn merge_models_dedupes_upstream_noise() {
        let mut profile = ApiProfile::new("a", "openai", "");
        profile.merge_models(vec!["x".into(), "x".into(), " y ".into(), "".into()]);
        assert_eq!(profile.models, vec!["x".to_string(), "y".to_string()]);
    }

    /// 引用解析：三种写法与空白容错。
    #[test]
    fn parse_ref_splits_name_and_optional_model() {
        assert_eq!(parse_ref("kimi"), ("kimi".into(), None));
        assert_eq!(parse_ref(" kimi "), ("kimi".into(), None));
        assert_eq!(parse_ref("kimi:k3"), ("kimi".into(), Some("k3".into())));
        assert_eq!(parse_ref("kimi:"), ("kimi".into(), None));
        assert_eq!(parse_ref(""), (String::new(), None));
        // 模型名自带冒号（Ollama 标签）：只在第一个冒号处切。
        assert_eq!(
            parse_ref("ollama:llama3:8b"),
            ("ollama".into(), Some("llama3:8b".into()))
        );
    }

    /// `label` 是"供应商:模型"，模型为空时退化成供应商名。
    #[test]
    fn label_reads_as_provider_model() {
        assert_eq!(ApiProfile::new("kimi", "kimi", "k3").label(), "kimi:k3");
        assert_eq!(ApiProfile::new("kimi", "kimi", "").label(), "kimi");
    }

    fn doc(text: &str) -> toml::Value {
        toml::Value::Table(toml::from_str(text).expect("toml"))
    }

    /// 老配置（没有 models 键）读出来清单为空，其余字段原样。
    #[test]
    fn parse_pool_accepts_legacy_shape() {
        let pool = parse_pool(&doc(r#"
[agent]
provider = "deepseek"
model = "deepseek-v4-flash"
active_api = "kimi"

[[agent.api_profiles]]
name = "kimi"
provider = "kimi"
model = "k3"
base_url = "https://api.kimi.com/coding"
api_key = "sk-b"
"#))
        .expect("老配置必须能解析");
        assert_eq!(pool.profiles.len(), 1);
        assert_eq!(pool.profiles[0].model, "k3");
        assert!(pool.profiles[0].models.is_empty());
        assert_eq!(pool.active_api, "kimi");
        assert_eq!(pool.default_provider, "deepseek");
    }

    /// 新配置：models 清单与当前模型一起读出来。
    #[test]
    fn parse_pool_reads_model_list() {
        let pool = parse_pool(&doc(r#"
[[agent.api_profiles]]
name = "openai"
provider = "openai"
model = "gpt-5"
models = ["gpt-5", "gpt-5-mini"]
"#))
        .expect("toml");
        assert_eq!(pool.profiles[0].models, vec!["gpt-5", "gpt-5-mini"]);
    }

    /// 空文档 = 空池（全新部署还没落盘）。
    #[test]
    fn parse_pool_empty_document_is_empty_pool() {
        let pool = parse_pool(&doc("")).expect("空文档");
        assert!(pool.profiles.is_empty());
        assert!(pool.active_api.is_empty());
    }

    /// 悬空引用回 None；命中时模型按"引用显式 > 配置当前"解析。
    #[test]
    fn resolve_ref_prefers_explicit_model() {
        let pool = parse_pool(&doc(r#"
[[agent.api_profiles]]
name = "kimi"
provider = "kimi"
model = "k3"
"#))
        .expect("toml");
        let (profile, model) = pool.resolve_ref("kimi").expect("命中");
        assert_eq!(profile.name, "kimi");
        assert_eq!(model, "k3");

        let (_, model) = pool.resolve_ref("kimi:k3-turbo").expect("命中");
        assert_eq!(model, "k3-turbo");

        assert!(pool.resolve_ref("gone").is_none(), "悬空引用必须回 None");
    }
}

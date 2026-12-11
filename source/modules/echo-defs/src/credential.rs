//! 凭证的**形状与读取契约**（定义层）。
//!
//! ## 为什么需要一层通用的"凭证"
//!
//! 面板上有越来越多功能需要**用户自己的登录态**：抓第三方站点的内容（小红书 /
//! 微博 / 知乎）、访问需要鉴权的自建服务。这些凭证有三个共同点，决定了它们不能
//! 各自塞进配置文件：
//!
//! 1. **不能回显**——`[agent].api_key` 那种"存明文、读时打码"的做法对 cookie
//!    不够：cookie 是一整串键值，面板不该有任何路径把它显示出来；
//! 2. **必须进脱敏器**——凭证一旦被模型看见，就等于泄漏给了第三方 API；
//! 3. **生命周期由用户控制**——过期、轮换、撤销都是用户决定的事，不是配置项。
//!
//! 所以这里是"一张表格 + 一条读取接口"，而不是又一个配置节。
//!
//! ## 谁来写、谁来读
//!
//! - **写**：只有面板（`SubmitCredential`）。模型绝不能提交凭证——那等于把
//!   "获取凭证"的能力交给提示注入（与 `StartChatGptLogin` 同一条理由）；
//! - **读**：同 uid 的**模块**经 `echo-agent.host.credentials` 服务读取。读到的
//!   是明文（要拿去发 HTTP 请求），所以使用方必须保证它只出现在请求头里。
//!
//! ## 这个模块里**没有**什么
//!
//! 没有存储实现、没有 pending 表、没有 TTL——那些是宿主（组合根）的事。
//! 定义层只放"面板与模块都看得懂"的数据形状，任何一端都不必依赖另一端。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 一个凭证字段的填写要求（面板据此渲染输入框）。
///
/// 字段是**有名字的**而不是一整串 blob：站点各有各的键（`web_session`、
/// `a1`、`webId`），拆开之后面板能只要求真正必需的那几个，用户也不必判断
/// "我复制的这串对不对"。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct CredentialFieldSpec {
    /// 键名（`web_session`）。存进表格时的唯一标识。
    pub key: String,
    /// 给人看的名字（`会话令牌`）。
    pub label: String,
    /// 是否必填。必填项缺失时提交直接失败，不存半份凭证。
    pub required: bool,
    /// 是否按密码处理（输入框打码、不记进日志）。
    ///
    /// 即便 `false`，值也**永不回显**——这个开关只影响输入时的可见性。
    pub secret: bool,
    /// 输入框占位提示。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub placeholder: Option<String>,
}

impl CredentialFieldSpec {
    /// 必填的秘密字段（最常见的一种）。
    pub fn secret_required(key: &str, label: &str) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            required: true,
            secret: true,
            placeholder: None,
        }
    }

    /// 可选字段（站点更新键名时用户能补）。
    pub fn optional(key: &str, label: &str) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            required: false,
            secret: true,
            placeholder: None,
        }
    }

    pub fn with_placeholder(mut self, text: &str) -> Self {
        self.placeholder = Some(text.into());
        self
    }
}

/// 一次凭证索取请求：面板拿到它就渲染弹层。
///
/// **请求是一次性的**：`id` 由宿主生成，提交或取消后即失效。同一个 `target`
/// 同时只允许一个未完成请求——两处并发索取会让用户在两份一模一样的表单之间
/// 犹豫，而它们写的是同一格。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct CredentialRequest {
    /// 一次性请求 id。
    pub id: String,
    /// 语义目标（`xiaohongshu`）。也是存储时的键。
    pub target: String,
    /// 弹层标题（`配置小红书凭证`）。
    pub title: String,
    /// 这段凭证**用来做什么**——必须写清楚，否则用户没有理由交出去。
    pub description: String,
    /// 登录页地址（面板给一个"打开"按钮）。空串 = 没有登录页可去。
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(optional = nullable))]
    pub login_url: Option<String>,
    /// 分步指引（面板按顺序列出来）。
    pub hint: Vec<String>,
    /// 要填哪些字段。
    pub fields: Vec<CredentialFieldSpec>,
    /// 过期时刻（Unix 毫秒）。过期后提交会被拒绝并告知"重新发起"。
    pub expires_at_ms: i64,
}

/// 已存凭证的**元信息**——绝不含值。
///
/// 面板列表、`RequestCredentialList` 只回这个形状。要读明文只有一条路：
/// 模块经 host service 的 [`CredentialStore::get`]。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS))]
pub struct CredentialSummary {
    /// 语义目标（`xiaohongshu`）。
    pub target: String,
    /// 存了哪些**键名**（不含值）。
    pub fields: Vec<String>,
    /// 最后更新时间（Unix 毫秒）。
    pub updated_at_ms: i64,
}

/// 凭证读取面（宿主实现，模块消费）。
///
/// ## 为什么读接口是同步的
///
/// 实现挂在内存表上（写盘在提交时已完成），一次 `get` 是几次哈希查找。做成
/// `async` 会逼每个调用方 `.await`，而那只是语法噪音——真正慢的部分（网络
/// 请求）在调用方那边。
///
/// ## 为什么 `get` 返回明文
///
/// 消费方拿它去发 HTTP 请求（`Cookie: web_session=…`），必须能拿到原值。
/// 加密存储在这里没有意义：同 uid 的进程能读到密钥，也能读到脱敏器的表。
/// 真正的边界是"不离开本机"——由脱敏器（`echo_defs::sanitize`）保证，
/// 本 trait 的实现**必须**在写入时把值登记进去。
pub trait CredentialStore: Send + Sync {
    /// 读某个目标下的全部字段（明文）。未配置返回 `None`。
    fn get(&self, target: &str) -> Option<BTreeMap<String, String>>;

    /// 是否已配置该目标。**优先用它**——只想知道"能不能干活"的地方不该
    /// 触碰明文。
    fn has(&self, target: &str) -> bool;

    /// 已配置目标的元信息清单（不含值）。按 `target` 字典序。
    fn list(&self) -> Vec<CredentialSummary>;

    /// 撤销某个目标。返回 `true` = 确实删掉了东西。
    ///
    /// 撤销后该值**仍留在脱敏器里**：已经泄漏到日志/会话里的旧值不会因为
    /// 撤销而变得安全，继续打码才是对的（脱敏器本身没有"忘记"接口）。
    fn remove(&self, target: &str) -> bool;

    /// 取该目标的字段填写要求。供面板在"编辑已有凭证"时复用同一份表单定义。
    ///
    /// 未登记的目标返回空——调用方应先用 `RequestCredential` 拿一份请求。
    fn schema(&self, target: &str) -> Vec<CredentialFieldSpec>;
}

/// 凭证的**管理面**（索取 / 提交 / 取消）。
///
/// 与 [`CredentialStore`] 分开是两个理由：
///
/// 1. **权限边界**——读面给模块（"我要干活的凭证"），写面只给命令泵。让模块
///    拿着同一个 trait 等于允许它替用户提交凭证，那和"提示注入能拿到登录态"
///    只差一次诱导；
/// 2. **测试替身的大小**——只想验证"读不到时怎么降级"的地方，不必实现
///    pending 表与 TTL。
///
/// 作为 [`CredentialStore`] 的 supertrait，管理面天然可读：命令泵在提交成功后
/// 要立刻回一份新清单，不必再持两个 `Arc`。
pub trait CredentialAdmin: CredentialStore {
    /// 发起（或复用）一次索取。同目标已有未完成请求时复用那一份。
    fn request(&self, target: &str) -> Result<CredentialRequest, String>;

    /// 提交一次索取；成功返回目标名。
    fn submit(&self, id: &str, values: BTreeMap<String, String>) -> Result<String, String>;

    /// 取消一次索取（不存在的 id 是空操作）。
    fn cancel(&self, id: &str);
}

/// 字段值的校验：必填项都在、没有空串。
///
/// 放在定义层是因为**两端都要用同一套判据**：宿主在提交时校验，模块在
/// 自行构造 `values` 时（测试 / 导入）也该过一遍。各写一遍必然分叉。
pub fn validate_values(
    fields: &[CredentialFieldSpec],
    values: &BTreeMap<String, String>,
) -> Result<(), String> {
    for field in fields.iter().filter(|f| f.required) {
        match values.get(&field.key) {
            None => return Err(format!("缺少必填项：{}", field.label)),
            Some(v) if v.trim().is_empty() => {
                return Err(format!("必填项为空：{}", field.label));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn validate_accepts_when_all_required_present() {
        let fields = vec![
            CredentialFieldSpec::secret_required("web_session", "会话令牌"),
            CredentialFieldSpec::optional("a1", "a1"),
        ];
        assert!(validate_values(&fields, &values(&[("web_session", "abc")])).is_ok());
    }

    #[test]
    fn validate_rejects_missing_required() {
        let fields = vec![CredentialFieldSpec::secret_required(
            "web_session",
            "会话令牌",
        )];
        let err = validate_values(&fields, &values(&[])).expect_err("必须报错");
        // 报的是**给人看的标签**而不是键��：用户不知道 `web_session` 是什么
        assert!(err.contains("会话令牌"), "错误信息应含标签: {err}");
    }

    #[test]
    fn validate_rejects_blank_required() {
        let fields = vec![CredentialFieldSpec::secret_required(
            "web_session",
            "会话令牌",
        )];
        let err =
            validate_values(&fields, &values(&[("web_session", "   ")])).expect_err("必须报错");
        assert!(err.contains("会话令牌"), "错误信息应含标签: {err}");
    }

    #[test]
    fn validate_accepts_blank_optional() {
        let fields = vec![
            CredentialFieldSpec::secret_required("web_session", "会话令牌"),
            CredentialFieldSpec::optional("a1", "a1"),
        ];
        assert!(validate_values(&fields, &values(&[("web_session", "x"), ("a1", "")])).is_ok());
    }
}

//! 凭证库：本机存储 + 脱敏器联动 + 一次性索取请求。
//!
//! ## 这个模块解决什么
//!
//! 面板上越来越多功能要用户自己的登录态（抓第三方站点的内容、访问自建服务）。
//! 它们既不能塞进配置文件（配置会被人**看一眼**，而 cookie 不该被看到），也不能
//! 明文躺在日志里。于是这里是三件事的组合：
//!
//! 1. **一次性索取**：面板发 `RequestCredential { target }`，宿主回一份带分步指引
//!    的请求（`CredentialRequested`），用户填完 `SubmitCredential`。请求有 TTL，
//!    过期即作废——不留一个"随时可提交"的长期入口。
//! 2. **本机存储**：单文件 `credentials.json`，落盘 `0600`。没有加密——同 uid 的
//!    进程总能读到读密钥的路径，加密只是把"读得到"换成"读得到且有钥匙"。
//! 3. **立刻登记脱敏**：提交的每个值马上进 `Redactor`。这是"敢收 cookie"的前提：
//!    从那一刻起它出现在工具结果、LLM 请求、平台外发里都会被替换成占位符。
//!
//! ## 为什么反查表是 `target → id` 而不是 `id → target`
//!
//! 同一 `target` 同时只允许一个未完成请求（[`Vault::request`] 的注释说明了原因）。
//! 反查表让"有没有正在进行的请求"变成一次哈希查找，而不是扫一遍 pending 表；
//! 更关键的是它把这条约束**表达在数据结构里**——没有反查表就得靠调用方自觉。
//!
//! ## 撤销为什么不等于遗忘
//!
//! [`Vault::remove`] 只从存储里删掉条目。值**仍留在脱敏器里**：已经散到会话历史
//! 或日志里的旧值不会因为撤销而变安全，继续打码才是对的。`Redactor` 本身也没有
//! "忘记某个值"的接口，这是刻意的（有了它，一次误调用就能让旧凭证重新可见）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use echo_defs::credential::{
    validate_values, CredentialAdmin, CredentialFieldSpec, CredentialRequest, CredentialStore,
    CredentialSummary,
};
use echo_defs::sanitize::Redactor;

/// 一次索取请求的有效期。
///
/// 5 分钟：够用户去登录页复制 cookie，又不至于让弹层在后台挂一整天。过期后
/// 提交会明确回"请求已过期，请重新发起"，而不是悄悄失败。
const REQUEST_TTL_MS: i64 = 5 * 60 * 1000;

/// 某个凭证目标的定义（面板据此渲染表单）。
///
/// 站点知识放在这里而不是定义层：`echo-defs` 是"面板与模块都看得懂的共享词汇"，
/// 而"小红书要哪几个 cookie 键"是业务事实，会随站点改版而变，不该混进词汇表。
pub struct CredentialTargetSpec {
    /// 语义名（`xiaohongshu`）——也是存储键。
    pub target: &'static str,
    /// 弹层标题。
    pub title: &'static str,
    /// 这段凭证**用来做什么**。必须写清楚：用户没有理由把登录态交给一个
    /// 不说明用途的程序。
    pub description: &'static str,
    /// 登录页（面板给一个"打开"按钮）。
    pub login_url: &'static str,
    /// 分步指引。
    pub hint: &'static [&'static str],
    /// 要填哪些字段。
    pub fields: fn() -> Vec<CredentialFieldSpec>,
}

/// 内置目标表。
///
/// 加一个站点只需要在这里加一项——`RequestCredential` 的参数是语义名，面板
/// 永远不需要知道具体站点要哪些键。
pub const BUILTIN_TARGETS: &[CredentialTargetSpec] = &[CredentialTargetSpec {
    target: "xiaohongshu",
    title: "配置小红书凭证",
    description: "用于按你的账号身份读取笔记内容（标题、正文、图片、视频）。\
                  凭证只存在本机，不会出现在对话或日志里。",
    login_url: "https://www.xiaohongshu.com",
    hint: &[
        "在浏览器里登录小红书（可以顺手点开任意一篇笔记验证）；",
        "按 F12 打开开发者工具，切到「网络」面板；",
        "刷新页面，点任意一条发往 xiaohongshu.com 的请求；",
        "在「请求标头」里找到 Cookie 那一行，复制冒号后面的一整串；",
        "粘贴到下面。只需要 web_session 就够，整串给我更省事。",
    ],
    fields: xiaohongshu_fields,
}];

fn xiaohongshu_fields() -> Vec<CredentialFieldSpec> {
    vec![
        CredentialFieldSpec::secret_required("web_session", "会话令牌 web_session")
            .with_placeholder("从 Cookie 里复制 web_session 的值"),
        CredentialFieldSpec::optional("a1", "a1（设备标识）"),
        CredentialFieldSpec::optional("webId", "webId"),
        CredentialFieldSpec::optional("cookie", "整串 Cookie（推荐，粘这里就够）")
            .with_placeholder("web_session=…; a1=…; webId=…"),
    ]
}

/// 按语义名取目标定义。
pub fn find_target(target: &str) -> Option<&'static CredentialTargetSpec> {
    BUILTIN_TARGETS.iter().find(|t| t.target == target)
}

/// 可用目标清单（错误信息里带上它，用户才知道该填什么）。
pub fn target_names() -> Vec<&'static str> {
    BUILTIN_TARGETS.iter().map(|t| t.target).collect()
}

/// 落盘形状。**刻意扁平**：一个 target 一张键值表，不嵌套、不存 schema
/// （schema 是代码里的常量，存进文件只会和图两份一起漂）。
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct VaultFile {
    #[serde(default)]
    entries: BTreeMap<String, VaultEntry>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct VaultEntry {
    #[serde(default)]
    fields: BTreeMap<String, String>,
    #[serde(default)]
    updated_at_ms: i64,
}

/// 一条进行中的索取请求。
#[derive(Clone)]
struct Pending {
    id: String,
    target: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct State {
    entries: BTreeMap<String, VaultEntry>,
    /// id → 请求（提交时按 id 找）。
    pending: BTreeMap<String, Pending>,
    /// target → id（保证同一目标只有一个未完成请求）。
    by_target: BTreeMap<String, String>,
}

/// 凭证库。
///
/// `redactor` 是 `Option`：嵌入式部署可以不装脱敏器（那时凭证仍能存取，但
/// **不保证**不泄漏到模型上下文——这是部署方的选择，不是本模块的默认）。
pub struct Vault {
    path: Option<PathBuf>,
    state: RwLock<State>,
    redactor: Option<Arc<dyn Redactor>>,
    /// 写盘串行化：两次并发提交不能各自写一份"最新"快照，否则后写的把先写的
    /// 覆盖掉（丢一次凭证，且没有任何报错）。
    write_lock: Mutex<()>,
    /// 一次性请求 id 的序号。
    ///
    /// **不能只靠时间戳**：`cancel` 之后在同一秒内重新索取会生成同一个 id
    /// （`target@秒`），而面板侧是拿 id 做"这份结算归不归当前弹层"的判据——
    /// 重号会让上一轮迟到的 `CredentialResolved` 把新弹层收掉。
    seq: std::sync::atomic::AtomicU64,
    /// 时钟注入点（测试用；生产为 [`now_ms`]）。
    ///
    /// 用 `Box<dyn Fn>` 而不是 `fn()` 指针：测试要**每个用例一个独立时钟**
    /// （`cargo test` 默认多线程并行，共享一个全局时钟会让"过期"用例把别的
    /// 用例一起拨进未来）。`fn()` 指针捕获不了状态，闭包可以。
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl Vault {
    /// 构造并尝试从磁盘加载。
    ///
    /// `path = None` 表示不持久化（测试 / 无配置目录的部署）：功能全在内存里，
    /// 重启即失。这不是"失败"，是显式的部署差异。
    pub fn new(path: Option<PathBuf>, redactor: Option<Arc<dyn Redactor>>) -> Arc<Self> {
        Self::with_clock(path, redactor, Box::new(now_ms))
    }

    fn with_clock(
        path: Option<PathBuf>,
        redactor: Option<Arc<dyn Redactor>>,
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        let vault = Arc::new(Self {
            path,
            state: RwLock::new(State::default()),
            redactor,
            write_lock: Mutex::new(()),
            seq: std::sync::atomic::AtomicU64::new(0),
            clock,
        });
        vault.reload_from_disk();
        vault
    }

    /// 从磁盘读入内存，并把每个已存值登记进脱敏器。
    ///
    /// **重启后也要登记**：脱敏器是进程内的表，重启就空了。不在这里补登记的话，
    /// "重启前存下的 cookie"会重新变得可被模型看见——而这恰恰是最容易被忽略的
    /// 一条路径（第一次提交时是安全的，重启之后就不是了）。
    fn reload_from_disk(&self) {
        let Some(path) = &self.path else { return };
        let Ok(text) = std::fs::read_to_string(path) else {
            // 文件不存在是正常首次运行；其它读错误也不该让 Core 起不来——
            // 凭证坏了只该影响用到凭证的功能。
            return;
        };
        let Ok(file) = serde_json::from_str::<VaultFile>(&text) else {
            tracing::warn!(
                path = %path.display(),
                "凭证文件解析失败，按空库启动（文件保持原样，不会覆盖）"
            );
            return;
        };
        if let Some(redactor) = &self.redactor {
            for (target, entry) in &file.entries {
                for (key, value) in &entry.fields {
                    register_into(redactor.as_ref(), value, target, key);
                }
            }
        }
        if let Ok(mut state) = self.state.write() {
            state.entries = file.entries;
        }
    }

    /// 把当前内存状态写回磁盘（原子替换 + `0600`）。
    fn flush(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let snapshot = {
            let state = self
                .state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            VaultFile {
                entries: state.entries.clone(),
            }
        };
        let text =
            serde_json::to_string_pretty(&snapshot).map_err(|e| format!("凭证序列化失败: {e}"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| format!("写入 {} 失败: {e}", tmp.display()))?;
        // 权限必须在 rename **之前**设：先 rename 再 chmod 会有一个短暂的窗口，
        // 期间文件按 umask（通常 0644）对同机其他用户可读。
        set_private(&tmp)?;
        std::fs::rename(&tmp, path).map_err(|e| format!("替换 {} 失败: {e}", path.display()))?;
        Ok(())
    }

    /// 该目标是否有进行中的索取。
    ///
    /// `#[cfg(test)]`：生产代码用不到它（命令全都走 `CredentialAdmin` 那三个
    /// 方法），留着会是一条永远不执行的死代码。但测试要断言"取消释放了槽"，
    /// 而那是唯一能直接观察 pending 表的方式。
    #[cfg(test)]
    pub fn has_pending(&self, target: &str) -> bool {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_target
            .contains_key(target)
    }
}

impl CredentialAdmin for Vault {
    /// 发起一次索取。同一目标有未完成请求时**复用**它而不是新建。
    ///
    /// 复用的理由：面板重复点了两下（或者用户刷新页面再点），拿到两份 `id`
    /// 不同的同形表单；如果新建，两条 pending 指向同一个存储格，先提交的那份
    /// 会被后提交的覆盖，而用户以为自己在填同一件事。
    fn request(&self, target: &str) -> Result<CredentialRequest, String> {
        let spec = find_target(target).ok_or_else(|| {
            format!(
                "未知的凭证目标：{target}。可用：{}",
                target_names().join(" / ")
            )
        })?;
        let now = (self.clock)();
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // 过期清理：顺手做，而不是靠后台清扫任务——后者要么漏跑，要么
            // 在无 tokio 的运行期（测试）里根本不存在。
            state.pending.retain(|_, p| p.expires_at_ms > now);
            // 借用检查器的锅：不能一边 mutate `by_target` 一边读 `pending`。
            // 先把存活 id 抄出来（几条而已）。
            let alive: std::collections::BTreeSet<String> = state.pending.keys().cloned().collect();
            state.by_target.retain(|_, id| alive.contains(id));
            if let Some(id) = state.by_target.get(target) {
                if let Some(pending) = state.pending.get(id) {
                    return Ok(build_request(spec, &pending.id, pending.expires_at_ms));
                }
            }
            let id = next_id(target, now, &self.seq);
            let expires_at_ms = now + REQUEST_TTL_MS;
            state.pending.insert(
                id.clone(),
                Pending {
                    id: id.clone(),
                    target: target.to_string(),
                    expires_at_ms,
                },
            );
            state.by_target.insert(target.to_string(), id.clone());
            Ok(build_request(spec, &id, expires_at_ms))
        }
    }

    /// 提交一次索取。成功后**先用后存**：校验 → 登记脱敏 → 写盘。
    ///
    /// 顺序的理由：先登记脱敏，值在内存里待过的那一小段时间就已经受保护；
    /// 万一写盘失败，脱敏器里多一条无害的登记，而不是"存了下来但没登记"。
    fn submit(&self, id: &str, values: BTreeMap<String, String>) -> Result<String, String> {
        let now = (self.clock)();
        let target = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(pending) = state.pending.get(id).cloned() else {
                return Err("这次凭证请求已失效（可能已提交过或已取消），请重新发起".to_string());
            };
            if pending.expires_at_ms <= now {
                state.pending.remove(id);
                state.by_target.remove(&pending.target);
                return Err("这次凭证请求已过期，请重新发起".to_string());
            }
            state.pending.remove(id);
            state.by_target.remove(&pending.target);
            pending.target
        };

        let spec = find_target(&target).ok_or_else(|| format!("未知的凭证目标：{target}"))?;
        let fields = (spec.fields)();
        // 只保留声明过的键：面板传上来的东西是不可信输入，未声明的键没有
        // 存储意义（也没有脱敏登记意义）。
        let mut clean: BTreeMap<String, String> = BTreeMap::new();
        for field in &fields {
            if let Some(value) = values.get(&field.key) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    clean.insert(field.key.clone(), trimmed.to_string());
                }
            }
        }
        validate_values(&fields, &clean)?;

        if let Some(redactor) = &self.redactor {
            for (key, value) in &clean {
                register_into(redactor.as_ref(), value, &target, key);
            }
        }

        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entries.insert(
                target.clone(),
                VaultEntry {
                    fields: clean,
                    updated_at_ms: now,
                },
            );
        }
        self.flush()?;
        Ok(target)
    }

    /// 取消一次索取。不存在的 id 是空操作（面板关弹层时无脑调用）。
    fn cancel(&self, id: &str) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(pending) = state.pending.remove(id) {
            state.by_target.remove(&pending.target);
        }
    }
}

impl CredentialStore for Vault {
    fn get(&self, target: &str) -> Option<BTreeMap<String, String>> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .get(target)
            .map(|e| e.fields.clone())
    }

    fn has(&self, target: &str) -> bool {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .contains_key(target)
    }

    fn list(&self) -> Vec<CredentialSummary> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .iter()
            .map(|(target, entry)| CredentialSummary {
                target: target.clone(),
                // 只回键名。这里如果顺手回了值，面板日志、开发者工具、
                // 错误上报都会成为泄漏路径。
                fields: entry.fields.keys().cloned().collect(),
                updated_at_ms: entry.updated_at_ms,
            })
            .collect()
    }

    fn remove(&self, target: &str) -> bool {
        let removed = {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.entries.remove(target).is_some()
        };
        if removed {
            if let Err(error) = self.flush() {
                tracing::warn!(%error, "撤销凭证后写盘失败：内存已删，磁盘可能仍有旧值");
            }
        }
        removed
    }

    fn schema(&self, target: &str) -> Vec<CredentialFieldSpec> {
        find_target(target)
            .map(|spec| (spec.fields)())
            .unwrap_or_default()
    }
}

/// 登记一个值到脱敏器。
///
/// 过短的值（< 6 字节）不登记：脱敏器按字面值匹配，一个三字符的"秘密"会把
/// 正常文本打成筛子（实现侧也有同样的门槛，这里只是别把噪音传下去）。
fn register_into(redactor: &dyn Redactor, value: &str, target: &str, key: &str) {
    if value.len() < 6 {
        return;
    }
    redactor.register_secret(value, &format!("credential:{target}:{key}"));
}

/// 生成一次性请求 id。
///
/// 目标名 + 秒级时间戳 + 进程内序号：`xiaohongshu@1796985287-3`。
///
/// **不用 UUID**：这个 id 只活 5 分钟、只在一次面板往返里用，可读的 id 在日志里
/// 比一串十六进制有用得多。但**必须带序号**——只靠秒级时间戳的话，取消后同一
/// 秒内重新索取会拿到同一个 id，而面板拿 id 判"这份结算归不归当前弹层"。
fn next_id(target: &str, now: i64, seq: &std::sync::atomic::AtomicU64) -> String {
    let n = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{target}@{}-{n}", now / 1000)
}

fn build_request(spec: &CredentialTargetSpec, id: &str, expires_at_ms: i64) -> CredentialRequest {
    CredentialRequest {
        id: id.to_string(),
        target: spec.target.to_string(),
        title: spec.title.to_string(),
        description: spec.description.to_string(),
        login_url: if spec.login_url.is_empty() {
            None
        } else {
            Some(spec.login_url.to_string())
        },
        hint: spec.hint.iter().map(|s| (*s).to_string()).collect(),
        fields: (spec.fields)(),
        expires_at_ms,
    }
}

/// 落盘文件权限 `0600`。
#[cfg(unix)]
fn set_private(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("设置 {} 权限失败: {e}", path.display()))
}

#[cfg(not(unix))]
fn set_private(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Mutex;

    use echo_defs::sanitize::{PatternError, RedactReport, SecretHit};

    /// 记录登记过哪些值的脱敏器替身。
    ///
    /// 用它来验证「提交即登记」这条不变量——这是"敢收 cookie"的全部依据，
    /// 也是唯一一件能在不跑真 redactor 的情况下测准的事。
    #[derive(Default)]
    struct SpyRedactor {
        registered: Mutex<Vec<(String, String)>>,
    }

    impl SpyRedactor {
        fn values(&self) -> Vec<String> {
            self.registered
                .lock()
                .unwrap()
                .iter()
                .map(|(v, _)| v.clone())
                .collect()
        }

        fn labels(&self) -> Vec<String> {
            self.registered
                .lock()
                .unwrap()
                .iter()
                .map(|(_, l)| l.clone())
                .collect()
        }
    }

    impl Redactor for SpyRedactor {
        fn name(&self) -> &str {
            "spy"
        }
        fn redact(&self, text: &str) -> RedactReport {
            RedactReport {
                text: text.to_string(),
                changed: false,
                hits: Vec::new(),
            }
        }
        fn scan(&self, _text: &str) -> Vec<SecretHit> {
            Vec::new()
        }
        fn register_secret(&self, value: &str, label: &str) {
            self.registered
                .lock()
                .unwrap()
                .push((value.to_string(), label.to_string()));
        }
        fn register_pattern(&self, _name: &str, _pattern: &str) -> Result<(), PatternError> {
            Ok(())
        }
        fn registered_count(&self) -> usize {
            self.registered.lock().unwrap().len()
        }
    }

    /// 每个用例一个独立时钟。
    ///
    /// `cargo test` 默认多线程跑，共享全局时钟会让 `submit_after_expiry_fails`
    /// 把同时执行的别的用例一起拨进未来——它们的凭证"莫名过期"。
    struct TestClock(Arc<AtomicI64>);

    impl TestClock {
        fn new() -> Self {
            Self(Arc::new(AtomicI64::new(1_000_000)))
        }

        fn advance(&self, ms: i64) {
            self.0.fetch_add(ms, Ordering::SeqCst);
        }

        /// 交给 `Vault` 的读取函数（捕获同一个 AtomicI64）。
        fn reader(&self) -> Box<dyn Fn() -> i64 + Send + Sync> {
            let inner = Arc::clone(&self.0);
            Box::new(move || inner.load(Ordering::SeqCst))
        }
    }

    fn vault_with(redactor: Option<Arc<dyn Redactor>>) -> Arc<Vault> {
        Vault::with_clock(None, redactor, TestClock::new().reader())
    }

    /// 需要拨时钟的用例用这个：返回 (vault, clock)，两者共享同一个表。
    fn vault_and_clock(redactor: Option<Arc<dyn Redactor>>) -> (Arc<Vault>, TestClock) {
        let clock = TestClock::new();
        let vault = Vault::with_clock(None, redactor, clock.reader());
        (vault, clock)
    }

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn request_returns_guidance_for_known_target() {
        let vault = vault_with(None);
        let request = vault.request("xiaohongshu").expect("已知目标应成功");
        assert_eq!(request.target, "xiaohongshu");
        // 用户没有理由把登录态交给一个不说明用途的程序
        assert!(!request.description.is_empty(), "必须说明用途");
        assert!(!request.hint.is_empty(), "必须给分步指引");
        assert!(!request.fields.is_empty(), "必须说明要填哪些字段");
        assert!(request.login_url.is_some(), "应带登录页地址");
        assert!(request.expires_at_ms > 1_000_000);
    }

    #[test]
    fn request_rejects_unknown_target_with_available_list() {
        let vault = vault_with(None);
        let error = vault.request("不存在的站点").expect_err("未知目标必须报错");
        // 错误信息要带上可用清单，否则用户不知道该填什么
        assert!(error.contains("xiaohongshu"), "错误应列出可用目标: {error}");
    }

    #[test]
    fn request_reuses_pending_for_same_target() {
        let vault = vault_with(None);
        let first = vault.request("xiaohongshu").unwrap();
        let second = vault.request("xiaohongshu").unwrap();
        // 复用而非新建：两份 id 不同的同形表单会写同一格
        assert_eq!(first.id, second.id);
    }

    #[test]
    fn submit_stores_values_and_registers_them() {
        let spy = Arc::new(SpyRedactor::default());
        let vault = vault_with(Some(spy.clone()));
        let request = vault.request("xiaohongshu").unwrap();
        let target = vault
            .submit(&request.id, values(&[("web_session", "abc123def456")]))
            .expect("提交应成功");
        assert_eq!(target, "xiaohongshu");
        assert_eq!(
            vault.get("xiaohongshu").unwrap().get("web_session"),
            Some(&"abc123def456".to_string())
        );
        // 提交即登记——这是"敢收 cookie"的全部依据
        assert!(spy.values().contains(&"abc123def456".to_string()));
        let labels = spy.labels();
        assert!(
            labels.iter().any(|l| l.contains("xiaohongshu")),
            "登记标签应可定位到目标: {labels:?}"
        );
    }

    #[test]
    fn submit_without_required_field_fails_and_stores_nothing() {
        let vault = vault_with(None);
        let request = vault.request("xiaohongshu").unwrap();
        let error = vault
            .submit(&request.id, values(&[("a1", "only-optional")]))
            .expect_err("缺必填项必须报错");
        assert!(error.contains("web_session"), "错误应点名缺哪项: {error}");
        // 不存半份凭证
        assert!(!vault.has("xiaohongshu"));
    }

    #[test]
    fn submit_after_expiry_fails() {
        let (vault, clock) = vault_and_clock(None);
        let request = vault.request("xiaohongshu").unwrap();
        clock.advance(REQUEST_TTL_MS + 1);
        let error = vault
            .submit(&request.id, values(&[("web_session", "abc123def456")]))
            .expect_err("过期必须报错");
        assert!(error.contains("过期"), "应明确说过期: {error}");
    }

    #[test]
    fn submit_with_unknown_id_fails() {
        let vault = vault_with(None);
        let error = vault
            .submit("xiaohongshu@0", values(&[("web_session", "x")]))
            .expect_err("未知 id 必须报错");
        assert!(error.contains("失效") || error.contains("过期"), "{error}");
    }

    #[test]
    fn submit_drops_undeclared_keys() {
        let vault = vault_with(None);
        let request = vault.request("xiaohongshu").unwrap();
        vault
            .submit(
                &request.id,
                values(&[("web_session", "abc123def456"), ("随便编的键", "x")]),
            )
            .unwrap();
        // 面板传上来的是不可信输入：未声明的键没有存储意义
        assert!(!vault.get("xiaohongshu").unwrap().contains_key("随便编的键"));
    }

    #[test]
    fn list_returns_key_names_only() {
        let vault = vault_with(None);
        let request = vault.request("xiaohongshu").unwrap();
        vault
            .submit(&request.id, values(&[("web_session", "abc123def456")]))
            .unwrap();
        let items = vault.list();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].target, "xiaohongshu");
        assert_eq!(items[0].fields, vec!["web_session".to_string()]);
        // 关键不变量：清单里不能出现值本身（面板日志 / devtools / 错误上报
        // 都会成为泄漏路径）
        let serialized = serde_json::to_string(&items).unwrap();
        assert!(
            !serialized.contains("abc123def456"),
            "清单泄漏了值: {serialized}"
        );
    }

    #[test]
    fn remove_clears_entry_but_value_stays_redacted() {
        let spy = Arc::new(SpyRedactor::default());
        let vault = vault_with(Some(spy.clone()));
        let request = vault.request("xiaohongshu").unwrap();
        vault
            .submit(&request.id, values(&[("web_session", "abc123def456")]))
            .unwrap();
        assert!(vault.remove("xiaohongshu"));
        assert!(!vault.has("xiaohongshu"));
        // 撤销 ≠ 遗忘：已经散到会话历史里的旧值不会因为撤销而变安全
        assert!(spy.values().contains(&"abc123def456".to_string()));
    }

    #[test]
    fn remove_missing_target_is_idempotent() {
        let vault = vault_with(None);
        assert!(!vault.remove("xiaohongshu"));
    }

    #[test]
    fn cancel_releases_the_slot() {
        let vault = vault_with(None);
        let request = vault.request("xiaohongshu").unwrap();
        assert!(vault.has_pending("xiaohongshu"));
        vault.cancel(&request.id);
        assert!(!vault.has_pending("xiaohongshu"));
        // 取消后重新发起：拿到的是新 id（旧的已失效）
        let again = vault.request("xiaohongshu").unwrap();
        assert_ne!(again.id, request.id);
    }

    #[test]
    fn short_values_are_not_registered_as_secrets() {
        // 三字符的"秘密"会把正常文本打成筛子：脱敏器按字面匹配
        let spy = Arc::new(SpyRedactor::default());
        let vault = vault_with(Some(spy.clone()));
        let request = vault.request("xiaohongshu").unwrap();
        vault
            .submit(
                &request.id,
                values(&[("a1", "abc"), ("web_session", "abc123def456")]),
            )
            .unwrap();
        assert!(!spy.values().contains(&"abc".to_string()));
        assert!(spy.values().contains(&"abc123def456".to_string()));
    }

    #[test]
    fn schema_matches_request_fields() {
        let vault = vault_with(None);
        let request = vault.request("xiaohongshu").unwrap();
        let keys: Vec<String> = vault
            .schema("xiaohongshu")
            .into_iter()
            .map(|f| f.key)
            .collect();
        let request_keys: Vec<String> = request.fields.into_iter().map(|f| f.key).collect();
        assert_eq!(keys, request_keys, "编辑已有凭证要复用同一份表单定义");
    }

    /// 落盘 + 重启这条路径：最容易漏的是「重启后没把值补登记进脱敏器」。
    #[test]
    fn persists_to_disk_with_private_mode_and_reregisters_on_reload() {
        let dir = std::env::temp_dir().join(format!("echo-cred-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("credentials.json");

        let spy1 = Arc::new(SpyRedactor::default());
        let clock = TestClock::new();
        let vault = Vault::with_clock(Some(path.clone()), Some(spy1.clone()), clock.reader());
        let request = vault.request("xiaohongshu").unwrap();
        vault
            .submit(&request.id, values(&[("web_session", "persist-me-please")]))
            .unwrap();
        assert!(path.exists(), "提交后必须落盘");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "凭证文件必须是 0600，实际 {mode:o}");
        }

        // 重启：新进程、空脱敏器
        let spy2 = Arc::new(SpyRedactor::default());
        let reloaded = Vault::with_clock(Some(path.clone()), Some(spy2.clone()), clock.reader());
        assert_eq!(
            reloaded.get("xiaohongshu").unwrap().get("web_session"),
            Some(&"persist-me-please".to_string())
        );
        // 不补登记的话，"重启前存下的 cookie"会重新对模型可见
        assert!(
            spy2.values().contains(&"persist-me-please".to_string()),
            "重启后必须重新登记进脱敏器"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_does_not_take_down_startup() {
        let dir = std::env::temp_dir().join(format!("echo-cred-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        std::fs::write(&path, "{ this is not json").unwrap();

        // 凭证坏了只该影响用到凭证的功能，不该让 Core 起不来
        let vault = Vault::with_clock(Some(path.clone()), None, TestClock::new().reader());
        assert!(!vault.has("xiaohongshu"));
        // 也不该顺手覆盖用户的文件（里面可能是手工修到一半的内容）
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ this is not json"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

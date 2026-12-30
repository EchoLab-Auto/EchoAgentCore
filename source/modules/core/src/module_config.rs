//! 模块的**数据目录 / 配置回写 / 凭证**三个宿主服务。
//!
//! ## 这个模块解决什么
//!
//! 在此之前，`modules.toml` 的 `[module.config]` 同时承担三种角色，而它们的要求
//! 完全不同：
//!
//! | 角色 | 变更频率 | 该由谁改 |
//! |---|---|---|
//! | 部署决策（跑不跑、跑哪个命令） | 以周计 | 运维手写 |
//! | 业务配置（服务端地址、默认频道） | 随时 | **用户**（面板） |
//! | 凭证（token、cookie） | 随时，且必须保密 | 用户，但**不能明文进配置** |
//!
//! 前两行挤在同一个文件里，于是"面板上改一项配置"要么写运维文件（下次升级被覆盖），
//! 要么各自发明一套落盘约定（三个模块三种路径、三种权限做法、三种环境变量回退链）。
//! 第三行更糟：框架自己的文档要每个模块各写一遍"凭证别放这里"。
//!
//! 这里给三件事各一个**明确的落点**：
//!
//! 1. **数据目录**：`$XDG_DATA_HOME/echo-agent-core/modules/<module-id>/`，宿主创建
//!    并以 `ECHO_MODULE_DATA_DIR` 环境变量下发给子进程。模块不再自己拼路径。
//! 2. **配置回写**：同一目录下的 `config.json`（0600）是**用户覆盖层**。合并优先级
//!    `config.json > modules.toml [module.config]`，由宿主在握手前算好、照旧经
//!    `Hello.config` 下发——**模块代码零改动**就能拿到用户改过的值。
//! 3. **凭证**：同目录的 `secrets.json`（0600），经 `HostCall service = "secrets"`
//!    读写、按模块隔离，且**写入即登记脱敏**（`Redactor`）——它不会出现在工具结果、
//!    LLM 请求、平台外发里。
//!
//! ## 为什么覆盖层与运维配置分开、而不是让模块自己写
//!
//! 配置真值只能有一处。模块自己写文件的话，`modules.toml` 里的值仍是"真值"，
//! 下次握手又把它覆盖回去，两份必然打架。分成"运维基线 + 用户覆盖层"之后：
//! **清空覆盖层 = 回到运维定的值**，语义唯一且可解释。
//!
//! ## 生效时机
//!
//! `config.set` 写盘后**不重启 Core**：`ReloadModules` 会重读覆盖层并按需替换
//! 模块。`config` 服务与运行时共享运维基线，在每轮对账后一起更新。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use echo_defs::sanitize::Redactor;
use serde_json::{json, Map, Value};

/// 模块数据目录的根（`<data home>/echo-agent-core/modules`）。
///
/// 与 Core 自己的状态目录同源（`XDG_DATA_HOME`，缺省 `~/.local/share`）：备份
/// 一个目录就能把"用户的模块配置与凭证"全带走，不用去打听每个模块各存哪。
pub fn modules_data_root() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("echo-agent-core").join("modules")
}

/// 某个模块的数据目录。
pub fn module_data_dir(module_id: &str) -> PathBuf {
    modules_data_root().join(module_id)
}

/// 数据目录 -> 用户覆盖层文件。
pub fn config_override_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.json")
}

/// 数据目录 -> 凭证文件。
pub fn secrets_path(data_dir: &Path) -> PathBuf {
    data_dir.join("secrets.json")
}

/// 为模块准备数据目录（幂等）。返回目录路径。
///
/// 目录以 0700 创建：里面有凭证文件，同机其它用户不该能列出来。
pub fn ensure_module_dir(module_id: &str) -> std::io::Result<PathBuf> {
    if module_id.contains('/') || module_id.contains("..") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("module id `{module_id}` 不能用作目录名"),
        ));
    }
    let dir = module_data_dir(module_id);
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 已存在的目录也要收紧（可能是旧版本以默认权限建的）。
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

/// 读一个 0600 的 JSON 对象（不存在 = 空表）。
fn read_json_object(path: &Path) -> Result<Map<String, Value>, (String, String)> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if text.trim().is_empty() {
                return Ok(Map::new());
            }
            match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Err((
                    "invalid_file".to_string(),
                    format!("{} 不是 JSON 对象", path.display()),
                )),
                Err(error) => Err((
                    "invalid_file".to_string(),
                    format!("{} 解析失败：{error}", path.display()),
                )),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(error) => Err((
            "read_failed".to_string(),
            format!("读取 {} 失败：{error}", path.display()),
        )),
    }
}

/// 原子写一个 0600 的 JSON 对象（先写临时文件再 rename）。
fn write_json_object(path: &Path, value: &Map<String, Value>) -> Result<(), (String, String)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            (
                "write_failed".to_string(),
                format!("创建 {} 失败：{error}", parent.display()),
            )
        })?;
    }
    let text = serde_json::to_string_pretty(&Value::Object(value.clone())).map_err(|error| {
        (
            "serialize_failed".to_string(),
            format!("序列化失败：{error}"),
        )
    })?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, text).map_err(|error| {
        (
            "write_failed".to_string(),
            format!("写 {} 失败：{error}", temporary.display()),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        (
            "write_failed".to_string(),
            format!("替换 {} 失败：{error}", path.display()),
        )
    })
}

/// 把用户覆盖层叠到运维基线之上（**浅合并**：顶层键逐个覆盖）。
///
/// 浅合并而不是深合并：配置键通常是一整项（`address` / `default_channel`），
/// 深合并会在"用户想整体替换一个对象"时留下运维层的残留键——那种"我以为改掉了"
/// 的错觉比少一个键更难查。
pub fn merge_config(base: Value, overrides: &Map<String, Value>) -> Value {
    if overrides.is_empty() {
        return base;
    }
    let mut merged = match base {
        Value::Object(map) => map,
        other => {
            // 基线不是对象（`[module.config]` 只写了一个标量）：覆盖层没法叠，
            // 原样保留基线并另放一个键——不静默丢弃任何一边。
            let mut map = Map::new();
            map.insert("_base".to_string(), other);
            map
        }
    };
    for (key, value) in overrides {
        merged.insert(key.clone(), value.clone());
    }
    Value::Object(merged)
}

/// 读出某个模块的**有效配置**（运维基线 + 用户覆盖），供握手前下发。
///
/// 失败时退回基线：一个坏掉的 `config.json` 不该让模块起不来——它是用户可编辑
/// 的文件，出错要能让用户在面板里看到并修，而不是把整个模块弄挂。
pub fn effective_config(module_id: &str, base: &Value) -> Value {
    let path = config_override_path(&module_data_dir(module_id));
    match read_json_object(&path) {
        Ok(overrides) => merge_config(base.clone(), &overrides),
        Err((code, message)) => {
            tracing::warn!(
                module = %module_id,
                path = %path.display(),
                %code,
                %message,
                "模块配置覆盖层读取失败；本次按运维基线启动"
            );
            base.clone()
        }
    }
}

/// 只存原始配置，不把用户覆盖写回基线，否则 `reset` 无法撤销覆盖。
pub(crate) type ConfigBases = BTreeMap<String, Value>;

#[derive(Default)]
struct ConfigState {
    bases: ConfigBases,
    /// 热替换失败时，磁盘覆盖层也可能已变，旧基线叠新覆盖并不是旧实例拿到的值。
    /// 仅对这些模块保留实际生效的配置，直到再次对账或用户明确写入 / 重置。
    retained: BTreeMap<String, Value>,
}

/// 配置服务（`HostCall service = "config"`）。
///
/// 方法契约：
/// - `get` → `{config: {...}, overrides: {...}}`（合并结果 / 用户层原文；热替换失败时
///   `config` 仍为旧实例的有效值，`overrides` 如实返回尚未生效的用户层）
/// - `set {values: {...}}` → `{saved: true, restart_required: true}`
/// - `reset` → `{cleared: true, restart_required: true}`（清空用户层 = 回到运维值）
/// - `diagnose` → `{data_dir, overrides: [键名], secret_keys: n}`（**不含任何值**）
///
/// **一个服务实例服务全部模块**：`HostCall` 的 `service` 字段是模块自己写的
/// 固定字符串（`"config"`），注册表按名字只放得下一份。隔离靠
/// `CallContext::caller`——调用者的模块 id 由宿主填（模块伪造不了），用它去查
/// 各自的覆盖层。
pub struct ModuleConfigService {
    state: RwLock<ConfigState>,
}

impl ModuleConfigService {
    pub fn new(bases: ConfigBases) -> Self {
        Self {
            state: RwLock::new(ConfigState {
                bases,
                ..ConfigState::default()
            }),
        }
    }

    /// 对账结束后一次换表，缺席的 id 自然移除。只有热替换失败保留旧基线；
    /// 启动 / 重启失败时 ModuleSet 已记下新规格，下一次会重试。
    pub fn publish_bases(&self, mut bases: ConfigBases, retained: BTreeMap<String, Value>) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for id in retained.keys() {
            if let Some(old) = state.bases.remove(id) {
                bases.insert(id.clone(), old);
            }
        }
        *state = ConfigState { bases, retained };
    }

    fn config_for(&self, module_id: &str, overrides: &Map<String, Value>) -> Value {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(config) = state.retained.get(module_id) {
            return config.clone();
        }
        let base = state
            .bases
            .get(module_id)
            .cloned()
            .unwrap_or_else(|| json!({}));
        merge_config(base, overrides)
    }

    fn clear_retained(&self, module_id: &str) {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retained
            .remove(module_id);
    }
}

#[async_trait::async_trait]
impl echo_module_host::AsyncHostService for ModuleConfigService {
    async fn call(
        &self,
        cx: echo_module_host::CallContext,
        method: &str,
        payload: Value,
    ) -> Result<Value, (String, String)> {
        let module_id = cx.caller;
        let path = config_override_path(&module_data_dir(&module_id));
        let overrides = read_json_object(&path)?;
        match method {
            "get" => Ok(json!({
                "config": self.config_for(&module_id, &overrides),
                "overrides": Value::Object(overrides),
            })),
            "set" => {
                let values = payload
                    .get("values")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        (
                            "invalid_payload".to_string(),
                            "set 需要 {values: object}".to_string(),
                        )
                    })?;
                // 合并而不是整份替换：面板改一个字段时不该把其它字段抹掉。
                let mut merged = overrides;
                for (key, value) in values {
                    merged.insert(key.clone(), value.clone());
                }
                write_json_object(&path, &merged)?;
                self.clear_retained(&module_id);
                Ok(json!({
                    "saved": true,
                    // 生效要等模块下次握手（重启的是**这个模块**，不是 Core）。
                    "restart_required": true,
                }))
            }
            // 诊断：这个模块有哪些用户覆盖键、数据目录在哪、存了几个凭证。
            // **不含任何值**——面板上一次点开就能看，不必担心把凭证摊开。
            "diagnose" => Ok(json!({
                "data_dir": module_data_dir(&module_id).display().to_string(),
                "overrides": override_keys(&module_id),
                "secret_keys": read_json_object(&secrets_path(&module_data_dir(&module_id)))
                    .map(|map| map.len())
                    .unwrap_or(0),
            })),
            "reset" => {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err((
                            "write_failed".to_string(),
                            format!("删除 {} 失败：{error}", path.display()),
                        ))
                    }
                }
                self.clear_retained(&module_id);
                Ok(json!({ "cleared": true, "restart_required": true }))
            }
            other => Err((
                "method_not_found".to_string(),
                format!("unknown config method: {other}"),
            )),
        }
    }
}

/// 凭证服务（`HostCall service = "secrets"`）。
///
/// 方法契约：
/// - `get {key}` → `{value: "…"}`（不存在 = `{value: null}`）
/// - `set {key, value}` → `{saved: true}`
/// - `remove {key}` → `{removed: bool}`
/// - `list` → `{keys: [...]}`（**只有键名，永不含值**）
///
/// 三条纪律（这个服务存在的全部理由）：
/// 1. **按模块隔离**：文件在模块自己的数据目录，`caller` 决定是哪一个；
/// 2. **永不进配置**：`config.json` / `modules.toml` / 模块清单接口都不含它；
/// 3. **写入即脱敏**：`set` 的值立刻进 `Redactor`，此后出现在工具结果、LLM
///    请求、平台外发里都会被替换成占位符。撤销只删存储，**不**从脱敏器里
///    删除（已散出去的旧值不会因为撤销而变安全）。
pub struct ModuleSecretsService {
    redactor: Option<Arc<dyn Redactor>>,
}

impl ModuleSecretsService {
    pub fn new(redactor: Option<Arc<dyn Redactor>>) -> Self {
        Self { redactor }
    }
}

#[async_trait::async_trait]
impl echo_module_host::AsyncHostService for ModuleSecretsService {
    async fn call(
        &self,
        cx: echo_module_host::CallContext,
        method: &str,
        payload: Value,
    ) -> Result<Value, (String, String)> {
        // 隔离靠宿主填的 `caller`（模块伪造不了）：它只可能读写自己数据目录下
        // 的那一个文件。
        let module_id = cx.caller;
        let path = secrets_path(&module_data_dir(&module_id));
        let mut secrets = read_json_object(&path)?;
        match method {
            "get" => {
                let key = required_key(&payload)?;
                Ok(json!({ "value": secrets.get(&key).cloned().unwrap_or(Value::Null) }))
            }
            "set" => {
                let key = required_key(&payload)?;
                let value = payload
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        (
                            "invalid_payload".to_string(),
                            "set 需要 {key, value: string}".to_string(),
                        )
                    })?;
                secrets.insert(key.clone(), Value::String(value.to_string()));
                write_json_object(&path, &secrets)?;
                // 立刻登记脱敏：「敢收凭证」的前提是它从这一刻起就不会被打印。
                if let Some(redactor) = &self.redactor {
                    redactor.register_secret(value, &format!("{module_id}/{key}"));
                }
                Ok(json!({ "saved": true }))
            }
            "remove" => {
                let key = required_key(&payload)?;
                let removed = secrets.remove(&key).is_some();
                if removed {
                    write_json_object(&path, &secrets)?;
                }
                Ok(json!({ "removed": removed }))
            }
            // 只回键名：`list` 若带值，面板一次诊断调用就能把凭证摊在屏幕上。
            "list" => Ok(json!({
                "keys": secrets.keys().cloned().collect::<Vec<_>>(),
            })),
            other => Err((
                "method_not_found".to_string(),
                format!("unknown secrets method: {other}"),
            )),
        }
    }
}

fn required_key(payload: &Value) -> Result<String, (String, String)> {
    payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            (
                "invalid_payload".to_string(),
                "此方法需要 {key: string}".to_string(),
            )
        })
}

/// 环境变量名：宿主为每个子进程模块注入的数据目录。
pub const DATA_DIR_ENV: &str = "ECHO_MODULE_DATA_DIR";

/// 给一个模块准备启动用的环境变量（数据目录）。
///
/// 只在能建出目录时注入：建不出来就明确告警并不注入，让模块按自己的兜底路径
/// 走——静默注入一个不存在的路径会让它第一次写文件时才失败，离原因更远。
pub fn data_dir_env(module_id: &str) -> Option<(String, String)> {
    match ensure_module_dir(module_id) {
        Ok(dir) => Some((DATA_DIR_ENV.to_string(), dir.to_string_lossy().to_string())),
        Err(error) => {
            tracing::warn!(
                module = %module_id,
                %error,
                "模块数据目录创建失败；不注入 ECHO_MODULE_DATA_DIR"
            );
            None
        }
    }
}

/// 把配置与凭证两个服务装进宿主服务表（**每个名字一个实例**，见上面的隔离说明）。
pub fn services_for(
    config: Arc<ModuleConfigService>,
    redactor: Option<Arc<dyn Redactor>>,
) -> Vec<(&'static str, Arc<dyn echo_module_host::AsyncHostService>)> {
    vec![
        (
            "config",
            config as Arc<dyn echo_module_host::AsyncHostService>,
        ),
        (
            "secrets",
            Arc::new(ModuleSecretsService::new(redactor))
                as Arc<dyn echo_module_host::AsyncHostService>,
        ),
    ]
}

/// 一个模块在数据目录里已有哪些覆盖键。
pub fn override_keys(module_id: &str) -> Vec<String> {
    read_json_object(&config_override_path(&module_data_dir(module_id)))
        .map(|map| map.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_module_host::{AsyncHostService, CallContext};

    #[test]
    fn merge_is_shallow_and_user_wins() {
        let base = json!({"address": "ws://ops", "timeout": 5, "nested": {"a": 1}});
        let mut overrides = Map::new();
        overrides.insert("address".to_string(), json!("ws://user"));
        let merged = merge_config(base, &overrides);
        assert_eq!(merged["address"], "ws://user");
        assert_eq!(merged["timeout"], 5, "没被覆盖的键必须保留");
        assert_eq!(merged["nested"]["a"], 1);
    }

    #[test]
    fn empty_overrides_keep_base_untouched() {
        let base = json!({"a": 1});
        assert_eq!(merge_config(base.clone(), &Map::new()), base);
    }

    /// 覆盖层的增删改：写一个键不影响别的键；清空回到基线。
    #[tokio::test]
    async fn set_and_reset_round_trip() {
        // 模块 id 带 pid：并发跑测试不互撞，也不需要伪造数据根。
        let module_id = format!("t{}", std::process::id());
        let service = ModuleConfigService::new(BTreeMap::from([(
            module_id.clone(),
            json!({"address": "ws://ops"}),
        )]));
        let cx = || CallContext {
            caller: module_id.clone(),
        };

        service
            .call(cx(), "set", json!({"values": {"address": "ws://user"}}))
            .await
            .expect("set");
        let got = service.call(cx(), "get", json!({})).await.expect("get");
        assert_eq!(got["config"]["address"], "ws://user");
        assert_eq!(got["overrides"]["address"], "ws://user");

        service
            .call(cx(), "set", json!({"values": {"timeout": 9}}))
            .await
            .expect("set 第二个键");
        let got = service.call(cx(), "get", json!({})).await.expect("get");
        assert_eq!(got["config"]["address"], "ws://user", "之前的覆盖不该丢");
        assert_eq!(got["config"]["timeout"], 9);

        let diagnosed = service
            .call(cx(), "diagnose", json!({}))
            .await
            .expect("diagnose");
        assert_eq!(diagnosed["overrides"], json!(["address", "timeout"]));

        service.call(cx(), "reset", json!({})).await.expect("reset");
        let got = service.call(cx(), "get", json!({})).await.expect("get");
        assert_eq!(
            got["config"]["address"], "ws://ops",
            "清空覆盖 = 回到运维值"
        );

        let _ = std::fs::remove_dir_all(module_data_dir(&module_id));
    }

    /// 凭证：值能读回、`list` 只有键名、文件是 0600。
    #[tokio::test]
    async fn secrets_store_values_but_list_only_keys() {
        let module_id = format!("s{}", std::process::id());
        let service = ModuleSecretsService::new(None);
        let cx = CallContext {
            caller: module_id.clone(),
        };
        service
            .call(cx, "set", json!({"key": "token", "value": "abc123"}))
            .await
            .expect("set");

        let cx = CallContext {
            caller: module_id.clone(),
        };
        let got = service
            .call(cx, "get", json!({"key": "token"}))
            .await
            .expect("get");
        assert_eq!(got["value"], "abc123");

        let cx = CallContext {
            caller: module_id.clone(),
        };
        let listed = service.call(cx, "list", json!({})).await.expect("list");
        assert_eq!(listed["keys"], json!(["token"]));
        assert!(
            listed.get("value").is_none(),
            "list 绝不能返回值——一次诊断调用就能把凭证摊在屏幕上"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(secrets_path(&module_data_dir(&module_id)))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "凭证文件必须只有主可读写");
        }

        let _ = std::fs::remove_dir_all(module_data_dir(&module_id));
    }

    /// 两个模块的凭证互不可见（隔离靠 `caller`，不是靠模块自觉）。
    #[tokio::test]
    async fn secrets_are_isolated_per_module() {
        let first = format!("i1-{}", std::process::id());
        let second = format!("i2-{}", std::process::id());
        let service = ModuleSecretsService::new(None);

        service
            .call(
                CallContext {
                    caller: first.clone(),
                },
                "set",
                json!({"key": "token", "value": "only-first"}),
            )
            .await
            .expect("set");

        let got = service
            .call(
                CallContext {
                    caller: second.clone(),
                },
                "get",
                json!({"key": "token"}),
            )
            .await
            .expect("get");
        assert_eq!(got["value"], Value::Null, "另一个模块读不到这条凭证");

        let _ = std::fs::remove_dir_all(module_data_dir(&first));
        let _ = std::fs::remove_dir_all(module_data_dir(&second));
    }

    /// 模块 id 里的 `/` 不许把目录撑到别处去。
    #[test]
    fn module_id_cannot_escape_data_root() {
        let error = ensure_module_dir("../../etc").expect_err("路径穿越必须被拒");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// 坏的覆盖层文件不让模块起不来：按基线启动并告警。
    #[test]
    fn broken_override_falls_back_to_base() {
        let module_id = format!("b{}", std::process::id());
        let dir = ensure_module_dir(&module_id).expect("mkdir");
        std::fs::write(config_override_path(&dir), "{not json").expect("write");
        let effective = effective_config(&module_id, &json!({"address": "ws://ops"}));
        assert_eq!(effective["address"], "ws://ops");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! 协议侧入口：把各 MCP server 的工具注册成宿主的工具贡献。
//!
//! # 时序（由框架的 `serve_stdio` 决定，这里只能顺从）
//!
//! ```text
//! Hello（带 [module.config]） → configure() → contributions() → Register → Ready
//!                                  ↑ 只有这里能异步干活        ↑ 同步、必须已有结果
//! ```
//!
//! 所以工具清单必须在 `configure` 里备好。而宿主的**握手总超时是 5 秒**，
//! `npx -y` 冷启动动辄十几秒——两头夹击之下只有一条路：
//!
//! 1. 读缓存，先把工具表填上（第二次启动立刻就有全表）；
//! 2. 并发拉起所有 server，在 `startup_budget_ms` 内谁先报出工具表谁就用真的
//!    覆盖缓存；
//! 3. 预算到了就返回，没就绪的那些留给后台监督循环慢慢连。
//!
//! 第 3 步是关键取舍：**宁可在握手时少等，也不要因为一个慢 server 让整个
//! 模块被宿主判超时**（那会让所有 server 一起消失，包括本来就健康的那些）。

use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};

use echo_defs::capability::{CapabilityDecl, ToolDecl};
use echo_module_sdk::echo_module_api::{Contribution, ModuleManifestClaim};
use echo_module_sdk::{async_trait, HostClient, InvokeOutcome, InvokeRequest, ModuleHandler};
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::cache::{self, ToolCache};
use crate::client::{ServerHandle, ToolsSink};
use crate::config::ModuleConfig;
use crate::invoke;
use crate::tools::{CacheBinding, ToolTable};

/// 宿主侧的贡献分类（定义层常量，2026-12 能力统一后由 `echo-defs` 提供）。
///
/// 从 `echo-agent.tool` 改成 `echo-agent.capability`：一条贡献可以装该 server
/// 的**全部**工具，不必每工具一条。旧分类宿主仍然认，但新代码不该再用。
pub use echo_defs::capability::CAPABILITY_KIND as TOOL_KIND;

/// 进程外形态的来源标签（面板据此把工具归到"外部"）。
pub const EXTERNAL_TAG: &str = "outside";

/// 协议侧 MCP 模块。
pub struct McpModule {
    /// 当前生效的配置（`configure` 之后）。
    config: std::sync::Mutex<ModuleConfig>,
    /// 工具表 + 缓存落盘绑定（`contributions()` 同步读它）。
    sink: std::sync::Mutex<Option<Arc<ToolsSink>>>,
    /// 各 server 的句柄（`invoke` 按名找）。
    handles: std::sync::Mutex<Vec<Arc<ServerHandle>>>,
    /// 监督任务句柄：重新 `configure` 时先 abort，避免两代任务同时改同一张表。
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    /// `on_ready` 交付的宿主句柄（v1 不主动 Emit，留着给后续版本）。
    host: std::sync::Mutex<Option<HostClient>>,
}

impl Default for McpModule {
    fn default() -> Self {
        Self::new()
    }
}

impl McpModule {
    pub fn new() -> Self {
        Self {
            config: std::sync::Mutex::new(ModuleConfig::default()),
            sink: std::sync::Mutex::new(None),
            handles: std::sync::Mutex::new(Vec::new()),
            tasks: std::sync::Mutex::new(Vec::new()),
            host: std::sync::Mutex::new(None),
        }
    }

    /// 处理目录：`[module.config] data_dir` > 环境变量 > 工作目录下 `mcp/`。
    ///
    /// 环境变量排第二是给"必须在 exec 之前就知道"的部署留的后门；`Hello.config`
    /// 握手后才到，而缓存要在第一次 `configure` 里读。
    fn resolve_data_dir(config: &ModuleConfig) -> PathBuf {
        if let Some(dir) = config
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return PathBuf::from(dir);
        }
        if let Some(dir) = std::env::var_os("ECHO_MCP_DATA_DIR") {
            let dir = PathBuf::from(dir);
            if !dir.as_os_str().is_empty() {
                return dir;
            }
        }
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("mcp")
    }

    /// 当前工具表快照（`contributions()` 与 `invoke()` 用）。
    fn table(&self) -> ToolTable {
        self.sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|sink| sink.snapshot())
            .unwrap_or_else(|| ToolTable::new(crate::config::DEFAULT_TOOL_PREFIX))
    }

    fn handle(&self, server: &str) -> Option<Arc<ServerHandle>> {
        self.handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|handle| handle.name == server)
            .cloned()
    }

    /// 正在生效的配置（`configure` 解析后的那份）副本：面板管理命令读它。
    pub(crate) fn running_config(&self) -> ModuleConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 当前各 server 的句柄快照（只有启用的 server 才有句柄）。
    pub(crate) fn handles_snapshot(&self) -> Vec<Arc<ServerHandle>> {
        self.handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// `on_ready` 交付的宿主回呼句柄（写配置 / 读覆盖层用）。
    pub(crate) fn host_client(&self) -> Option<HostClient> {
        self.host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 清掉上一代监督任务（重复 `configure` 时）。
    fn abort_tasks(&self) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for task in tasks.drain(..) {
            task.abort();
        }
    }
}

#[async_trait]
impl ModuleHandler for McpModule {
    /// 解析配置、读缓存、并发拉起 server、在预算内等到尽量多的工具表。
    ///
    /// 配置非法 → `Err`（宿主按启动失败处理，日志里有完整原因）。这是刻意的：
    /// 拼错的配置静默生效只会让"工具为什么不见了"变成一个查不出来的问题。
    async fn configure(&self, config: Value) -> Result<(), String> {
        let parsed = ModuleConfig::parse(&config)?;
        self.abort_tasks();

        let data_dir = Self::resolve_data_dir(&parsed);
        let cache_path = cache::cache_path(&data_dir);
        let mut cache = ToolCache::load(&cache_path);
        let active: Vec<_> = parsed.active_servers().cloned().collect();
        let keep: Vec<String> = active.iter().map(|spec| spec.name.clone()).collect();
        cache.retain_servers(&keep);

        // 1) 缓存预填：慢 server 的第二次启动靠它拿到完整工具表。
        let mut table = ToolTable::new(parsed.tool_prefix.clone());
        table.seed_from_cache(&cache, &active);
        let cached_tools = table.entries().len();

        let sink = ToolsSink::new(
            table,
            CacheBinding::new(Some(cache_path.clone())),
        );
        *self
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&sink));

        // 2) 并发拉起：每个 server 一个监督任务，永不返回。
        // 从 0 起：每完成一次"首次尝试"（成功或失败）由监督任务 +1。
        // 初始值千万不能给成 `active.len()`——那会让下面的等待循环第一轮就
        // 认为"全都有了"，握手立刻带一张空工具表返回（实测踩过）。
        let settled = Arc::new(AtomicUsize::new(0));
        let totals = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        let mut tasks = Vec::new();
        for spec in &active {
            totals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let handle = ServerHandle::new(spec.clone(), Arc::clone(&settled));
            handles.push(Arc::clone(&handle));
            let on_tools = Arc::clone(&sink);
            tasks.push(tokio::spawn(async move {
                handle.supervise(on_tools).await;
            }));
        }
        *self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = handles;
        *self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tasks;
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = parsed.clone();

        // 3) 预算内尽量等：`settled` 是"首次尝试有结果"的计数，不等于成功——
        //    失败的也该早点放行，别把预算全花在一个永远起不来的 server 上。
        let total = totals.load(std::sync::atomic::Ordering::SeqCst);
        if total > 0 {
            let deadline = Instant::now() + Duration::from_millis(parsed.startup_budget_ms);
            loop {
                let done = settled.load(std::sync::atomic::Ordering::SeqCst) >= total;
                if done || Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        let live = self.table().entries().len();
        tracing::info!(
            servers = total,
            cached_tools,
            live_tools = live,
            data_dir = %data_dir.display(),
            "MCP 模块就绪"
        );
        Ok(())
    }

    fn manifest_claim(&self) -> Option<ModuleManifestClaim> {
        let manifest = crate::manifest(env!("CARGO_PKG_VERSION"));
        Some(
            ModuleManifestClaim::new(manifest.id, manifest.kind)
                .with_name(manifest.name)
                .with_version(manifest.version)
                .with_description(manifest.description)
                .with_tag(EXTERNAL_TAG),
        )
    }

    async fn on_ready(&self, host: HostClient) {
        *self
            .host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(host);
    }

    /// 工具贡献：一条工具一个 `Custom{kind:"echo-agent.tool"}`。
    ///
    /// **MCP 工具没有自己的「包」**：它们一律归属某个模块——server 显式配了
    /// `module` 就归它（如 prodoc → `echo-agent.prodoc`），没配的默认归本模块
    /// （`echo-agent.mcp`，即「MCP 客户端」）。`package` 与 `module` 都写归属
    /// 模块 id：`module` 驱动宿主门控（**随模块的人格勾选**，不看工具的
    /// `enabled_tools` / `disabled_tools`，面板也没有独立开关、折叠显示在模块
    /// 名下）；`package` 只是"包 = 模块"的统一标签（面板工具页按包分组时显示
    /// 模块名）。
    fn contributions(&self) -> Vec<Contribution> {
        let config = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let timeout_secs = config
            .servers
            .iter()
            .map(|spec| (spec.name.clone(), spec.call_timeout_secs))
            .collect::<std::collections::BTreeMap<_, _>>();
        // server → 归属模块：显式 `module` 优先（`prodoc` → `echo-agent.prodoc`），
        // 没写 / 空白的默认是 **本模块** `echo-agent.mcp`。
        let owner_of = |server: &str| -> String {
            config
                .servers
                .iter()
                .find(|spec| spec.name == server)
                .and_then(|spec| spec.module.as_deref())
                .map(str::trim)
                .filter(|module| !module.is_empty())
                .unwrap_or(crate::MODULE_ID)
                .to_string()
        };
        let table = self.table();
        let mut contributions: Vec<Contribution> = table
            .entries()
            .iter()
            .map(|entry| {
                let owner = owner_of(&entry.server);
                let decl = ToolDecl {
                    name: entry.exposed.clone(),
                    description: invoke::describe_tool(entry),
                    parameters: entry.input_schema.clone(),
                    category: "module".into(),
                    // 包 = 模块：MCP 工具不属于自己独立的 `mcp:<server>` 包。
                    package: Some(owner.clone()),
                    // 归属模块：随模块的人格勾选生效（没有独立开关）。
                    module: Some(owner),
                    // 声明的超时就是模块自己的超时：宿主的外圈守卫据此放宽到
                    // hint + 15s，模块才能在超时后给出"哪个 server 超时了"。
                    timeout_hint_secs: timeout_secs.get(&entry.server).copied(),
                    visible_reply: false,
                };
                // 一个工具一条贡献：宿主按名字寻址 `invoke`，名字即地址。
                let payload = echo_defs::capability::encode(&[CapabilityDecl::Tool(decl)]);
                Contribution::Custom {
                    kind: TOOL_KIND.to_string(),
                    name: entry.exposed.clone(),
                    payload,
                }
            })
            .collect();
        // 面板管理命令（`InvokeModuleOp`，见 `admin`）：不是工具，不进工具表——
        // `Contribution::Command` 只登记方法名与说明。
        contributions.extend(crate::admin::command_contributions());
        contributions
    }

    async fn invoke(&self, req: InvokeRequest) -> InvokeOutcome {
        let exposed = req.contribution.as_str();
        // 面板管理命令先分流：它们不在工具表里（上面 `invoke` 的查表路径找不到）。
        if crate::admin::is_admin_method(exposed) {
            return crate::admin::handle(self, exposed, req.payload).await;
        }
        let Some(entry) = self.table().find(exposed).cloned() else {
            return InvokeOutcome::Error {
                code: "mcp_unknown_tool".to_string(),
                message: format!(
                    "没有这个 MCP 工具：{exposed}。它可能来自一个已经从配置里移除的 server（改完配置后在面板重载模块配置，或重启 Core）"
                ),
            };
        };
        let Some(handle) = self.handle(&entry.server) else {
            return InvokeOutcome::Error {
                code: "mcp_unknown_server".to_string(),
                message: format!("MCP server「{}」不在当前配置里", entry.server),
            };
        };
        let peer = match handle.peer().await {
            Ok(peer) => peer,
            Err(message) => {
                return InvokeOutcome::Error {
                    code: "mcp_unavailable".to_string(),
                    message,
                }
            }
        };

        let arguments = match req.payload {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            other => {
                return InvokeOutcome::Error {
                    code: "mcp_bad_arguments".to_string(),
                    message: format!("参数必须是 JSON 对象，收到：{other}"),
                }
            }
        };
        let params = rmcp::model::CallToolRequestParams::new(entry.original.clone())
            .with_arguments(arguments);

        let timeout = Duration::from_secs(handle.spec.call_timeout_secs);
        let called = tokio::time::timeout(timeout, peer.call_tool(params)).await;
        let result = match called {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                return InvokeOutcome::Error {
                    code: "mcp_call_failed".to_string(),
                    message: format!(
                        "MCP server「{}」的工具「{}」调用失败：{error}",
                        entry.server, entry.original
                    ),
                }
            }
            Err(_) => {
                return InvokeOutcome::Error {
                    code: "mcp_timeout".to_string(),
                    message: format!(
                        "MCP server「{}」的工具「{}」超过 {} 秒没有返回（可在 modules.toml 的 call_timeout_secs 调整）",
                        entry.server, entry.original, handle.spec.call_timeout_secs
                    ),
                }
            }
        };

        let max_bytes = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .max_result_bytes;
        let mut mapped = invoke::map_content(
            &result.content,
            result.structured_content.as_ref(),
            max_bytes,
        );
        mapped.is_error = result.is_error.unwrap_or(false);

        if mapped.is_error {
            // server 报的工具级错误：这是"工具说它失败了"，不是"我们没调到"。
            // 用 `Error` 回，宿主会把它渲染成失败的工具行——与内置工具一致。
            return InvokeOutcome::Error {
                code: "mcp_tool_error".to_string(),
                message: if mapped.text.is_empty() {
                    "MCP 工具返回失败（server 未给原因）".to_string()
                } else {
                    mapped.text
                },
            };
        }

        InvokeOutcome::Ok {
            text: mapped.text,
            images: mapped.images,
            result: Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn w2_owner_is_per_server_not_per_tool() {
        // 只装内存表，不 configure、不读缓存、不启动 server。
        let config = ModuleConfig::parse(&json!({"servers": [
            {"name":"plain", "command":"stub"},
            {"name":"docs", "command":"stub", "module":" echo-agent.prodoc "}
        ]}))
        .unwrap();
        let mut table = ToolTable::new(config.tool_prefix.clone());
        for spec in config.active_servers() {
            let tools = ["read", "list"]
                .into_iter()
                .map(|name| {
                    serde_json::from_value(json!({"name":name, "inputSchema":{"type":"object"}}))
                        .unwrap()
                })
                .collect();
            table.install(spec, tools);
        }
        let module = McpModule::new();
        *module.config.lock().unwrap() = config;
        *module.sink.lock().unwrap() = Some(ToolsSink::new(table, CacheBinding::new(None)));
        let mut seen = std::collections::BTreeSet::new();
        for contribution in module.contributions() {
            let Contribution::Custom { name, payload, .. } = contribution else {
                continue;
            };
            let decls = echo_defs::capability::decode(&payload).unwrap();
            assert_eq!(decls.len(), 1);
            let tool = decls[0].as_tool().unwrap();
            let owner = match name.as_str() {
                "mcp__plain__read" | "mcp__plain__list" => crate::MODULE_ID,
                "mcp__docs__read" | "mcp__docs__list" => "echo-agent.prodoc",
                _ => panic!("unexpected tool: {name}"),
            };
            assert_eq!(tool.name, name);
            assert_eq!(tool.module.as_deref(), Some(owner));
            assert_eq!(tool.package.as_deref(), Some(owner));
            assert!(seen.insert(name));
        }
        assert_eq!(seen.len(), 4);
    }

    /// 无配置 = 无工具 = 合法部署（模块挂着，工具表里什么都不出现）。
    ///
    /// 「什么都不贡献」只对**工具**成立：面板管理命令（`mcp.servers*`）恒在——
    /// 一个 server 都没配时，面板正是靠它把第一条配置写进来。
    #[tokio::test]
    async fn empty_config_contributes_no_tools() {
        let module = McpModule::new();
        module.configure(Value::Null).await.expect("空配置合法");
        let contributions = module.contributions();
        assert!(
            !contributions
                .iter()
                .any(|c| matches!(c, Contribution::Custom { .. })),
            "空配置不应贡献任何工具：{contributions:?}"
        );
        let commands: Vec<&str> = contributions
            .iter()
            .filter_map(|c| match c {
                Contribution::Command(command) => Some(command.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            commands,
            vec![
                crate::admin::LIST_METHOD,
                crate::admin::SET_METHOD,
                crate::admin::RESET_METHOD
            ]
        );
    }

    /// 拼错的配置必须让 `configure` 失败——宿主会把它记成启动失败并打日志，
    /// 比"工具莫名消失"好查得多。
    #[tokio::test]
    async fn invalid_config_is_rejected() {
        let module = McpModule::new();
        let error = module
            .configure(json!({"servers": [{"name": "x"}]}))
            .await
            .unwrap_err();
        assert!(error.contains("缺少 command"), "{error}");
    }

    /// 缓存能在握手阶段就给出工具表——这是慢 server 唯一可用的补救。
    #[tokio::test]
    async fn cache_seeds_contributions_before_any_server_answers() {
        let dir = std::env::temp_dir().join(format!(
            "echo-mcp-serve-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // 先造一份缓存：模拟"上一次启动时这个 server 报过工具"。
        let spec = crate::config::ServerSpec {
            name: "fs".into(),
            module: None,
            transport: crate::config::TransportKind::Stdio,
            command: Some("/nonexistent/mcp-fs".into()),
            url: None,
            headers: Default::default(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            call_timeout_secs: 5,
            enabled: true,
        };
        let mut writer = ToolTable::new("mcp__");
        writer.install(
            &spec,
            vec![serde_json::from_value(json!({
                "name": "read",
                "description": "读文件",
                "inputSchema": {"type": "object"}
            }))
            .expect("Tool 的线格式")],
        );
        writer.to_cache().save(&cache::cache_path(&dir));

        let module = McpModule::new();
        module
            .configure(json!({
                "data_dir": dir.to_string_lossy(),
                "startup_budget_ms": 200,
                "servers": [{
                    "name": "fs",
                    "command": "/nonexistent/mcp-fs",
                    "args": [],
                    "call_timeout_secs": 5
                }]
            }))
            .await
            .expect("配置合法");

        // server 永远起不来，但缓存里的工具必须在握手时就看得见。
        let contributions = module.contributions();
        let tools: Vec<&Contribution> = contributions
            .iter()
            .filter(|c| matches!(c, Contribution::Custom { .. }))
            .collect();
        assert_eq!(tools.len(), 1, "工具只该有缓存里那一个：{contributions:?}");
        let Contribution::Custom { name, payload, .. } = tools[0] else {
            panic!("必须是 Custom 贡献");
        };
        assert_eq!(name, "mcp__fs__read");
        // 2026-12 能力统一：载荷是 `{"capabilities": [ <tool decl> ]}`，
        // 不再是"一个平面对象 = 一个工具"。
        let decls = echo_defs::capability::decode(payload).expect("载荷必须是能力数组");
        assert_eq!(decls.len(), 1);
        let tool = decls[0].as_tool().expect("必须是工具声明");
        assert_eq!(tool.name, "mcp__fs__read");
        // MCP 工具没有自己的包：默认归属本模块（MCP 客户端）。
        assert_eq!(tool.package.as_deref(), Some(crate::MODULE_ID));
        assert_eq!(tool.module.as_deref(), Some(crate::MODULE_ID));
        assert_eq!(tool.timeout_hint_secs, Some(5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// server 配了 `module`（归属模块）时，工具声明带上 `module` 与同名 `package`
    /// （包 = 模块）：宿主据此把它当「随模块人格勾选生效」的 MCP 工具（面板不出
    /// 独立开关）。
    #[tokio::test]
    async fn module_attached_server_declares_owner_module() {
        let dir = std::env::temp_dir().join(format!(
            "echo-mcp-serve-mod-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let spec = crate::config::ServerSpec {
            name: "prodoc".into(),
            module: Some("echo-agent.prodoc".into()),
            transport: crate::config::TransportKind::Stdio,
            command: Some("/nonexistent/prodoc".into()),
            url: None,
            headers: Default::default(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            call_timeout_secs: 5,
            enabled: true,
        };
        let mut writer = ToolTable::new("mcp__");
        writer.install(
            &spec,
            vec![serde_json::from_value(json!({
                "name": "prodoc_check",
                "description": "检查文档群",
                "inputSchema": {"type": "object"}
            }))
            .expect("Tool 的线格式")],
        );
        writer.to_cache().save(&cache::cache_path(&dir));

        let module = McpModule::new();
        module
            .configure(json!({
                "data_dir": dir.to_string_lossy(),
                "startup_budget_ms": 200,
                "servers": [{
                    "name": "prodoc",
                    "module": "echo-agent.prodoc",
                    "command": "/nonexistent/prodoc",
                    "args": [],
                    "call_timeout_secs": 5
                }]
            }))
            .await
            .expect("配置合法");

        let contributions = module.contributions();
        let tool_contributions: Vec<&Contribution> = contributions
            .iter()
            .filter(|c| matches!(c, Contribution::Custom { .. }))
            .collect();
        assert_eq!(tool_contributions.len(), 1, "{contributions:?}");
        let Contribution::Custom { payload, .. } = tool_contributions[0] else {
            panic!("必须是 Custom 贡献");
        };
        let decls = echo_defs::capability::decode(payload).expect("能力载荷");
        let tool = decls[0].as_tool().expect("工具声明");
        assert_eq!(tool.name, "mcp__prodoc__prodoc_check");
        assert_eq!(
            tool.package.as_deref(),
            Some("echo-agent.prodoc"),
            "包 = 归属模块（不再有 mcp:<server> 独立包）"
        );
        assert_eq!(
            tool.module.as_deref(),
            Some("echo-agent.prodoc"),
            "归属模块：随该模块的人格勾选生效"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 未知工具给出可执行的说明（"改配置后重载模块配置"），不是一个空错误。
    #[tokio::test]
    async fn unknown_tool_error_is_actionable() {
        let module = McpModule::new();
        module.configure(Value::Null).await.unwrap();
        let outcome = module
            .invoke(InvokeRequest {
                call_id: "c1".into(),
                contribution: "mcp__nope__x".into(),
                ctx: Default::default(),
                payload: json!({}),
            })
            .await;
        match outcome {
            InvokeOutcome::Error { code, message } => {
                assert_eq!(code, "mcp_unknown_tool");
                assert!(message.contains("重载模块配置"), "{message}");
            }
            other => panic!("应为 Error，实际 {other:?}"),
        }
    }
}

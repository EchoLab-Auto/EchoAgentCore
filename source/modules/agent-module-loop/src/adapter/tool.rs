//! # 远程工具适配（`echo-module-adapter`）
//!
//! 把模块的工具声明（[`ToolDecl`]）桥接为宿主侧
//! [`echo_defs::tool::Tool`]——无论模块是 inproc 还是子进程，经此适配后
//! 的用法与内置工具完全一致（注册进 `ToolRegistry` 即可被模型调用）。
//!
//! ## 为什么在 adapter crate 而不在 `echo-module-host`
//!
//! 本适配器认识 `echo-defs` 的 `Tool` trait——那是**agent 领域词汇**。
//! 宿主（`echo-module-host`）必须保持领域中立：它只认协议（
//! `echo-module-api`），因此能把「模块机制」整体复用到任何 Rust 服务上。
//! 适配器是「把远程调用伪装成本地 trait 对象」的那一层，属于 agent 框架侧；
//! 外迁后 `echo-module-host` 的 echo-* 依赖收窄到 `api` + `loader`，
//! 由 `scripts/deps-policy.txt` 与 `module_dependency_direction.rs` 双门禁守着。
//!
//! ## 调用上下文（`__session_id` 过渡桥）
//!
//! `Tool::execute` 签名不携带会话上下文；本模块实例按过渡约定从参数中读取
//! `__session_id` / `__team_id` / `__branch_id`（若存在），**从发给模块的
//! payload 中剥离**后放入 [`InvokeContext`]。当宿主循环后续改为向远程工具
//! 注入这些键（替代硬编码特判）时，本桥自动生效。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use echo_defs::tool::{Tool, ToolError, ToolResult};

use echo_defs::capability::{CapabilityDecl, ToolDecl};
use echo_module_host::api::{InvokeContext, InvokeOutcome};
use echo_module_host::ModuleHandle;

/// 模块工具在宿主侧的 `Tool` 模块实例。
pub struct RemoteTool {
    handle: ModuleHandle,
    contribution: ToolDecl,
}

impl RemoteTool {
    /// 以已启动的模块句柄 + 工具贡献构造模块实例。
    pub fn new(handle: ModuleHandle, contribution: ToolDecl) -> Self {
        Self {
            handle,
            contribution,
        }
    }
    /// 贡献声明的所属包 id（注册进 `ToolRegistry` 时用于前端按包分组）。
    pub fn package(&self) -> Option<&str> {
        self.contribution.package.as_deref()
    }
    /// 贡献声明的归属模块 id（`ToolDecl.module`：模块附带接入的 MCP 工具随
    /// 这个模块的人格勾选生效，没有独立开关）。
    pub fn module(&self) -> Option<&str> {
        self.contribution.module.as_deref()
    }
}

/// 从参数中剥离上下文键，返回（剥离后的 payload, 上下文）。
fn split_context(mut args: Value) -> (Value, InvokeContext) {
    let mut ctx = InvokeContext::default();
    if let Some(obj) = args.as_object_mut() {
        let take = |obj: &mut serde_json::Map<String, Value>, key: &str| {
            obj.remove(key).and_then(|v| v.as_str().map(str::to_string))
        };
        ctx.session_id = take(obj, "__session_id");
        ctx.team_id = take(obj, "__team_id");
        ctx.branch_id = take(obj, "__branch_id");
    }
    (args, ctx)
}

#[async_trait]
impl Tool for RemoteTool {
    fn name(&self) -> &str {
        &self.contribution.name
    }

    fn description(&self) -> &str {
        &self.contribution.description
    }

    fn category(&self) -> &'static str {
        // 贡献里的 category 是 String，本 trait 要求 &'static str；远程工具
        // 统一归入 "module" 分组（前端显示为「模块」类）。
        "module"
    }

    fn parameters(&self) -> Value {
        self.contribution.parameters.clone()
    }

    fn timeout_hint(&self, _arguments: &Value) -> Option<Duration> {
        self.contribution.timeout_hint_secs.map(Duration::from_secs)
    }

    async fn execute(&self, arguments: Value) -> Result<String, ToolError> {
        let result = self.execute_rich(arguments).await?;
        Ok(result.text)
    }

    /// 带上下文的执行：**这是外部模块工具拿到会话 / 人格的唯一途径**。
    ///
    /// 此前只有 `execute`（签名不带上下文），于是 RemoteTool 只能从参数里捞
    /// `__session_id` / `__team_id`——而执行链早已改成"覆写 `execute_in`
    /// 直接拿上下文"，不再往参数里注入那些键。结果：远程工具永远拿不到会话，
    /// 一切按会话隔离的状态（清单！）全部落到 `__global` 一个桶里。
    ///
    /// 这里把 `ToolContext` 映射成协议侧 `InvokeContext`：模块与宿主之间
    /// 只有这一种身份传递方式（参数是模型可见面，**不可**当身份用）。
    async fn execute_in(
        &self,
        cx: &echo_defs::tool::ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        // 参数里残留的旧式上下文键仍要剥掉：它们是模型可见面，不可信。
        let (payload, mut ctx) = split_context(arguments);
        ctx.session_id = Some(cx.session_id.clone()).filter(|id| !id.is_empty());
        ctx.team_id = cx.team_id.clone().filter(|id| !id.is_empty());
        ctx.branch_id = Some(cx.branch_id.clone()).filter(|id| !id.is_empty());
        let outcome = self
            .handle
            .invoke(&self.contribution.name, ctx, payload)
            .await;
        match outcome {
            InvokeOutcome::Ok {
                text,
                images,
                result,
            } => Ok(ToolResult::with_images(
                if text.is_empty() && !result.is_null() {
                    result.to_string()
                } else {
                    text
                },
                images,
            )),
            InvokeOutcome::Error { code, message } => {
                Err(ToolError::Execution(format!("{message} ({code})")))
            }
        }
    }

    async fn execute_rich(&self, arguments: Value) -> Result<ToolResult, ToolError> {
        let (payload, ctx) = split_context(arguments);
        let outcome = self
            .handle
            .invoke(&self.contribution.name, ctx, payload)
            .await;
        match outcome {
            InvokeOutcome::Ok {
                text,
                images,
                result,
            } => {
                // 结构化结果（W1.1，模块实例 op 场景）不进工具面：文本为空时以
                // JSON 文本兜底（防静默丢数据），非空文本保持原文。
                let text = if text.is_empty() && !result.is_null() {
                    result.to_string()
                } else {
                    text
                };
                Ok(ToolResult::with_images(text, images))
            }
            InvokeOutcome::Error { code, message } => {
                Err(ToolError::Execution(format!("{message} ({code})")))
            }
        }
    }
}

/// 模块句柄的工具视图（扩展 trait）。
///
/// 用扩展 trait 而非 `impl ModuleHandle`：`ModuleHandle` 定义在
/// `echo-module-host`，跨 crate 不能为它添加 inherent 方法——而「工具贡献
/// → `Tool` trait 对象」这层适配**必须**留在认识 `echo-defs` 的 crate 里。
pub trait ModuleHandleTools {
    /// 把本模块的全部工具贡献包装为模块实例（未注册工具贡献的模块返回空表）。
    fn remote_tools(&self) -> Vec<Arc<RemoteTool>>;
}

impl ModuleHandleTools for ModuleHandle {
    /// 工具声明是**能力表的一个投影**（见 [`ModuleHandleCapabilities`]）。
    ///
    /// 此前这里直接遍历贡献、只认 `echo-agent.tool`；现在走统一能力读取面，
    /// 于是发 [`CAPABILITY_KIND`](echo_defs::capability::CAPABILITY_KIND) 的
    /// 模块也能提供工具，而旧分类由同一条路兼容解出。
    ///
    /// [`ModuleHandleCapabilities`]: crate::adapter::capabilities::ModuleHandleCapabilities
    fn remote_tools(&self) -> Vec<Arc<RemoteTool>> {
        use crate::adapter::capabilities::ModuleHandleCapabilities;
        self.capabilities()
            .into_iter()
            .filter_map(|decl| match decl {
                CapabilityDecl::Tool(tool) => {
                    Some(Arc::new(RemoteTool::new(self.clone(), tool)))
                }
                CapabilityDecl::Skill(_) => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_module_host::api::{ModuleToHost, Register, Welcome, PROTOCOL_NAME, PROTOCOL_VERSION};
    use echo_module_host::inproc::{InprocIo, InprocModule, InprocTransport};
    use echo_module_host::ModuleSpec;
    use echo_module_host::ModuleSupervisor;
    use serde_json::json;

    /// 测试模块：注册 `add` 工具（返回两数之和）；`boom` 触发错误；
    /// 其余调用回 `unknown: <name>` 错误。
    struct CalcModule;

    impl InprocModule for CalcModule {
        fn run(
            self: Box<Self>,
            mut io: InprocIo,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(async move {
                while let Some(msg) = io.recv().await {
                    match msg {
                        echo_module_host::api::HostToModule::Hello(hello) => {
                            let _ = io
                                .send(ModuleToHost::Welcome(Welcome {
                                    protocol: PROTOCOL_NAME.into(),
                                    version: PROTOCOL_VERSION,
                                    module_id: hello.module_id,
                                    capabilities: vec!["tools".into()],
                                }))
                                .await;
                            let _ = io
                                .send(ModuleToHost::Register(Register {
                                    manifest: None,
                                    contributions: vec![crate::adapter::contract::capability_contribution(&[
                                        CapabilityDecl::Tool(
                                            ToolDecl::new("add", "两数之和")
                                                .with_parameters(json!({"type": "object"}))
                                                .with_timeout_hint(5),
                                        ),
                                    ])],
                                }))
                                .await;
                            let _ = io.send(ModuleToHost::Ready).await;
                        }
                        echo_module_host::api::HostToModule::Invoke(inv) => {
                            let outcome = match inv.contribution.as_str() {
                                "add" => {
                                    let a = inv.payload["a"].as_f64().unwrap_or(0.0);
                                    let b = inv.payload["b"].as_f64().unwrap_or(0.0);
                                    InvokeOutcome::ok((a + b).to_string())
                                }
                                "ctx" => InvokeOutcome::ok(format!(
                                    "session={}",
                                    inv.ctx.session_id.as_deref().unwrap_or("-")
                                )),
                                other => InvokeOutcome::Error {
                                    code: "unknown_tool".into(),
                                    message: format!("no such tool: {other}"),
                                },
                            };
                            let _ = io
                                .send(ModuleToHost::InvokeResult(
                                    echo_module_host::api::InvokeResult {
                                        call_id: inv.call_id,
                                        outcome,
                                    },
                                ))
                                .await;
                        }
                        echo_module_host::api::HostToModule::Drain(_) => return,
                        echo_module_host::api::HostToModule::Dispose => return,
                        _ => {}
                    }
                }
            })
        }
    }

    /// 取句柄上报的第一个工具声明（测试里造变体用的基座）。
    fn first_tool_decl(handle: &ModuleHandle) -> ToolDecl {
        use crate::adapter::capabilities::ModuleHandleCapabilities;
        handle
            .capabilities()
            .into_iter()
            .find_map(|decl| match decl {
                CapabilityDecl::Tool(tool) => Some(tool),
                CapabilityDecl::Skill(_) => None,
            })
            .expect("expected tool capability")
    }

    async fn start_handle() -> ModuleHandle {
        let transport =
            InprocTransport::new(|_spec: ModuleSpec| Box::new(CalcModule) as Box<dyn InprocModule>);
        let supervisor = ModuleSupervisor::new();
        supervisor
            .start(
                ModuleSpec {
                    module_id: "calc".into(),
                    config: json!({}),
                    handshake_timeout: None,
                },
                Box::new(transport),
            )
            .await
            .expect("module start")
    }

    #[tokio::test]
    async fn remote_tool_implements_tool_trait() {
        let handle = start_handle().await;
        let tools = handle.remote_tools();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];

        assert_eq!(tool.name(), "add");
        assert_eq!(tool.description(), "两数之和");
        let hint = tool.timeout_hint(&json!({})).expect("timeout hint");
        assert_eq!(hint, Duration::from_secs(5));

        let out = tool.execute(json!({"a": 2, "b": 3})).await.expect("ok");
        assert_eq!(out, "5");
    }

    #[tokio::test]
    async fn remote_tool_maps_module_error() {
        let handle = start_handle().await;
        // 直接造一个指向不存在贡献的模块实例：错误码应透传进 message。
        let mut tc = first_tool_decl(&handle);
        tc.name = "missing".into();
        let tool = RemoteTool::new(handle.clone(), tc);
        let err = tool.execute(json!({})).await.expect_err("error");
        let text = err.to_string();
        assert!(text.contains("unknown_tool"), "got: {text}");
        assert!(text.contains("no such tool: missing"), "got: {text}");
    }

    #[tokio::test]
    async fn context_keys_are_split_from_payload() {
        let handle = start_handle().await;
        let mut tc = first_tool_decl(&handle);
        tc.name = "ctx".into();
        let tool = RemoteTool::new(handle.clone(), tc);
        // __session_id 应进 ctx 且不残留在 payload（模块将回显 session）。
        let out = tool
            .execute(json!({"__session_id": "s-1", "other": true}))
            .await
            .expect("ok");
        assert_eq!(out, "session=s-1");
    }

    #[tokio::test]
    async fn drain_shuts_module_down() {
        let handle = start_handle().await;
        handle
            .drain(Duration::from_secs(2))
            .await
            .expect("drain ok");
    }
}

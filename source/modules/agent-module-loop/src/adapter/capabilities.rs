//! 模块能力的**唯一读取面**：一条贡献 → 一份能力声明。
//!
//! 这里是"模块创建工具和技能"这条链的宿主侧入口。此前工具与技能各有一条
//! 独立的路：
//!
//! ```text
//! tools_of()            → tool_from_custom()  → RemoteTool
//! skills_of()           → skill_from_custom() → Skill
//! ```
//!
//! 两条路各自认一个分类，于是「一个模块同时给工具和技能」必须发两条贡献，
//! 且新增能力种类就得再加一条路。现在两者都是 [`capabilities`] 的投影：
//! 模块发一条 [`CAPABILITY_KIND`] 贡献（内含任意条工具与技能声明），两条路
//! 各自筛自己要的那一半。
//!
//! [`capabilities`]: ModuleHandleCapabilities::capabilities
//! [`CAPABILITY_KIND`]: echo_defs::capability::CAPABILITY_KIND
//!
//! ## 坏载荷的处置
//!
//! 解析失败的贡献**跳过并 warn**，不让一个模块的坏声明把整张能力表清空；
//! 但也不静默——`module` 与原始错误都进日志，因为"某个模块的工具突然消失"
//! 是这类故障唯一的外部表现。

use echo_defs::capability::CapabilityDecl;
use echo_module_host::ModuleHandle;

use crate::adapter::contract::decls_from_custom;

/// 模块句柄的能力读取扩展。
pub trait ModuleHandleCapabilities {
    /// 本模块声明的全部能力（工具 + 技能，按贡献顺序）。
    ///
    /// 三种分类都认：新的 [`CAPABILITY_KIND`](echo_defs::capability::CAPABILITY_KIND)
    /// 与旧的两条各解一条。不属于能力的贡献（实例 / 命令 / 文本块）返回空。
    fn capabilities(&self) -> Vec<CapabilityDecl>;
}

impl ModuleHandleCapabilities for ModuleHandle {
    fn capabilities(&self) -> Vec<CapabilityDecl> {
        let mut out = Vec::new();
        for contribution in self.contributions() {
            match decls_from_custom(&contribution) {
                // 不是能力贡献：实例 / 命令 / 文本块都走这条，静默跳过。
                None => {}
                Some(Ok(decls)) => out.extend(decls),
                Some(Err(error)) => {
                    tracing::warn!(
                        module = %self.module_id(),
                        %error,
                        "模块能力声明解码失败，已跳过该条贡献"
                    );
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_defs::capability::{CapabilityDecl, SkillDecl, ToolDecl};
    use echo_module_host::api::{
        Contribution, HostToModule, ModuleToHost, Register, Welcome, PROTOCOL_NAME,
        PROTOCOL_VERSION,
    };
    use echo_module_host::inproc::{InprocIo, InprocModule, InprocTransport};
    use echo_module_host::{ModuleSpec, ModuleSupervisor};
    use serde_json::json;

    /// 测试模块：按贡献表原样上报（贡献在构造时给定）。
    struct DeclaringModule {
        contributions: Vec<Contribution>,
    }

    impl InprocModule for DeclaringModule {
        fn run(
            self: Box<Self>,
            mut io: InprocIo,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(async move {
                while let Some(msg) = io.recv().await {
                    match msg {
                        HostToModule::Hello(hello) => {
                            let _ = io
                                .send(ModuleToHost::Welcome(Welcome {
                                    protocol: PROTOCOL_NAME.into(),
                                    version: PROTOCOL_VERSION,
                                    module_id: hello.module_id,
                                    capabilities: vec![],
                                }))
                                .await;
                            let _ = io
                                .send(ModuleToHost::Register(Register {
                                    manifest: None,
                                    contributions: self.contributions.clone(),
                                }))
                                .await;
                            let _ = io.send(ModuleToHost::Ready).await;
                        }
                        HostToModule::Invoke(inv) => {
                            let _ = io
                                .send(ModuleToHost::InvokeResult(
                                    echo_module_host::api::InvokeResult {
                                        call_id: inv.call_id,
                                        outcome: echo_module_host::api::InvokeOutcome::ok("ok"),
                                    },
                                ))
                                .await;
                        }
                        HostToModule::Drain(_) | HostToModule::Dispose => return,
                        _ => {}
                    }
                }
            })
        }
    }

    async fn start_handle(contributions: Vec<Contribution>) -> ModuleHandle {
        let transport = InprocTransport::new(move |_spec: ModuleSpec| {
            Box::new(DeclaringModule {
                contributions: contributions.clone(),
            }) as Box<dyn InprocModule>
        });
        let supervisor = ModuleSupervisor::new();
        supervisor
            .start(
                ModuleSpec {
                    module_id: "cap-demo".into(),
                    config: json!({}),
                    handshake_timeout: None,
                },
                Box::new(transport),
            )
            .await
            .expect("module start")
    }

    /// 一条新分类贡献里的工具与技能必须都被读到——这是第 2 批的核心。
    #[tokio::test]
    async fn one_contribution_yields_tool_and_skill() {
        let handle = start_handle(vec![crate::adapter::contract::capability_contribution(
            &[
                CapabilityDecl::Tool(ToolDecl::new("echo", "回显")),
                CapabilityDecl::Skill(SkillDecl::new("正文", "demo")),
            ],
        )])
        .await;
        assert_eq!(
            handle.capabilities(),
            vec![
                CapabilityDecl::Tool(ToolDecl::new("echo", "回显")),
                CapabilityDecl::Skill(SkillDecl::new("正文", "demo")),
            ]
        );
    }

    /// 旧分类仍然被认（兼容窗口在这一层生效于两条投影）。
    #[tokio::test]
    async fn legacy_tool_contribution_is_still_a_capability() {
        use crate::adapter::contract::ToolContribution;
        let handle = start_handle(vec![ToolContribution {
            name: "sum".into(),
            description: "求和".into(),
            parameters: json!({"type": "object"}),
            category: "module".into(),
            timeout_hint_secs: None,
            package: None,
            visible_reply: false,
        }
        .into_custom()])
        .await;
        let capabilities = handle.capabilities();
        assert_eq!(capabilities.len(), 1);
        assert_eq!(capabilities[0].as_tool().map(|t| t.name.as_str()), Some("sum"));
    }

    /// 非能力贡献（实例）不产出任何声明——不能把它们的载荷当工具解。
    #[tokio::test]
    async fn instance_contribution_is_not_a_capability() {
        let handle = start_handle(vec![Contribution::Custom {
            kind: "echo-agent.instance".into(),
            name: "qq".into(),
            payload: json!({"name": "qq", "platform": "qq"}),
        }])
        .await;
        assert!(
            handle.capabilities().is_empty(),
            "实例贡献不该产出能力：{:?}",
            handle.capabilities()
        );
    }
}

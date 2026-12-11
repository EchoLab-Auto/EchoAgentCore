//! `prodoc_check` 工具的**宿主侧代理**。
//!
//! 检查逻辑在模块仓（`agent-module-prodoc` 的 `check` 模块，命令
//! `ProDocCheck`）。宿主这边只留一个转发壳，理由与 `workspace` 工具相同：
//!
//! 1. 工具清单是宿主的注册表（`ToolRegistry`），模型看到的是那里的条目；
//! 2. 工具调用带 [`ToolContext`]（`team_id`），模块侧的检查是**按人格**取
//!    store/配置的，上下文得由宿主补进载荷。
//!
//! ## 为什么把报告再排版一遍
//!
//! 命令回执里是结构化的 `issues`。直接把 JSON 丢给模型能省一层代码，但模型
//! 读一屏 JSON 再去数"有几条错误"是在浪费 token，而且容易漏掉中间的条目。
//! 所以按级别分组、每行一条，最后给一句结论——模型要的是"有没有问题、在哪"。
//!
//! 结论措辞刻意区分两件事：**检查失败**（目录打不开 / 不在白名单）与
//! **检查出问题**（文档图有断链）。前者是工具错误，后者是正常结果——文档
//! 里有未完成的草稿是常态，不该让模型以为工具坏了。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use echo_defs::tool::{Tool, ToolContext, ToolError, ToolResult};

use crate::modules::ModuleHost;

/// 暴露给模型的工具名。
pub const TOOL_NAME: &str = "prodoc_check";

/// 转发到 prodoc 模块 `ProDocCheck` 命令的宿主代理。
pub struct ProDocCheckTool {
    host: Arc<ModuleHost>,
}

impl ProDocCheckTool {
    pub fn new(host: Arc<ModuleHost>) -> Self {
        Self { host }
    }
}

#[async_trait]
impl Tool for ProDocCheckTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }

    fn description(&self) -> &str {
        "检查 ProDoc 文档群（一棵 Markdown 目录）的文档图：断链、连线自身、\
         重复 id、循环连线、孤立文档、空正文、超长文档、缺参数区、只声明单轴坐标。\
         `root` 必须是 Core 配置允许的文档根（模块 `roots`，缺省只有家目录）。\
         返回按级别分组的清单与一句结论。"
    }

    fn category(&self) -> &'static str {
        "module"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "root": {
                    "type": "string",
                    "description": "文档根绝对路径（必须在模块配置的 roots 内）"
                }
            },
            "required": ["root"]
        })
    }

    async fn execute(&self, arguments: Value) -> Result<String, ToolError> {
        Ok(self.execute_rich(arguments).await?.text)
    }

    async fn execute_rich(&self, arguments: Value) -> Result<ToolResult, ToolError> {
        self.execute_in(&ToolContext::default(), arguments).await
    }

    async fn execute_in(
        &self,
        context: &ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        let mut payload = arguments;
        if let (Some(team_id), Some(object)) = (context.team_id.as_deref(), payload.as_object_mut())
        {
            object.insert("team_id".into(), Value::String(team_id.to_string()));
        }
        let outcome = self
            .host
            .dispatch_raw(agent_module_prodoc::commands::CHECK_COMMAND, payload)
            .await;
        match outcome {
            None => Err(ToolError::Execution(
                "prodoc 模块未启用（该智能体未挂载 ProDoc 文档群）".into(),
            )),
            Some(Err(message)) => Err(ToolError::Execution(message)),
            Some(Ok(receipt)) => Ok(ToolResult::text(render_report(&receipt)?)),
        }
    }
}

/// 暴露给模型的文档清单 / 定位链接工具名。
pub const DOCS_TOOL_NAME: &str = "prodoc_docs";

/// 转发到 prodoc 模块 `ProDocDocs` 命令的宿主代理。
///
/// ## 为什么它必须由宿主提供，而不是让模型自己拼链接
///
/// agent 想在回复里给一个"点一下跳到文档图那个节点"的入口，链接的 href 形状
/// 是 `#prodoc/<编码后的根>/<相对路径>.md`——它要同时满足渲染器的拦截判据
/// （以 `.md` 结束）和消息净化的白名单（`#` 开头）。这些规则**不该由模型记**：
/// 拼错的表现是用户点了一下、什么都没发生，而任何日志里都不会有痕迹。
///
/// 所以工具替它拼，并且**在生成前校验那篇文档真的存在**——同样这条判断如果
/// 留给浏览器做，那时用户已经点过了。
pub struct ProDocDocsTool {
    host: Arc<ModuleHost>,
}

impl ProDocDocsTool {
    pub fn new(host: Arc<ModuleHost>) -> Self {
        Self { host }
    }
}

#[async_trait]
impl Tool for ProDocDocsTool {
    fn name(&self) -> &str {
        DOCS_TOOL_NAME
    }

    fn description(&self) -> &str {
        "在 ProDoc 文档群里找到一篇文档，并给出「点一下就在文档图中定位到它」的链接。\
         op=list 列出文档群里的文档（可用 query 过滤），op=link 取某一篇的链接。\
         返回的 link 是完整的 Markdown 链接，**原样放进回复正文**即可——用户\
         点它会切到面板的「文档」视图并把这篇文档的框居中。\
         root 必须是文档群根目录（与 prodoc_check 的 root 同一套白名单）。"
    }

    fn category(&self) -> &'static str {
        "module"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["list", "link"],
                    "description": "list 列文档（默认）；link 取某一篇的定位链接"
                },
                "root": {
                    "type": "string",
                    "description": "文档群根目录绝对路径（必须在模块配置的 roots 内）"
                },
                "path": {
                    "type": "string",
                    "description": "文档相对路径，如 `modules/tools.md`（op=link 必填）"
                },
                "query": {
                    "type": "string",
                    "description": "op=list 时的过滤词（按路径或标题包含匹配，大小写不敏感）"
                },
                "label": {
                    "type": "string",
                    "description": "可选：自定义链接文字（缺省用文档标题）"
                }
            },
            "required": ["root"]
        })
    }

    async fn execute(&self, arguments: Value) -> Result<String, ToolError> {
        Ok(self.execute_rich(arguments).await?.text)
    }

    async fn execute_rich(&self, arguments: Value) -> Result<ToolResult, ToolError> {
        self.execute_in(&ToolContext::default(), arguments).await
    }

    async fn execute_in(
        &self,
        context: &ToolContext,
        arguments: Value,
    ) -> Result<ToolResult, ToolError> {
        let mut payload = arguments;
        if let (Some(team_id), Some(object)) = (context.team_id.as_deref(), payload.as_object_mut())
        {
            object.insert("team_id".into(), Value::String(team_id.to_string()));
        }
        let outcome = self
            .host
            .dispatch_raw(agent_module_prodoc::commands::DOCS_COMMAND, payload)
            .await;
        match outcome {
            None => Err(ToolError::Execution(
                "prodoc 模块未启用（该智能体未挂载 ProDoc 文档群）".into(),
            )),
            Some(Err(message)) => Err(ToolError::Execution(message)),
            Some(Ok(receipt)) => Ok(ToolResult::text(render_docs(&receipt)?)),
        }
    }
}

/// 曝光给模型的工具名（与 `prodoc_check` 同一条注册路径）。
pub const TOOL_NAMES: [&str; 2] = [TOOL_NAME, DOCS_TOOL_NAME];

/// 把清单 / 链接回执排版成给人/模型读的文本。
///
/// ## 为什么清单也要排版，而不是直接把 JSON 丢过去
///
/// `list` 回执里每篇都带一个完整链接，直接给 JSON 会让模型看到几十条
/// `{"link": …}`——它要的是"哪几篇、叫什么"，需要链接时再取一条。所以清单
/// 每行只给「标题 —— 路径」，而 `link` 回执单独把那条链接顶到第一行，让它
/// 一眼就能原样复制。
fn render_docs(receipt: &Value) -> Result<String, ToolError> {
    let op = receipt
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("list")
        .to_string();
    let root = receipt
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ToolError::Execution(
                "prodoc 回执没有 root（模块与宿主的回执契约不一致）".into(),
            )
        })?
        .to_string();

    match op.as_str() {
        "link" => {
            let link = receipt
                .get("link")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    ToolError::Execution("prodoc 回执没有 link（契约不一致）".into())
                })?;
            let mut out = format!("{link}\n\n点它会在文档图中定位到这篇。原样放进回复正文即可。\n");
            if let Some(id) = receipt.get("id").and_then(Value::as_str) {
                out.push_str(&format!("节点 id：{id}\n"));
            }
            out.push_str(&format!("文档根：{root}\n"));
            Ok(out)
        }
        _ => {
            let documents = receipt
                .get("documents")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    ToolError::Execution("prodoc 回执没有 documents（契约不一致）".into())
                })?;
            let total = receipt.get("total").and_then(Value::as_u64).unwrap_or(0);
            let matched = receipt.get("matched").and_then(Value::as_u64).unwrap_or(0);
            let query = receipt.get("query").and_then(Value::as_str);
            let mut out = format!("文档群 {root}\n");
            match query {
                Some(query) => out.push_str(&format!(
                    "共 {total} 篇，匹配「{query}」的 {matched} 篇\n"
                )),
                None => out.push_str(&format!("共 {total} 篇\n")),
            }
            for document in documents {
                let path = document.get("path").and_then(Value::as_str).unwrap_or("");
                let title = document.get("title").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("- {title} —— `{path}`\n"));
            }
            if receipt
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                // 截断必须说出来：否则模型会以为"这个文档群只有这么多篇"。
                out.push_str("\n（清单已截断，用 query 缩小范围）\n");
            }
            if documents.is_empty() {
                out.push_str("\n没有匹配的文档。\n");
            }
            out.push_str("\n取某一篇的定位链接：op=link 加 path。\n");
            Ok(out)
        }
    }
}

/// 把命令回执排版成给人/模型读的文本。
///
/// ## 为什么参数是模块导出的类型，而不是 `Value`
///
/// 此前这里用 `receipt["documents"].as_u64().unwrap_or(0)` 逐字段取——**模块
/// 改一个字段名，工具就会安静地报告"0 个错误 / 0 条警告"**，而实际上有一堆
/// 问题。这种降级没有任何痕迹：模型看到的是"文档群很健康"，用户也找不到
/// 报警的入口。
///
/// 现在反序列化成 `agent_module_prodoc::check::CheckReceipt`——模块与宿主共用
/// 一个类型，改名会两侧一起编译失败。反序列化失败也给明确错误（而不是退化成
/// 一份"零问题"的报告）。
fn render_report(receipt: &Value) -> Result<String, ToolError> {
    let receipt: agent_module_prodoc::check::CheckReceipt = serde_json::from_value(receipt.clone())
        .map_err(|error| {
            // 这条错误信息是排查入口：它说明"模块与宿主的回执契约不一致"，
            // 而不是"检查没发现问题"。
            ToolError::Execution(format!(
                "prodoc 检查回执无法解析（模块与宿主的回执契约不一致）: {error}"
            ))
        })?;
    let agent_module_prodoc::check::CheckReceipt {
        root,
        documents,
        relations,
        errors,
        warnings,
        issues,
        ..
    } = receipt;

    let mut out = format!(
        "文档群 {root}\n{documents} 篇 · {relations} 条连线 · {errors} 个错误 / {warnings} 条警告\n"
    );
    if issues.is_empty() {
        out.push_str("\n没有发现问题。\n");
        return Ok(out);
    }
    for (level, title) in [("error", "错误"), ("warning", "警告"), ("info", "提示")] {
        let group: Vec<&agent_module_prodoc::check::ReceiptIssue> =
            issues.iter().filter(|issue| issue.level == level).collect();
        if group.is_empty() {
            continue;
        }
        out.push_str(&format!("\n── {title} ──\n"));
        for issue in group {
            let rule = &issue.rule;
            let message = &issue.message;
            match issue.file.as_deref() {
                Some(file) if !file.is_empty() => {
                    out.push_str(&format!("- [{rule}] {message} ({file})\n"))
                }
                _ => out.push_str(&format!("- [{rule}] {message}\n")),
            }
        }
    }
    if errors == 0 {
        out.push_str("\n结论：只有警告/提示，文档图结构可用。\n");
    } else {
        out.push_str(&format!(
            "\n结论：{errors} 个错误需要修（断链 / 重复 id / 连线自身）。\n"
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(issues: Value) -> Value {
        json!({
            "root": "/srv/docs",
            "documents": 3,
            "relations": 2,
            "errors": 1,
            "warnings": 1,
            "ok": false,
            "issues": issues,
        })
    }

    /// 按级别分组、每行一条、给结论——模型扫一眼就知道要改什么。
    #[test]
    fn render_groups_by_level() {
        let text = render_report(&receipt(json!([
            {"level": "error", "rule": "broken-link", "message": "引用了不存在的文档 \"ghost\"", "file": "a.md"},
            {"level": "warning", "rule": "orphan", "message": "「B」没有任何连线", "file": "b.md"},
            {"level": "info", "rule": "no-frame", "message": "「C」没有参数区", "file": "c.md"},
        ])))
        .expect("回执可解析");
        assert!(text.contains("3 篇 · 2 条连线 · 1 个错误 / 1 条警告"));
        let error_at = text.find("── 错误 ──").expect("错误分组");
        let warn_at = text.find("── 警告 ──").expect("警告分组");
        let info_at = text.find("── 提示 ──").expect("提示分组");
        assert!(error_at < warn_at && warn_at < info_at, "分组顺序: {text}");
        assert!(text.contains("[broken-link] 引用了不存在的文档 \"ghost\" (a.md)"));
        assert!(text.contains("1 个错误需要修"));
    }

    /// 全绿：明确说"没有发现问题"，而不是给一个空列表让人猜。
    #[test]
    fn render_clean_says_so() {
        let mut value = receipt(json!([]));
        value["errors"] = json!(0);
        value["warnings"] = json!(0);
        let text = render_report(&value).expect("回执可解析");
        assert!(text.contains("没有发现问题"), "{text}");
    }

    /// 只有警告：不能暗示"结构不可用"（草稿是常态）。
    #[test]
    fn render_warnings_only_says_usable() {
        let mut value = receipt(json!([
            {"level": "warning", "rule": "orphan", "message": "孤立", "file": "b.md"},
        ]));
        value["errors"] = json!(0);
        let text = render_report(&value).expect("回执可解析");
        assert!(text.contains("文档图结构可用"), "{text}");
        assert!(!text.contains("需要修"), "{text}");
    }
}

#[cfg(test)]
mod receipt_contract_tests {
    use super::*;

    /// 回执形状与模块的类型**必须**对得上——这条测试是那个静默降级的兜底。
    ///
    /// 此前宿主逐字段 `as_u64().unwrap_or(0)`：模块把 `errors` 改名成
    /// `error_count`，工具会安静地报告"0 个错误"。反序列化路径让这种情况变成
    /// 一条明确错误，本测试再把它提前到编译/测试阶段。
    #[test]
    fn receipt_shape_round_trips_through_the_module_type() {
        let receipt = json!({
            "root": "/srv/docs",
            "documents": 3,
            "relations": 2,
            "errors": 1,
            "warnings": 1,
            "ok": false,
            "issues": [
                {"level": "error", "rule": "broken-link", "message": "引用了不存在", "file": "a.md"},
                {"level": "info", "rule": "no-frame", "message": "没有参数区"},
            ],
        });
        let text = render_report(&receipt).expect("模块导出的类型必须能解析这份回执");
        assert!(text.contains("3 篇 · 2 条连线 · 1 个错误 / 1 条警告"));
        // `file` 缺失的问题不该渲染出空括号
        assert!(text.contains("- [no-frame] 没有参数区\n"), "{text}");
    }

    /// 链接回执：那条链接必须在第一行，模型才能一眼原样复制。
    #[test]
    fn render_link_puts_the_link_first() {
        let text = render_docs(&json!({
            "op": "link",
            "root": "/srv/docs",
            "path": "modules/tools.md",
            "title": "工具系统",
            "id": "tools",
            "link": "[📄 工具系统](#prodoc/%2Fsrv%2Fdocs/modules/tools.md)",
        }))
        .expect("回执可解析");
        let first = text.lines().next().expect("有第一行");
        assert_eq!(first, "[📄 工具系统](#prodoc/%2Fsrv%2Fdocs/modules/tools.md)");
        assert!(text.contains("节点 id：tools"), "{text}");
    }

    /// 清单回执：只列「标题 —— 路径」，不把每条的链接都摊开刷屏。
    #[test]
    fn render_list_is_compact_and_mentions_truncation() {
        let text = render_docs(&json!({
            "op": "list",
            "root": "/srv/docs",
            "total": 120,
            "matched": 120,
            "truncated": true,
            "documents": [
                {"path": "a.md", "title": "甲", "link": "[📄 甲](#prodoc/%2Fsrv%2Fdocs/a.md)"},
                {"path": "b.md", "title": "乙"},
            ],
        }))
        .expect("回执可解析");
        assert!(text.contains("共 120 篇"), "{text}");
        assert!(text.contains("- 甲 —— `a.md`"), "{text}");
        // 链接不该出现在清单里（需要时再 op=link 取一条）。
        assert!(!text.contains("#prodoc/"), "清单不应摊开全部链接: {text}");
        // 截断必须说出来，否则模型以为文档群只有 80 篇。
        assert!(text.contains("已截断"), "{text}");
    }

    /// 空结果也要有话说，不能让模型看到一片空白自己去猜。
    #[test]
    fn render_list_explains_empty_result() {
        let text = render_docs(&json!({
            "op": "list", "root": "/srv/docs", "total": 3, "matched": 0, "documents": [],
        }))
        .expect("回执可解析");
        assert!(text.contains("没有匹配的文档"), "{text}");
    }

    /// 契约不一致时给**明确错误**，而不是退化成"没有问题"。
    ///
    /// 这条比上一条更重要：上一条测"正常路径对得上"，这条测"对不上时会不会
    /// 假装一切正常"——那正是修复前的行为。
    #[test]
    fn mismatched_receipt_reports_the_contract_break() {
        let broken = json!({ "documents": 3 }); // 缺 root / errors / issues…
        let error = render_report(&broken).expect_err("缺字段必须报错");
        let message = format!("{error:?}");
        assert!(
            message.contains("回执契约不一致"),
            "错误信息要指向契约而不是数据: {message}"
        );
        assert!(
            !message.contains("没有发现问题"),
            "绝不能把契约错误渲染成一份健康的报告"
        );
    }
}

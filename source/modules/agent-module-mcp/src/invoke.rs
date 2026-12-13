//! 把 MCP 的 `CallToolResult` 翻成宿主能消费的形状。
//!
//! # 三类内容的去处
//!
//! | MCP 内容 | 去处 | 为什么 |
//! |---|---|---|
//! | 文本 | 结果正文 | 直接给模型看 |
//! | 图片（base64） | **媒体库**，正文里留 `/media/<id>` | 内联 base64 会把会话文件、事件流一起撑爆（2026-09 图片那次改造的同一个教训） |
//! | 资源 / 资源链接 / 音频 | 正文里一行说明 | 宿主没有对应的渲染通道；写清"这里有一个资源、它的 URI 是什么"比静默丢弃有用 |
//!
//! # 截断
//!
//! `max_result_bytes` 是**硬上限**：一个返回 5MB 日志的 server 会把上下文直接
//! 撑爆。截断时保留头部并注明总长度——用户据此知道该让 agent 换一种取法
//! （分页参数、`share_file` 落盘），而不是以为工具坏了。

use rmcp::model::{ContentBlock, ResourceContents};

use crate::tools::ToolEntry;

/// 调用结果的三部分。
#[derive(Debug, Clone, Default)]
pub struct Mapped {
    pub text: String,
    /// `/media/<id>` 引用（宿主把它们还原成 data URI 发给模型、面板渲染成图）。
    pub images: Vec<String>,
    /// `true` = server 自己报的工具级错误（`isError: true`）。
    pub is_error: bool,
}

/// 翻译一条 `CallToolResult`。
pub fn map_content(
    content: &[ContentBlock],
    structured: Option<&serde_json::Value>,
    max_bytes: usize,
) -> Mapped {
    let mut parts: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();

    for block in content {
        match block {
            ContentBlock::Text(text) => {
                if !text.text.is_empty() {
                    parts.push(text.text.clone());
                }
            }
            ContentBlock::Image(image) => match store_image(&image.data, &image.mime_type) {
                Ok(reference) => {
                    images.push(reference.clone());
                    parts.push(format!("[图片已存入媒体库：{reference}]"));
                }
                Err(error) => {
                    // 落盘失败要说出来：静默丢图会让模型以为"这工具没返回图"。
                    parts.push(format!("[图片无法入库：{error}]"));
                }
            },
            ContentBlock::Audio(audio) => {
                parts.push(format!(
                    "[音频内容 {}，{} 字节 base64 —— 本通道暂不支持回放]",
                    audio.mime_type,
                    audio.data.len()
                ));
            }
            ContentBlock::Resource(resource) => parts.push(describe_resource(&resource.resource)),
            ContentBlock::ResourceLink(link) => {
                parts.push(format!("[资源：{} ({})]", link.name, link.uri));
            }
            // `ContentBlock` 是 `#[non_exhaustive]`：SDK 加新内容类型时这里
            // 必须仍然编译。静默丢弃最糟——写一行"有个不认识的块"，用户至少
            // 知道工具确实返回了东西。
            other => parts.push(format!("[暂不支持的内容类型：{other:?}]")),
        }
    }

    // 结构化结果是"同一份数据的机器可读版"。只有当它没被文本表达时才补上：
    // 大多数 server 两者都给（text 是给人看的摘要），重复既浪费 token 又让
    // 模型看到两份"内容"。
    if parts.is_empty() {
        if let Some(value) = structured.filter(|value| !value.is_null()) {
            parts.push(pretty_json(value));
        }
    }

    let text = truncate(parts.join("\n\n"), max_bytes);
    Mapped {
        text,
        images,
        is_error: false,
    }
}

/// 资源内容的一行说明（文本型直接展开，二进制型说明大小）。
fn describe_resource(contents: &ResourceContents) -> String {
    match contents {
        ResourceContents::TextResourceContents {
            uri,
            mime_type,
            text,
            ..
        } => {
            let mime = mime_type.as_deref().unwrap_or("text/plain");
            format!("[资源 {uri} ({mime})]\n{text}")
        }
        ResourceContents::BlobResourceContents { uri, mime_type, blob, .. } => format!(
            "[资源 {uri} ({})，{} 字节 base64 —— 宿主暂不支持直接展开]",
            mime_type.as_deref().unwrap_or("application/octet-stream"),
            blob.len()
        ),
        _ => "[资源（未知类型）]".to_string(),
    }
}

/// base64 图片落进媒体库，返回 `/media/<id>`。
///
/// 复用 `echo-defs` 的媒体库（与入站图片、`share_file` 同一个目录、同一套
/// 内容哈希命名）：面板的 `/media/{name}` 路由已经能读，无需第二套服务。
fn store_image(data: &str, mime: &str) -> Result<String, String> {
    let uri = format!("data:{mime};base64,{data}");
    let id = echo_defs::media_store::save_data_uri(&uri)?;
    Ok(echo_defs::media_store::media_ref(&id))
}

/// 截断到字节上限（按字符边界切，不制造半个 UTF-8 字符）。
fn truncate(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n[结果已截断：原文 {} 字节，上限 {} 字节。要完整内容请让 server 分页，或用它提供的导出方式]",
        &text[..end],
        text.len(),
        max_bytes
    )
}

fn pretty_json(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

/// 工具描述：把 server 的说明 + 来源拼成一句，让模型知道"这是外部工具"。
///
/// 前缀不是装饰：当同一件事既有内置工具又有 MCP 工具时（比如两个都能读文件），
/// 模型需要知道该优先用哪个。知名内置工具的说明里会写"优先用内置"这种提示，
/// 而 MCP 工具的名字里带 `mcp__`，成本最低。
pub fn describe_tool(entry: &ToolEntry) -> String {
    let base = entry.description.trim();
    if base.is_empty() {
        format!("（来自 MCP server「{}」）", entry.server)
    } else {
        format!("{base}\n\n（来自 MCP server「{}」）", entry.server)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{TextContent, Tool};

    fn text(body: &str) -> ContentBlock {
        ContentBlock::Text(TextContent::new(body))
    }

    #[test]
    fn joins_text_blocks_with_blank_lines() {
        let mapped = map_content(&[text("a"), text("b")], None, 4096);
        assert_eq!(mapped.text, "a\n\nb");
        assert!(mapped.images.is_empty());
    }

    /// 结构化结果只在没有文本时补——两份一样的"内容"白烧 token。
    #[test]
    fn structured_content_only_fills_the_gap() {
        let value = serde_json::json!({"rows": 2});
        let with_text = map_content(&[text("查了 2 行")], Some(&value), 4096);
        assert_eq!(with_text.text, "查了 2 行");
        assert!(!with_text.text.contains("rows"));

        let empty = map_content(&[], Some(&value), 4096);
        assert!(empty.text.contains("\"rows\": 2"), "{}", empty.text);
    }

    #[test]
    fn truncation_keeps_char_boundary_and_says_so() {
        let body = "中".repeat(100); // 每个字 3 字节
        let mapped = map_content(&[text(&body)], None, 40);
        assert!(mapped.text.len() > 40, "要带上说明后缀");
        assert!(mapped.text.contains("结果已截断"));
        assert!(mapped.text.contains("300 字节"), "要说出原文多大");
        // 前缀部分必须是合法的 UTF-8（能构造出 String 就说明没切坏）。
        assert!(mapped.text.starts_with('中'));
    }

    #[test]
    fn resource_link_is_reported_not_dropped() {
        let link: rmcp::model::Resource = serde_json::from_value(serde_json::json!({
            "uri": "file:///tmp/a.txt",
            "name": "a.txt"
        }))
        .expect("Resource 的线格式");
        let mapped = map_content(&[ContentBlock::ResourceLink(link)], None, 4096);
        assert!(mapped.text.contains("a.txt"), "{}", mapped.text);
        assert!(mapped.text.contains("file:///tmp/a.txt"), "{}", mapped.text);
    }

    /// 描述里必须标出来源 server——模型据此判断该用外部工具还是内置工具。
    #[test]
    fn description_names_the_server() {
        let entry = ToolEntry {
            exposed: "mcp__fs__read".into(),
            original: "read".into(),
            server: "fs".into(),
            description: "读文件".into(),
            input_schema: serde_json::json!({}),
        };
        let text = describe_tool(&entry);
        assert!(text.contains("读文件"));
        assert!(text.contains("MCP server「fs」"));
        // 没有说明的 server 也要能拼出合法描述。
        let bare = ToolEntry { description: String::new(), ..entry };
        assert!(describe_tool(&bare).contains("MCP server「fs」"));
    }

    #[test]
    fn sdk_types_are_reachable() {
        // 编译期清单：升级 SDK 时这几条路径搬家会先在这里断。
        fn _a(_: Option<Tool>) {}
        fn _b(_: Option<rmcp::model::CallToolResult>) {}
    }
}

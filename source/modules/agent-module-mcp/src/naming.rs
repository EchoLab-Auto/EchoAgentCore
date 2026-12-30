//! 工具名映射：`<prefix><server>__<tool>`，并把它压进 provider 的硬约束。
//!
//! # 为什么要映射，不能直接用原名
//!
//! 两个原因，都会**静默失败**：
//!
//! 1. **名字空间**：两个 server 都有一个叫 `search` 的工具。宿主注册表以名字
//!    为键（`ToolRegistry::register` 是同名覆盖），直接用原名等于后注册的把
//!    先注册的顶掉——用户看到的是"某个 server 的工具行为变了"。
//! 2. **字符集与长度**：MCP 规范对工具名宽松（可以是任意字符串），而 OpenAI /
//!    Anthropic 的 function calling 要求 `^[a-zA-Z0-9_-]{1,64}$`。不合规的名字
//!    在宿主的注册表里不会报错，一路到 provider 那边才被整个请求拒掉——那时
//!    报错信息指向的是"消息发不出去"，不是"某个工具名不合规"。
//!
//! 所以映射在**进注册表之前**做，且长度、字符集都在这里保证。

/// provider 侧工具名的长度上限（OpenAI / Anthropic 同一口径）。
pub const MAX_TOOL_NAME_LEN: usize = 64;

/// 把一段任意文本压成合规片段：只留 `[A-Za-z0-9_-]`，其余换 `_`。
///
/// 不做小写化：MCP 里 `ReadFile` 与 `readfile` 是两个工具，改名会撞。
pub fn sanitize(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// 期望的名字（未去重、未截断）：`<prefix><server>__<tool>`。
pub fn shape(prefix: &str, server: &str, tool: &str) -> String {
    format!("{prefix}{}__{}", sanitize(server), sanitize(tool))
}

/// 最终名字：截断到 [`MAX_TOOL_NAME_LEN`]，并避免与 `taken` 里的重复。
///
/// 截断策略是"留前缀 + 留尾部 + 加短哈希"：前缀（`mcp__` 与 server 名）是分组
/// 信息，尾部（通常带动作词 `_list` / `_get`）是辨认信息，中间截掉最不疼。
/// 短哈希保证"两个长名字截断后不撞成同一个"。
pub fn assign(prefix: &str, server: &str, tool: &str, taken: &mut std::collections::BTreeSet<String>) -> String {
    let full = shape(prefix, server, tool);
    let mut candidate = if full.len() <= MAX_TOOL_NAME_LEN {
        full.clone()
    } else {
        shorten(&full)
    };
    if taken.contains(&candidate) {
        // 同一 server 里两个工具截断后撞车：加序号。序号本身也要让位给长度上限。
        // 不能在 _999 耗尽后退回已占用的原名。
        for index in 2usize.. {
            let suffix = format!("_{index}");
            let room = MAX_TOOL_NAME_LEN.saturating_sub(suffix.len());
            let head: String = candidate.chars().take(room).collect();
            let attempt = format!("{head}{suffix}");
            if !taken.contains(&attempt) {
                candidate = attempt;
                break;
            }
        }
    }
    taken.insert(candidate.clone());
    candidate
}

/// 超长名字压缩：`<前 40 字符>_<8 字节指纹>`。
fn shorten(full: &str) -> String {
    const HASH_LEN: usize = 8;
    let hash = format!("{:016x}", fnv1a(full.as_bytes()));
    let tail = &hash[..HASH_LEN];
    let room = MAX_TOOL_NAME_LEN.saturating_sub(HASH_LEN + 1);
    let head: String = full.chars().take(room).collect();
    format!("{head}_{tail}")
}

fn fnv1a(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken() -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::new()
    }

    #[test]
    fn basic_shape_is_readable() {
        let mut set = taken();
        let name = assign("mcp__", "github", "create_issue", &mut set);
        assert_eq!(name, "mcp__github__create_issue");
    }

    /// 空格、斜杠、点、中文全部压成 `_`——provider 只认 `[A-Za-z0-9_-]`。
    #[test]
    fn illegal_characters_are_replaced() {
        let mut set = taken();
        let name = assign("mcp__", "my server", "read/file.v2", &mut set);
        assert_eq!(name, "mcp__my_server__read_file_v2");
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    }

    /// 超长名字截断后仍合规，且**不同**的输入截断后不撞车。
    #[test]
    fn long_names_are_shortened_and_stay_unique() {
        let long_a = "a".repeat(80);
        let long_b = format!("{}b", "a".repeat(79));
        let mut set = taken();
        let first = assign("mcp__", "srv", &long_a, &mut set);
        let second = assign("mcp__", "srv", &long_b, &mut set);
        assert!(first.len() <= MAX_TOOL_NAME_LEN, "{first}");
        assert!(second.len() <= MAX_TOOL_NAME_LEN, "{second}");
        assert_ne!(first, second, "不同输入必须映射到不同名字");
    }

    /// 同名接两次要自动加序号，不能静默顶掉先注册的那个。
    #[test]
    fn duplicate_shapes_get_a_numeric_suffix() {
        let mut set = taken();
        let a = assign("mcp__", "srv", "dup", &mut set);
        let b = assign("mcp__", "srv", "dup", &mut set);
        assert_eq!(a, "mcp__srv__dup");
        assert_eq!(b, "mcp__srv__dup_2");
        assert!(b.len() <= MAX_TOOL_NAME_LEN);
    }

    /// 两个 server 的同名工具互不干扰——这是前缀存在的意义。
    #[test]
    fn same_tool_name_on_two_servers_does_not_collide() {
        let mut set = taken();
        let a = assign("mcp__", "alpha", "search", &mut set);
        let b = assign("mcp__", "beta", "search", &mut set);
        assert_ne!(a, b);
        assert_eq!(a, "mcp__alpha__search");
        assert_eq!(b, "mcp__beta__search");
    }

    /// 空片段也要产出合法名字（非法输入不该 panic）。
    #[test]
    fn empty_pieces_still_legal() {
        let mut set = taken();
        let name = assign("mcp__", "", "", &mut set);
        // 前缀 5 字符 + 两个空片段各补一个 `_` + 分隔符 `__`。
        assert_eq!(name, "mcp______");
        assert!(!name.is_empty());
    }

    #[test]
    fn suffix_search_continues_past_999() {
        let mut set = taken();
        set.insert("mcp__srv__dup".into());
        for index in 2..=999 {
            set.insert(format!("mcp__srv__dup_{index}"));
        }
        assert_eq!(assign("mcp__", "srv", "dup", &mut set), "mcp__srv__dup_1000");
        assert_eq!(set.len(), 1000);
    }
}

//! 工具表：把各 server 的 `tools/list` 合成一张宿主可用的表。
//!
//! # 为什么每次都整表重算
//!
//! server 会重连、会换工具（`tools/list_changed`）、配置会改。如果按"增删
//! 单条"维护，名字去重（`naming::assign`）的输入就依赖历史的插入顺序——两次
//! 启动可能给出两套不同的名字，面板里用户刚勾选禁用的那个工具就换了名字。
//!
//! 所以装配是**无状态重算**：保留每个 server 的原始工具清单，按 server 名 →
//! 工具名的字典序重建整张表。同样的输入永远得到同样的名字。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use rmcp::model::Tool;
use serde_json::Value;

use crate::cache::{CACHE_VERSION, CachedTool, ToolCache};
use crate::config::ServerSpec;
use crate::naming;

/// 一个 server 的原始工具（名字是 server 上的原名）。
#[derive(Debug, Clone)]
pub struct RawTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// 宿主侧看到的一条工具。
#[derive(Debug, Clone)]
pub struct ToolEntry {
    /// 已映射的名字（`mcp__<server>__<tool>`，合规且唯一）。
    pub exposed: String,
    /// server 上的原始名字，`tools/call` 用它。
    pub original: String,
    pub server: String,
    pub description: String,
    pub input_schema: Value,
}

/// 各家 server 的原始工具 + 编译出的扁平表。
#[derive(Debug, Clone, Default)]
pub struct ToolTable {
    /// server 名 → (配置指纹, 原始工具)。
    per_server: BTreeMap<String, (String, Vec<RawTool>)>,
    /// 扁平结果（按 server 名、工具名排序）。
    entries: Vec<ToolEntry>,
    /// 生成时用的前缀（配置可改）。
    prefix: String,
}

impl ToolTable {
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            per_server: BTreeMap::new(),
            entries: Vec::new(),
            prefix: prefix.into(),
        }
    }

    /// 用缓存预填（让第二次启动在握手阶段就有完整工具表）。
    ///
    /// 只保留**当前配置里存在的** server：删掉一个 server 之后，它的工具不该
    /// 继续出现在工具表里——那会让模型调用一个永远不会成功的工具。
    pub fn seed_from_cache(&mut self, cache: &ToolCache, servers: &[ServerSpec]) {
        for spec in servers {
            let fingerprint = spec.fingerprint();
            let cached = cache.tools_for(&spec.name, &fingerprint);
            if cached.is_empty() {
                continue;
            }
            let raw: Vec<RawTool> = cached
                .iter()
                .map(|tool| RawTool {
                    name: tool.original.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                })
                .collect();
            self.per_server
                .insert(spec.name.clone(), (fingerprint, raw));
        }
        self.rebuild();
    }

    /// 用最新的 `tools/list` 结果替换某个 server 的那一份，然后整表重算。
    pub fn install(&mut self, spec: &ServerSpec, tools: Vec<Tool>) {
        let raw: Vec<RawTool> = tools
            .into_iter()
            .map(|tool| RawTool {
                name: tool.name.to_string(),
                description: tool
                    .description
                    .map(|text| text.to_string())
                    .unwrap_or_default(),
                input_schema: Value::Object((*tool.input_schema).clone()),
            })
            .collect();
        self.per_server
            .insert(spec.name.clone(), (spec.fingerprint(), raw));
        self.rebuild();
    }

    pub fn entries(&self) -> &[ToolEntry] {
        &self.entries
    }

    /// 按宿主侧名字找条目（`invoke` 的路由依据）。
    pub fn find(&self, exposed: &str) -> Option<&ToolEntry> {
        self.entries.iter().find(|entry| entry.exposed == exposed)
    }

    /// 写成缓存快照。
    pub fn to_cache(&self) -> ToolCache {
        let mut cache = ToolCache {
            version: CACHE_VERSION,
            servers: Default::default(),
        };
        for (server, (fingerprint, raw)) in &self.per_server {
            let tools = raw
                .iter()
                .map(|tool| CachedTool {
                    exposed: String::new(),
                    original: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                })
                .collect();
            cache.put(server, fingerprint, tools);
        }
        cache
    }

    /// 整表重算（确定性：字典序 + 去重集合）。
    fn rebuild(&mut self) {
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut entries = Vec::new();
        // `per_server` 是 BTreeMap，迭代顺序即 server 名字典序；每个 server 内
        // 再按工具名排序。两层排序让同一份输入永远产出同一张表。
        for (server, (_, raw)) in self.per_server.iter() {
            let mut sorted: Vec<&RawTool> = raw.iter().collect();
            sorted.sort_by(|a, b| a.name.cmp(&b.name));
            for tool in sorted {
                entries.push(ToolEntry {
                    exposed: naming::assign(&self.prefix, server, &tool.name, &mut taken),
                    original: tool.name.clone(),
                    server: server.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                });
            }
        }
        self.entries = entries;
    }
}

/// 缓存落盘绑定（`None` = 不落盘，测试与 `data_dir` 缺失时的兜底）。
pub struct CacheBinding {
    path: Option<PathBuf>,
}

impl CacheBinding {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    /// 把当前表写成缓存。失败只记日志——缓存不是真值。
    pub fn persist(&self, table: &ToolTable) {
        let Some(path) = &self.path else {
            return;
        };
        table.to_cache().save(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    
    fn spec(name: &str) -> ServerSpec {
        ServerSpec {
            name: name.into(),
            module: None,
            transport: crate::config::TransportKind::Stdio,
            command: Some("srv".into()),
            url: None,
            headers: Default::default(),
            args: vec![],
            env: Default::default(),
            cwd: None,
            call_timeout_secs: 30,
            enabled: true,
        }
    }

    /// `rmcp::model::Tool` 是 `#[non_exhaustive]`（SDK 会加字段），只能用
    /// 反序列化构造。走 JSON 也顺带证明"线格式能进得来"。
    fn tool(name: &str) -> Tool {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "description": format!("{name} 的说明"),
            "inputSchema": {"type": "object"}
        }))
        .expect("Tool 的线格式")
    }

    #[test]
    fn installs_and_prefixes() {
        let mut table = ToolTable::new("mcp__");
        table.install(&spec("fs"), vec![tool("read"), tool("write")]);
        let names: Vec<&str> = table.entries().iter().map(|e| e.exposed.as_str()).collect();
        assert_eq!(names, vec!["mcp__fs__read", "mcp__fs__write"]);
        assert_eq!(table.find("mcp__fs__read").unwrap().original, "read");
        assert!(table.find("read").is_none(), "未映射的名字不该被找到");
    }

    /// 同一个 server 重复 install（重连）不该让名字漂移。
    #[test]
    fn reinstall_is_stable() {
        let mut table = ToolTable::new("mcp__");
        table.install(&spec("fs"), vec![tool("b"), tool("a")]);
        let first: Vec<String> = table.entries().iter().map(|e| e.exposed.clone()).collect();
        table.install(&spec("fs"), vec![tool("a"), tool("b")]);
        let second: Vec<String> = table.entries().iter().map(|e| e.exposed.clone()).collect();
        assert_eq!(first, second);
    }

    /// 两个 server 的同名工具都能进来，互不覆盖（前缀的意义）。
    #[test]
    fn two_servers_can_expose_the_same_tool_name() {
        let mut table = ToolTable::new("mcp__");
        table.install(&spec("alpha"), vec![tool("search")]);
        table.install(&spec("beta"), vec![tool("search")]);
        assert_eq!(table.entries().len(), 2);
        assert_eq!(table.find("mcp__alpha__search").unwrap().server, "alpha");
        assert_eq!(table.find("mcp__beta__search").unwrap().server, "beta");
    }

    /// 缓存预填：只有配置里还在、且指纹一致的 server 才被采纳。
    #[test]
    fn cache_seed_respects_config_and_fingerprint() {
        let mut source = ToolTable::new("mcp__");
        source.install(&spec("fs"), vec![tool("read")]);
        source.install(&spec("gone"), vec![tool("x")]);
        let cache = source.to_cache();

        let mut table = ToolTable::new("mcp__");
        // 只留 fs：gone 已从配置里删掉。
        table.seed_from_cache(&cache, &[spec("fs")]);
        assert_eq!(table.entries().len(), 1);
        assert_eq!(table.entries()[0].exposed, "mcp__fs__read");

        // 命令变了 → 指纹变 → 缓存不采纳。
        let mut changed = spec("fs");
        changed.command = Some("other".into());
        let mut table = ToolTable::new("mcp__");
        table.seed_from_cache(&cache, &[changed]);
        assert!(table.entries().is_empty());
    }

    /// 缓存往返：写出去再读回来，工具表一样。
    #[test]
    fn cache_roundtrip_preserves_tools() {
        let mut table = ToolTable::new("mcp__");
        table.install(&spec("fs"), vec![tool("read")]);
        let cache = table.to_cache();
        let mut restored = ToolTable::new("mcp__");
        restored.seed_from_cache(&cache, &[spec("fs")]);
        assert_eq!(restored.entries().len(), 1);
        assert_eq!(restored.entries()[0].description, "read 的说明");
    }

    #[test]
    fn live_list_replaces_same_fingerprint_cache_including_schema() {
        let server = spec("fs");
        let mut old = ToolTable::new("mcp__");
        old.install(&server, vec![tool("read"), tool("removed")]);
        let mut table = ToolTable::new("mcp__");
        table.seed_from_cache(&old.to_cache(), std::slice::from_ref(&server));
        assert!(table.find("mcp__fs__removed").is_some());
        let changed = serde_json::from_value(serde_json::json!({
            "name": "read", "inputSchema": {"type": "object", "required": ["path"]}
        }))
        .unwrap();
        table.install(&server, vec![changed]);
        let cache = table.to_cache();
        let mut restored = ToolTable::new("mcp__");
        restored.seed_from_cache(&cache, &[server]);
        for current in [&table, &restored] {
            assert!(current.find("mcp__fs__removed").is_none());
            let read = current.find("mcp__fs__read").unwrap();
            assert_eq!(read.input_schema["required"][0], "path");
        }
    }

    #[test]
    fn colliding_names_are_stable_across_list_order() {
        let mut table = ToolTable::new("mcp__");
        for names in [["a.b", "a b"], ["a b", "a.b"]] {
            table.install(&spec("fs"), names.into_iter().map(tool).collect());
            assert_eq!(table.find("mcp__fs__a_b").unwrap().original, "a b");
            assert_eq!(table.find("mcp__fs__a_b_2").unwrap().original, "a.b");
        }
    }
}

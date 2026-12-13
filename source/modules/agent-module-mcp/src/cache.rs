//! 工具清单缓存（`<data_dir>/tools-cache.json`）。
//!
//! # 它解决的具体问题
//!
//! 宿主的握手总超时是 **5 秒**，而 `configure` 必须在握手完成前返回——工具
//! 清单正是在 `configure` 里收集的（`contributions()` 紧随其后被调用）。可
//! `npx -y @modelcontextprotocol/server-github` 首次冷启动要装包，实测十几秒。
//!
//! 有缓存之后：**第二次启动立刻就有完整工具表**，慢的那几秒在后台补——工具
//! 已经能被模型看见、被调用时如果连接还没好会得到一条明确的"正在连接"错误，
//! 而不是"这个工具不存在"。
//!
//! # 失效
//!
//! 按 server 的**配置指纹**（[`crate::config::ServerSpec::fingerprint`]）判断：
//! 命令 / 参数 / 环境 / 工作目录变了就是另一个 server，它的缓存条目整段丢弃。
//! 缓存文件损坏不报错——直接当空缓存重建（它只是加速，不是真值）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 缓存格式版本。结构变化时 +1，旧文件自动作废。
pub const CACHE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedTool {
    /// 宿主侧看到的（已映射的）名字。
    pub exposed: String,
    /// server 上的原始名字（`tools/call` 用它）。
    pub original: String,
    #[serde(default)]
    pub description: String,
    /// 参数 JSON Schema（原样保存；缺省空对象）。
    #[serde(default)]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedServer {
    /// 生成这批条目时的配置指纹。
    pub fingerprint: String,
    #[serde(default)]
    pub tools: Vec<CachedTool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolCache {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub servers: BTreeMap<String, CachedServer>,
}

impl ToolCache {
    /// 读缓存。**任何失败都退化成空缓存**：这文件只影响"第一次启动快不快"，
    /// 读不动的时候不该让整个模块起不来。
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(cache) if cache.version == CACHE_VERSION => cache,
            Ok(cache) => {
                tracing::info!(
                    found = cache.version,
                    expected = CACHE_VERSION,
                    "工具缓存版本不匹配，丢弃"
                );
                Self::default()
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "工具缓存损坏，按空缓存处理");
                Self::default()
            }
        }
    }

    /// 写缓存（tmp + rename，避免读到半截文件）。失败只记日志。
    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                tracing::warn!(%error, dir = %parent.display(), "创建缓存目录失败");
                return;
            }
        }
        let text = match serde_json::to_string_pretty(self) {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(%error, "序列化工具缓存失败");
                return;
            }
        };
        let temporary = path.with_extension("json.part");
        if let Err(error) = std::fs::write(&temporary, text) {
            tracing::warn!(%error, path = %temporary.display(), "写缓存失败");
            return;
        }
        if let Err(error) = std::fs::rename(&temporary, path) {
            tracing::warn!(%error, path = %path.display(), "提交缓存失败");
            let _ = std::fs::remove_file(&temporary);
        }
    }

    /// 取某个 server 的缓存工具（指纹不符 = 没有）。
    pub fn tools_for(&self, server: &str, fingerprint: &str) -> &[CachedTool] {
        self.servers
            .get(server)
            .filter(|entry| entry.fingerprint == fingerprint)
            .map(|entry| entry.tools.as_slice())
            .unwrap_or(&[])
    }

    /// 记录某个 server 的最新工具表。
    pub fn put(&mut self, server: &str, fingerprint: &str, tools: Vec<CachedTool>) {
        self.version = CACHE_VERSION;
        self.servers.insert(
            server.to_string(),
            CachedServer {
                fingerprint: fingerprint.to_string(),
                tools,
            },
        );
    }

    /// 丢掉不在当前配置里的 server 条目（配置删了一个 server，缓存别留垃圾）。
    pub fn retain_servers(&mut self, keep: &[String]) {
        self.servers.retain(|name, _| keep.iter().any(|item| item == name));
    }
}

/// 缓存文件路径。
pub fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("tools-cache.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "echo-mcp-cache-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn tool(exposed: &str) -> CachedTool {
        CachedTool {
            exposed: exposed.into(),
            original: exposed.into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    #[test]
    fn roundtrips_through_disk() {
        let dir = temp_dir("roundtrip");
        let path = cache_path(&dir);
        let mut cache = ToolCache::default();
        cache.put("fs", "fp1", vec![tool("mcp__fs__read")]);
        cache.save(&path);
        let loaded = ToolCache::load(&path);
        assert_eq!(loaded.version, CACHE_VERSION);
        assert_eq!(loaded.tools_for("fs", "fp1").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 指纹不符 = 没有缓存：改了 command 却还拿旧工具表比"没有工具"更糟。
    #[test]
    fn fingerprint_mismatch_invalidates() {
        let mut cache = ToolCache::default();
        cache.put("fs", "fp1", vec![tool("a")]);
        assert!(cache.tools_for("fs", "fp2").is_empty());
        assert_eq!(cache.tools_for("fs", "fp1").len(), 1);
    }

    /// 坏文件不该炸——缓存只是加速。
    #[test]
    fn corrupt_file_degrades_to_empty() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = cache_path(&dir);
        std::fs::write(&path, "{ not json").unwrap();
        let cache = ToolCache::load(&path);
        assert!(cache.servers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 版本不匹配也当空缓存。
    #[test]
    fn version_mismatch_degrades_to_empty() {
        let dir = temp_dir("version");
        std::fs::create_dir_all(&dir).unwrap();
        let path = cache_path(&dir);
        std::fs::write(&path, r#"{"version": 999, "servers": {}}"#).unwrap();
        assert!(ToolCache::load(&path).servers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retain_drops_removed_servers() {
        let mut cache = ToolCache::default();
        cache.put("a", "fp", vec![]);
        cache.put("b", "fp", vec![]);
        cache.retain_servers(&["a".to_string()]);
        assert!(cache.servers.contains_key("a"));
        assert!(!cache.servers.contains_key("b"));
    }
}

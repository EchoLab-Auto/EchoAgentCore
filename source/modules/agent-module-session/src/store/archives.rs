//! 压缩前归档的**读取与切片**（2026-11）。
//!
//! ## 为什么需要
//!
//! 压缩（`apply_compaction`）不是给日志加个标记就完事：它把被替换的前缀事件
//! **从日志里摘掉**，换成一条 `Compaction` 事件（带摘要 + 归档路径）。于是
//! "压缩前到底聊了什么"在投影、显示时间线、面板里都**看不见了**——只有
//! `archives/` 里那份快照还留着全量事件日志。用户要能回看，就得从这里读。
//!
//! ## 这里只做 I/O，不做投影
//!
//! 本模块的职责是"把归档里某会话的前 N 条事件读出来"，投影交给
//! [`super::history::display_history_extended`]——它与在线历史共用同一批展示
//! 规则（工具概要截断 / 定时信封 / 单行折叠），所以归档里看到的形状和在线
//! 看到的一致。这条分工也让派生逻辑可以单测（喂假事件即可，不必造 20 MB
//! JSON）。
//!
//! ## 切片为什么按**事件**数
//!
//! `CompactionEvent.replaced_count` 是**按会话数的事件数**：一次工具调用 +
//! 它的结果 = 2 条事件、派生后只有 1 行。所以边界只能按事件切，"取前 N 条
//! 消息"会切歪。
//!
//! ## 安全边界
//!
//! 只接受**文件名**：路径分隔符、`..` 一律拒绝，且必须能在本团队
//! `archives/` 目录里找到。归档是只读的事实记录，不存在"写回"路径。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use echo_session::SessionEvent;

use super::TrunkStore;

/// 归档解析缓存条目上限。
///
/// 一份归档 18–23 MB，解析一次 1–3 s，而同一层会被反复请求（展开→收起→
/// 再展开、分页都会重走派生）。缓存**会话事件前缀**（不是投影结果，
/// `count` 也参与键）。一层事件带推理全文可达数 MB，所以只留
/// 同一宿主最近 4 份；未注入预算的存储独享 4 份。
const ARCHIVE_CACHE_ENTRIES: usize = 4;

/// 缓存键：路径 + mtime + 大小 + 会话 + 条数。
///
/// 带上 mtime/大小是为了归档被轮转后同名文件（理论上不会，但轮转策略可能
/// 变成复用文件名）不会被旧缓存命中。
type ArchiveCacheKey = (String, i64, u64, String, usize);

struct CacheEntry {
    owner: Arc<()>,
    key: ArchiveCacheKey,
    events: Arc<Vec<SessionEvent>>,
    last_used: Instant,
}

/// 宿主级 LRU。克隆只共享容量与淘汰顺序，不共享 store 身份。
#[derive(Clone, Default)]
pub struct ArchiveCacheBudget {
    entries: Arc<Mutex<Vec<CacheEntry>>>,
}

#[derive(Default)]
pub(super) struct ArchiveCache {
    budget: ArchiveCacheBudget,
    // 条目持有同一分配的强引用，旧条目仍在时身份不可能复用。
    owner: Arc<()>,
}

impl Drop for ArchiveCache {
    fn drop(&mut self) {
        // 最后一个 trunk 克隆释放。预算锁是叶子锁，不回调 store。
        if let Ok(mut cache) = self.budget.entries.lock() {
            cache.retain(|entry| !Arc::ptr_eq(&entry.owner, &self.owner));
        }
    }
}

// 与 Agent 的巡检周期一致，避免多存储各自长期保留冷数据。
const CACHE_IDLE: Duration = Duration::from_secs(300);

/// 归档文件名合法性（只允许本模块自己生成的那种名字）。
fn is_safe_archive_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 256
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.ends_with(".json")
}

/// 归档文档里我们关心的部分（其余字段——header / identities / timeline /
/// version——反序列化时忽略）。
#[derive(serde::Deserialize)]
struct ArchiveDocument {
    #[serde(default)]
    events: Vec<SessionEvent>,
}

impl TrunkStore {
    /// 本团队的 `archives/` 目录（`None` = 未启用持久化 / 尚无目录）。
    pub fn archives_dir(&self) -> Option<std::path::PathBuf> {
        let path = self.persist_path()?;
        let dir = path.parent()?.join("archives");
        dir.is_dir().then_some(dir)
    }

    /// 读 `archive` 里 `session_id` 的**前** `count` 条事件（压缩边界切分）。
    ///
    /// 返回 `(events, error)`；`error` 非空时 `events` 为空（面板据此显示
    /// "归档已清理"而不是空列表）。读取/解析失败不 panic——归档是可选的历史，
    /// 坏一份不该让整个历史请求失败。
    ///
    /// 阻塞 I/O + CPU（解析 20 MB JSON），调用方应放到 `spawn_blocking`。
    pub fn archive_prefix_events(
        &self,
        archive: &str,
        session_id: &str,
        count: usize,
    ) -> (Vec<SessionEvent>, Option<String>) {
        if !is_safe_archive_name(archive) {
            return (Vec::new(), Some(format!("归档名不合法：{archive}")));
        }
        let Some(dir) = self.archives_dir() else {
            return (
                Vec::new(),
                Some("该 persona 没有归档目录（未启用持久化？）".into()),
            );
        };
        let path = dir.join(archive);
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                // 归档有**保留上限**（`DEFAULT_ARCHIVE_MAX_FILES`，20 份）：
                // 压缩越频繁，越早的归档越可能已被清理。这条提示要让人知道
                // "不是坏了，是被轮转掉了"。
                let hint = if error.kind() == std::io::ErrorKind::NotFound {
                    "该归档已被清理（archives 只保留最近 20 份），更早的压缩历史不再可读"
                } else {
                    "读取归档失败"
                };
                return (Vec::new(), Some(format!("{hint}：{error}")));
            }
        };
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|delta| delta.as_secs() as i64)
            .unwrap_or(0);
        let key: ArchiveCacheKey = (
            path.to_string_lossy().into_owned(),
            mtime,
            metadata.len(),
            session_id.to_string(),
            count,
        );
        if let Some(hit) = self.archive_cache.lookup(&key) {
            return ((*hit).clone(), None);
        }

        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) => return (Vec::new(), Some(format!("读取归档失败：{error}"))),
        };
        // 直接反序列化成事件数组（不经 `serde_json::Value` 中转：20 MB 文档
        // 走 Value 会多一份完整语法树，峰值内存翻倍）。
        let document: ArchiveDocument = match serde_json::from_str(&raw) {
            Ok(document) => document,
            Err(error) => return (Vec::new(), Some(format!("归档不是合法的事件文档：{error}"))),
        };
        let events: Vec<SessionEvent> = document
            .events
            .into_iter()
            .filter(|event| event.session() == Some(session_id))
            .take(count)
            .collect();
        let events = Arc::new(events);
        self.archive_cache.store(key, events.clone());
        ((*events).clone(), None)
    }
}

impl ArchiveCache {
    pub(super) fn new(budget: ArchiveCacheBudget) -> Self {
        Self {
            budget,
            owner: Arc::new(()),
        }
    }

    fn lookup(&self, key: &ArchiveCacheKey) -> Option<Arc<Vec<SessionEvent>>> {
        let mut cache = self.budget.entries.lock().ok()?;
        let position = cache
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.owner, &self.owner) && &entry.key == key)?;
        let mut entry = cache.remove(position);
        entry.last_used = Instant::now();
        let value = Arc::clone(&entry.events);
        cache.push(entry);
        Some(value)
    }

    fn store(&self, key: ArchiveCacheKey, events: Arc<Vec<SessionEvent>>) {
        let Ok(mut cache) = self.budget.entries.lock() else {
            return;
        };
        cache.retain(|entry| !Arc::ptr_eq(&entry.owner, &self.owner) || entry.key != key);
        if cache.len() == ARCHIVE_CACHE_ENTRIES {
            cache.remove(0);
        }
        cache.push(CacheEntry {
            owner: Arc::clone(&self.owner),
            key,
            events,
            last_used: Instant::now(),
        });
    }

    pub(super) fn evict_idle(&self, now: Instant) {
        if let Ok(mut cache) = self.budget.entries.lock() {
            cache.retain(|entry| now.saturating_duration_since(entry.last_used) < CACHE_IDLE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_name_guard_rejects_path_traversal() {
        assert!(is_safe_archive_name(
            "echo-sessions-x-20261109-022842-820-precompact.json"
        ));
        assert!(!is_safe_archive_name("../etc/passwd"));
        assert!(!is_safe_archive_name("a/b.json"));
        assert!(!is_safe_archive_name("compaction.json.bak"));
        assert!(!is_safe_archive_name(""));
    }

    #[test]
    fn archive_budget_bounds_live_stores_and_isolates_same_key() {
        use crate::SessionFactory;
        let budget = ArchiveCacheBudget::default();
        let stores: Vec<_> = (0..6).map(|_| budget.create(1000, None)).collect();
        let key = ("same.json".into(), 1, 1, "s".into(), 1);
        let values: Vec<_> = (0..6).map(|_| Arc::new(Vec::new())).collect();
        for (i, store) in stores.iter().enumerate() {
            assert!(store.archive_cache.lookup(&key).is_none());
            store.archive_cache.store(key.clone(), values[i].clone());
            assert_eq!(budget.entries.lock().unwrap().len(), (i + 1).min(4));
            if i == 3 {
                // 刷新第一个，随后应淘汰第二和第三个。
                assert!(stores[0].clone().archive_cache.lookup(&key).is_some());
            }
        }
        for (i, store) in stores.iter().enumerate() {
            let hit = store.archive_cache.lookup(&key);
            if matches!(i, 1 | 2) {
                assert!(hit.is_none());
            } else {
                assert!(Arc::ptr_eq(&hit.unwrap(), &values[i]));
            }
        }
    }

    #[test]
    fn archive_budget_reclaims_last_clone_and_idle_entries() {
        let budget = ArchiveCacheBudget::default();
        let make = || TrunkStore::with_archive_budget(1000, budget.clone());
        let a = make();
        let b = make();
        let key = ("same.json".into(), 1, 1, "s".into(), 1);
        let value = Arc::new(Vec::new());
        let weak = Arc::downgrade(&value);
        a.archive_cache.store(key.clone(), value);
        b.archive_cache.store(key.clone(), Arc::new(Vec::new()));
        let clone = a.clone();
        drop(a);
        assert!(clone.archive_cache.lookup(&key).is_some());
        drop(clone);
        assert!(weak.upgrade().is_none());
        assert!(b.archive_cache.lookup(&key).is_some());
        let replacement = make();
        assert!(replacement.archive_cache.lookup(&key).is_none());
        replacement
            .archive_cache
            .evict_idle(Instant::now() + CACHE_IDLE);
        assert!(budget.entries.lock().unwrap().is_empty());
    }

    /// 缓存命中返回同一份内容，且不会因为超出上限而丢最新的。
    #[test]
    fn cache_is_lru_and_bounded() {
        let make = |n: usize| (format!("/tmp/a{n}.json"), 1, 1, format!("s{n}"), n);
        let cache = ArchiveCache::default();
        let first = Arc::new(Vec::new());
        cache.store(make(0), Arc::clone(&first));
        for i in 1..ARCHIVE_CACHE_ENTRIES {
            cache.store(make(i), Arc::new(Vec::new()));
        }
        assert!(Arc::ptr_eq(&cache.lookup(&make(0)).unwrap(), &first));
        cache.store(make(ARCHIVE_CACHE_ENTRIES), Arc::new(Vec::new()));
        assert_eq!(
            cache.budget.entries.lock().unwrap().len(),
            ARCHIVE_CACHE_ENTRIES
        );
        assert!(cache.lookup(&make(1)).is_none());
        assert!(cache.lookup(&make(0)).is_some());
        assert!(cache.lookup(&make(ARCHIVE_CACHE_ENTRIES)).is_some());
        cache.evict_idle(Instant::now() + CACHE_IDLE);
        assert!(cache.budget.entries.lock().unwrap().is_empty());
    }
}

//! 会话级 API 覆盖的**唯一权威**（`session_id → 三态条目`）。
//!
//! ## 为什么需要它
//!
//! Core 的路由依据一直是内存表 `session_providers`（见
//! [`crate::model_service::ModelService`]）。它有两个缺口，都只影响非工作区
//! 通道：
//!
//! | 通道 | 覆盖存哪 | 重启后 |
//! |---|---|---|
//! | `local:workspace:*` | 工作区模块的对话文档（`api_profile` 字段） | 还在 |
//! | TUI / QQ / shell … | 只有内存表 | **没了** |
//!
//! 于是 Panel 自己用 localStorage 记了一份并重放——第二份真相：两个浏览器
//! 同时开，A 设 deepseek、B 拿旧缓存回放 kimi，谁也没错，而 Core 的路由只可能
//! 是其中一个。
//!
//! 本模块把持久化收归 Core：**所有通道**的覆盖写同一个旁路文件，Panel 只读
//! （`BackendEvent::SessionApiOverrides`）。
//!
//! ## 单一权威（2026-12）：与工作区对话文档的单向关系
//!
//! 工作区通道还额外有一份 `api_profile` 写在模块的对话文档里。两处并列就是
//! 两份真相：任一方写回都能覆盖另一方，用户看到的是"选完刷新又变回默认"。
//!
//! 现在的规则**单向**：本 store 是权威，对话文档只在"本 store 没有该会话的
//! 条目"时被**采纳一次**（`Agent::adopt_workspace_api_profile`）。文档为空的
//! 快照**不构成清除指令**——清除只能来自用户的显式动作。
//!
//! ## 三态（为什么条目不是裸字符串）
//!
//! | 状态 | 内存 | 含义 |
//! |---|---|---|
//! | 未设过 | 键不存在 | 允许对话文档迁入 |
//! | 覆盖 | `profile: Some(p)` | 该会话走 p |
//! | 显式继承 | `profile: None` | 用户要求跟随 agent 默认；**禁止**迁入 |
//!
//! 第三态曾经无法表达（点"跟随"= 删键 = 回到第一态），于是旧文档值必然复活。
//!
//! 下发时是**进程级快照**（跨全部人格合并，`team_id: None`，
//! 见 [`merge_overrides`]）——因为 Panel 对这条事件是「整体替换」语义，
//! 发局部切片会让刷新后的界面把整张表替成空表。
//!
//! ## 为什么是独立文件而不是塞进 `echo-sessions-{id}.json`
//!
//! 会话文件是**事件溯源**格式（append-only 事件日志 + 派生视图），加一个可变
//! 字段要么破格式、要么写迁移。而覆盖是"少量、可变、与事件历史无关"的键值对
//! ——独立小文件最简单，也最容易在出问题时手工修。
//!
//! 文件位置由调用方给（`core` 组合根按 `echo-session-api-{persona}.json` 派生，
//! 与会话文件同目录）。**未注入路径 = 纯内存**，与 `TrunkStore` 的
//! `persist_path` 同一约定——测试与嵌入式用法不必碰磁盘。
//!
//! ## 写盘策略
//!
//! 「临时文件 + 原子 rename」。直接覆写有两个真实风险：进程在写入中途被杀会
//! 留下半截 JSON（下次启动全部覆盖丢失，且没有任何提示）；并发读端可能读到
//! 半截内容。原子 rename 让"文件存在"恒等于"内容完整"。
//!
//! **盘上合并 + 墓碑**（2026-12）：同一路径可能被两个实例持有（部署期新旧
//! 进程、重复构造的 Agent）。旧做法是"内存全量写回"，后写的那个把对方的条目
//! 整片抹掉——实测出现过"某个会话的覆盖凭空消失、日志干干净净"。现在写盘前
//! 先读盘，继承对方写入的条目；删除则靠**落盘墓碑**（`removed: {sid: ts}`）
//! 传播，否则对方的旧条目会把它复活。
//!
//! ## 格式版本
//!
//! v2（`{schema_version, overrides, removed}`）与 v1（`{sid: "profile"}`）
//! 都能读；写回一律 v2。升级不丢覆盖是硬要求——旧文件读不出来等于用户所有
//! 会话的 API 选择一次性作废。
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::RwLock;

use agent_module_management::protocol::SessionApiOverrideEntry;

/// 一条会话级覆盖的内存形态（含"显式继承"这一态）。
///
/// 三态映射：**键不存在** = 从未设过（允许工作区对话文档迁入）；
/// `profile: Some(x)` = 走 x；`profile: None` = 用户明确选择跟随 agent 默认
/// （禁止任何来源复活）。第三种曾经无法表达，于是"点跟随 → 刷新 → 旧值回来"
/// 这条路径永远修不掉（2026-12 用户报障）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Override {
    /// `None` = 显式继承（跟随 agent 默认）。`Some("")` 一律归一成 `None`。
    #[serde(default)]
    pub profile: Option<String>,
    /// 写入时间（epoch 毫秒）。旧文件没有这个字段 → 0（视为最旧）。
    #[serde(default)]
    pub set_at_ms: i64,
    /// 出处：`user` / `migrated` / 空串（旧数据）。
    #[serde(default)]
    pub origin: String,
}

impl Override {
    fn user(profile: impl Into<String>) -> Self {
        Self {
            profile: Some(profile.into()),
            set_at_ms: now_ms(),
            origin: "user".into(),
        }
    }

    fn migrated(profile: impl Into<String>) -> Self {
        Self {
            profile: Some(profile.into()),
            set_at_ms: now_ms(),
            origin: "migrated".into(),
        }
    }

    fn explicit_inherit() -> Self {
        Self {
            profile: None,
            set_at_ms: now_ms(),
            origin: "user".into(),
        }
    }

    /// 协议形态（空串 = 显式继承）。
    fn to_entry(&self, session_id: String) -> SessionApiOverrideEntry {
        SessionApiOverrideEntry {
            session_id,
            profile: self.profile.clone().unwrap_or_default(),
            set_at_ms: self.set_at_ms,
            origin: self.origin.clone(),
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 内存表：`session_id → Override`。
///
/// `BTreeMap` 而不是 `HashMap`：写盘结果与内存顺序一致，`git diff` 与人工
/// 排障时不会因为迭代顺序随机而看到无意义的抖动。
type Entries = BTreeMap<String, Override>;

/// 磁盘格式（v2）：带版本号，条目是对象。
///
/// 为什么不加版本号就改格式：读端必须能区分"一个人的旧文件"和"解析失败"。
/// 旧格式 `{sid: "profile"}` 在没有版本号时与"新格式但条目是字符串"无法区分，
/// `open` 会把能读的文件当损坏丢掉——等于升级即丢全部覆盖。
const SCHEMA_VERSION: u32 = 2;

#[derive(serde::Serialize)]
struct FileV2<'a> {
    schema_version: u32,
    overrides: &'a Entries,
    /// 墓碑：`session_id → 删除时间(ms)`。
    ///
    /// 没有墓碑时"删除"只是一条在本进程内存里成立的**否定事实**，写盘后
    /// 盘上就没有痕迹了——另一个持有同一文件的实例（部署期新旧进程）还留着
    /// 旧条目，它下一次 flush 就把删掉的键复活回来。有了墓碑，删除也能跨实例
    /// 传播：flush 时看到墓碑晚于条目的 `set_at_ms` 就从内存里删掉。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    removed: &'a BTreeMap<String, i64>,
}

/// 磁盘读取：v2 对象格式与 v1 字符串格式都能吃。
///
/// `untagged` 的判定依据是**结构**，不是版本号先看到谁：v1 的值是字符串、
/// v2 的值是对象，互不匹配，所以两条分支不会互相误吃。
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum FileRead {
    V2 {
        #[allow(dead_code)]
        schema_version: u32,
        overrides: Entries,
        #[serde(default)]
        removed: BTreeMap<String, i64>,
    },
    V1(BTreeMap<String, String>),
}

impl FileRead {
    fn into_payload(self) -> FilePayload {
        match self {
            Self::V2 {
                mut overrides,
                removed,
                ..
            } => {
                // `profile: ""` 与 `null` 同义（显式继承）。历史版本曾把 `null`
                // 经协议形态（`String`）回写成了 `""`，读盘时统一归一成 `None`，
                // 否则 `profile()` 会把它当成"有覆盖"。
                for entry in overrides.values_mut() {
                    if entry.profile.as_deref().is_some_and(|p| p.trim().is_empty()) {
                        entry.profile = None;
                    }
                }
                FilePayload { overrides, removed }
            }
            Self::V1(map) => FilePayload {
                overrides: map
                    .into_iter()
                    .filter(|(_, profile)| !profile.is_empty())
                    .map(|(session_id, profile)| {
                        (
                            session_id,
                            Override {
                                profile: Some(profile),
                                set_at_ms: 0,
                                origin: String::new(),
                            },
                        )
                    })
                    .collect(),
                removed: BTreeMap::new(),
            },
        }
    }
}

/// 一次读盘的结果：条目 + 墓碑。
struct FilePayload {
    overrides: Entries,
    removed: BTreeMap<String, i64>,
}

fn parse_file(text: &str) -> Result<FilePayload, serde_json::Error> {
    serde_json::from_str::<FileRead>(text).map(FileRead::into_payload)
}

pub struct SessionApiStore {
    /// 持久化文件（`None` = 纯内存）。可**晚绑定**：组合根在 `Agent` 构造之后
    /// 才拿到数据目录，而测试与嵌入式用法永远不绑定。
    path: RwLock<Option<PathBuf>>,
    entries: RwLock<Entries>,
    /// 本进程**显式删除**的 session_id → 删除时间（epoch 毫秒）。
    ///
    /// 只在 `flush` 的盘上合并里用：盘上有、内存没有、且没有墓碑的条目是
    /// **别的实例写的**（部署期新旧进程、重复构造的 Agent），要继承；有墓碑的
    /// 才是真删的，不许复活。墓碑会落盘，所以删除能跨实例传播——没有时间戳
    /// 时"删除"只是一条本进程内的否定事实，对方一 flush 就复活。
    removed: RwLock<BTreeMap<String, i64>>,
}

impl std::fmt::Debug for SessionApiStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionApiStore")
            .field("path", &self.path.read().ok().and_then(|p| p.clone()))
            .field(
                "entries",
                &self.entries.read().map(|e| e.len()).unwrap_or(0),
            )
            .finish()
    }
}

impl SessionApiStore {
    /// 纯内存（测试 / 未注入路径）。
    pub fn in_memory() -> Self {
        Self {
            path: RwLock::new(None),
            entries: RwLock::new(Entries::new()),
            removed: RwLock::new(BTreeMap::new()),
        }
    }

    /// 从 `path` 打开：文件不存在 = 空表（首次启动的正常情形），不报错。
    ///
    /// 内容损坏时**记 warn 后按空表继续**，而不是让 Core 起不来：这份文件只是
    /// "上次的偏好"，丢了会退回 persona 默认配置，不影响任何数据正确性。相反的
    /// 选择（启动失败）会让一个坏字符挡住整个服务。
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let entries = match std::fs::read_to_string(&path) {
            Ok(text) => match parse_file(&text) {
                Ok(payload) => payload.overrides,
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "会话级 API 覆盖文件内容损坏，按空表继续（各会话回落到 persona 配置）"
                    );
                    Entries::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Entries::new(),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "读不到会话级 API 覆盖文件，按空表继续"
                );
                Entries::new()
            }
        };
        Self {
            path: RwLock::new(Some(path)),
            entries: RwLock::new(entries),
            removed: RwLock::new(BTreeMap::new()),
        }
    }

    /// 晚绑定持久化文件。
    ///
    /// 磁盘内容与**已有的内存条目合并**，内存条目优先：装配顺序是
    /// `Agent::new`（空表）→ 可能被测试注入几条 → 组合根接线。文件里有的是
    /// "上次进程的意图"，内存里有的是"本次进程已经做出的决定"，后者更新。
    pub fn attach(&self, path: impl Into<PathBuf>) {
        let path = path.into();
        let loaded = Self::open(&path);
        let merged: Vec<(String, Override)> = loaded
            .lock_read()
            .iter()
            .map(|(id, entry)| (id.clone(), entry.clone()))
            .collect();
        *self
            .path
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
        for (session_id, entry) in merged {
            // 只补内存里没有的：已有条目代表本次进程已做出的决定。
            if self.lock_read().contains_key(&session_id) {
                continue;
            }
            self.lock_write().insert(session_id, entry);
        }
        self.flush();
    }

    /// 当前文件路径（`None` = 纯内存；测试与诊断用）。
    pub fn path(&self) -> Option<PathBuf> {
        self.path
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 某会话**生效的 profile**（`None` = 跟随 agent 默认）。
    ///
    /// 显式继承与"从未设过"在这里都返回 `None`——路由不需要区分它们，区别只
    /// 在迁移与清除的判定（见 [`Self::override_of`]）。
    pub fn profile(&self, session_id: &str) -> Option<String> {
        self.lock_read()
            .get(session_id)
            .and_then(|entry| entry.profile.clone())
    }

    /// 某会话的完整条目（`None` = 从未设过）。
    ///
    /// 与 [`Self::profile`] 的差别正是这一版新增的"显式继承"：条目存在但
    /// `profile` 为 `None` 表示用户明确要求跟随 agent 默认。
    pub fn override_of(&self, session_id: &str) -> Option<Override> {
        self.lock_read().get(session_id).cloned()
    }

    /// 该会话是否有**显式继承**决定（用户点过「跟随 agent 默认」）。
    pub fn is_explicit_inherit(&self, session_id: &str) -> bool {
        self.lock_read()
            .get(session_id)
            .is_some_and(|entry| entry.profile.is_none())
    }

    /// 全部条目（会话 id 排序，供 `SessionApiOverrides` 事件）。
    pub fn snapshot(&self) -> Vec<SessionApiOverrideEntry> {
        self.lock_read()
            .iter()
            .map(|(session_id, entry)| entry.to_entry(session_id.clone()))
            .collect()
    }

    /// 设一条覆盖（`profile` 空串 = **显式继承**，不是删除）。返回是否变了。
    ///
    /// 变化才写盘：`SetSessionApi` 与「已是目标值」的幂等路径都会走到这里，
    /// 每次点击都重写文件既无意义也会让 mtime 抖动。
    ///
    /// `origin` 用于区分"用户在面板选的"与"从工作区对话文档迁入的"——后者
    /// 不该挡住用户后手的选择。
    pub fn set(&self, session_id: &str, profile: &str) -> bool {
        let entry = if profile.is_empty() {
            Override::explicit_inherit()
        } else {
            Override::user(profile)
        };
        self.put(session_id, entry)
    }

    /// 从工作区对话文档迁入一条覆盖（`origin = migrated`）。
    pub fn set_migrated(&self, session_id: &str, profile: &str) -> bool {
        if profile.is_empty() {
            return false;
        }
        self.put(session_id, Override::migrated(profile))
    }

    /// 用户明确选择跟随 agent 默认。
    pub fn set_explicit_inherit(&self, session_id: &str) -> bool {
        self.put(session_id, Override::explicit_inherit())
    }

    fn put(&self, session_id: &str, entry: Override) -> bool {
        let changed = {
            let mut entries = self.lock_write();
            match entries.get(session_id) {
                // 同一个决定（profile 相同、出处相同）不重复写盘：`set_at_ms`
                // 也不动，避免"点两次同一条"让时间戳漂移。
                Some(existing)
                    if existing.profile == entry.profile && existing.origin == entry.origin =>
                {
                    false
                }
                _ => {
                    entries.insert(session_id.to_string(), entry);
                    // 重新设过的键不再是"本进程删除过的"。
                    self.removed
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(session_id);
                    true
                }
            }
        };
        if changed {
            self.flush();
        }
        changed
    }

    /// **真删除**某会话的条目（会话生命周期结束：clear / archive / 删除对话）。
    ///
    /// 与 [`Self::set_explicit_inherit`] 的区别是语义而不是存储：显式继承表示
    /// "这条会话还活着，用户要求跟随默认"；真删除表示"这条会话不该再有偏好"。
    /// 混用会让删除的对话在重建后继承旧 profile。
    pub fn remove(&self, session_id: &str) -> bool {
        let changed = {
            let mut entries = self.lock_write();
            let existed = entries.remove(session_id).is_some();
            self.removed
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session_id.to_string(), now_ms());
            existed
        };
        if changed {
            self.flush();
        }
        changed
    }

    /// 把当前内存表写回磁盘（原子替换 + 盘上合并）。
    ///
    /// 失败只记 warn：覆盖是偏好而不是数据，一次写盘失败不该让命令调用方看到
    /// 错误、更不该让 turn 中断——本次会话的路由仍然生效（内存表已更新）。
    ///
    /// ## 盘上合并（2026-12 从"只留痕"升级为"真保留"）
    ///
    /// 本文件是"内存全量覆盖"，一旦有第二个持有同一路径的实例（部署期新旧
    /// 进程、重复构造的 Agent），它的 flush 会把别人写的条目整片抹掉。此前只
    /// 记一条 warn（"抹掉了哪些"），现场表现为"某个会话的覆盖凭空消失、日志
    /// 干干净净"——留痕���能阻止丢数据。
    ///
    /// 现在**继承**盘上多出来的条目（内存没有 + 本进程没显式删过），再整份
    /// 写回。`removed` 保证真删除仍然生效，不会因为继承而复活。
    fn flush(&self) {
        let Some(path) = self.path() else {
            return;
        };
        let path = path.as_path();
        let payload = {
            let mut entries = self.lock_write();
            let mut tombstones = self
                .removed
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(previous) = parse_file(&raw) {
                    // 盘上的墓碑优先：另一个实例删过、且删除时间晚于我们这条
                    // 的写入时间 → 我们这条已经作废，从内存里删掉。
                    for (key, removed_at) in &previous.removed {
                        let stale = entries
                            .get(key)
                            .is_some_and(|own| *removed_at >= own.set_at_ms);
                        if stale {
                            entries.remove(key);
                        }
                        tombstones
                            .entry(key.clone())
                            .and_modify(|mine| *mine = (*mine).max(*removed_at))
                            .or_insert(*removed_at);
                    }
                    let adopted: Vec<String> = previous
                        .overrides
                        .keys()
                        .filter(|key| !entries.contains_key(*key) && !tombstones.contains_key(*key))
                        .cloned()
                        .collect();
                    if !adopted.is_empty() {
                        tracing::info!(
                            path = %path.display(),
                            adopted = ?adopted,
                            "会话级 API 覆盖写盘时继承了盘上其它实例写入的条目"
                        );
                    }
                    for key in adopted {
                        if let Some(entry) = previous.overrides.get(&key) {
                            entries.insert(key, entry.clone());
                        }
                    }
                }
            }
            // 内存表里已经没有的键，墓碑留着也没用（条目都没了）；但**不能**
            // 反向清理——墓碑正是防复活的那一份记录。只把"条目已存在且墓碑
            // 更旧"的墓碑丢掉，防止文件无限增长。
            tombstones.retain(|key, removed_at| {
                entries
                    .get(key)
                    .map(|entry| *removed_at >= entry.set_at_ms)
                    .unwrap_or(true)
            });
            match serde_json::to_vec_pretty(&FileV2 {
                schema_version: SCHEMA_VERSION,
                overrides: &entries,
                removed: &tombstones,
            }) {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(%error, "会话级 API 覆盖序列化失败");
                    return;
                }
            }
        };
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                tracing::warn!(dir = %parent.display(), %error, "创建目录失败");
                return;
            }
        }
        let tmp = path.with_extension("json.tmp");
        if let Err(error) = std::fs::write(&tmp, &payload) {
            tracing::warn!(path = %tmp.display(), %error, "写临时文件失败");
            return;
        }
        if let Err(error) = std::fs::rename(&tmp, path) {
            tracing::warn!(path = %path.display(), %error, "原子替换失败");
            let _ = std::fs::remove_file(&tmp);
        }
    }

    fn lock_read(&self) -> std::sync::RwLockReadGuard<'_, Entries> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Entries> {
        self.entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
/// 还在，且 Core 在该会话下次被唤醒时会照着它路由。只发运行中人格的切片会让
/// 这些会话在面板上"回落成 persona 值"——显示与路由又不一致（2026-11 用户
/// 报障的形态之一）。
///
/// 判据与 [`SessionApiStore::open`] 一致：文件不存在 / 内容损坏 / 读不到都返回
/// 空表并记 warn——覆盖是偏好，不是数据；一份坏文件不该让事件组装失败。
pub fn read_override_file(path: &std::path::Path) -> Vec<SessionApiOverrideEntry> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "读不到会话级 API 覆盖文件，该人格的覆盖本次不下发"
            );
            return Vec::new();
        }
    };
    match parse_file(&text).map(|payload| payload.overrides) {
        Ok(entries) => entries
            .into_iter()
            .map(|(session_id, entry)| entry.to_entry(session_id))
            .collect(),
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "会话级 API 覆盖文件内容损坏，该人格的覆盖本次不下发"
            );
            Vec::new()
        }
    }
}

/// 把多个人格的覆盖合并成**一份进程级快照**（`SessionApiOverrides` 的载荷）。
/// 把多个人格的覆盖合并成**一份进程级快照**（`SessionApiOverrides` 的载荷）。
///
/// # 为什么必须合并
///
/// Panel 对这条事件采取「整体替换」语义（某会话不再出现 = 它已经没有覆盖），
/// 而 Core 过去只发**发命令那个 agent 自己的**切片。两者对不上时，面板刷新
/// 拿到的是一份局部表：其他人格的条目、连同当前会话刚设的那条一起消失，表现
/// 为「换完会话模型一刷新就变回去」（2026-11 用户报障）。更糟的是处理
/// `RequestState` 的那个 agent 恰好没有 team_id 也没有任何覆盖，于是刷新 = 清空。
///
/// 合并后的事件是**进程级**的（`team_id: None`），与 Panel「缺省 = 全进程」
/// 的判断一致，也与路由真源（每个 agent 各自的内存表）一致。
///
/// # 冲突
///
/// 两个 agent 对同一个 session_id 各有覆盖：`set_at_ms` 较新的胜（同值或
/// 都无时间戳时保留先到的）并记 warn。同一对话同时属于两个人格本不该发生；
/// 为此让整份快照报错，界面只会更糟。
pub fn merge_overrides(
    slices: impl IntoIterator<Item = (String, Vec<SessionApiOverrideEntry>)>,
) -> Vec<SessionApiOverrideEntry> {
    let mut merged: BTreeMap<String, (String, SessionApiOverrideEntry)> = BTreeMap::new();
    for (owner, entries) in slices {
        for entry in entries {
            match merged.get(&entry.session_id) {
                Some((kept_owner, existing)) => {
                    // 显式继承（空 profile）也是**决定**，比"没有条目"强；
                    // 两条都非空时按时间戳判先后。
                    let newer = entry.set_at_ms > existing.set_at_ms;
                    if existing.profile != entry.profile && newer {
                        tracing::warn!(
                            owner = %owner,
                            session = %entry.session_id,
                            kept = %entry.profile,
                            replaced = %existing.profile,
                            kept_owner = %kept_owner,
                            "同一会话在两个人格下各有 API 覆盖，取较新的"
                        );
                        merged.insert(entry.session_id.clone(), (owner.clone(), entry));
                    } else if existing.profile != entry.profile {
                        tracing::warn!(
                            owner = %owner,
                            session = %entry.session_id,
                            kept = %existing.profile,
                            ignored = %entry.profile,
                            "同一会话在两个人格下各有 API 覆盖，保留较新的"
                        );
                    }
                }
                None => {
                    merged.insert(entry.session_id.clone(), (owner.clone(), entry));
                }
            }
        }
    }
    merged.into_values().map(|(_, entry)| entry).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "echo-session-api-{}-{tag}.json",
            std::process::id()
        ))
    }

    #[test]
    fn set_get_clear_roundtrip_in_memory() {
        let store = SessionApiStore::in_memory();
        assert!(store.profile("s1").is_none());
        assert!(store.profile("s1").is_none());
        assert!(store.set("s1", "kimi"));
        assert_eq!(store.profile("s1").as_deref(), Some("kimi"));
        // 幂等：同值不算变化
        assert!(!store.set("s1", "kimi"));
        // 「跟随 agent 默认」= 显式继承（条目还在，profile 为空）
        assert!(store.set("s1", ""));
        assert!(store.profile("s1").is_none());
        assert!(
            store.is_explicit_inherit("s1"),
            "点击跟随必须留下痕迹，否则工作区文档里的旧值会被迁回来"
        );
        assert!(!store.set("s1", ""), "重复点同一个决定不重写盘");
        // 生命周期结束才是真删除
        assert!(store.remove("s1"));
        assert!(!store.is_explicit_inherit("s1"));
        assert!(!store.remove("s1"));
    }

    /// 盘上合并：别人的条目不许被本进程整片抹掉。
    ///
    /// 这条钉住 2026-11/12 的两次真实事故：同一路径被两个实例持有
    /// （部署期新旧进程、重复构造的 Agent）时，后 flush 的那个会把对方写的
    /// 条目扫掉，现场只剩一条"抹掉留痕"的 warn。
    #[test]
    fn flush_adopts_entries_written_by_another_instance() {
        let path = temp_path("adopt");
        let _ = std::fs::remove_file(&path);
        let first = SessionApiStore::open(&path);
        let second = SessionApiStore::open(&path);
        first.set("local:tui::u", "kimi");
        // 第二个实例的内存表是打开时的旧快照，它写自己的条目
        second.set("local:workspace:ws::u", "deepseek");
        // 第一个实例再写一次：必须继承对方那条，而不是抹掉
        first.set("local:tui::u", "opencode");
        let reopened = SessionApiStore::open(&path);
        let snapshot = reopened.snapshot();
        assert_eq!(
            snapshot.len(),
            2,
            "两个实例的条目都要在（盘上合并，不是整片重写）：{snapshot:?}"
        );
        assert_eq!(
            reopened.profile("local:tui::u").as_deref(),
            Some("opencode")
        );
        assert_eq!(
            reopened.profile("local:workspace:ws::u").as_deref(),
            Some("deepseek")
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 合并是保留别人的，**不能**让本进程的删除失效。
    #[test]
    fn remove_survives_adoption() {
        let path = temp_path("adopt-remove");
        let _ = std::fs::remove_file(&path);
        let first = SessionApiStore::open(&path);
        first.set("gone", "kimi");
        let second = SessionApiStore::open(&path); // 读到 gone
        second.remove("gone");
        first.set("other", "deepseek"); // 触发 first 的 flush（盘上已无 gone）
        let reopened = SessionApiStore::open(&path);
        assert!(
            reopened.profile("gone").is_none(),
            "删除的键不许被盘上合并复活"
        );
        assert_eq!(reopened.profile("other").as_deref(), Some("deepseek"));
        let _ = std::fs::remove_file(&path);
    }

    /// v1 文件（`{sid: "profile"}`）必须能读——升级不能等于丢全部覆盖。
    #[test]
    fn reads_v1_file_format() {
        let path = temp_path("v1");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            br#"{"local:tui::u":"kimi","local:workspace:ws::u":"opencode"}"#,
        )
        .unwrap();
        let store = SessionApiStore::open(&path);
        assert_eq!(store.profile("local:tui::u").as_deref(), Some("kimi"));
        assert_eq!(
            store.profile("local:workspace:ws::u").as_deref(),
            Some("opencode"),
            "旧格式的覆盖读不出来 = 升级即丢，这是不可接受的"
        );
        // 再写一次升级成 v2，且内容不丢
        store.set("local:tui::u", "deepseek");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"schema_version\""), "写回必须是 v2 格式");
        let reopened = SessionApiStore::open(&path);
        assert_eq!(
            reopened.profile("local:workspace:ws::u").as_deref(),
            Some("opencode")
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 显式继承要跨重启存活（否则"点跟随 → 重启 → 旧值回来"）。
    #[test]
    fn explicit_inherit_survives_reopen() {
        let path = temp_path("explicit");
        let _ = std::fs::remove_file(&path);
        {
            let store = SessionApiStore::open(&path);
            store.set("local:workspace:ws/v:u", "kimi");
            store.set("local:workspace:ws/v:u", "");
        }
        let reopened = SessionApiStore::open(&path);
        assert!(reopened.profile("local:workspace:ws/v:u").is_none());
        assert!(reopened.is_explicit_inherit("local:workspace:ws/v:u"));
        let _ = std::fs::remove_file(&path);
    }

    /// `attach` 与读盘都必须保留"显式继承 = None"：曾经 `attach` 经协议形态
    /// （`profile: String`）回写，把 `null` 变成 `Some("")`，于是 `profile()`
    /// 误报"有覆盖"并触发一次无意义的重建（每次重启后的首次使用都会改写时间戳）。
    #[test]
    fn attach_keeps_explicit_inherit_as_none() {
        let path = temp_path("attach-inherit");
        let _ = std::fs::remove_file(&path);
        {
            let store = SessionApiStore::open(&path);
            store.set("s-inherit", "");
            store.set("s-override", "kimi");
        }
        // 磁盘上 `null` 与 `""` 都读成 None（后者是历史版本写坏的形态）。
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"profile\": null"));
        let store = SessionApiStore::in_memory();
        store.attach(&path);
        assert!(store.profile("s-inherit").is_none(), "显式继承不得变成 Some(\"\")");
        assert!(store.is_explicit_inherit("s-inherit"));
        assert_eq!(store.profile("s-override").as_deref(), Some("kimi"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn snapshot_is_sorted_by_session_id() {
        let store = SessionApiStore::in_memory();
        store.set("b", "p1");
        store.set("a", "p2");
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot
                .iter()
                .map(|e| e.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"],
            "快照顺序必须稳定（BTreeMap），否则每次事件内容都在抖"
        );
    }

    #[test]
    fn survives_reopen() {
        let path = temp_path("reopen");
        let _ = std::fs::remove_file(&path);
        {
            let store = SessionApiStore::open(&path);
            store.set("local:tui::u", "deepseek");
            store.set("local:workspace:ws::u", "kimi");
        }
        let reopened = SessionApiStore::open(&path);
        assert_eq!(
            reopened.profile("local:tui::u").as_deref(),
            Some("deepseek"),
            "非工作区通道的覆盖必须跨重启存活（这正是本模块存在的理由）"
        );
        assert_eq!(
            reopened.profile("local:workspace:ws::u").as_deref(),
            Some("kimi")
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn corrupt_file_degrades_to_empty_instead_of_failing() {
        let path = temp_path("corrupt");
        std::fs::write(&path, b"{ not json").unwrap();
        let store = SessionApiStore::open(&path);
        assert!(
            store.profile("any").is_none(),
            "内容损坏时按空表继续——一次坏字符不该挡住整个服务启动"
        );
        // 仍然可用
        store.set("s1", "kimi");
        assert_eq!(store.profile("s1").as_deref(), Some("kimi"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        let store = SessionApiStore::open(&path);
        assert!(store.snapshot().is_empty());
    }

    /// 合并必须**跨人格**：只取当前 agent 的切片会让面板刷新后看到空表。
    ///
    /// 这正是用户报的「换完会话模型一刷新就变回去」——处理 `RequestState` 的
    /// agent 自己没有任何覆盖，于是整张表被替成空的。
    #[test]
    fn merge_overrides_keeps_entries_from_every_persona() {
        let merged = merge_overrides(vec![
            (
                "EchoCode".to_string(),
                vec![SessionApiOverrideEntry {
                    session_id: "local:workspace:echo-agent/v:local_user".into(),
                    profile: "opencode".into(),
                    ..Default::default()
                }],
            ),
            (
                "Alice".to_string(),
                vec![SessionApiOverrideEntry {
                    session_id: "local:tui::local_user".into(),
                    profile: "kimi".into(),
                    ..Default::default()
                }],
            ),
            ("__core".to_string(), Vec::new()),
        ]);
        assert_eq!(merged.len(), 2, "两个人格的条目都要在：{merged:?}");
        // 名称排序（BTreeMap）：输出稳定，便于 diff 与人工核对。
        assert_eq!(merged[0].session_id, "local:tui::local_user");
        assert_eq!(
            merged[1].session_id,
            "local:workspace:echo-agent/v:local_user"
        );
    }

    /// 同一会话被两个人格各设一次：保留第一个，不丢整张表。
    #[test]
    fn merge_overrides_prefers_newer_on_conflict() {
        // 都无时间戳（旧数据）→ 保留先到的
        let merged = merge_overrides(vec![
            (
                "A".to_string(),
                vec![SessionApiOverrideEntry {
                    session_id: "s".into(),
                    profile: "one".into(),
                    ..Default::default()
                }],
            ),
            (
                "B".to_string(),
                vec![SessionApiOverrideEntry {
                    session_id: "s".into(),
                    profile: "two".into(),
                    ..Default::default()
                }],
            ),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].profile, "one");

        // 有时间戳 → 新的胜（否则"部署期两个实例各写一次"会随机定胜负）
        let merged = merge_overrides(vec![
            (
                "A".to_string(),
                vec![SessionApiOverrideEntry {
                    session_id: "s".into(),
                    profile: "old".into(),
                    set_at_ms: 100,
                    ..Default::default()
                }],
            ),
            (
                "B".to_string(),
                vec![SessionApiOverrideEntry {
                    session_id: "s".into(),
                    profile: "new".into(),
                    set_at_ms: 200,
                    ..Default::default()
                }],
            ),
        ]);
        assert_eq!(merged[0].profile, "new");
    }

    /// `attach`（真实启动路径）必须读回盘上已有条目。
    ///
    /// 组合根的装配顺序是 `Agent::new`（纯内存空表）→ `session_api_path(...)`
    /// → `attach`。重启后覆盖能不能活下来，全看这一步。
    #[test]
    fn attach_loads_existing_entries() {
        let path = temp_path("attach");
        let _ = std::fs::remove_file(&path);
        {
            let seeding = SessionApiStore::open(&path);
            seeding.set("local:workspace:ws/v:u", "opencode");
        }
        // 晚绑定：先纯内存，再挂文件。
        let store = SessionApiStore::in_memory();
        assert!(store.path().is_none());
        store.attach(&path);
        assert_eq!(store.path().as_deref(), Some(path.as_path()));
        assert_eq!(
            store.profile("local:workspace:ws/v:u").as_deref(),
            Some("opencode"),
            "attach 必须把盘上条目读进内存，否则重启后徽标回落成 persona 值"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 晚绑定前内存里已有的条目**优先**于盘上的旧值。
    ///
    /// 顺序理由：内存代表"本次进程已经做出的决定"，盘上只是上次进程的意图。
    #[test]
    fn attach_keeps_in_memory_decisions() {
        let path = temp_path("attach-merge");
        let _ = std::fs::remove_file(&path);
        {
            let seeding = SessionApiStore::open(&path);
            seeding.set("s", "old");
            seeding.set("only-on-disk", "kimi");
        }
        let store = SessionApiStore::in_memory();
        store.set("s", "new");
        store.attach(&path);
        assert_eq!(store.profile("s").as_deref(), Some("new"));
        assert_eq!(store.profile("only-on-disk").as_deref(), Some("kimi"));
        let _ = std::fs::remove_file(&path);
    }

    /// 旁路只读：未运行的人格靠它把覆盖下发给面板（缺了这条，面板会在人格
    /// 退休后把该会话的覆盖当成"没有"，而 Core 仍按文件路由）。
    #[test]
    fn read_override_file_reads_another_personas_entries() {
        let path = temp_path("read-file");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, r#"{"local:tui::u":"opencode go"}"#).unwrap();
        let entries = read_override_file(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].session_id, "local:tui::u");
        assert_eq!(entries[0].profile, "opencode go");
        let _ = std::fs::remove_file(&path);
    }

    /// 文件不存在 / 内容损坏都退化成空表：覆盖是偏好，不是数据。
    #[test]
    fn read_override_file_tolerates_missing_and_broken() {
        let missing = temp_path("read-missing");
        let _ = std::fs::remove_file(&missing);
        assert!(read_override_file(&missing).is_empty());

        let broken = temp_path("read-broken");
        std::fs::write(&broken, "{not json").unwrap();
        assert!(read_override_file(&broken).is_empty());
        let _ = std::fs::remove_file(&broken);
    }
}

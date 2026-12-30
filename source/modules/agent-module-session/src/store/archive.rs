//! 会话级与全量清理、归档快照、提交校验与文件轮转。

use super::*;

/// 归档第一阶段（锁内）捕获的**提交凭据**：第二阶段在同一把
/// `commit_barrier` 写锁内逐项核对，全部一致才允许清理在线历史。
///
/// 事件用 SHA-256 指纹而不是条数：同数替换（`replace_all`、归并路径）能在
/// 不改变条数的情况下改写内容，只比条数会把它们当成“未变化”而错误清理。
/// 时间线有长度上限（`TRUNK_TIMELINE_MAX`），保留目标条目的副本做逐字段
/// 比对，防止清掉快照之后就地更新的内容。
struct ArchiveCommit {
    /// 快照时的历史内容代次（清理会推进）。
    history_epoch: u64,
    /// 目标会话（`None` = 全量）事件指纹。
    event_fingerprint: echo_session::CompactionPrefix,
    /// 快照时目标事件条数（仅诊断文案；判定以指纹为准）。
    event_count: usize,
    /// 快照时目标会话（`None` = 全量）的时间线条目。
    timeline: Vec<agent_module_management::protocol::TimelineMessage>,
}

impl TrunkStore {
    /// Erase all conversation memory: the durable event log, the in-memory
    /// trunk projection and the display timeline, then persist immediately so
    /// a restart cannot resurrect the cleared history. Identity labels
    /// (provenance metadata) and the session header are kept — they carry no
    /// message content.
    pub async fn clear_history(&self) -> Result<(), PersistSaveError> {
        let _guard = self.destructive_gate.lock().await;
        let (events_cleared, timeline_cleared) = self.clear_history_in_memory();
        self.save_now_checked().await?;
        tracing::info!(
            events_cleared,
            timeline_cleared,
            "clear_history: all sessions wiped and saved (events + projections + timeline)"
        );
        Ok(())
    }

    /// [`Self::clear_history`] 的内存部分（同步，不跨 await）：
    /// `commit_barrier` **写锁**覆盖"清日志 + 清投影 + 清时间线 + 推进
    /// 历史代次"。
    ///
    /// 与加载提交的互斥（2026-11 第二轮补充）：加载提交持同一把写锁，
    /// 且在写锁内比对 `history_epoch`。清空要么整个发生在加载提交之前
    /// （提交看到代次变化 → 拒绝安装旧历史），要么整个发生在之后
    /// （提交装完，清空再抹掉）——不会出现"清空后旧历史又被装回来"。
    ///
    /// 锁序：`destructive_gate` → `commit_barrier`。加载只取后者。
    pub(super) fn clear_history_in_memory(&self) -> (usize, usize) {
        let _commit_guard = self.commit_barrier.write();
        self.clear_history_under_commit_guard()
    }

    fn clear_history_under_commit_guard(&self) -> (usize, usize) {
        // 先拿 timeline 锁，再清事件日志/投影：归档提交用同一个 guard
        // 完成“核对目标时间线 → 清时间线 → 推归档提示”，`timeline_mut`
        // 的就地修改插不进核对与清理之间。
        let mut timeline = self.timeline.lock();
        self.clear_history_with_timeline(&mut timeline)
    }

    /// 清空事件日志 / 投影 / 已锁定的 timeline（调用方持 timeline 锁）。
    fn clear_history_with_timeline(
        &self,
        timeline: &mut Vec<agent_module_management::protocol::TimelineMessage>,
    ) -> (usize, usize) {
        let events_cleared = self.event_log.len();
        self.event_log.clear();
        for entry in self.session_histories.iter() {
            entry.value().lock().clear();
        }
        let timeline_cleared = timeline.len();
        timeline.clear();
        self.timeline_removed.fetch_add(
            timeline_cleared as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.bump_history_epoch(None);
        self.mark_dirty();
        (events_cleared, timeline_cleared)
    }

    /// 清理**单个会话**的记忆：事件日志中该会话的事件、该会话的上下文
    /// 投影、时间线中该会话的条目。
    ///
    /// 2026-10 用户报告修复：面板「清理历史记忆」此前映射到
    /// [`Self::clear_history`]（全量）——同一人格下其他会话（QQ 群/私聊、
    /// 其他 workspace 会话）的记忆被一并抹掉。现在 UI 走本方法按
    /// `session_id` 精确清理；全量版本保留（显式全清的管理语义）。
    ///
    /// `session == None` 的旧版事件不删（无归属信息，宁保守不误删）。
    pub async fn clear_session(&self, session_id: &str) -> Result<(), PersistSaveError> {
        let _guard = self.destructive_gate.lock().await;
        let (removed, timeline_removed, timeline_remaining) =
            self.clear_session_in_memory(session_id);
        self.save_now_checked().await?;
        tracing::info!(
            session = %session_id,
            removed_events = removed,
            timeline_removed,
            timeline_remaining,
            "session memory cleared and saved (scoped)"
        );
        Ok(())
    }

    /// [`Self::clear_session`] 的内存部分；`commit_barrier` 写锁 + 历史
    /// 代次推进与 [`Self::clear_history_in_memory`] 同语义——加载提交在
    /// 写锁内看到代次变化就拒绝安装文件历史，不会把刚清掉的会话装回来。
    pub(super) fn clear_session_in_memory(&self, session_id: &str) -> (usize, usize, usize) {
        let _commit_guard = self.commit_barrier.write();
        self.clear_session_under_commit_guard(session_id)
    }

    fn clear_session_under_commit_guard(&self, session_id: &str) -> (usize, usize, usize) {
        let mut timeline = self.timeline.lock();
        self.clear_session_with_timeline(session_id, &mut timeline)
    }

    /// 清空单会话的事件 / 投影 / 已锁定的 timeline（调用方持 timeline 锁）。
    fn clear_session_with_timeline(
        &self,
        session_id: &str,
        timeline: &mut Vec<agent_module_management::protocol::TimelineMessage>,
    ) -> (usize, usize, usize) {
        let removed = self.event_log.retain_excluding_session(session_id);
        // 2026-10-15 用户报障修复（uuapi 端点 400 "field messages is
        // required"）：必须**保留映射条目并原地清空**，不能 `remove`。
        // 身份对象 `Session.history` 持有同一 Arc 的拷贝（`get_or_create`
        // 命中既有身份时原样返回，`register_incoming_branch`/`process_message`
        // 读的也是它）。一旦摘除映射，下一条事件的 `reproject` 会经
        // `history_or_create` 新建第二个 Arc——旧 Arc 与后续投影永久脱节：
        // 该会话此后每个请求只剩系统提示词（严格端点 400 "field messages
        // is required"；宽松端点回复退化成自我介绍式问候），直到重启才自愈。
        // 保留 + 原地 clear 与全量 `clear_history` 语义一致。
        if let Some(history) = self.history_for(session_id) {
            history.lock().clear();
        }
        let before = timeline.len();
        timeline.retain(|entry| entry.session_id != session_id);
        let timeline_removed = before - timeline.len();
        let timeline_remaining = timeline.len();
        self.timeline_removed.fetch_add(
            timeline_removed as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.bump_history_epoch(Some(session_id));
        self.mark_dirty();
        (removed, timeline_removed, timeline_remaining)
    }

    /// 归档保留上限（archives/ 下本 stem 的归档文件数，最旧先删；
    /// 2026-10 议题：此前归档只增不减，一年可达数百 MB）。
    pub const DEFAULT_ARCHIVE_MAX_FILES: usize = 20;

    /// 仅测试：同一 store 克隆共享一次性钩子，在归档开始时取走。
    /// 不依赖路径或全局变量；即使归档提前失败也不会污染下一次操作。
    #[cfg(test)]
    pub(super) fn install_archive_io_hook(&self, hook: Box<dyn FnOnce() + Send + 'static>) {
        let mut slot = self
            .hooks
            .before_archive_io
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(slot.is_none(), "归档测试钩子尚未消费");
        *slot = Some(hook);
    }

    /// 归档文件名是否属于本 stem：`{stem}-{8位日期}-{6位时间}[-{reason}].json`。
    ///
    /// 2026-10 审计：前缀匹配必须**锚定时间戳段**——`starts_with("{stem}-")`
    /// 会让 stem `x` 误统计/删除 `x-y` 的归档（改名/新增 agent 后旧 stem
    /// 归档被连带清理）。
    pub(super) fn is_own_archive_name(name: &str, stem: &str) -> bool {
        let Some(rest) = name.strip_prefix(stem) else {
            return false;
        };
        let Some(rest) = rest.strip_prefix('-') else {
            return false;
        };
        let Some(stamp) = rest.strip_suffix(".json") else {
            return false;
        };
        // stamp: `20261013-074421` / `20261013-074421-123`（2026-10 起带毫秒）
        // 或追加 `-{reason}`（如 `-precompact`）。
        let bytes = stamp.as_bytes();
        if bytes.len() < 15 || bytes[8] != b'-' {
            return false;
        }
        if !bytes[..8].iter().all(u8::is_ascii_digit)
            || !bytes[9..15].iter().all(u8::is_ascii_digit)
        {
            return false;
        }
        // 仅轮转已知生产格式；未知 reason、短尾、嵌套时间戳（更长的 stem）
        // 不能证明归属，不删。先验证 ASCII 前缀，避免短 UTF-8 尾部切片越界。
        let mut parts = stamp[15..].split('-');
        if parts.next() != Some("") {
            return false;
        }
        let mut parts = parts.peekable();
        if parts
            .peek()
            .is_some_and(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
        {
            parts.next();
        }
        if parts.peek() == Some(&"precompact") {
            parts.next();
        }
        match parts.next() {
            None => true,
            Some(serial) => {
                serial
                    .parse::<u64>()
                    .is_ok_and(|n| n > 0 && n.to_string() == serial)
                    && parts.next().is_none()
            }
        }
    }

    /// 归档保留清理：`archives/` 下**本 stem**（时间戳锚定）的归档按
    /// 文件名内嵌时间戳（字典序 = 时间序）保留最新 `max` 份，多余的最旧
    /// 先删（删除失败仅记日志不阻塞归档）。
    pub fn prune_archives(archive_dir: &std::path::Path, stem: &str, max: usize) {
        if max == 0 || !archive_dir.is_dir() {
            return;
        }
        let Ok(_guard) = Self::archive_io_lock(archive_dir) else {
            return;
        };
        Self::prune_locked(archive_dir, stem, max, None);
    }

    // 独立 store、直接调用 archive_snapshot 和已取消的 spawn_blocking 也须互斥。
    // 锁文件在归档目录外，不参与枚举；锁只跨同步文件操作，不跨 await。
    fn archive_io_lock(dir: &std::path::Path) -> std::io::Result<std::fs::File> {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.with_extension("archive-lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    fn prune_locked(archive_dir: &std::path::Path, stem: &str, max: usize, before: Option<&str>) {
        if max == 0 {
            return;
        }
        let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
        if let Ok(read) = std::fs::read_dir(archive_dir) {
            for entry in read.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if !entry.file_type().is_ok_and(|kind| kind.is_file())
                    || !Self::is_own_archive_name(name, stem)
                {
                    continue;
                }
                entries.push((name.to_string(), entry.path()));
            }
        }
        if entries.len() <= max {
            return;
        }
        // 2026-10 上下文审计 🔵 修复：按文件名排序而非 mtime——归档名内嵌
        // 时间戳（字典序 = 时间序），文件被复制/恢复后 mtime 失真会淘汰错
        // 目标。
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let doomed = entries.len() - max;
        for (name, path) in entries.into_iter().take(doomed) {
            // 同秒的 reason / 冲突序号不能按字典序判新旧；时钟回拨亦宁可超限。
            if before.is_some_and(|cutoff| &name[..stem.len() + 16] >= cutoff) {
                break;
            }
            if let Err(e) = std::fs::remove_file(&path) {
                tracing::warn!(path = %path.display(), %e, "archive prune failed");
            } else {
                tracing::info!(path = %path.display(), "old archive pruned");
            }
        }
    }

    /// 归档会话（整档）：把**内存快照**（序列化当前态）复制到
    /// `archives/{stem}-{ts}.json`，再清空全部历史（归档后从头开始）。
    /// 返回归档文件路径。
    ///
    /// 2026-10 审计修复两处：
    /// - 归档源从"复制磁盘文件"改为内存快照——磁盘最多落后 30s 保存
    ///   周期，窗口内已接收的事件此前"未归档即被清"，归档与日志双失；
    /// - 提示行走统一 `push_timeline_blocking`（seq / 计数 / 上限），
    ///   不再绕过探针对账（见 [`Self::push_timeline_blocking`]）。
    pub async fn archive_history(&self) -> Result<String, String> {
        self.archive_scoped(None).await
    }

    /// 归档整档快照并只清理指定会话。快照写出前不会清理任何事件。
    pub async fn archive_session(&self, session_id: &str) -> Result<String, String> {
        self.archive_scoped(Some(session_id.to_string())).await
    }

    async fn archive_scoped(&self, session: Option<String>) -> Result<String, String> {
        // 与其他归档、清理互斥，从读快照前一直持有到清理结果落盘。
        let _guard = self.destructive_gate.lock().await;
        #[cfg(test)]
        let io_hook = self
            .hooks
            .before_archive_io
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        // ── 阶段 1：锁内只捕获结构化快照与提交凭据 ─────────────────────
        //
        // 读锁（不是写锁）：append / push 都持读锁，快照 clone 期间它们
        // 可以继续；写锁只在下面很短的第二阶段提交窗口内持有。快照的
        // 事件日志克隆自身在 EventLog 内部锁里是一次一致的时点副本。
        let (snapshot, history_epoch) = {
            let _commit_guard = self.commit_barrier.read();
            let snapshot = self.snapshot_under_commit_guard();
            let has_content = match session.as_deref() {
                Some(id) => {
                    snapshot
                        .events
                        .iter()
                        .any(|event| event.session() == Some(id))
                        || snapshot.timeline.iter().any(|entry| entry.session_id == id)
                }
                None => !snapshot.events.is_empty() || !snapshot.timeline.is_empty(),
            };
            if !has_content {
                return Err("没有可归档的历史（会话为空）".to_string());
            }
            (snapshot, self.history_epoch())
        };

        // 指纹/时间线副本从同一份不可变快照推导，放在锁外：归档不需要
        // 为 SHA-256 / 逐条 clone 占住 commit_barrier。
        let (event_fingerprint, event_count) = match session.as_deref() {
            Some(id) => {
                let events: Vec<_> = snapshot
                    .events
                    .iter()
                    .filter(|event| event.session() == Some(id))
                    .cloned()
                    .collect();
                (echo_session::CompactionPrefix::of(&events), events.len())
            }
            None => (
                echo_session::CompactionPrefix::of(&snapshot.events),
                snapshot.events.len(),
            ),
        };
        let timeline = match session.as_deref() {
            Some(id) => snapshot
                .timeline
                .iter()
                .filter(|entry| entry.session_id == id)
                .cloned()
                .collect(),
            None => snapshot.timeline.clone(),
        };
        let commit = ArchiveCommit {
            history_epoch,
            event_fingerprint,
            event_count,
            timeline,
        };

        // ── 阶段 1b：锁外序列化 + 可靠写出归档（blocking 线程） ────────
        let store = self.clone();
        let archive = tokio::task::spawn_blocking(move || {
            let data = snapshot
                .serialize()
                .ok_or_else(|| "会话快照序列化失败，历史未改动".to_string())?;
            // 仅测试：在“序列化完成 → 写归档”之间模拟慢 IO。
            #[cfg(test)]
            if let Some(hook) = io_hook {
                hook();
            }
            store.write_archive_file(&data, None)
        })
        .await
        .map_err(|error| format!("归档任务异常，请核对内存及归档状态：{error}"))??;

        // ── 阶段 2：锁内核对提交凭据，全部一致才清理 ───────────────────
        //
        // 变化（append / insert / 同数改写 / 时间线就地修改 / 清空）
        // 一律拒绝清理，并保留刚写出的备份：错误返回，在线历史原样保留。
        let commit_result = {
            let _commit_guard = self.commit_barrier.write();
            let current_epoch = self.history_epoch();
            if current_epoch != commit.history_epoch {
                Err(format!(
                    "历史代次已变化（快照 {} → 当前 {current_epoch}）",
                    commit.history_epoch
                ))
            } else {
                let (current_fingerprint, current_count) = match session.as_deref() {
                    Some(id) => {
                        let events = self.event_log.events_for_session(id);
                        let count = events.len();
                        (echo_session::CompactionPrefix::of(&events), count)
                    }
                    None => self.event_log.with_events(|events| {
                        (echo_session::CompactionPrefix::of(events), events.len())
                    }),
                };
                let scope = if session.is_some() {
                    "目标会话事件"
                } else {
                    "全量事件"
                };
                if current_fingerprint != commit.event_fingerprint
                    || current_count != commit.event_count
                {
                    Err(format!(
                        "{scope}内容或条数已变化（快照 {} 条，当前 {} 条）",
                        commit.event_count, current_count
                    ))
                } else {
                    // 核对与清理共用同一把 timeline 锁：`timeline_mut` 的
                    // 就地修改（工具完成回填等）不经过 commit_barrier，
                    // 只有把“比对 → 清目标条目 → 推归档提示”放在同一个
                    // guard 里，才能保证不会清掉核对之后才补上的内容。
                    let mut timeline = self.timeline.lock();
                    let timeline_matches = match session.as_deref() {
                        Some(id) => timeline
                            .iter()
                            .filter(|entry| entry.session_id == id)
                            .eq(commit.timeline.iter()),
                        None => timeline.as_slice() == commit.timeline.as_slice(),
                    };
                    let scope = if session.is_some() {
                        "目标会话时间线"
                    } else {
                        "全量时间线"
                    };
                    if !timeline_matches {
                        Err(format!(
                            "{scope}内容或条数已变化（快照 {} 条，当前 {} 条）",
                            commit.timeline.len(),
                            timeline
                                .iter()
                                .filter(|entry| session
                                    .as_deref()
                                    .is_none_or(|id| entry.session_id == id))
                                .count()
                        ))
                    } else {
                        match session.as_deref() {
                            Some(id) => {
                                self.clear_session_with_timeline(id, &mut timeline);
                            }
                            None => {
                                self.clear_history_with_timeline(&mut timeline);
                            }
                        }
                        self.push_timeline_locked(
                            &mut timeline,
                            agent_module_management::protocol::TimelineMessage::system(
                                match session.as_deref() {
                                    Some(id) => {
                                        format!("会话历史已归档：{archive}（会话 {id}）")
                                    }
                                    None => format!("历史已归档：{archive}"),
                                },
                                session.clone().unwrap_or_default(),
                                chrono::Utc::now().timestamp(),
                            ),
                        );
                        self.mark_dirty();
                        Ok(())
                    }
                }
            }
        };
        if let Err(reason) = commit_result {
            return Err(format!(
                "归档期间历史已变化，在线历史未清理（备份已保留：{archive}）：{reason}"
            ));
        }

        self.save_now_checked().await.map_err(|error| format!(
            "归档快照已写入 {archive}，内存历史已清理，但清理结果尚未落盘；重启可能恢复旧历史：{error}"
        ))?;
        Ok(archive)
    }

    /// 把序列化数据写入 `archives/{stem}-{ts}[-{suffix}].json`，并按
    /// [`Self::DEFAULT_ARCHIVE_MAX_FILES`] 做保留清理。返回归档文件路径。
    ///
    /// 2026-10 审计：归档数据统一**来自内存快照**（调用方先 `serialize()`），
    /// 不再复制磁盘文件——磁盘最多落后 30s 保存周期，此前 ArchiveHistory
    /// 走磁盘会在"归档后立即清空"时让窗口内已接收事件"未归档即被清"，
    /// 归档与日志双失。
    pub(super) fn write_archive_file(
        &self,
        data: &str,
        suffix: Option<&str>,
    ) -> Result<String, String> {
        let path = self
            .persist_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "没有可归档的会话文件（未启用持久化）".to_string())?;
        let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        let archive_dir = dir.join("archives");
        std::fs::create_dir_all(&archive_dir)
            .map_err(|e| format!("create archives dir failed: {e}"))?;
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| "无法确定归档文件名".to_string())?;
        if suffix.is_some_and(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }) {
            return Err("归档原因不合法".to_string());
        }
        let _guard = Self::archive_io_lock(&archive_dir)
            .map_err(|e| format!("lock archive directory failed: {e}"))?;
        // 时间戳带毫秒段，减少同秒内连续归档的文件名冲突。
        let now = chrono::Utc::now();
        let ts = now.format("%Y%m%d-%H%M%S-%3f");
        let cutoff = format!("{stem}-{}", now.format("%Y%m%d-%H%M%S"));
        // 同毫秒也可能并发归档；create_new 从文件系统层拒绝覆盖旧备份。
        let mut serial = 0u64;
        let (archive, mut file) = loop {
            let reason = match suffix {
                Some(reason) => format!("-{reason}"),
                None => String::new(),
            };
            let disambiguator = if serial == 0 {
                String::new()
            } else {
                format!("-{serial}")
            };
            let candidate = archive_dir.join(format!("{stem}-{ts}{reason}{disambiguator}.json"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    serial += 1;
                }
                Err(error) => return Err(format!("create archive failed: {error}")),
            }
        };
        use std::io::Write as _;
        if let Err(error) = file
            .write_all(data.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&archive);
            return Err(format!("write/sync archive failed（历史未清理）: {error}"));
        }
        // 备份作为删除原事件的前置条件，Unix 下还需同步目录项。
        #[cfg(unix)]
        std::fs::File::open(&archive_dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| format!("sync archive directory failed（历史未清理）: {error}"))?;
        Self::prune_locked(
            &archive_dir,
            stem,
            Self::DEFAULT_ARCHIVE_MAX_FILES,
            Some(&cutoff),
        );
        Ok(archive.display().to_string())
    }

    /// 归档当前会话文件的**内存快照**到 `archives/{stem}-{ts}-{reason}.json`。
    ///
    /// 只写备份，不清理在线历史；未配置持久化路径时返回 Err。
    pub async fn archive_snapshot(&self, reason: &str) -> Result<String, String> {
        let data = self
            .serialize()
            .ok_or_else(|| "会话快照序列化失败（时间线锁被占用）".to_string())?;
        self.write_archive_file(&data, Some(reason))
    }
}

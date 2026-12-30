//! 自愈：代理挂了自动拉起，节点失效自动重挑。
//!
//! # 为什么需要它
//!
//! 这套机制此前失效过两次，**两次都不是代码 bug，而是"没人知道它什么时候
//! 坏了"**：
//!
//! 1. 钉住的节点停了（TCP 连不上）→ 表现为 `tls handshake eof`，
//!    Core 的日志里刷一片连接失败，而真因是一个远端服务器下线了；
//! 2. 订阅换了命名风格 → 挑节点的脚本筛不出候选，报"所有节点都不可达"，
//!    而其实 47 个节点一个都没试过。
//!
//! 两次都靠人工看日志才发现。而这类失败的形态很固定：**代理还活着、配置还
//! 合法、只有一个节点不可用了**。于是它可以被自动发现并自动修好。
//!
//! # 判据与动作
//!
//! 每隔 [`DEFAULT_INTERVAL`]（默认 5 分钟）做一次检查：
//!
//! | 观察 | 动作 |
//! |---|---|
//! | 单元没在跑 | 重新启动它 |
//! | 代理组没有成员（订阅没拉到） | 同步订阅（重新生成配置并重启） |
//! | 当前节点探测不到 / 落地不在白名单 | 重新挑节点 |
//! | 一切正常 | 什么都不做 |
//!
//! # 为什么必须"连续 N 次才动作"
//!
//! 单次探测失败最常见的原因是**网络抖动**（尤其跨境线路）。一次抖动就切节点
//! 会让代理一直在换出口，而 OpenAI 对频繁变化的出口 IP 更敏感。所以所有
//! "不通"类判定都要连续 [`FAILURE_THRESHOLD`] 次（默认 2 次 = 约 10 分钟）
//! 才触发动作。
//!
//! 唯一的例外是"单元没在跑"——那是确定性事实，不需要确认。
//!
//! # 为什么在后台任务里而不是 timer 单元
//!
//! 自愈要读设置（间隔、开关）、要更新模块状态（`last_pick` / `last_error`
//! 供面板显示），还要和面板的手动操作互斥。这些都是进程内状态——扔给外部
//! timer 就得把同一份状态序列化出去再读回来，而它本来就在内存里。
//!
//! 代价是 Core 重启时自愈也停（但那时模块自己的 `auto_start` 会先把代理拉起）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::{config, picker, service::ProxyState, supervisor};

/// 默认检查间隔。
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(300);

/// 连续多少次探测失败才动作（避免单次抖动就切节点）。
pub const FAILURE_THRESHOLD: u32 = 2;

/// 一次检查的结论（也是日志里的一句话）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// 设置里关掉了自愈，或没配订阅。
    Skip,
    /// 一切正常。
    Healthy,
    /// 单元没在跑 → 已重新启动。
    Restarted,
    /// 代理组没有成员 → 已同步订阅。
    Refreshed,
    /// 当前节点失效 → 已重新挑节点。
    Repicked,
    /// 这一次探测失败，但还没到阈值。
    Tolerating { consecutive: u32 },
    /// 处理失败（错误原因）。
    Failed(String),
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 用变体名（不含参数）——日志字段里要的是"哪一类结论"，
        // 人话版本走 `describe()`。
        let tag = match self {
            Verdict::Skip => "skip",
            Verdict::Healthy => "healthy",
            Verdict::Restarted => "restarted",
            Verdict::Refreshed => "refreshed",
            Verdict::Repicked => "repicked",
            Verdict::Tolerating { .. } => "tolerating",
            Verdict::Failed(_) => "failed",
        };
        f.write_str(tag)
    }
}

impl Verdict {
    /// 是否需要写进日志（`Healthy` / `Skip` / `Tolerating` 是常态，只在 debug 级）。
    pub fn is_notable(&self) -> bool {
        matches!(
            self,
            Verdict::Restarted | Verdict::Refreshed | Verdict::Repicked | Verdict::Failed(_)
        )
    }

    pub fn describe(&self) -> String {
        match self {
            Verdict::Skip => "未启用自愈或未配订阅，跳过".into(),
            Verdict::Healthy => "代理正常".into(),
            Verdict::Restarted => "代理单元未运行，已重新启动".into(),
            Verdict::Refreshed => "代理组没有成员，已同步订阅".into(),
            Verdict::Repicked => "当前节点失效，已重新挑节点".into(),
            Verdict::Tolerating { consecutive } => format!(
                "探测失败（连续 {consecutive}/{FAILURE_THRESHOLD} 次），暂不动作"
            ),
            Verdict::Failed(reason) => format!("自愈失败：{reason}"),
        }
    }
}

/// 检查一次（**阻塞**；调用方放在阻塞线程里跑）。
///
/// `consecutive` 是"当前节点已连续失败几次"（本次之前）。返回的
/// `(Verdict, 新的 consecutive)` 由调用方持有——它跨 tick 保留状态，
/// 而本函数保持无状态（便于单测）。
pub fn check_once(state: &Arc<ProxyState>, consecutive: u32) -> (Verdict, u32) {
    let settings = state.settings();
    if !settings.auto_heal {
        return (Verdict::Skip, 0);
    }
    if !settings.has_subscription() {
        return (Verdict::Skip, 0);
    }

    // ── 1. 进程在吗 ──
    //
    // 这是确定性事实，不需要连续确认：单元不在跑就是"代理没在工作"，
    // 此刻任何 OpenAI 请求都会失败。直接重启。
    match super::ensure_started(state) {
        Ok(true) => return (Verdict::Restarted, 0),
        Ok(false) => {}
        Err(error) => {
            state.set_error(Some(error.clone()));
            return (Verdict::Failed(error), 0);
        }
    }
    let Ok(settings) = state.live_settings() else {
        return (Verdict::Failed("无法确认代理实际端口".into()), 0);
    };

    // ── 2. 代理组有成员吗 ──
    //
    // 没有成员 = 订阅没拉到（`proxy-providers` 的首次拉取失败 / 订阅地址失效）。
    // 空组下"探测失败"是必然的，此时切节点没有意义——先同步订阅。
    if let Ok(0) = supervisor::wait_provider(&settings, config::GROUP, Duration::from_secs(1)) {
        let outcome = super::refresh_proxy(state);
        return match outcome {
            Ok(_) => (Verdict::Refreshed, 0),
            Err(error) => {
                state.set_error(Some(error.clone()));
                (Verdict::Failed(error), 0)
            }
        };
    }
    // 有成员（或超时但组存在）→ 继续探测。

    // ── 3. 当前节点还能用吗 ──
    let allowed = settings.allowed_country_codes();
    match picker::probe_once(&settings) {
        Ok((loc, _ip)) => {
            if allowed.iter().any(|code| code == &loc) {
                state.set_error(None);
                (Verdict::Healthy, 0)
            } else {
                // 通了但落地在不支持的地区（节点被换到别处、或机场改了路由）。
                // 这是确定性问题，立刻重挑。
                repick(state, &format!("当前节点落地 {loc}（不在白名单）"))
            }
        }
        Err(reason) => {
            let next = consecutive.saturating_add(1);
            if next < FAILURE_THRESHOLD {
                // 单次失败最常见是跨境抖动，容忍一次。
                (Verdict::Tolerating { consecutive: next }, next)
            } else {
                repick(state, &reason)
            }
        }
    }
}

/// 重新挑节点并把结论折进 `Verdict`。
fn repick(state: &Arc<ProxyState>, reason: &str) -> (Verdict, u32) {
    let Ok(settings) = state.live_settings() else {
        return (Verdict::Failed("无法确认代理实际端口".into()), 0);
    };
    match picker::pick(&settings, config::GROUP, picker::default_budget()) {
        Ok(outcome) => {
            let node = outcome.node.clone();
            let location = outcome.location.clone();
            // `summary()` 在 pick 内部已用于日志；这里把结论记进 `last_pick`
            // 让面板能显示"上次为什么被切"。
            state.record_pick(outcome);
            state.set_error(None);
            tracing::warn!(
                module = super::MODULE_ID,
                reason,
                node,
                location,
                "已在自愈中重新挑节点"
            );
            (Verdict::Repicked, 0)
        }
        Err(error) => {
            let message = format!("{reason}；重新挑节点也失败：{error}");
            state.set_error(Some(message.clone()));
            (Verdict::Failed(message), 0)
        }
    }
}

/// 起一个后台自愈循环。
///
/// 返回的 `CancellationToken` 用于停机；调用方（模块 mount）把它持有到
/// 卸载。不给取消时进程退出会直接带走任务，但显式取消能让"卸载模块"也干净。
pub fn spawn(state: Arc<ProxyState>, cancel: tokio_util::sync::CancellationToken) {
    tokio::spawn(async move {
        // 首轮延后：Core 启动时模块自己的 auto_start 正在拉代理（下载 / 等
        // 端口可能几十秒），立刻检查只会得到一个"还在启动中"的假失败。
        tokio::time::sleep(Duration::from_secs(60)).await;
        let mut consecutive: u32 = 0;
        // 防止两轮重叠：`pick` 可能要跑一两分钟，而间隔是 5 分钟——正常情况下
        // 不会重叠，但若用户把间隔调到很小就会。用 CAS 挡住。
        let guard = Arc::new(AtomicBool::new(false));
        loop {
            // **先检查再睡**：首轮的 60 秒等待已经在循环外做过，这里立刻
            // 检查一次比"再等 5 分钟"有用得多——Core 刚起来的这段时间恰好是
            // 配置最容易出问题的窗口（代理还没稳定、节点还没验证）。
            if cancel.is_cancelled() {
                tracing::debug!(module = super::MODULE_ID, "自愈循环收到取消信号，退出");
                return;
            }
            if guard.swap(true, Ordering::SeqCst) {
                tracing::debug!(module = super::MODULE_ID, "上一轮自愈尚未结束，跳过本次检查");
                continue;
            }
            let worker = Arc::clone(&state);
            let previous = consecutive;
            let result = tokio::task::spawn_blocking(move || check_once(&worker, previous)).await;
            guard.store(false, Ordering::SeqCst);
            match result {
                Ok((verdict, next)) => {
                    consecutive = next;
                    if verdict.is_notable() {
                        tracing::info!(
                            module = super::MODULE_ID,
                            verdict = %verdict,
                            detail = %verdict.describe(),
                            "代理自愈"
                        );
                    } else {
                        // 心跳用 info：它是"这套机制还活着"的唯一证据。
                        // 此前两次失效都是"没人知道它什么时候坏了"——而如果
                        // 正常轮次完全不落日志，坏了也看不出来（只能从"没有
                        // 日志"推断，而那与"没启用"无法区分）。
                        tracing::info!(
                            module = super::MODULE_ID,
                            verdict = %verdict.describe(),
                            "代理自愈检查"
                        );
                    }
                }
                Err(error) => {
                    consecutive = 0;
                    tracing::warn!(
                        module = super::MODULE_ID,
                        %error,
                        "自愈检查线程崩溃（下一轮继续）"
                    );
                }
            }
            // 睡到下一轮（可被取消打断）。
            tokio::select! {
                _ = cancel.cancelled() => {
                    tracing::debug!(module = super::MODULE_ID, "自愈循环收到取消信号，退出");
                    return;
                }
                _ = tokio::time::sleep(DEFAULT_INTERVAL) => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings;

    fn state(auto_heal: bool, subscription: bool) -> Arc<ProxyState> {
        let settings = settings::Settings {
            auto_heal,
            subscription_url: if subscription {
                "https://example.com/sub".into()
            } else {
                String::new()
            },
            // 用一个不存在的单元名：`supervisor::state` 回默认空状态（running=false）。
            unit_name: "echo-agent-proxy-watchdog-test-nonexistent".into(),
            ..Default::default()
        };
        ProxyState::new(std::env::temp_dir().join(format!("echo-proxy-watchdog-{}", std::process::id())), settings)
    }

    /// 关掉自愈时不做任何事——不能因为"没开"就去动用户手动停掉的代理。
    #[test]
    fn disabled_heal_does_nothing() {
        let state = state(false, true);
        let (verdict, next) = check_once(&state, 5);
        assert_eq!(verdict, Verdict::Skip);
        assert_eq!(next, 0, "跳过要清零计数，否则下次开起来会立刻动作");
    }

    /// 没配订阅时同样跳过：此时"启动代理"必然失败，报错只会制造噪音。
    #[test]
    fn missing_subscription_is_skipped() {
        let state = state(true, false);
        let (verdict, _) = check_once(&state, 0);
        assert_eq!(verdict, Verdict::Skip);
    }

    /// 单元没在跑是确定性事实：**一次**就该重启，不等阈值。
    ///
    /// 这里断言的是"没有订阅时不会走到启动"与"有订阅时会尝试启动"两件事的
    /// 分界——真正的启动需要 mihomo 二进制，单测里不装，所以断言的是失败
    /// 形态而不是成功形态。
    #[test]
    fn stopped_unit_is_actionable_without_confirmation() {
        let state = state(true, true);
        std::fs::create_dir(state.data_dir()).unwrap();
        let (verdict, next) = check_once(&state, 0);
        std::fs::remove_dir_all(state.data_dir()).unwrap();
        assert_eq!(next, 0, "确定性事实不该累积失败计数");
        match verdict {
            // 没有真实二进制 → 启动失败是预期结果；关键是不停在 Tolerating。
            Verdict::Failed(reason) => assert!(reason.contains("mihomo"), "{reason}"),
            other => panic!("停着的单元必须立刻有动作，实际 {other:?}"),
        }
    }

    #[test]
    fn notable_verdicts_are_the_actionable_ones() {
        for verdict in [
            Verdict::Restarted,
            Verdict::Refreshed,
            Verdict::Repicked,
            Verdict::Failed("x".into()),
        ] {
            assert!(verdict.is_notable(), "{verdict:?} 应写进日志");
        }
        for verdict in [
            Verdict::Skip,
            Verdict::Healthy,
            Verdict::Tolerating { consecutive: 1 },
        ] {
            assert!(!verdict.is_notable(), "{verdict:?} 不该刷日志");
        }
    }

    #[test]
    fn tolerating_message_shows_progress() {
        let text = Verdict::Tolerating { consecutive: 1 }.describe();
        assert!(text.contains(&format!("1/{FAILURE_THRESHOLD}")), "{text}");
    }
}

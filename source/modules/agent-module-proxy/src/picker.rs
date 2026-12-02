//! 从代理组里挑一个**真正能落地 OpenAI 支持地区**的节点并钉住。
//!
//! # 为什么绝不能只靠 mihomo 的健康检查
//!
//! 健康检查只看"连不连得通"（通常是 `gstatic.com/generate_204`）。一个名字叫
//! 「英国-优化」的节点完全可能实际落地在香港——机场的线路名与真实出口经常
//! 不一致。香港会被 OpenAI 拒绝（`403 unsupported_country_region_territory`），
//! 于是"节点健康、登录却失败"，症状与真因差得很远。
//!
//! 所以判据只有一个：**问 OpenAI 本人**——请求 `chatgpt.com/cdn-cgi/trace`，
//! 看返回的 `loc=` 是否在白名单里。这同时也是"地区是否被拒"的最终事实。
//!
//! # 为什么必须逐个真探
//!
//! 节点名里的国家码也只是机场的声明。要证明它真在支持地区，只能拨过去看。
//! 探测一次约 1–10 秒，48 个节点全探一遍是分钟级——所以这里按顺序探到第一个
//! 可用的就停，并优先试**当前已选**的那个（多数情况下它还是好的，省一次切换）。

use std::time::{Duration, Instant};

use super::settings::Settings;

/// 一次挑节点的结果。
#[derive(Debug, Clone, Default)]
pub struct PickOutcome {
    /// 最终钉住的节点名（空 = 一个都没探通）。
    pub node: String,
    /// 该节点的落地国家码。
    pub location: String,
    /// 该节点的出口 IP（trace 返回的原值���排查用）。
    pub exit_ip: String,
    /// 探测过的节点数。
    pub probed: usize,
    /// 跳过的节点数与原因摘要（前几条，供面板显示）。
    pub skipped: Vec<String>,
    /// 总耗时（毫秒）。
    pub elapsed_ms: u64,
}

impl PickOutcome {
    /// 人话摘要（写进面板的状态行）。
    pub fn summary(&self) -> String {
        if self.node.is_empty() {
            return format!(
                "没有可用节点：探测 {} 个，全部不在支持地区或不可达",
                self.probed
            );
        }
        format!(
            "已钉住 {}（loc={}），探测 {} 个节点，耗时 {}s",
            self.node,
            self.location,
            self.probed,
            self.elapsed_ms / 1000
        )
    }
}

/// 单次探测的超时（拨号 + TLS + 一个很小的响应）。
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 整个挑选过程的时间上限：超了就返回"已知最好的"，不让面板干等。
const PICK_BUDGET: Duration = Duration::from_secs(150);

/// 代理组里的一个节点（面板的节点列表）。
#[derive(Debug, Clone)]
pub struct GroupNode {
    /// 节点名（就是面板上要显示、也是 `select` 要回传的那个字符串）。
    pub name: String,
    /// mihomo 的节点类型（`Shadowsocks` / `Vmess` / `Hysteria2` / `Direct` …）。
    pub kind: String,
    /// 最近一次测得的延迟（毫秒；`None` = 从未测过或测不通）。
    pub delay_ms: Option<u64>,
    /// 是否是当前选中的那个。
    pub current: bool,
}

/// 读代理组的节点清单（面板据此画"像 Clash 一样的节点列表"）。
///
/// ## 为什么只请求一次 `/proxies`
///
/// `/proxies/{group}` 只给 `all`（名字数组）与 `now`，不给每个节点的类型与
/// 延迟；要拿延迟就得再请求 `/proxies`（全量）。而 `/proxies` 的响应里
/// **每个组的条目本身就带 `all` 与 `now`**，所以一次请求就能拿到全部三样。
/// 订阅节点多时 `/proxies` 有几十 KB，两次请求的差别不大，但少一次往返、少
/// 一条"其中一个失败了怎么办"的分支。
///
/// ## 延迟是"历史"不是"现在"
///
/// mihomo 的 `history` 只在**测过之后**才有值（启动时全空，Clash 也是这个
/// 行为）。所以 `delay_ms = None` 不是"这条不通"，而是"还没测过"——面板要
/// 分得清这两件事，否则会把没测过的节点全部标红。
pub fn nodes(settings: &Settings, group: &str) -> Result<Vec<GroupNode>, String> {
    let client = http_client()?;
    let base = format!("http://127.0.0.1:{}", settings.controller_port);
    let text = client
        .get(format!("{base}/proxies"))
        .send()
        .map_err(|error| format!("读代理列表失败（代理没在运行？）：{error}"))?
        .text()
        .map_err(|error| format!("读代理列表响应失败：{error}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("代理列表不是 JSON：{error}"))?;
    parse_nodes(&value, group)
}

/// 从 `/proxies` 的响应里取出某组的节点（纯函数，便于用固定 JSON 测）。
///
/// 单独拆出来的理由：这段解析有一串"缺字段就默认"的分支，而它们的正确性
/// 不该依赖一台正在运行的 mihomo。固定 JSON 能钉住：成员的**顺序**按组的
/// `all`（Clash 的面板就是这个顺序）、`history` 取最后一条、`delay: 0` 视为
/// "未测出"而不是"0 毫秒"。
fn parse_nodes(value: &serde_json::Value, group: &str) -> Result<Vec<GroupNode>, String> {
    let proxies = value
        .get("proxies")
        .and_then(|proxies| proxies.as_object())
        .ok_or_else(|| "代理列表里没有 proxies 字段（mihomo 版本不兼容？）".to_string())?;

    let group_entry = proxies
        .get(group)
        .ok_or_else(|| format!("代理组 {group} 不存在（订阅没拉到？先点「同步订阅」）"))?;
    let all = group_entry
        .get("all")
        .and_then(|all| all.as_array())
        .ok_or_else(|| format!("代理组 {group} 没有成员列表"))?;
    let current = group_entry
        .get("now")
        .and_then(|now| now.as_str())
        .unwrap_or_default()
        .to_string();

    let mut nodes = Vec::with_capacity(all.len());
    for item in all {
        let Some(name) = item.as_str() else {
            continue;
        };
        let entry = proxies.get(name);
        let kind = entry
            .and_then(|entry| entry.get("type"))
            .and_then(|kind| kind.as_str())
            .unwrap_or_default()
            .to_string();
        // `history` 是数组，取**最后一条**：它是最近一次测速。
        let delay_ms = entry
            .and_then(|entry| entry.get("history"))
            .and_then(|history| history.as_array())
            .and_then(|history| history.last())
            .and_then(|last| last.get("delay"))
            .and_then(|delay| delay.as_u64())
            .filter(|delay| *delay > 0);
        nodes.push(GroupNode {
            name: name.to_string(),
            kind,
            delay_ms,
            current: name == current,
        });
    }
    Ok(nodes)
}

/// 把组切到**指定名字**的节点（不挑、不重试——用户点名要哪一个）。
///
/// 返回切换后的 `(loc, ip)`：切换本身是毫秒级的，但"切过去了"不等于"能
/// 出去"，所以紧接着打一次 trace。用户点节点最想知道的就是"这个能不能用"。
///
/// 名字先对成员表校验：mihomo 对未知名字回 400，而那句 400 看不出是"打错字"
/// 还是"节点已从订阅里消失"。
pub fn select_node(
    settings: &Settings,
    group: &str,
    name: &str,
) -> Result<(String, String), String> {
    let members = nodes(settings, group)?;
    if members.is_empty() {
        return Err(format!("代理组 {group} 没有成员（订阅没拉到？）"));
    }
    if !members.iter().any(|node| node.name == name) {
        return Err(format!(
            "代理组 {group} 里没有节点「{name}」（可能已被订阅移除；刷新节点列表看看）"
        ));
    }
    let client = http_client()?;
    let base = format!("http://127.0.0.1:{}", settings.controller_port);
    select(&client, &base, group, name)?;
    // 切换后给 mihomo 一点时间重建连接池（与 picker 里同一口径：立即拨会
    // 偶发仍然走旧节点）。
    std::thread::sleep(Duration::from_millis(500));
    probe(settings)
}

/// 挑节点过程中的进度（面板「已试 3/7 节点」）。
#[derive(Debug, Clone)]
pub struct PickProgress {
    /// 已探测的节点数。
    pub probed: usize,
    /// 候选总数。
    pub total: usize,
    /// 正在试（或刚试完）的节点名。
    pub node: String,
}

/// 挑节点并钉住（无进度回调的薄封装）。
///
/// 阻塞式（串行探测），调用方放在阻塞线程里跑。
pub fn pick(
    settings: &Settings,
    group: &str,
    budget: Duration,
) -> Result<PickOutcome, String> {
    pick_with_progress(settings, group, budget, &mut |_| {})
}

/// 挑节点并钉住，逐节点回调进度。
///
/// 为什么需要这个：一次挑选的预算是 150 秒（每个节点要切换 + 等连接池重建
/// + 打一次 trace），远超面板 15 秒的服务超时。没有进度的话，用户只能盯着
/// 一个转圈按钮猜"它到底在试第几个、还剩多少"。
pub fn pick_with_progress(
    settings: &Settings,
    group: &str,
    budget: Duration,
    on_progress: &mut dyn FnMut(PickProgress),
) -> Result<PickOutcome, String> {
    let started = Instant::now();
    let allowed = settings.allowed_country_codes();
    let client = http_client()?;
    let base = format!("http://127.0.0.1:{}", settings.controller_port);

    let members = group_members(&client, &base, group)?;
    if members.is_empty() {
        return Err(format!(
            "代理组 {group} 没有成员（订阅没拉到？先点「同步订阅」）"
        ));
    }
    let current = current_selection(&client, &base, group).unwrap_or_default();

    // 先试当前节点（多数情况下它还活着，省一次切换），再按名字顺序试其余。
    let mut candidates: Vec<String> = Vec::with_capacity(members.len());
    if !current.is_empty() && members.iter().any(|name| name == &current) {
        candidates.push(current.clone());
    }
    for name in &members {
        if name != &current {
            candidates.push(name.clone());
        }
    }

    let mut outcome = PickOutcome::default();
    let total = candidates.len();
    for name in candidates {
        if started.elapsed() > budget {
            outcome.skipped.push(format!(
                "预算用尽（{}s），剩余节点未探测",
                budget.as_secs()
            ));
            break;
        }
        outcome.probed += 1;
        on_progress(PickProgress {
            probed: outcome.probed,
            total,
            node: name.clone(),
        });
        if let Err(error) = select(&client, &base, group, &name) {
            outcome.skipped.push(format!("{name}: 切换失败（{error}）"));
            continue;
        }
        // 切换后给 mihomo 一点时间重建连接池（实测立即拨会偶发用到旧节点）。
        std::thread::sleep(Duration::from_millis(500));
        match probe(settings) {
            Ok((loc, ip)) => {
                if allowed.iter().any(|code| code == &loc) {
                    outcome.node = name;
                    outcome.location = loc;
                    outcome.exit_ip = ip;
                    outcome.elapsed_ms = started.elapsed().as_millis() as u64;
                    return Ok(outcome);
                }
                outcome.skipped.push(format!(
                    "{name}: 落地 {}（不在白名单）",
                    if loc.is_empty() { "未知" } else { &loc }
                ));
            }
            Err(error) => outcome.skipped.push(format!("{name}: {error}")),
        }
    }

    outcome.elapsed_ms = started.elapsed().as_millis() as u64;
    Err(format!(
        "{}；探测明细（前 5 条）：{}",
        outcome.summary(),
        outcome
            .skipped
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("；")
    ))
}

/// 经当前代理打一次 trace，返回 `(loc, ip)`（面板「测试连通性」用）。
pub fn probe_once(settings: &Settings) -> Result<(String, String), String> {
    probe(settings)
}

/// 通过本代理请求 trace，返回 `(loc, ip)`。
fn probe(settings: &Settings) -> Result<(String, String), String> {
    let proxy = reqwest::Proxy::all(settings.proxy_url())
        .map_err(|error| format!("代理地址无效：{error}"))?;
    // 每探一次建一个客户端：节点刚被切换，复用连接池会走旧节点。
    let probe_client = reqwest::blocking::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .proxy(proxy)
        .build()
        .map_err(|error| format!("构造探测客户端失败：{error}"))?;
    let response = probe_client
        .get("https://chatgpt.com/cdn-cgi/trace")
        .send()
        .map_err(|error| format!("请求失败（{error}）"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let text = response.text().map_err(|error| format!("读响应失败：{error}"))?;
    let loc = field(&text, "loc");
    let ip = field(&text, "ip");
    if loc.is_empty() {
        return Err("响应里没有 loc=（不是 Cloudflare trace）".into());
    }
    Ok((loc, ip))
}

fn field(text: &str, key: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .map(|value| value.trim().to_string())
        .unwrap_or_default()
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| format!("构造控制口客户端失败：{error}"))
}

/// 代理组成员名。
fn group_members(
    client: &reqwest::blocking::Client,
    base: &str,
    group: &str,
) -> Result<Vec<String>, String> {
    let url = format!("{base}/proxies/{}", urlencode(group));
    let text = client
        .get(&url)
        .send()
        .map_err(|error| format!("读代理组失败：{error}"))?
        .text()
        .map_err(|error| format!("读代理组响应失败：{error}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("代理组响应不是 JSON：{error}"))?;
    Ok(value
        .get("all")
        .and_then(|all| all.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default())
}

/// 当前选中的节点名。
fn current_selection(
    client: &reqwest::blocking::Client,
    base: &str,
    group: &str,
) -> Option<String> {
    let url = format!("{base}/proxies/{}", urlencode(group));
    let text = client.get(&url).send().ok()?.text().ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("now")
        .and_then(|now| now.as_str())
        .filter(|now| !now.is_empty())
        .map(str::to_string)
}

/// 把组切到指定节点。
fn select(
    client: &reqwest::blocking::Client,
    base: &str,
    group: &str,
    name: &str,
) -> Result<(), String> {
    let url = format!("{base}/proxies/{}", urlencode(group));
    let response = client
        .put(&url)
        .json(&serde_json::json!({ "name": name }))
        .send()
        .map_err(|error| format!("PUT 失败：{error}"))?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    Ok(())
}

fn urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 挑节点的默认预算（面板不给时）。
pub fn default_budget() -> Duration {
    PICK_BUDGET
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 节点列表解析（2026-12）────────────────────────────────────
    //
    // 面板的"像 Clash 一样的节点列表"完全依赖这段解析。它有几处容易错的地
    // 方，各用一条用例钉住：顺序、当前项、history 取最后一条、delay:0 的语义。

    fn proxies_fixture() -> serde_json::Value {
        serde_json::json!({
            "proxies": {
                "GLOBAL": {
                    "type": "Selector",
                    "now": "香港 01",
                    "all": ["香港 01", "日本 02", "美国 03", "从未测过"]
                },
                "香港 01": {
                    "type": "Shadowsocks",
                    "history": [
                        {"delay": 300},
                        {"delay": 120}
                    ]
                },
                "日本 02": {
                    "type": "Vmess",
                    // delay: 0 在 mihomo 里表示"这次没测出"，不是"0 毫秒"
                    "history": [{"delay": 0}]
                },
                "美国 03": {
                    "type": "Hysteria2"
                    // 没有 history 字段：启动后还没测过
                }
                // "从未测过" 在 proxies 里完全没有条目（订阅里被移除的残留名）
            }
        })
    }

    #[test]
    fn nodes_keep_group_order_and_flag_current() {
        let nodes = parse_nodes(&proxies_fixture(), "GLOBAL").expect("解析应成功");
        let names: Vec<&str> = nodes.iter().map(|node| node.name.as_str()).collect();
        // 顺序必须跟组的 `all`（Clash 面板就是这个顺序），不能按字典序或
        // 按 proxies 的键顺序——那会让用户找不到"我昨天用的那个"。
        assert_eq!(names, ["香港 01", "日本 02", "美国 03", "从未测过"]);

        assert!(nodes[0].current, "now 指向的那个才是当前节点");
        assert!(nodes[1..].iter().all(|node| !node.current));
    }

    #[test]
    fn nodes_take_the_last_history_sample() {
        let nodes = parse_nodes(&proxies_fixture(), "GLOBAL").unwrap();
        // history 有两条（300 / 120）：要的是**最后一条**（最近一次测速）。
        assert_eq!(nodes[0].delay_ms, Some(120));
        assert_eq!(nodes[0].kind, "Shadowsocks");
    }

    #[test]
    fn delay_zero_means_unmeasured_not_instant() {
        let nodes = parse_nodes(&proxies_fixture(), "GLOBAL").unwrap();
        // 0 必须映射成 None："没测出"与"0 毫秒"对用户是两件事——前者要显示
        // 「未测速」，后者会让人以为这是最快的节点。
        assert_eq!(nodes[1].delay_ms, None, "delay:0 应视为未测出");
        assert_eq!(nodes[2].delay_ms, None, "没有 history 也是未测出");
    }

    #[test]
    fn nodes_tolerate_missing_metadata() {
        let nodes = parse_nodes(&proxies_fixture(), "GLOBAL").unwrap();
        // 名字在组的 `all` 里但 proxies 里没有条目：仍然是组的一个成员，
        // 只是拿不到类型/延迟。整份列表不能因此报错——那会让面板空白。
        assert_eq!(nodes[3].name, "从未测过");
        assert_eq!(nodes[3].kind, "");
        assert_eq!(nodes[3].delay_ms, None);
    }

    #[test]
    fn unknown_group_names_the_group_and_hints_the_fix() {
        let error = parse_nodes(&proxies_fixture(), "不存在的组").unwrap_err();
        assert!(error.contains("不存在的组"), "{error}");
        // 错误要指向下一步动作（同步订阅），而不是只说"没有这个组"。
        assert!(error.contains("同步订阅"), "{error}");
    }

    /// `all` 里混进非字符串（mihomo 版本差异）时跳过该项，不整份失败。
    #[test]
    fn non_string_members_are_skipped() {
        let value = serde_json::json!({
            "proxies": {
                "G": {"type": "Selector", "now": "", "all": [1, "ok", null]}
            }
        });
        let nodes = parse_nodes(&value, "G").unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "ok");
    }

    #[test]
    fn trace_field_parsing() {
        let text = "fl=612f231\nh=chatgpt.com\nip=1.2.3.4\nloc=US\ntls=TLSv1.3\n";
        assert_eq!(field(text, "loc"), "US");
        assert_eq!(field(text, "ip"), "1.2.3.4");
        assert_eq!(field(text, "missing"), "");
    }

    #[test]
    fn summary_explains_failure_without_a_node() {
        let outcome = PickOutcome {
            probed: 12,
            ..Default::default()
        };
        let text = outcome.summary();
        assert!(text.contains("没有可用节点"), "{text}");
        assert!(text.contains("12"), "{text}");
    }

    #[test]
    fn summary_names_the_pinned_node() {
        let outcome = PickOutcome {
            node: "🇩🇪[DE]德国-Frankfurt01-a".into(),
            location: "DE".into(),
            probed: 3,
            elapsed_ms: 4200,
            ..Default::default()
        };
        let text = outcome.summary();
        assert!(text.contains("🇩🇪[DE]德国-Frankfurt01-a"), "{text}");
        assert!(text.contains("loc=DE"), "{text}");
        assert!(text.contains("4s"), "{text}");
    }
}

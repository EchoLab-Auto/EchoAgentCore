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

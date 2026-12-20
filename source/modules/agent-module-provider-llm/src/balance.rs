//! 账户余额 / 订阅额度 / 用量窗口查询。
//!
//! 三个通道各走各的端点：DeepSeek 的 `/user/balance`（金额）、ChatGPT 的
//! `/backend-api/codex/usage`（单一配额窗口）、OpenCode Go 的
//! `/inference/go/v1/usage`（5 小时 / 周 / 月三窗口）。
//!
//! ## 为什么归本模块
//!
//! 这是 **provider 的 HTTP 知识**：端点的形状由供应商决定（`/anthropic`、
//! `/v1`、`/beta` 后缀都要归一到根域）、响应字段由供应商决定
//! （`balance_infos[].total_balance` 的字符串金额）。
//!
//! 它此前住在宿主 `agent/api_admin.rs`（约 110 行），与「读 `AgentConfig` /
//! 重建 provider / 广播事件」混在一起——于是"DeepSeek 的余额接口怎么算"
//! 这条知识在一个跟 provider 无关的模块里。
//!
//! 现在只剩一件事是宿主的：把 `AgentConfig` 投影成 [`ProviderConfig`]
//! （见 `echo_agent::agent::api_admin::fetch_balance` 的适配器）。

use echo_defs::token::truncate;

use crate::ProviderConfig;

/// 一次余额查询的原始结果（金额是**字符串**：供应商可能回 `"1287.91"`，
/// 也可能回 `"0"`；保留原文，交给宿主决定怎么格式化与记录）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BalanceFetch {
    /// 账户是否可用（供应商回的 `is_available`）。
    pub available: bool,
    /// 总余额。
    pub total: String,
    /// 赠送余额。
    pub granted: String,
    /// 充值余额。
    pub topped_up: String,
    /// 币种（`CNY` / `USD`）。
    pub currency: String,
    /// 订阅配额的结构化明细（只有 `openai-chatgpt` 有；金额类通道为 `None`）。
    ///
    /// 为什么另开一个字段而不是继续往上面那五个里塞：那五个是**金额**语义
    /// （`total` / `granted` / `topped_up`），ChatGPT 通道一直在借用它们
    /// （百分比塞 `total`、套餐名塞 `currency`），够用但读起来别扭。新增的
    /// 明细是"配额窗口 + 重置卡 + 付费余额"，塞不进金额语义。
    pub quota: Option<BalanceQuota>,
    /// 多窗口用量（只有 `opencode-go` 有；其它通道为空）。
    ///
    /// 与 `quota` 分开：后者是 ChatGPT 专属形状（套餐、重置卡、付费余额）。
    pub windows: Vec<BalanceWindow>,
}

/// 一条用量窗口（OpenCode Go 的 5 小时 / 周 / 月窗口）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BalanceWindow {
    /// 窗口标识（`rolling` / `weekly` / `monthly`）。
    pub id: String,
    /// 已用百分比（0-100）。
    pub used_percent: u32,
    /// 是否已触顶（`status = "rate-limited"`）。
    pub reached: bool,
    /// 下次重置的 Unix 秒；0 = 未知。
    pub reset_at: u64,
    /// 距离重置还有多少秒；0 = 未知或已到期。
    pub reset_after_seconds: u64,
}

/// 订阅配额的明细（`/backend-api/codex/usage` 的窄投影）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BalanceQuota {
    /// 套餐类型（`prolite` / `pro` / `plus` …）。
    pub plan_type: String,
    /// 当前窗口已用百分比（0-100）。
    pub used_percent: u32,
    /// 主配额窗口长度（秒）；0 = 上游没给。
    pub window_seconds: u64,
    /// 下次重置的 Unix 秒；0 = 未知。
    pub reset_at: u64,
    /// 距离重置还有多少秒；0 = 未知或立即可用。
    pub reset_after_seconds: u64,
    /// 重置卡总张数（`rate_limit_reset_credits.available_count`）。
    pub reset_credits: u32,
    /// 当前窗口可用的重置卡张数。
    pub applicable_reset_credits: u32,
    /// 付费余额原样字符串（`credits.balance`）。
    pub credits_balance: String,
    /// 是否有付费余额。
    pub has_credits: bool,
    /// 是否无限量。
    pub unlimited: bool,
    /// 消费控制是否已触顶。
    pub spend_control_reached: bool,
}

/// 从 `base_url` 推导 DeepSeek 余额查询端点。
///
/// `https://api.deepseek.com/anthropic` / `.../v1` / `.../beta` / 裸域
/// 统一映射为 `{root}/user/balance`；非 DeepSeek 域返回 `None`（余额接口
/// 是供应商专有的，没有通用形态可猜）。
pub fn deepseek_balance_endpoint(base_url: &str) -> Option<String> {
    let mut root = base_url.trim().trim_end_matches('/');
    for suffix in ["/anthropic", "/v1", "/beta"] {
        if let Some(stripped) = root.strip_suffix(suffix) {
            root = stripped;
            break;
        }
    }
    if root.contains("deepseek.com") {
        Some(format!("{root}/user/balance"))
    } else {
        None
    }
}

/// 宽松解析金额字符串（失败 = 0.0；不阻断快照记录）。
///
/// 「解析失败不该让整条快照失败」是刻意的：供应商偶尔回 `"-"` 或空串，
/// 那时我们宁可记 0 也不丢这一时刻的数据点。
pub fn parse_amount(text: &str) -> f64 {
    text.trim().parse::<f64>().unwrap_or(0.0)
}

/// 请求供应商余额/额度/用量（15s 超时；**无副作用**——不 emit、不记录，
/// 供手动查询与周期快照共用）。
///
/// 按 provider 分流：
/// - `openai-chatgpt`：走 [`crate::chatgpt::usage`]，把配额百分比塞进 `total`，
///   `plan_type` 塞进 `currency`，`granted` / `topped_up` 留空——语义对齐
///   「总余额 / 币种」但不真的是钱。人话摘要由宿主 `api_admin` 拼。
/// - `opencode-go`：走 `/inference/go/v1/usage`，结果在 [`BalanceFetch::windows`]
///   （三窗口列表），金额字段留空。
/// - 其它（DeepSeek）：走 `/user/balance`。
pub async fn fetch_balance(probe: &ProviderConfig) -> Result<BalanceFetch, String> {
    if probe.provider == "openai-chatgpt" {
        return fetch_chatgpt_quota(probe.proxy_url.as_deref()).await;
    }
    if probe.provider == "opencode-go" {
        return fetch_opencode_go_usage(probe).await;
    }
    fetch_deepseek_balance(probe).await
}

/// 从聊天 `base_url` 推导 OpenCode Go 的用量窗口端点。
///
/// 聊天端点经 [`crate::opencode_base_url`] 归一化成 `…/inference/go/openai/v1`；
/// 用量端点在同一个网关根的 `/v1/usage` 上（官方文档：
/// `GET https://opencode.ai/inference/go/v1/usage`）。只认 `/inference/go` 这一段；
/// 找不到返回 `None`（不猜别的路径）。
pub fn opencode_usage_endpoint(base_url: &str) -> Option<String> {
    let base = crate::opencode_base_url(base_url);
    let marker = "/inference/go";
    let idx = base.find(marker)?;
    let after = &base[idx + marker.len()..];
    if !after.is_empty() && !after.starts_with('/') {
        return None;
    }
    Some(format!("{}{marker}/v1/usage", &base[..idx]))
}

#[derive(serde::Deserialize)]
struct OpenCodeUsageResponse {
    #[serde(default)]
    usage: Option<OpenCodeUsageRoot>,
}

#[derive(serde::Deserialize, Default)]
struct OpenCodeUsageRoot {
    #[serde(default)]
    rolling: Option<OpenCodeUsageEntry>,
    #[serde(default)]
    weekly: Option<OpenCodeUsageEntry>,
    #[serde(default)]
    monthly: Option<OpenCodeUsageEntry>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpenCodeUsageEntry {
    #[serde(default)]
    status: String,
    #[serde(default)]
    percent: u32,
    #[serde(default)]
    resets_at: String,
}

/// 解析 `/inference/go/v1/usage` 的响应为三窗口列表（固定顺序：5 小时 → 周 → 月）。
///
/// `resetsAt` 是 ISO 8601（UTC），换算成 Unix 秒；`reset_after_seconds`
/// 按 `now_secs` 算（已过期的窗口记 0）。解析不了的时间当 0（未知），
/// 不让整份结果失败——窗口的百分比仍然可读。
pub fn parse_opencode_usage_windows(
    text: &str,
    now_secs: i64,
) -> Result<Vec<BalanceWindow>, String> {
    let parsed: OpenCodeUsageResponse =
        serde_json::from_str(text).map_err(|e| format!("OpenCode Go 用量响应解析失败: {e}"))?;
    let usage = parsed
        .usage
        .ok_or_else(|| "OpenCode Go 用量响应缺少 usage".to_string())?;
    let now = now_secs.max(0) as u64;
    let mut out = Vec::new();
    for (id, entry) in [
        ("rolling", usage.rolling),
        ("weekly", usage.weekly),
        ("monthly", usage.monthly),
    ] {
        let Some(entry) = entry else { continue };
        let reset_at = chrono::DateTime::parse_from_rfc3339(entry.resets_at.trim())
            .map(|dt| dt.timestamp().max(0) as u64)
            .unwrap_or(0);
        out.push(BalanceWindow {
            id: id.to_string(),
            used_percent: entry.percent,
            reached: entry.status.eq_ignore_ascii_case("rate-limited"),
            reset_at,
            reset_after_seconds: reset_at.saturating_sub(now),
        });
    }
    if out.is_empty() {
        return Err("OpenCode Go 用量响应里没有任何窗口".into());
    }
    Ok(out)
}

/// 请求 OpenCode Go 用量窗口（`/inference/go/v1/usage`；15s 超时；无副作用）。
///
/// 与聊天同一口径的两个头：`x-opencode-session`（网关路由 / 缓存用的稳定会话
/// id）与自报 `user-agent`。代理走 `proxy_mode` 三态（非 ChatGPT 通道默认直连）。
async fn fetch_opencode_go_usage(probe: &ProviderConfig) -> Result<BalanceFetch, String> {
    let api_key = probe.api_key.trim();
    if api_key.is_empty() {
        return Err("缺少 API Key，无法查询用量".into());
    }
    let Some(endpoint) = opencode_usage_endpoint(&probe.base_url) else {
        return Err(format!(
            "无法从 base_url 推导 OpenCode Go 用量端点（应指向 …/inference/go…）：{}",
            probe.base_url
        ));
    };
    let choice =
        crate::providers::transport::choice(probe.proxy_mode, false, probe.proxy_url.as_deref());
    let client = crate::providers::transport::client_with(choice);
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let response = client
            .get(&endpoint)
            .bearer_auth(api_key)
            .header("x-opencode-session", crate::new_session_id())
            .header("user-agent", crate::client_user_agent())
            .send()
            .await
            .map_err(|e| format!("请求失败: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        Ok::<(reqwest::StatusCode, String), String>((status, text))
    })
    .await;
    match result {
        Ok(Ok((status, text))) => {
            if !status.is_success() {
                return Err(format!("HTTP {status}: {}", truncate(&text, 200)));
            }
            let now = chrono::Utc::now().timestamp();
            let windows = parse_opencode_usage_windows(&text, now)?;
            let available = windows.iter().all(|w| !w.reached);
            Ok(BalanceFetch {
                available,
                windows,
                ..Default::default()
            })
        }
        Ok(Err(message)) => Err(message),
        Err(_) => Err("请求超时（>15s）".into()),
    }
}

/// ChatGPT 订阅额度 → `BalanceFetch` 的窄投影。
///
/// 字段借用（语义上不是钱，但能让现有 `ApiBalanceResult` 直接携带）：
/// - `available` = `rate_limit.allowed`（配额触顶 = false）
/// - `total` = `used_percent` 字符串（如 `"100"`）
/// - `currency` = `plan_type`（如 `"prolite"`）
/// - `granted` = `reset_at`（Unix 秒字符串；给上层拼人话用）
/// - `topped_up` = `reset_after_seconds`
async fn fetch_chatgpt_quota(proxy_url: Option<&str>) -> Result<BalanceFetch, String> {
    let usage = crate::chatgpt::usage::fetch_usage_with(proxy_url).await?;
    Ok(BalanceFetch {
        available: usage.allowed,
        total: usage.used_percent.to_string(),
        granted: usage.reset_at.to_string(),
        topped_up: usage.reset_after_seconds.to_string(),
        currency: usage.plan_type.clone(),
        quota: Some(BalanceQuota {
            plan_type: usage.plan_type,
            used_percent: usage.used_percent,
            window_seconds: usage.window_seconds,
            reset_at: usage.reset_at,
            reset_after_seconds: usage.reset_after_seconds,
            reset_credits: usage.reset_credits,
            applicable_reset_credits: usage.applicable_reset_credits,
            credits_balance: usage.credits_balance,
            has_credits: usage.has_credits,
            unlimited: usage.unlimited,
            spend_control_reached: usage.spend_control_reached,
        }),
        windows: Vec::new(),
    })
}

/// 请求 DeepSeek `/user/balance`（15s 超时；**无副作用**）。
async fn fetch_deepseek_balance(probe: &ProviderConfig) -> Result<BalanceFetch, String> {
    #[derive(serde::Deserialize)]
    struct BalanceResponse {
        #[serde(default)]
        is_available: bool,
        #[serde(default)]
        balance_infos: Vec<BalanceInfo>,
    }
    #[derive(serde::Deserialize)]
    struct BalanceInfo {
        #[serde(default)]
        currency: String,
        #[serde(default)]
        total_balance: String,
        #[serde(default)]
        granted_balance: String,
        #[serde(default)]
        topped_up_balance: String,
    }

    let Some(endpoint) = deepseek_balance_endpoint(&probe.base_url) else {
        return Err(format!(
            "余额查询仅支持 DeepSeek 官方端点（当前 base_url: {}）",
            probe.base_url
        ));
    };
    let api_key = probe.api_key.trim();
    if api_key.is_empty() {
        return Err("缺少 API Key，无法查询余额".into());
    }

    let result = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|e| format!("HTTP client build failed: {e}"))?;
        let response = client
            .get(&endpoint)
            .bearer_auth(api_key)
            .send()
            .await
            .map_err(|e| format!("请求失败: {e}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| format!("读取响应失败: {e}"))?;
        if !status.is_success() {
            return Err(format!("HTTP {status}: {}", truncate(&text, 200)));
        }
        let parsed: BalanceResponse = serde_json::from_str(&text)
            .map_err(|e| format!("响应解析失败: {e} — body: {}", truncate(&text, 200)))?;
        Ok::<BalanceResponse, String>(parsed)
    })
    .await;

    match result {
        Ok(Ok(parsed)) => {
            let info = parsed.balance_infos.first();
            Ok(BalanceFetch {
                available: parsed.is_available,
                total: info.map(|i| i.total_balance.clone()).unwrap_or_default(),
                granted: info.map(|i| i.granted_balance.clone()).unwrap_or_default(),
                topped_up: info
                    .map(|i| i.topped_up_balance.clone())
                    .unwrap_or_default(),
                currency: info.map(|i| i.currency.clone()).unwrap_or_default(),
                // 金额类通道没有配额 / 用量窗口，明确留空（不是"查不到"）。
                quota: None,
                windows: Vec::new(),
            })
        }
        Ok(Err(message)) => Err(message),
        Err(_) => Err("请求超时（>15s）".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 端点归一：三种常见后缀都要映射回根域。
    ///
    /// 这条知识来自真实故障——用户把 base_url 填成 `/anthropic`（Anthropic
    /// 兼容端点）后，余额查询拼出 `.../anthropic/user/balance` 而 404。
    #[test]
    fn endpoint_normalises_provider_suffixes() {
        for base in [
            "https://api.deepseek.com",
            "https://api.deepseek.com/",
            "https://api.deepseek.com/v1",
            "https://api.deepseek.com/beta",
            "https://api.deepseek.com/anthropic",
        ] {
            assert_eq!(
                deepseek_balance_endpoint(base).as_deref(),
                Some("https://api.deepseek.com/user/balance"),
                "base_url = {base}"
            );
        }
        // 非 DeepSeek 域：余额接口是供应商专有的，不猜。
        assert!(deepseek_balance_endpoint("https://api.openai.com/v1").is_none());
        assert!(deepseek_balance_endpoint("http://127.0.0.1:8080/ollama").is_none());
    }

    /// 金额解析宽松：解析不了记 0（不阻断快照）。
    #[test]
    fn amount_parsing_is_lenient() {
        assert_eq!(parse_amount("1287.91"), 1287.91);
        assert_eq!(parse_amount(" 0 "), 0.0);
        assert_eq!(parse_amount(""), 0.0);
        assert_eq!(parse_amount("-"), 0.0);
        assert_eq!(parse_amount("n/a"), 0.0);
    }

    /// 非 DeepSeek 端点直接报错，且错误里带上当前 base_url（排查用）。
    #[tokio::test]
    async fn non_deepseek_endpoint_fails_with_context() {
        let probe = ProviderConfig {
            base_url: "https://api.example.com/v1".into(),
            api_key: "sk-x".into(),
            ..Default::default()
        };
        let error = fetch_balance(&probe)
            .await
            .expect_err("非 DeepSeek 必须失败");
        assert!(error.contains("api.example.com"), "{error}");
    }

    /// OpenCode Go 用量端点：各种 base_url 写法都要归一化到 `/inference/go/v1/usage`。
    #[test]
    fn opencode_usage_endpoint_derives_from_chat_base() {
        for base in [
            "https://opencode.ai/inference",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference/go/",
            "https://opencode.ai/inference/go/openai/v1",
            "https://opencode.ai/inference/go/openai/v1/",
            "https://opencode.ai/inference/go/openai/v1/chat/completions",
        ] {
            assert_eq!(
                opencode_usage_endpoint(base).as_deref(),
                Some("https://opencode.ai/inference/go/v1/usage"),
                "base_url = {base}"
            );
        }
        assert!(opencode_usage_endpoint("https://example.com/v1").is_none());
    }

    /// 三窗口解析：顺序固定（5 小时 → 周 → 月）、状态映射、时间换算与倒计时。
    #[test]
    fn parses_opencode_usage_windows() {
        let body = r#"{
          "usage": {
            "rolling": {"status":"ok","percent":2,"resetsAt":"2026-12-21T00:08:08.000Z"},
            "weekly": {"status":"rate-limited","percent":100,"resetsAt":"2026-12-21T00:00:00.000Z"},
            "monthly": {"status":"ok","percent":29,"resetsAt":"2026-12-27T22:04:52.000Z"}
          }
        }"#;
        // 取一个比第一个重置时间早 392 秒的时刻：rolling 倒计时 = 392s。
        let now = 1_797_811_688 - 392;
        let windows = parse_opencode_usage_windows(body, now).expect("解析成功");
        let ids: Vec<&str> = windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, vec!["rolling", "weekly", "monthly"]);
        assert_eq!(windows[0].used_percent, 2);
        assert_eq!(windows[0].reset_at, 1_797_811_688);
        assert_eq!(windows[0].reset_after_seconds, 392);
        assert!(!windows[0].reached);
        assert!(windows[1].reached, "status = rate-limited 要标为触顶");
        assert_eq!(windows[2].used_percent, 29);

        // 已过期的时间不产生负倒计时。
        let late = parse_opencode_usage_windows(body, 1_797_900_000).expect("解析成功");
        assert_eq!(late[0].reset_after_seconds, 0);
    }

    /// 响应缺 usage / 空窗口 / 不是 JSON → 报错，不假装 0 窗口成功。
    #[test]
    fn opencode_usage_rejects_malformed_or_empty_body() {
        assert!(parse_opencode_usage_windows("not json", 0).is_err());
        assert!(parse_opencode_usage_windows("{}", 0).is_err());
        assert!(parse_opencode_usage_windows(r#"{"usage":{}}"#, 0).is_err());
    }

    /// 缺 key 时不去打网络（避免把"没配 key"报成网络错误）。
    #[tokio::test]
    async fn missing_key_fails_before_any_request() {
        let probe = ProviderConfig {
            base_url: "https://api.deepseek.com".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let error = fetch_balance(&probe).await.expect_err("缺 key 必须失败");
        assert!(error.contains("API Key"), "{error}");
    }
}

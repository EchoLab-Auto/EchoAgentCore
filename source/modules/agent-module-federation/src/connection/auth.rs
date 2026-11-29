//! `Authorization` 头的解析（单调、无歧义）。
//!
//! ## 为什么单独成一个模块，而不在各处 `strip_prefix("Bearer ")`
//!
//! 这条头的解析直接决定「你是谁」——管理面、联邦链路、Panel 身份三条路都用
//! 它分流。三处各写一遍 `get("authorization").strip_prefix("Bearer ")` 的问题
//! 不在于重复，而在于**它们对边角情况的处理会各自漂移**（2026-11 安全审计
//! M2 就是这么来的）：
//!
//! | 边角 | 裸 `strip_prefix` 的行为 | 为什么危险 |
//! |---|---|---|
//! | `bearer xxx`（小写） | 不匹配 → 当"没带凭据" | RFC 7235 说 scheme 大小写不敏感；行为不一致会让"上游校验了、这里没认"变成两条不同的语义 |
//! | 两个 `Authorization` 头 | `get()` 只看**第一个** | 中间层可能校验**最后一个**——经典的头走私面 |
//! | `Bearer  xxx`（两个空格） | token 变成 `" xxx"`，比较失败 | 不危险但让人误判"令牌不对" |
//! | token 里的控制字符 | 原样进比较 | 日志注入 / 比较语义偏移 |
//! | 超长头 | 完整参与常时比较 | 长度上限是廉价的 DoS 面 |
//!
//! 所以这里做**一个**严格解析器，三处共用：宁可在边角上拒绝（错误可见），
//! 也不要让三处各自"差不多能用"。

use tokio_tungstenite::tungstenite::handshake::server::Request;

/// 令牌长度上限。
///
/// 现实中的令牌是 64 位十六进制（256 bit）或 UUID 拼接（≤ 64 字符）。给到
/// 1 KiB 是留足余量的同时挡住"用十几兆的头让每次比较都跑满"这类廉价噪声。
pub const MAX_TOKEN_BYTES: usize = 1024;

/// 凭据头解析失败的原因（**只进日志，不回给客户端**——回给客户端等于告诉
/// 扫描器"你的头形状哪里不对"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthHeaderError {
    /// 没有 `Authorization` 头。
    Missing,
    /// 出现了两个及以上 `Authorization` 头（歧义，直接拒）。
    Duplicate,
    /// 头值不是合法 UTF-8（HTTP 头理论上可为 opaque bytes，凭据不该是）。
    NotUtf8,
    /// scheme 不是 `Bearer`。
    WrongScheme,
    /// scheme 与凭据之间的分隔不是恰好一个空格。
    MalformedSeparator,
    /// 凭据为空 / 含空白或控制字符 / 超长。
    InvalidToken,
}

impl std::fmt::Display for AuthHeaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Missing => "缺少 Authorization 头",
            Self::Duplicate => "出现多个 Authorization 头",
            Self::NotUtf8 => "Authorization 头不是合法 UTF-8",
            Self::WrongScheme => "认证方案不是 Bearer",
            Self::MalformedSeparator => "Bearer 与凭据之间必须恰好一个空格",
            Self::InvalidToken => "凭据为空、含空白/控制字符或过长",
        };
        f.write_str(text)
    }
}

/// 从 WS 升级请求里取出 Bearer 凭据（严格）。
///
/// 严格到什么程度、以及为什么：
///
/// - **恰好一个** `Authorization` 头。两个就拒，而不是"取第一个"——取第一个
///   与取最后一个的差异，正是头走私的利用面。
/// - scheme **大小写不敏感**地比较 `Bearer`（RFC 7235），但**必须恰好一个
///   空格**分隔。多空格不是"宽松一点"，而是让"令牌里带空格"成为可能。
/// - 凭据**不得含任何空白或控制字符**，且长度 ≤ [`MAX_TOKEN_BYTES`]。
pub fn bearer_from_request(request: &Request) -> Result<String, AuthHeaderError> {
    let mut headers = request.headers().get_all("authorization").iter();
    let Some(raw) = headers.next() else {
        return Err(AuthHeaderError::Missing);
    };
    if headers.next().is_some() {
        return Err(AuthHeaderError::Duplicate);
    }
    let value = raw.to_str().map_err(|_| AuthHeaderError::NotUtf8)?;
    parse_bearer_value(value)
}

/// 解析 `Bearer <token>` 形式的头值（与 [`bearer_from_request`] 同一套规则，
/// 单独暴露是为了能在不回环完整 HTTP 请求的场景下复用与测试）。
pub fn parse_bearer_value(value: &str) -> Result<String, AuthHeaderError> {
    let (scheme, rest) = match value.split_once(' ') {
        Some(parts) => parts,
        None => return Err(AuthHeaderError::WrongScheme),
    };
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return Err(AuthHeaderError::WrongScheme);
    }
    // 恰好一个空格：`split_once` 之后 `rest` 不得以空格开头。
    if rest.starts_with(' ') {
        return Err(AuthHeaderError::MalformedSeparator);
    }
    if rest.is_empty()
        || rest.len() > MAX_TOKEN_BYTES
        || rest.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(AuthHeaderError::InvalidToken);
    }
    Ok(rest.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_canonical_and_lowercase_scheme() {
        assert_eq!(parse_bearer_value("Bearer abc123").unwrap(), "abc123");
        // RFC 7235：scheme 大小写不敏感。此前各处用 `strip_prefix("Bearer ")`，
        // 小写的合法凭据会被当成"没带凭据"——行为不一致本身就是风险面。
        assert_eq!(parse_bearer_value("bearer abc123").unwrap(), "abc123");
        assert_eq!(parse_bearer_value("BEARER abc123").unwrap(), "abc123");
    }

    #[test]
    fn rejects_oversized_and_malformed_tokens() {
        assert!(parse_bearer_value("Bearer ").is_err());
        assert!(parse_bearer_value("Bearer  abc").is_err(), "两个空格");
        assert!(parse_bearer_value("Bearer abc def").is_err(), "令牌含空格");
        assert!(parse_bearer_value("Bearer abc\tdef").is_err(), "令牌含控制字符");
        assert!(parse_bearer_value("Basic abc").is_err(), "方案不对");
        assert!(parse_bearer_value("Bearer").is_err(), "没有分隔");
        let huge = format!("Bearer {}", "a".repeat(MAX_TOKEN_BYTES + 1));
        assert!(parse_bearer_value(&huge).is_err(), "超长凭据");
    }

    /// 空凭据必须被当作**错误**，不能"返回空串"——下游多处用空串表示
    /// "没带凭据"，两者混在一起会让"管理令牌为空 = 不校验"的老分支被误命中。
    #[test]
    fn empty_credential_is_an_error_not_empty_string() {
        assert_eq!(parse_bearer_value("Bearer "), Err(AuthHeaderError::InvalidToken));
        assert_eq!(parse_bearer_value("Bearer  "), Err(AuthHeaderError::MalformedSeparator));
    }
}

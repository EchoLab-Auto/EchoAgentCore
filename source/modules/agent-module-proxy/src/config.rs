//! 生成 mihomo 配置。
//!
//! # 为什么用 `proxy-providers` 而不是自己解析订阅
//!
//! 订阅返回的是一份**完整的 Clash 配置**（端口、DNS、上百个节点、几千条规则）。
//! 自己解析它需要 YAML 库 + 逐字段搬迁，而"规则里有 `[ \t].*` 会吞掉后续顶层
//! 键"这种坑，旧脚本的注释里已经记过一次事故。
//!
//! `proxy-providers` 把这件事交回 mihomo：它自己拉订阅、自己解析、自己按
//! `interval` 定期更新。我们只声明**我们要什么**：
//!
//! - 一个 `ChatGPT` 组，成员 = 订阅里名字像支持地区的那批（`use` + `filter`）
//! - 五条域名规则把 OpenAI 相关流量送进这个组
//! - 其余一律 `DIRECT`——这是**专用**出口，不是系统代理
//!
//! 于是整份配置四十行、全部由我们生成、没有一行来自订阅内容。
//!
//! # 为什么规则要显式写
//!
//! 旧 sidecar 从 Clash Verge 复制 514 条规则再注入 5 条；那 514 条对"只给出境
//! ChatGPT 流量"毫无用处，反而让每次请求多走一遍匹配。专用出口只需要
//! "OpenAI → 代理组，其它 → 直连"。

use super::settings::Settings;

/// 需要走代理的域名后缀。
///
/// `auth0.com` 也在里面：ChatGPT 登录态由 auth0 承载，漏了它会出现
/// "能聊天但一登录就转圈"。
const PROXIED_SUFFIXES: &[&str] = &[
    "chatgpt.com",
    "openai.com",
    "oaistatic.com",
    "oaiusercontent.com",
    "auth0.com",
];

/// 代理组名（`pick-node` 按这个名字钉节点，面板也按它显示）。
pub const GROUP: &str = "ChatGPT";
/// 订阅来源的 provider 名。
pub const PROVIDER: &str = "sub";

/// 生成完整配置文本。
///
/// 纯函数（除了读取 settings）——单测直接比对输出，不需要起进程。
pub fn render(settings: &Settings) -> String {
    let codes = settings.allowed_country_codes();
    let filter = node_filter(&codes);
    let exclude = exclude_filter(&settings.exclude_keywords);
    let mut out = String::with_capacity(2048);

    out.push_str("# 本文件由 echo-agent.proxy 模块生成，手工修改会在下一次 refresh 时被覆盖。\n");
    out.push_str(&format!("# 订阅来源：{}\n", redact_url(&settings.subscription_url)));
    out.push_str(&format!("# 生成时间：{}\n", chrono::Utc::now().to_rfc3339()));
    out.push('\n');

    out.push_str(&format!("mixed-port: {}\n", settings.mixed_port));
    out.push_str(&format!(
        "external-controller: 127.0.0.1:{}\n",
        settings.controller_port
    ));
    out.push_str("allow-lan: false\n");
    out.push_str("bind-address: 127.0.0.1\n");
    // 必须是 rule：global 模式下 `ChatGPT` 组根本不参与路由，于是
    // "探测全部不通"会被误读成"节点全挂"（旧脚本注释里记过这个假象）。
    out.push_str("mode: rule\n");
    out.push_str("log-level: info\n");
    out.push_str("ipv6: true\n");
    out.push_str("unified-delay: true\n");
    out.push_str("tcp-concurrent: true\n");
    out.push('\n');

    // DNS：fake-ip 是 mihomo 处理"先连后解析"的标准姿势；端口与主端口错开，
    // 否则和本机其它 mihomo 实例抢 53。
    out.push_str("dns:\n");
    out.push_str("  enable: true\n");
    out.push_str(&format!("  listen: 127.0.0.1:{}\n", settings.dns_port));
    out.push_str("  ipv6: true\n");
    out.push_str("  enhanced-mode: fake-ip\n");
    out.push_str("  fake-ip-range: 198.18.0.1/16\n");
    out.push_str("  default-nameserver: [223.5.5.5, 119.29.29.29]\n");
    out.push_str("  nameserver: ['https://doh.pub/dns-query', 'https://dns.alidns.com/dns-query']\n");
    out.push_str("  fallback-filter: { geoip: true, ipcidr: [240.0.0.0/4] }\n");
    out.push('\n');

    out.push_str("proxy-providers:\n");
    out.push_str(&format!("  {PROVIDER}:\n"));
    out.push_str("    type: http\n");
    out.push_str(&format!(
        "    url: {}\n",
        yaml_quote(settings.subscription_url.trim())
    ));
    // 一天一次：机场节点列表不会分钟级变化，而每次拉取都是对机场的一次请求。
    out.push_str("    interval: 86400\n");
    out.push_str(&format!("    path: ./providers/{PROVIDER}.yaml\n"));
    out.push_str("    header:\n");
    out.push_str(&format!(
        "      User-Agent: [{}]\n",
        yaml_quote(settings.subscription_user_agent.trim())
    ));
    out.push_str("    health-check:\n");
    out.push_str("      enable: true\n");
    out.push_str("      url: https://www.gstatic.com/generate_204\n");
    out.push_str("      interval: 300\n");
    out.push('\n');

    out.push_str("proxy-groups:\n");
    out.push_str(&format!("  - name: {GROUP}\n"));
    // select（不是 fallback / url-test）：健康检查只看"连不连得通"，而线路名
    // 与真实出口经常不一致（名字写美国、实际落地 HK）。真正的判据由
    // `picker` 提供——它请求 chatgpt.com 的 trace 看 `loc=`。select 是唯一
    // 能被外部「钉」到某个已验证节点的组类型（fallback 不接受 PUT）。
    out.push_str("    type: select\n");
    out.push_str("    use:\n");
    out.push_str(&format!("      - {PROVIDER}\n"));
    out.push_str(&format!("    filter: {}\n", yaml_quote(&filter)));
    if !exclude.is_empty() {
        out.push_str(&format!("    exclude-filter: {}\n", yaml_quote(&exclude)));
    }
    out.push('\n');

    out.push_str("rules:\n");
    for suffix in PROXIED_SUFFIXES {
        out.push_str(&format!("  - DOMAIN-SUFFIX,{suffix},{GROUP}\n"));
    }
    out.push_str("  - MATCH,DIRECT\n");
    out
}

/// 节点名筛选正则（mihomo 的 `filter`）。
///
/// 两条轨并存，因为订阅命名风格不止一种：
/// 1. 新式：emoji + `[XX]` 国家码，如 `🇸🇬[SG]Singapore01-a`
/// 2. 旧式：中文名开头，如 `美国USLA-A`
///
/// 只认一种的后果是真实事故：脚本只认中文前缀，换订阅后候选集恒为空，
/// 于是报"节点全部不通"——而 47 个节点一个都没试过。
fn node_filter(codes: &[String]) -> String {
    let joined = codes.join("|");
    let cjk = [
        "美国", "日本", "韩国", "新加坡", "英国", "德国", "法国", "加拿大", "荷兰", "澳大利亚",
        "新西兰", "爱尔兰", "西班牙", "意大利", "瑞典", "挪威", "芬兰", "丹麦",
    ]
    .join("|");
    format!(r"(?i)(\[({joined})\])|^({cjk})")
}

/// 排除词正则（机场把余额/到期信息也塞进 proxies 列表）。
fn exclude_filter(keywords: &[String]) -> String {
    keywords
        .iter()
        .map(|keyword| keyword.trim())
        .filter(|keyword| !keyword.is_empty())
        .map(regex_escape)
        .collect::<Vec<_>>()
        .join("|")
}

/// 转义正则元字符（关键词是用户输入，不能当正则用）。
fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// YAML 双引号标量的转义。
///
/// 只处理 `"` 与 `\`：我们的取值集（URL / UA / 正则）里不会出现控制字符，
/// 而这两个字符不转义会直接破坏文档结构。**不能用单引号**——订阅 URL 里的
/// `'` 虽然罕见，但正则里的 `\` 在单引号里是字面量，行为与双引号不同。
fn yaml_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// 日志里显示订阅地址时抹掉 token 部分。
///
/// 订阅 URL 的凭证在 query 里（`?token=…`），整条打进日志等于把机场账号
/// 写进 journald。
pub fn redact_url(url: &str) -> String {
    match url.split_once('?') {
        Some((head, _)) => format!("{head}?<redacted>"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            subscription_url: "https://example.com/sub?token=secret".into(),
            ..Settings::default()
        }
    }

    #[test]
    fn rendered_config_carries_both_naming_schemes() {
        let text = render(&settings());
        // 新式 emoji + [XX]
        assert!(text.contains(r"\[(US|"), "应含 [XX] 国家码轨：{text}");
        // 旧式中文前缀
        assert!(text.contains("美国"), "应含中文前缀轨：{text}");
    }

    /// 组类型必须是 select：只有它接受 PUT（外部"钉节点"的前提）。
    #[test]
    fn group_is_select_not_fallback() {
        let text = render(&settings());
        assert!(text.contains("type: select"), "{text}");
        assert!(!text.contains("type: fallback"), "{text}");
        assert!(!text.contains("type: url-test"), "{text}");
    }

    #[test]
    fn only_openai_traffic_is_proxied() {
        let text = render(&settings());
        for suffix in ["chatgpt.com", "openai.com", "auth0.com"] {
            assert!(text.contains(suffix), "缺少 {suffix} 规则：{text}");
        }
        // 专用出口：其余直连，不给整机流量兜底。
        assert!(text.contains("MATCH,DIRECT"), "{text}");
    }

    #[test]
    fn mode_is_rule_so_the_group_is_actually_used() {
        let text = render(&settings());
        assert!(text.contains("mode: rule"), "global 模式下钉的组不生效：{text}");
    }

    #[test]
    fn ports_come_from_settings() {
        let text = render(&Settings {
            mixed_port: 27897,
            controller_port: 29097,
            dns_port: 21053,
            ..settings()
        });
        assert!(text.contains("mixed-port: 27897"), "{text}");
        assert!(text.contains("external-controller: 127.0.0.1:29097"), "{text}");
        assert!(text.contains("listen: 127.0.0.1:21053"), "{text}");
    }

    /// 排除词是用户输入，必须当字面量用——否则一个 `(` 就让整份配置非法。
    ///
    /// 断言的是 **YAML 里实际落地的形状**：正则要的是 `a\\(b`（正则转义），
    /// 而 YAML 双引号标量里反斜杠还要再转一次，于是文件里是 `a\\\\(b`。
    /// 只断言"包含反斜杠"会漏掉"转义层数不对"这种错——而那正好是让 mihomo
    /// 报 `invalid regex` 的形态。
    #[test]
    fn exclude_keywords_are_regex_escaped() {
        let text = render(&Settings {
            exclude_keywords: vec!["剩余流量".into(), "a(b".into()],
            ..settings()
        });
        let line = text
            .lines()
            .find(|line| line.trim_start().starts_with("exclude-filter:"))
            .expect("必须写出 exclude-filter");
        // YAML 双引号里：正则的 `\\(` 写成 `\\\\(`。
        assert!(line.contains(r"a\\(b"), "YAML 转义层数不对：{line}");
        assert!(line.contains("剩余流量"), "{line}");
    }

    /// 注释里不能出现 token；但 `url:` 那一行**必须**是完整地址——mihomo
    /// 要用它拉订阅，脱敏只针对"会被人看到的地方"（日志 / 注释）。
    #[test]
    fn token_is_redacted_in_comments_but_kept_in_url_line() {
        assert_eq!(
            redact_url("https://x/sub?token=secret"),
            "https://x/sub?<redacted>"
        );
        let text = render(&settings());
        for line in text.lines().filter(|line| line.starts_with('#')) {
            assert!(
                !line.contains("token=secret"),
                "注释里泄露了 token：{line}"
            );
        }
        let url_line = text
            .lines()
            .find(|line| line.trim_start().starts_with("url:"))
            .expect("必须写出 url");
        assert!(
            url_line.contains("token=secret"),
            "url 行必须是完整地址，否则拉不到订阅：{url_line}"
        );
    }

    #[test]
    fn yaml_quote_escapes_quotes_and_backslashes() {
        assert_eq!(yaml_quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(yaml_quote("plain"), "\"plain\"");
    }

    /// 生成的配置必须能被 mihomo 接受——这条是离线的格式自检（真正的
    /// `mihomo -t` 在集成测试里，需要二进制在场）。
    #[test]
    fn rendered_config_has_no_unquoted_colon_in_url() {
        let text = render(&settings());
        let url_line = text
            .lines()
            .find(|line| line.trim_start().starts_with("url:"))
            .expect("must have url");
        assert!(url_line.trim_end().ends_with('"'), "URL 必须被引号包住：{url_line}");
    }
}

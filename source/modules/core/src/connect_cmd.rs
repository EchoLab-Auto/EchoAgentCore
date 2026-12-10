//! `echo-agent-core connect`：打印**连接本机 Core 所需的一切**（2026-12）。
//!
//! 起因是一次真实对话：用户装完 Core，问"我怎么拿到连 Core 的令牌"。`token`
//! 子命令其实一直在（打印 `management_access_token`），但它只给一个裸值——
//! 拿到值之后还有三个问题没答案：连哪个地址、`0.0.0.0` 该换成什么、粘到 Panel
//! 配置里是哪个键。三条都要靠翻文档或猜。
//!
//! 所以这里把它们合成一条命令：URL + 令牌 + 可直接粘贴的配置片段，外加给脚本
//! 用的 `--json`。**不引入新的状态**——值全部来自配置文件本身。

use std::path::Path;

use anyhow::{Context, Result};

use crate::config::{display_path, read_config_text};
use crate::token_cmd;

/// 一条连接需要的全部信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    /// 配置文件绝对路径（这条信息是"从哪读来的"）。
    pub config: String,
    /// 配置里写的监听地址，原样（`0.0.0.0:3132`）。
    pub listen: String,
    /// 可直接使用的 WebSocket 地址（`ws://127.0.0.1:3132`）。
    pub url: String,
    /// 管理面令牌（空 = 无认证）。
    pub token: String,
    /// 监听在通配地址时，远端该把 host 换成什么（给人看的提示）。
    pub remote_hint: Option<String>,
}

/// Core 管理面的缺省监听（与 `config.rs` / `port_cmd.rs` 一致）。
const DEFAULT_MANAGEMENT: &str = "0.0.0.0:3132";

/// 把配置里的监听地址翻成"本机能直接拨号"的 WebSocket URL。
///
/// 通配地址（`0.0.0.0` / `[::]`）不能直接当 URL 主机——它会变成"连到本机所有
/// 地址"，而多数客户端库不接受，人也看不懂。换成回环，并另给一句远端提示。
fn to_url(listen: &str) -> (String, Option<String>) {
    let (host, port) = match listen.rsplit_once(':') {
        Some((host, port)) => (host.trim(), port.trim()),
        None => ("0.0.0.0", listen.trim()),
    };
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let (url_host, remote) = match bare {
        "" | "0.0.0.0" | "::" | "*" => (
            "127.0.0.1".to_string(),
            Some(
                "监听在通配地址：本机用 127.0.0.1，其他机器把 host 换成本机 IP 或域名".to_string(),
            ),
        ),
        "127.0.0.1" | "localhost" | "::1" => ("127.0.0.1".to_string(), None),
        other if other.contains(':') => (format!("[{other}]"), None),
        other => (other.to_string(), None),
    };
    (format!("ws://{url_host}:{port}"), remote)
}

/// 读配置 → 组装成 [`Connection`]。
pub fn gather(config_path: &Path, rotate: bool) -> Result<Connection> {
    let text = read_config_text(config_path)?;
    let table: toml::Table = text.parse().with_context(|| {
        format!(
            "解析配置 {} 失败（TOML 语法错误）",
            display_path(config_path)
        )
    })?;
    let listen = table
        .get("core")
        .and_then(|core| core.get("management_address"))
        .and_then(|value| value.as_str())
        .unwrap_or(DEFAULT_MANAGEMENT)
        .to_string();
    let (url, remote_hint) = to_url(&listen);
    // 令牌复用 `token` 的实现（同一个 `[core]` 段、同样的轮换语义）。
    let token = token_cmd::ensure(config_path, rotate)?;
    Ok(Connection {
        config: display_path(config_path),
        listen,
        url,
        token,
        remote_hint,
    })
}

/// 可直接粘贴的 Panel 配置片段。
fn snippet(connection: &Connection) -> String {
    if connection.token.is_empty() {
        format!(
            "[core]\nconnect_url = \"{}\"\n# 未设置令牌（无认证）；生成：echo-agent-core token --rotate\naccess_token = \"\"",
            connection.url
        )
    } else {
        format!(
            "[core]\nconnect_url = \"{}\"\naccess_token = \"{}\"",
            connection.url, connection.token
        )
    }
}

/// 人读格式。
pub fn render_human(connection: &Connection) -> String {
    let mut out = String::new();
    out.push_str(&format!("Core 连接信息（{}）\n", connection.config));
    out.push_str(&format!("  URL    {}\n", connection.url));
    if connection.token.is_empty() {
        out.push_str("  令牌   （未设置——任何能连到该端口的人都能全权控制 Agent）\n");
    } else {
        out.push_str(&format!("  令牌   {}\n", connection.token));
    }
    out.push_str(&format!("  监听   {}", connection.listen));
    if let Some(hint) = &connection.remote_hint {
        out.push_str(&format!("\n         {hint}"));
    }
    out.push('\n');
    out.push_str("\n粘到 Panel 配置：\n");
    out.push_str(&snippet(connection));
    out.push('\n');
    if connection.token.is_empty() {
        out.push_str(
            "\n生成令牌：echo-agent-core token --rotate（写回后重启 echo-agent-core 生效）\n",
        );
    }
    out
}

/// 机器读格式（单行 JSON）。
pub fn render_json(connection: &Connection) -> Result<String> {
    let value = serde_json::json!({
        "config": connection.config,
        "listen": connection.listen,
        "url": connection.url,
        "token": connection.token,
        "remote_hint": connection.remote_hint,
    });
    Ok(serde_json::to_string(&value)?)
}

/// `echo-agent-core connect [--json] [--rotate]`。
pub fn run(config_path: &Path, json: bool, rotate: bool) -> Result<()> {
    let connection = gather(config_path, rotate)?;
    if json {
        println!("{}", render_json(&connection)?);
    } else {
        print!("{}", render_human(&connection));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 通配地址不能原样进 URL——换成回环，另给远端提示。
    #[test]
    fn wildcard_listen_becomes_loopback_url() {
        let (url, hint) = to_url("0.0.0.0:3132");
        assert_eq!(url, "ws://127.0.0.1:3132");
        assert!(hint.is_some(), "通配监听要提示远端换 host");

        let (url, hint) = to_url("[::]:3132");
        assert_eq!(url, "ws://127.0.0.1:3132");
        assert!(hint.is_some());
    }

    /// 回环监听：URL 就是它，不需要提示。
    #[test]
    fn loopback_listen_needs_no_hint() {
        for listen in ["127.0.0.1:3132", "localhost:3132", "[::1]:3132"] {
            let (url, hint) = to_url(listen);
            assert_eq!(url, "ws://127.0.0.1:3132", "listen = {listen}");
            assert!(hint.is_none(), "listen = {listen} 不该有远端提示");
        }
    }

    /// 具体主机名 / IP 原样使用（它是用户显式指定给外面连的）。
    #[test]
    fn explicit_host_is_kept() {
        assert_eq!(to_url("10.0.0.5:3132").0, "ws://10.0.0.5:3132");
        assert_eq!(
            to_url("core.example.com:3132").0,
            "ws://core.example.com:3132"
        );
        // IPv6 字面量要带方括号，否则 URL 里冒号有歧义。
        assert_eq!(to_url("[fd00::1]:3132").0, "ws://[fd00::1]:3132");
    }

    /// 片段里的两个键必须与 Panel 侧一致（`[core].connect_url` / `access_token`）。
    #[test]
    fn snippet_uses_panel_keys() {
        let connection = Connection {
            config: "/tmp/core.toml".to_string(),
            listen: "0.0.0.0:3132".to_string(),
            url: "ws://127.0.0.1:3132".to_string(),
            token: "abc".to_string(),
            remote_hint: None,
        };
        let text = snippet(&connection);
        assert!(text.contains("connect_url = \"ws://127.0.0.1:3132\""));
        assert!(text.contains("access_token = \"abc\""));
    }

    /// 空令牌：片段里不能留一个看起来能用的空值而不加说明。
    #[test]
    fn empty_token_snippet_explains_itself() {
        let connection = Connection {
            config: "/tmp/core.toml".to_string(),
            listen: "127.0.0.1:3132".to_string(),
            url: "ws://127.0.0.1:3132".to_string(),
            token: String::new(),
            remote_hint: None,
        };
        let text = snippet(&connection);
        assert!(
            text.contains("# 未设置令牌"),
            "空令牌要说明，别让人以为配置对了：{text}"
        );
        assert!(render_human(&connection).contains("token --rotate"));
    }
}

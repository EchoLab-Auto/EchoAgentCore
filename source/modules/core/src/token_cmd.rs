//! `echo-agent-core token`：读 / 生成 `management_access_token`。
//!
//! 与 `port` 同款策略：**直接操作 TOML 文本**（保留注释与其他段），不加载
//! 完整配置。写成独立模块是因为 [`connect`](crate::connect_cmd) 也要读同一个
//! 值——两处各写一遍取值逻辑，迟早在一处漏掉 `[core]` 段归属这种细节。

use std::path::Path;

use anyhow::{Context, Result};

use crate::config::{display_path, read_config_text};

/// 从配置文本里取 `management_access_token`（未设置 = 空串）。
///
/// 只认 `[core]` 段里的键：同一份文件里还有 `[module.config]` 等段，
/// 裸按行首匹配会把别处的同名键也当成它。
pub fn read_token(text: &str) -> String {
    let mut in_core = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            in_core = trimmed == "[core]";
            continue;
        }
        if !in_core {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("management_access_token") {
            return rest
                .trim_start_matches(['=', ' '])
                .trim()
                .trim_matches('"')
                .to_string();
        }
    }
    String::new()
}

/// 生成 32 字节随机 hex 并写回（原地替换 `[core]` 里那一行；不存在则补到段尾）。
fn rotate(config_path: &Path, text: &str) -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).context("生成随机令牌失败")?;
    let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let new_line = format!("management_access_token = \"{token}\"");
    let mut out = String::with_capacity(text.len() + 96);
    let mut replaced = false;
    let mut in_core = false;
    let mut appended = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            if in_core && !replaced && !appended {
                out.push_str(&new_line);
                out.push('\n');
                appended = true;
            }
            in_core = trimmed == "[core]";
        }
        if in_core && trimmed.starts_with("management_access_token") {
            out.push_str(&new_line);
            replaced = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !replaced && !appended {
        if !in_core {
            out.push_str("\n[core]\n");
        }
        out.push_str(&new_line);
        out.push('\n');
    }
    // tmp+rename 原子写（与配置写回其他路径同约定）。
    let tmp = config_path.with_extension("toml.token-tmp");
    std::fs::write(&tmp, &out).with_context(|| format!("写入 {} 失败", tmp.display()))?;
    std::fs::rename(&tmp, config_path)
        .with_context(|| format!("替换 {} 失败", display_path(config_path)))?;
    eprintln!(
        "# 已写回 {}——下次重启 echo-agent-core 生效",
        display_path(config_path)
    );
    Ok(token)
}

/// 取令牌（`rotate = true` 时先重新生成并写回）。
///
/// `token` 与 `connect` 共用这一处——两边都要"要么现有值、要么新生成的"。
pub fn ensure(config_path: &Path, rotate_now: bool) -> Result<String> {
    let text = read_config_text(config_path)?;
    if rotate_now {
        return rotate(config_path, &text);
    }
    Ok(read_token(&text))
}

/// `echo-agent-core token [--rotate]`。
pub fn run(config_path: &Path, rotate_now: bool) -> Result<()> {
    let token = ensure(config_path, rotate_now)?;
    if rotate_now {
        println!("{token}");
        return Ok(());
    }
    if token.is_empty() {
        // 提示走 stderr，stdout 保持**空**：`TOKEN=$(echo-agent-core token)`
        // 是这条命令最常见的用法，把中文注释写进 stdout 会让调用方把提示
        // 当成令牌本身（2026-12 实测）。“没设令牌”不是错误，退出码仍是 0。
        eprintln!(
            "# {} 的 management_access_token 为空（无认证——仅本机回环监听场景安全）",
            display_path(config_path)
        );
    } else {
        println!("{token}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只认 `[core]` 段里的键。
    #[test]
    fn reads_only_the_core_section() {
        let text = "\
[module.config]
management_access_token = \"wrong\"

[core]
management_address = \"0.0.0.0:3132\"
management_access_token = \"right\"
";
        assert_eq!(read_token(text), "right");
    }

    /// 未设置 / 段不存在 / 只有别的段 → 空串（不是 error）。
    #[test]
    fn missing_token_reads_as_empty() {
        assert_eq!(read_token(""), "");
        assert_eq!(read_token("[core]\nmanagement_address = \"x\"\n"), "");
        assert_eq!(read_token("[agent]\nmodel = \"m\"\n"), "");
    }

    /// 轮换后写回的位置仍在 `[core]` 段内，且不碰其他段。
    #[test]
    fn rotate_writes_back_inside_core() {
        let dir = std::env::temp_dir().join(format!("echo-core-tok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("core.toml");
        std::fs::write(
            &path,
            "[agent]\nmodel = \"m\"\n\n[core]\nmanagement_address = \"0.0.0.0:3132\"\n",
        )
        .expect("write");

        let token = rotate(&path, &std::fs::read_to_string(&path).expect("read")).expect("rotate");
        let written = std::fs::read_to_string(&path).expect("read back");
        assert_eq!(read_token(&written), token, "写回后应能读回同一个值");
        assert!(written.contains("model = \"m\""), "其他段必须保留");
        let core_at = written.find("[core]").expect("core section");
        let token_at = written.find("management_access_token").expect("token line");
        assert!(token_at > core_at, "令牌行必须在 [core] 段内");
        assert_eq!(token.len(), 64, "32 字节 hex");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! 仅供面板安装前判定；不执行 Git、构建或降权。允许构建不等于沙箱隔离：
//! 管理员仍须确保 Core 账号没有特权资源访问权，且只提交受信源码。

const OPT_IN: &str = "ECHO_ALLOW_TRUSTED_MODULE_BUILDS";

/// Git 克隆前、本地源码打包前调用。不能从环境变量推断进程身份。
pub(super) fn check_source_build() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let status = std::fs::read_to_string("/proc/self/status").ok();
    #[cfg(not(target_os = "linux"))]
    let status: Option<String> = None;

    source_build_policy(status.as_deref(), std::env::var(OPT_IN).ok().as_deref())
}

fn source_build_policy(status: Option<&str>, opt_in: Option<&str>) -> Result<(), String> {
    const HINT: &str =
        "请管理员在独立的低权限环境用 module-pack 构建受信源码，再通过面板上传二进制包。";
    if !status.is_some_and(unprivileged) {
        return Err(format!(
            "禁止面板源码构建：Core 为 root、权限过高或无法确认低权限身份。{HINT}"
        ));
    }
    if opt_in != Some("1") {
        return Err(format!(
            "面板源码构建默认关闭（仅限低权限 Core 显式设置 {OPT_IN}=1 并只构建受信源码）。{HINT}"
        ));
    }
    Ok(())
}

fn unprivileged(status: &str) -> bool {
    // 缺失或重复的字段都不能作为低权限证明。
    let field = |key: &str| {
        let mut values = status.lines().filter_map(|line| line.strip_prefix(key));
        let value = values.next()?;
        values.next().is_none().then_some(value.trim())
    };
    // real / effective / saved / filesystem 四列都必须是同一个非零身份。
    fn identity(value: &str) -> Option<&str> {
        let mut ids = value.split_ascii_whitespace();
        let id = ids.next()?;
        let number = id.parse::<u32>().ok()?;
        (number != 0
            && number != u32::MAX
            && id.bytes().all(|b| b.is_ascii_digit())
            && (0..3).all(|_| ids.next() == Some(id))
            && ids.next().is_none())
        .then_some(id)
    }
    let Some(gid) = field("Gid:").and_then(identity) else {
        return false;
    };
    // 附加组可能授予管理权限，不能靠硬编码各发行版的组号判断。
    // CapBnd 只是能力上限，不是进程已经持有的能力。
    field("Uid:").and_then(identity).is_some()
        && field("Groups:").is_some_and(|groups| groups.split_ascii_whitespace().all(|g| g == gid))
        && ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"]
            .iter()
            .all(|key| field(key) == Some("0000000000000000"))
}

/// 必须在生成来源标签、进度事件和安装记录前校验原值；错误不回显输入。
/// 只允许常见仓库路径，SSH 仅允许省略用户名或使用固定的 git 用户。
pub(super) fn validate_git_source(url: &str, branch: Option<&str>) -> Result<(), String> {
    if url.len() > 2048 || !valid_git_url(url) {
        return Err("Git 地址仅支持 https://、ssh:// 或 git@主机:仓库路径，不得含凭证、参数、片段或转义字符。".into());
    }
    if let Some(name) = branch {
        if name.len() > 255
            || !valid_path(name)
            || name.ends_with('.')
            || name
                .split('/')
                .any(|s| s.starts_with('.') || s.ends_with(".lock"))
        {
            return Err("Git 分支或标签无效，请填写普通名称或省略该字段。".into());
        }
    }
    Ok(())
}

fn valid_git_url(url: &str) -> bool {
    let (host, path) = if let Some(scp) = url.strip_prefix("git@") {
        let Some(parts) = scp.split_once(':') else {
            return false;
        };
        parts
    } else {
        let remote = if let Some(https) = url.strip_prefix("https://") {
            https
        } else if let Some(ssh) = url.strip_prefix("ssh://") {
            ssh.strip_prefix("git@").unwrap_or(ssh)
        } else {
            return false;
        };
        let Some((authority, path)) = remote.split_once('/') else {
            return false;
        };
        let host = match authority.split_once(':') {
            Some((host, port)) => {
                if !port.bytes().all(|b| b.is_ascii_digit())
                    || !matches!(port.parse::<u16>(), Ok(1..))
                {
                    return false;
                }
                host
            }
            None => authority,
        };
        (host, path)
    };
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && valid_path(path.strip_suffix('/').unwrap_or(path))
}

// 不解码、不 trim：校验的字符串必须就是传给 Git 的字符串。
fn valid_path(path: &str) -> bool {
    !path.contains("..")
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && !part.starts_with('-')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'+'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOW: &str = "Uid:\t1001\t1001\t1001\t1001\n\
                       Gid:\t1002\t1002\t1002\t1002\n\
                       Groups:\t1002 \n\
                       CapInh:\t0000000000000000\n\
                       CapPrm:\t0000000000000000\n\
                       CapEff:\t0000000000000000\n\
                       CapBnd:\t000001ffffffffff\n\
                       CapAmb:\t0000000000000000\n";

    #[test]
    fn low_privilege_needs_exact_opt_in() {
        for opt_in in [None, Some(""), Some("0"), Some("true"), Some(" 1")] {
            let error = source_build_policy(Some(LOW), opt_in).unwrap_err();
            assert!(error.contains(OPT_IN) && error.contains("module-pack"));
        }
        assert!(source_build_policy(Some(LOW), Some("1")).is_ok());
        assert!(unprivileged(&LOW.replace("Groups:\t1002", "Groups:\t")));
    }

    #[test]
    fn opt_in_cannot_override_privilege_or_unknown_status() {
        assert!(source_build_policy(None, Some("1")).is_err());
        for status in [
            LOW.replace("1001", "0"),
            LOW.replace("1002", "0"),
            LOW.replace("Uid:\t1001", "Uid:\t0"),
            LOW.replace("1001\t1001\n", "0\t1001\n"),
            LOW.replace("Gid:\t1002", "Gid:\t2000"),
            LOW.replace("Groups:", "Groups: 0"),
            LOW.replace("Groups:", "Groups: 99"),
            LOW.replace("Groups:", "Other:"),
            LOW.replace("1001\t1001", "1001"),
            LOW.replace("1001", "unknown"),
            format!("{LOW}Uid: 0 0 0 0\n"),
        ] {
            let error = source_build_policy(Some(&status), Some("1")).unwrap_err();
            assert!(error.contains("module-pack") && !error.contains(OPT_IN));
        }
    }

    #[test]
    fn capabilities_must_be_known_and_empty() {
        for key in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
            let line = format!("{key}\t0000000000000000");
            for replacement in ["", "invalid", "0000000000000001"] {
                let status = LOW.replace(&line, &format!("{key}\t{replacement}"));
                assert!(source_build_policy(Some(&status), Some("1")).is_err());
            }
            assert!(!unprivileged(&LOW.replace(&line, "")));
        }
    }

    #[test]
    fn accepts_common_remotes_branches_and_tags() {
        for url in [
            "https://git.example.org/team/repo.git",
            "https://git.example.org:8443/a/b/repo/",
            "ssh://git@host:2222/team/repo.git",
            "ssh://host/repo",
            "git@git-host:team/repo_name.git",
        ] {
            for branch in [None, Some("feature/fast-build"), Some("v1.2.0-rc.1")] {
                validate_git_source(url, branch).unwrap();
            }
        }
    }

    #[test]
    fn rejects_unsafe_remotes_without_echoing_input() {
        for url in [
            "https://secret@host/repo",
            "https://user:secret@host/repo",
            "https://host/repo?token=secret",
            "https://host/repo#secret",
            "https://host/repo%3Ftoken%3Dsecret",
            "ssh://secret@host/repo",
            "ssh://git:secret@host/repo",
            "git@host:repo;secret",
            "git@-option:repo",
            "git@host:repo\nsecret",
            "https://host:65536/repo",
            "https:///repo",
            "https://host/../repo",
            "https://host/repo --option",
            "https://host/evil\\repo",
            "http://host/repo",
            "file:///tmp/repo",
            "ext::secret",
            "--upload-pack=secret",
        ] {
            let error = validate_git_source(url, None).unwrap_err();
            assert!(!error.contains("secret") && !error.contains(url));
        }
    }

    #[test]
    fn rejects_options_and_ambiguous_refs_without_echoing_input() {
        for branch in [
            "",
            "--secret",
            " main",
            "main\n",
            "a//b",
            "../secret",
            "a/.b",
            "a.lock/b",
            "main?token=secret",
            "main@{1}",
            "a:b",
            "main.",
            "main;secret",
        ] {
            let error = validate_git_source("git@host:repo", Some(branch)).unwrap_err();
            assert!(!error.contains("secret"));
        }
    }
}

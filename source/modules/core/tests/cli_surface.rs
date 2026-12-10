//! CLI 表面行为：help 文本、退出码、以及"输出能不能被脚本消费"。
//!
//! 这些断言只能靠**真跑二进制**（`CARGO_BIN_EXE_*`）验证：help 是 clap 渲染
//! 出来的、stdout/stderr 的分流是进程级事实。用源码字符串断言过一版，结果
//! 静态切割切错了区间，测试反而在正确实现上报红（2026-12 踩到）。

use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_echo-agent-core"))
        .args(args)
        .output()
        .expect("run echo-agent-core")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// help 是给终端看的，不是 Markdown 文档。
///
/// 曾经混进两类东西：`**加粗**`（终端原样打印星号）与一段解释"为什么给
/// --config 加 global"的开发者推理（clap 的约束、哪个子命令会报
/// `unexpected argument`）——那段在六处 help 里各重复一遍。用户在终端要的是
/// "这个参数干什么、缺省是什么"。
#[test]
fn help_text_reads_like_cli_help() {
    let commands: &[&[&str]] = &[
        &["--help"],
        &["-h"],
        &["token", "--help"],
        &["port", "--help"],
        &["port", "set", "--help"],
        &["dump-config", "--help"],
        &["login-chatgpt", "--help"],
        &["module-upgrade", "--help"],
    ];
    for args in commands {
        let output = run(args);
        assert!(
            output.status.success(),
            "`{}` 应成功退出（help 不是错误）",
            args.join(" ")
        );
        let text = stdout(&output);
        let where_ = args.join(" ");
        assert!(
            !text.contains("**"),
            "{where_} 里有未渲染的 Markdown 加粗（终端只打印星号）：\n{text}"
        );
        for dev_note in ["`global`", "unexpected argument"] {
            assert!(
                !text.contains(dev_note),
                "{where_} 里混进了开发者推理（{dev_note}）：\n{text}"
            );
        }
        // clap 把 doc comment 的换行拼成空格；中文段落被折行时会得到
        // "配置 通常"这种断词空格。查中文之间的孤立空格。
        assert!(
            !has_cjk_space(&text),
            "{where_} 里中文被折行拼出了多余空格（doc comment 的多行段落会\
             被 clap 用空格连接，中文段落必须写成单行）：\n{text}"
        );
    }
}

/// 中文字符之间夹一个空格——`clap` 合并 doc comment 换行产生的痕迹。
///
/// 只认"两个中文之间恰好一个空格"，避免误报 `client_id 均取自`（英文词边界）
/// 与表格对齐用的连续空格。
fn has_cjk_space(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for window in chars.windows(3) {
        let (before, middle, after) = (window[0], window[1], window[2]);
        if middle == ' ' && is_cjk(before) && is_cjk(after) {
            return true;
        }
    }
    false
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3000..=0x303F | 0xFF00..=0xFFEF)
}

/// 配置读不到时，错误里要有出路。
///
/// 缺省路径是**相对当前目录**的 `config/echo-agent-core.toml`：裸跑二进制
/// （没经过启动器）几乎一定读不到，而用户手里真正在用的那份在
/// `~/.config/echo-agent-core/core.toml`。只回一句英文的
/// `No such file or directory`，人就卡在第一步。
#[test]
fn missing_config_error_says_where_to_look() {
    let output = run(&["-c", "/nonexistent/echo-agent-core.toml", "token"]);
    assert!(!output.status.success(), "读不到配置应非零退出");
    let text = stderr(&output);
    assert!(
        text.contains("文件不存在"),
        "io 错误应翻成中文（原样是 No such file or directory）：{text}"
    );
    assert!(
        text.contains("core.toml"),
        "报错应指向装好的配置位置，否则用户不知道下一步做什么：{text}"
    );
}

/// `token` 无令牌时 stdout 必须**为空**。
///
/// `TOKEN=$(echo-agent-core token)` 是这条命令最常见的用法；把中文提示写进
/// stdout，调用方会把提示当成令牌本身（2026-12 实测踩到）。提示走 stderr，
/// 退出码仍是 0——"没设令牌"不是错误。
#[test]
fn empty_token_keeps_stdout_machine_readable() {
    let dir = std::env::temp_dir().join(format!("echo-core-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("core.toml");
    std::fs::write(&path, "[core]\nmanagement_access_token = \"\"\n").expect("write config");

    let output = run(&["-c", path.to_str().expect("utf-8 path"), "token"]);
    assert!(output.status.success(), "没设令牌不是错误，应退出 0");
    assert_eq!(
        stdout(&output),
        "",
        "stdout 必须是空的，否则 `$(…)` 会把提示当成令牌"
    );
    assert!(
        stderr(&output).contains("management_access_token"),
        "提示应说明是什么为空：{}",
        stderr(&output)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 有令牌时 stdout **只有**令牌本身（一行），提示走 stderr。
#[test]
fn token_prints_bare_value_on_stdout() {
    let dir = std::env::temp_dir().join(format!("echo-core-cli-tok-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("core.toml");
    std::fs::write(
        &path,
        "[core]\nmanagement_access_token = \"deadbeef0123456789abcdef01234567\"\n",
    )
    .expect("write config");

    let output = run(&["-c", path.to_str().expect("utf-8 path"), "token"]);
    assert!(output.status.success());
    assert_eq!(
        stdout(&output),
        "deadbeef0123456789abcdef01234567\n",
        "stdout 只该有令牌值（便于 $(…) 消费）"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `port list` 的路径必须是绝对的。
///
/// 这份输出经常被贴进 issue / 对话；`config/echo-agent-core.toml` 这种相对
/// 路径看不出指哪个文件（cwd 不同就是另一个文件）。
#[test]
fn port_list_shows_absolute_path() {
    let dir = std::env::temp_dir().join(format!("echo-core-cli-port-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("core.toml");
    std::fs::write(&path, "[core]\nmanagement_address = \"0.0.0.0:3132\"\n").expect("write config");

    // 用**相对**路径调用，看它是否在输出里被展开成绝对。
    let relative = path
        .strip_prefix(std::env::current_dir().expect("cwd"))
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|_| path.clone());
    let output = run(&["-c", relative.to_str().expect("utf-8 path"), "port"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let text = stdout(&output);
    if relative != path {
        assert!(
            !text.contains("端口清单（./"),
            "相对路径应展开成绝对：{text}"
        );
    }
    assert!(
        text.contains(
            &dir.file_name()
                .expect("temp dir name")
                .to_string_lossy()
                .to_string()
        ),
        "输出应给出可辨认的绝对路径：{text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 建一份临时配置，返回 (目录, 路径)。用完由调用方删目录。
fn temp_config(tag: &str, body: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("echo-core-cli-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("core.toml");
    std::fs::write(&path, body).expect("write config");
    (dir, path)
}

/// `connect` 一条命令给全三样：URL、令牌、可粘贴的配置片段。
///
/// 这是用户视角的入口——"我怎么拿到连 Core 的令牌"。`token` 只给裸值，
/// 拿到值之后还得自己猜地址与键名。
#[test]
fn connect_prints_url_token_and_panel_snippet() {
    let token = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
    let (dir, path) = temp_config(
        "connect",
        &format!("[core]\nmanagement_address = \"0.0.0.0:3132\"\nmanagement_access_token = \"{token}\"\n"),
    );

    let output = run(&["-c", path.to_str().expect("utf-8"), "connect"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);

    assert!(
        text.contains("ws://127.0.0.1:3132"),
        "通配监听要给一个能直接拨的 URL：{text}"
    );
    assert!(text.contains(token), "令牌要给全值（用户要复制它）：{text}");
    assert!(
        text.contains("connect_url = \"ws://127.0.0.1:3132\""),
        "片段要用 Panel 侧的键名：{text}"
    );
    assert!(
        text.contains(&format!("access_token = \"{token}\"")),
        "片段里要有完整令牌：{text}"
    );
    assert!(
        text.contains("其他机器把 host 换成"),
        "通配监听要说明远端怎么用：{text}"
    );
    // 令牌是给人复制的，不能只打前几位。
    assert!(!text.contains("…"), "不要截断令牌：{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// `--json` 的字段是脚本契约：改字段名等于改接口。
#[test]
fn connect_json_is_machine_readable() {
    let (dir, path) = temp_config(
        "connect-json",
        "[core]\nmanagement_address = \"127.0.0.1:3132\"\nmanagement_access_token = \"abc123\"\n",
    );

    let output = run(&["-c", path.to_str().expect("utf-8"), "connect", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let value: serde_json::Value = serde_json::from_str(text.trim()).expect("应是合法 JSON");

    assert_eq!(value["url"], "ws://127.0.0.1:3132");
    assert_eq!(value["token"], "abc123");
    assert_eq!(value["listen"], "127.0.0.1:3132");
    assert_eq!(value["config"], path.to_str().expect("utf-8"));
    assert!(
        value["remote_hint"].is_null(),
        "回环监听的 remote_hint 应为 null（没有要提醒的）"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 令牌为空时不能只丢一个空 `access_token = ""` 让人以为配好了。
#[test]
fn connect_explains_an_empty_token() {
    let (dir, path) = temp_config(
        "connect-empty",
        "[core]\nmanagement_address = \"127.0.0.1:3132\"\nmanagement_access_token = \"\"\n",
    );

    let output = run(&["-c", path.to_str().expect("utf-8"), "connect"]);
    assert!(output.status.success(), "没设令牌不是错误");
    let text = stdout(&output);
    assert!(text.contains("# 未设置令牌"), "片段里要有一行说明：{text}");
    assert!(
        text.contains("token --rotate"),
        "要给出生成令牌的命令：{text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `connect --rotate` 现场生成一个并写回——省掉"先 token --rotate 再 connect"两步。
#[test]
fn connect_can_rotate_the_token_inline() {
    let (dir, path) = temp_config(
        "connect-rotate",
        "[core]\nmanagement_address = \"127.0.0.1:3132\"\nmanagement_access_token = \"\"\n",
    );

    let output = run(&["-c", path.to_str().expect("utf-8"), "connect", "--rotate"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let written = std::fs::read_to_string(&path).expect("read back");
    assert!(
        written.contains("management_access_token = \""),
        "应写回配置：{written}"
    );
    let token = written
        .split("management_access_token = \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("token line");
    assert_eq!(token.len(), 64, "32 字节 hex");
    assert!(text.contains(token), "打印结果应与写回的值一致：{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// 帮助里的程序名必须是 `echo-agent-core`，不是 `echo-agent-core-bin`。
///
/// 安装器生成的启动器是 `exec …/echo-agent-core-bin "$@"`，于是 argv[0] 变成了
/// 真正的二进制名。clap 缺省从 argv[0] 推导 usage 里的名字，结果是：
///
///     $ echo-agent-core --help
///     Usage: echo-agent-core-bin [OPTIONS] [COMMAND]
///
/// 用户第一反应是"我装错程序了"（2026-12 实测被问到）。修法是在 `#[command]`
/// 上固定 `bin_name`——clap 只在 `bin_name` 为空时才用 argv[0] 覆盖。
///
/// 这条测试用**改名的副本**跑：只有在这种情况下 argv[0] 才和期望名不同，
/// 直接跑 `CARGO_BIN_EXE_echo-agent-core` 会让 bug 藏起来（名字恰好一致）。
#[test]
fn help_shows_the_launcher_name_not_the_binary_name() {
    // 落点必须**可执行**：不少机器把 /tmp 挂成 noexec（这个仓库的安装器
    // 就踩过同一件事），复制过去的二进制会 EACCES 而不是跑起来。
    // 用被测二进制自己的目录——它就在那儿跑，必然可执行。
    let bin = std::path::Path::new(env!("CARGO_BIN_EXE_echo-agent-core"));
    let dir = bin
        .parent()
        .expect("binary has a parent")
        .join(format!("cli-binname-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create sibling dir");
    // 复制成 `echo-agent-core-bin`（启动器 exec 的正是这个名字）。
    let renamed = dir.join("echo-agent-core-bin");
    std::fs::copy(bin, &renamed).expect("copy binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&renamed, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    for args in [vec!["--help"], vec!["port", "set", "--help"], vec![]] {
        let output = Command::new(&renamed)
            .args(&args)
            .output()
            .expect("run renamed binary");
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(
            !text.contains("echo-agent-core-bin"),
            "名为 echo-agent-core-bin 时，输出里不该出现这个名字（argv[0] 不是用户敲的命令）：\n{text}"
        );
        assert!(
            text.contains("echo-agent-core"),
            "输出里应有真正的命令名：\n{text}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

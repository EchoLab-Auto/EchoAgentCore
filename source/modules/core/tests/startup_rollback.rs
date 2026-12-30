//! 真二进制 + 临时 stdio 模块。仅用 Child 句柄回收自己启动的 Core。
#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Sandbox(PathBuf);
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// 与宿主一致的 u32 LE + JSON。EOF/kill_on_drop 不算收到 Drain。
const PEER: &str = r#"
import json, pathlib, signal, struct, sys, time
signal.alarm(25)
reader = sys.stdin.buffer
writer = sys.stdout.buffer
trace = pathlib.Path(__file__).with_suffix('.trace')
def send(msg):
    body = json.dumps(msg).encode()
    writer.write(struct.pack('<I', len(body)) + body)
    writer.flush()
while True:
    size = reader.read(4)
    if not size:
        break
    msg = json.loads(reader.read(struct.unpack('<I', size)[0]))
    if msg['type'] == 'hello':
        send({'type':'welcome', 'payload':{k:msg['payload'][k] for k in ('protocol','version','module_id')}})
        trace.write_text('ready')
        send({'type':'ready'})
    elif msg['type'] == 'drain':
        time.sleep(0.1)
        trace.write_text('drained')
        break
"#;

#[test]
fn disabled_kernel_drains_started_module_before_returning_error() {
    assert_rollback(
        &format!(
            r#"[[module]]
id = "{}"
kind = "builtin"
enabled = false
"#,
            echo_defs::MODULE_ID
        ),
        None,
        "kernel module cannot be disabled",
    );
}

#[test]
fn invalid_control_path_drains_started_module_after_pump_start() {
    // 相对路径在 bind 前即失败，不创建控制 socket。
    assert_rollback(
        "",
        Some("relative.sock"),
        "ECHO_DEPLOY_CONTROL_SOCKET must be an absolute path",
    );
}

fn assert_rollback(extra: &str, socket: Option<&str>, expected: &str) {
    let mut nonce = [0; 8];
    getrandom::getrandom(&mut nonce).unwrap();
    let path = std::env::temp_dir().join(format!("echo-rollback-{}", u64::from_ne_bytes(nonce)));
    fs::create_dir(&path).unwrap();
    let sandbox = Sandbox(path);
    let dir = &sandbox.0;
    fs::write(dir.join("peer.py"), PEER).unwrap();
    fs::write(
        dir.join("core.toml"),
        r#"[core]
management_address = '127.0.0.1:0'
[federation]
listen = ''
[agent]
provider = 'openai'
model = 'test'
api_key = 'test'
base_url = 'http://127.0.0.1:0'
"#,
    )
    .unwrap();
    fs::write(
        dir.join("modules.toml"),
        format!(
            r#"[[module]]
id = "test.rollback"
name = "rollback"
kind = "stdio"
command = "/usr/bin/python3"
args = ["-I", {:?}]

{extra}
"#,
            dir.join("peer.py"),
        ),
    )
    .unwrap();
    let log = dir.join("stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_echo-agent-core"));
    command.env_clear();
    if let Some(path) = socket {
        command.env("ECHO_DEPLOY_CONTROL_SOCKET", path);
    }
    let mut core = command
        .env("HOME", dir)
        .env("PATH", "/usr/bin:/bin")
        .current_dir(dir)
        .arg("--config")
        .arg(dir.join("core.toml"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = core.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = core.kill();
            let _ = core.wait();
            panic!("startup timed out: {}", fs::read_to_string(log).unwrap());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stderr = fs::read_to_string(log).unwrap();
    assert!(!status.success() && stderr.contains(expected), "{stderr}");
    assert_eq!(
        fs::read_to_string(dir.join("peer.trace"))
            .unwrap_or_else(|e| panic!("peer trace: {e}; {stderr}")),
        "drained",
        "{stderr}"
    );
}

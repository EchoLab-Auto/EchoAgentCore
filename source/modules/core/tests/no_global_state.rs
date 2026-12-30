//! 进程共享状态棘轮：全 source 的生产 Rust 文件，文件白名单为空。
//! 宿主字段、构造期注入、局部 let 和不可变 ServiceKey 不是全局存储；
//! 函数内 static 则和模块级一样跨实例。原 OnceLock/LazyLock 零限制不变。
//! 无额外解析依赖：按源码 token 检查，不展开宏、不解析类型别名或求值复杂 cfg。

use std::path::{Path, PathBuf};

const EXPECTED_MAX: usize = 0;

// 扩大检测口径后首次盘点的存量，不是可替换的名额。按相对路径 + 完整声明
// 一对一核销；迁移时必须同步删除对应记录。不得加入 OnceLock/LazyLock。
const SEQ: &str = "static SEQ: AtomicU64 = AtomicU64::new(0);";
const EXISTING: &[(&str, &str)] = &[
    // 归档读取的四项缓存（含会话事件），并非注入的 store 字段。
    ("modules/agent-module-session/src/store/archives.rs", "static ARCHIVE_CACHE: Mutex<Vec<(ArchiveCacheKey, Arc<Vec<SessionEvent>>)>> = Mutex::new(Vec::new());"),
    // ChatGPT 凭据刷新、落盘分别串行化。
    ("modules/agent-module-provider-llm/src/chatgpt/auth.rs", "static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());"),
    ("modules/agent-module-provider-llm/src/chatgpt/auth.rs", "static AUTH_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());"),
    // 更新启动入口将同一把进程锁传给下层。
    ("modules/agent-module-self-update/src/commands.rs", "static START_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());"),
    // rustls 进程默认 provider 注册。
    ("modules/agent-module-federation/src/connection/tls.rs", "static ONCE: Once = Once::new();"),
    // 会话、联邦调用、节点 ID 序号。
    ("modules/agent-module-provider-llm/src/lib.rs", SEQ),
    ("modules/agent-module-federation/src/frame.rs", SEQ),
    ("modules/echo-defs/src/node.rs", "static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);"),
    // 原子写入临时文件的防撞序号。
    ("modules/echo-config/src/lib.rs", SEQ),
    ("modules/echo-module-package/src/modules_toml.rs", SEQ),
    ("modules/echo-defs/src/media_store.rs", "static TMP_SEQ: AtomicU64 = AtomicU64::new(0);"),
];

// 保留字面量为单个 token（不能把其内容当代码，也不能在比对存量时吞掉值）。
fn tokens(mut s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    while !s.is_empty() {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }
        if s.starts_with("//") {
            s = s.split_once('\n').map_or("", |(_, tail)| tail);
            continue;
        }
        if s.starts_with("/*") {
            s = &s[2..];
            let mut depth = 1;
            while depth > 0 {
                if let Some(rest) = s.strip_prefix("/*") {
                    depth += 1;
                    s = rest;
                } else if let Some(rest) = s.strip_prefix("*/") {
                    depth -= 1;
                    s = rest;
                } else {
                    s = &s[s.chars().next().expect("unclosed block comment").len_utf8()..];
                }
            }
            continue;
        }
        let first = s.chars().next().unwrap();
        let raw = s
            .strip_prefix("br")
            .or_else(|| s.strip_prefix("cr"))
            .or_else(|| s.strip_prefix('r'));
        let n = if let Some(rest) = raw.filter(|r| r.trim_start_matches('#').starts_with('"')) {
            let hashes = &rest[..rest.len() - rest.trim_start_matches('#').len()];
            let body = &rest[hashes.len() + 1..];
            s.len() - body.len()
                + body.find(&format!("\"{hashes}")).expect("raw literal")
                + 1
                + hashes.len()
        } else if first == '"'
            || (first == '\'' && (s.starts_with("'\\") || s.chars().nth(2) == Some('\'')))
        {
            let mut chars = s.char_indices().skip(1);
            loop {
                let (i, c) = chars.next().expect("quoted literal");
                if c == first {
                    break i + 1;
                }
                if c == '\\' {
                    chars.next();
                }
            }
        } else if first.is_alphanumeric() || first == '_' {
            s.find(|c: char| !c.is_alphanumeric() && c != '_')
                .unwrap_or(s.len())
        } else {
            first.len_utf8()
        };
        out.push(&s[..n]);
        s = &s[n..];
    }
    out
}

// 跳过平衡括号，避免数组类型、初始化块内的分号提前结束声明。
fn group_end(t: &[&str], start: usize) -> usize {
    let mut depth = 0;
    for (i, token) in t.iter().enumerate().skip(start) {
        match *token {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => (),
        }
    }
    panic!("unclosed group near {:?}", t[start]);
}

fn item_end(t: &[&str], mut i: usize, test_item: bool) -> usize {
    let mut initializer = false;
    let conditional = t.get(i) == Some(&"if");
    while i < t.len() {
        match t[i] {
            ";" => return i + 1,
            "{" if test_item && !initializer => return group_end(t, i),
            "(" | "[" | "{" => {
                i = group_end(t, i);
                continue;
            }
            // cfg(test) 也可能标在 if let 等语句上，不能越过外层函数。
            "}" => return i,
            "=" if !conditional => initializer = true,
            _ => (),
        }
        i += 1;
    }
    i
}

fn shared(t: &[&str]) -> Vec<std::ops::Range<usize>> {
    let mut hits = Vec::new();
    let mut i = 0;
    while i < t.len() {
        if t[i..].starts_with(&["#", "[", "cfg", "(", "test", ")", "]"]) {
            // 只跳过受控项，而不是截断其后的所有生产代码。
            i = item_end(t, i + 7, true);
            continue;
        }
        if t[i] == "static" && (i == 0 || t[i - 1] != "'") {
            let mutable = t.get(i + 1) == Some(&"mut");
            let name = i + 1 + usize::from(mutable);
            let colon = name
                + if t[name..].starts_with(&["r", "#"]) {
                    3
                } else {
                    1
                };
            if t.get(colon) == Some(&":") {
                let end = item_end(t, colon + 1, false);
                if mutable
                    || t[colon + 1..end].iter().any(|name| {
                        matches!(
                            *name,
                            "OnceLock"
                                | "LazyLock"
                                | "OnceCell"
                                | "Lazy"
                                | "Once"
                                | "Mutex"
                                | "RwLock"
                                | "ReentrantMutex"
                                | "Cell"
                                | "RefCell"
                                | "UnsafeCell"
                                | "DashMap"
                                | "DashSet"
                                | "Semaphore"
                                | "Notify"
                        ) || name.starts_with("Atomic")
                            || name.ends_with("Cache")
                    })
                {
                    hits.push(i..end);
                }
            }
        }
        // 继续查看初始化块：内部也可以声明 static。
        i += 1;
    }
    hits
}

fn scan(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if !path.ends_with("tests") {
                scan(&path, files);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
            files.push(path);
        }
    }
}

fn audit(path: &Path, text: &str, remaining: &mut Vec<(&str, &str)>) -> Vec<String> {
    let t = tokens(text);
    let mut errors = Vec::new();
    for range in shared(&t) {
        let decl = &t[range];
        if !decl.contains(&"OnceLock") && !decl.contains(&"LazyLock") {
            if let Some(index) = remaining
                .iter()
                .position(|(file, src)| path == Path::new(file) && decl == tokens(src))
            {
                remaining.remove(index);
                continue;
            }
        }
        let offset = decl[0].as_ptr() as usize - text.as_ptr() as usize;
        let line = text[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
        errors.push(format!(
            "source/{}:{line}: {}",
            path.display(),
            decl.join(" ")
        ));
    }
    errors
}

#[test]
fn global_state_ratchet_only_decreases() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .unwrap();
    let mut files = Vec::new();
    scan(source, &mut files);
    let mut remaining = EXISTING.to_vec();
    let mut errors = Vec::new();
    for file in files {
        let text =
            std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        if text.contains("static") {
            errors.extend(audit(
                file.strip_prefix(source).unwrap(),
                &text,
                &mut remaining,
            ));
        }
    }
    errors.sort();
    assert_eq!(
        errors.len(),
        EXPECTED_MAX,
        "新增进程共享状态，请改为实例注入：\n{}",
        errors.join("\n")
    );
    assert!(
        remaining.is_empty(),
        "存量已迁移或声明改变，请复核并收紧记录：{remaining:?}"
    );
}

#[test]
fn catches_multiline_and_function_statics() {
    for src in [
        "pub static\n A: std::sync::\n OnceLock<u8> = OnceLock::new();",
        "static B: /* comment */ LazyLock<[u8; 2]> = make();",
        "fn f() { static LOCK: tokio::sync::Mutex<()> = make(); }",
        "static C: RwLock<Vec<u8>> = make();",
        "static mut BUF: [u8; 8] = [0; 8];",
        "static C: Alias = { let x = 1; OnceLock::new() };",
        "static D: DashMap<String, usize> = make();",
        "static E: AtomicBool = make();",
        "static r#type: Mutex<()> = make();",
        "fn url() { #[cfg(test)] if let Ok(x) = mock() { return x; } fallback() } static REFRESH_LOCK: Mutex<()> = make();",
    ] {
        assert_eq!(shared(&tokens(src)).len(), 1, "{src}");
    }
}

#[test]
fn injection_literals_and_test_items_are_not_globals() {
    let src = r##"
        struct Host { cache: Arc<Mutex<Vec<u8>>>, cell: OnceLock<String> }
        fn inject(lock: &'static RwLock<u8>) { let local = LazyLock::new(make); }
        static KEY: ServiceKey<Arc<dyn Host>> = ServiceKey::new("static A: Mutex");
        /* /* nested */ static FAKE: OnceLock<u8> = make(); */
        // #[cfg(test)] static FAKE: LazyLock<u8> = make();
        let sample = r#" " static FAKE: Mutex<()> = make(); "#;
        #[cfg(test)] mod tests { fn check() { static A: Mutex<()> = make(); } }
        #[cfg (test)] pub(crate) static B: Mutex<()> = make();
        static REAL: Mutex<()> = make(); static OTHER: OnceLock<u8> = make();
    "##;
    let t = tokens(src);
    assert_eq!(
        shared(&t)
            .iter()
            .map(|r| t[r.start + 1])
            .collect::<Vec<_>>(),
        ["REAL", "OTHER"]
    );
}

#[test]
fn inventory_is_declaration_specific_and_single_use() {
    let path = Path::new("example.rs");
    let mut remaining = vec![("example.rs", SEQ)];
    assert_eq!(audit(Path::new("other.rs"), SEQ, &mut remaining).len(), 1);
    assert_eq!(
        audit(path, &SEQ.replace("(0)", "(1)"), &mut remaining).len(),
        1
    );
    assert_eq!(
        audit(
            path,
            &format!("{SEQ}{SEQ} static NEW: Mutex<()> = make();"),
            &mut remaining
        )
        .len(),
        2
    );
    assert!(remaining.is_empty());
}

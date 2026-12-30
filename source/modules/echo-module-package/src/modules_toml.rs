//! `modules.toml` 的保格式编辑：只动目标那一行 `[[module]]`，其余原样保留。
//!
//! ## 为什么用 `toml_edit` 而不是 `toml::Value` 重写整份文件
//!
//! `modules.toml` 是**用户手写**的运维文件：有注释、有分节标题、有 `[module.config]`
//! 子表。解析成 `toml::Value` 再序列化会把注释与排版全部吃掉——下一次用户打开
//! 文件就认不出自己写的东西了。`toml_edit` 保留原文本的排版与注释，只改被赋值
//! 的那个键。
//!
//! ## 语义：按 id 定位，整行新增 / 局部更新
//!
//! - **已有该 id 的行**：只改 `command`（以及空 `name`）——`[module.config]`、
//!   `enabled` 等用户配置**一律不动**（重装一个模块不该把它的配置抹掉）；
//! - **没有的行**：追加一条 `kind = "stdio"` 的新行；
//! - 删行：按 id 找到并从 `[[module]]` 数组里摘掉。

use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use toml_edit::{value, ArrayOfTables, DocumentMut, Item, Table};

fn set_string(table: &mut Table, key: &str, text: &str) {
    let mut updated = toml_edit::Value::from(text);
    if let Some(old) = table.get(key).and_then(Item::as_value) {
        *updated.decor_mut() = old.decor().clone();
    }
    table[key] = Item::Value(updated);
}

/// `modules.toml` 里一条 `[[module]]` 的关键字段（调试 / 判断用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRowInfo {
    /// 模块 id。
    pub id: String,
    /// 行的 `kind`（`builtin` / `stdio` / …）。
    pub kind: String,
    /// 显示名。
    pub name: String,
    /// 启动命令（`kind = "stdio"` 才有意义）。
    pub command: Option<String>,
    /// 是否启用（缺省 true）。
    pub enabled: bool,
}

/// 读 `modules.toml`，按 id 找一行。文件不存在 = `None`；解析失败 = 报错。
pub fn find_row(path: &Path, id: &str) -> Result<Option<ModuleRowInfo>, String> {
    let Some(doc) = load_doc(path)? else {
        return Ok(None);
    };
    let Some(modules) = doc.get("module").and_then(Item::as_array_of_tables) else {
        return Ok(None);
    };
    let found = modules
        .iter()
        .find(|table| table.get("id").and_then(Item::as_str) == Some(id))
        .map(|table| ModuleRowInfo {
            id: id.to_string(),
            kind: table
                .get("kind")
                .and_then(Item::as_str)
                .unwrap_or("stdio")
                .to_string(),
            name: table
                .get("name")
                .and_then(Item::as_str)
                .unwrap_or("")
                .to_string(),
            command: table
                .get("command")
                .and_then(Item::as_str)
                .map(str::to_string),
            enabled: table.get("enabled").and_then(Item::as_bool).unwrap_or(true),
        });
    Ok(found)
}

/// 在 `modules.toml` 里登记 / 更新一个外部模块行。
///
/// 已有行只改 `command`（与空 `name`）；没有则追加 `kind = "stdio"` 的新行。
pub fn upsert_row(path: &Path, id: &str, name: &str, command: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建 {} 失败：{e}", parent.display()))?;
    }
    let _lock = lock_writer(path).map_err(|e| format!("锁定 {} 失败：{e}", path.display()))?;
    let loaded = load_doc(path)?;
    let existed = loaded.is_some();
    let mut doc = loaded.unwrap_or_default();
    {
        let table = doc
            .as_table_mut()
            .entry("module")
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()));
        let modules = table.as_array_of_tables_mut().ok_or_else(|| {
            format!(
                "{} 里的 `module` 不是 [[module]] 表数组，拒绝改写",
                path.display()
            )
        })?;
        let position = modules
            .iter()
            .position(|table| table.get("id").and_then(Item::as_str) == Some(id));
        if let Some(index) = position {
            let Some(existing) = modules.get_mut(index) else {
                return Err(format!(
                    "内部错误：找不到 {} 的第 {index} 行",
                    path.display()
                ));
            };
            set_string(existing, "command", command);
            let name_is_empty = existing
                .get("name")
                .and_then(Item::as_str)
                .map(|text| text.trim().is_empty())
                .unwrap_or(true);
            if name_is_empty && !name.trim().is_empty() {
                set_string(existing, "name", name);
            }
        } else {
            let mut row = Table::new();
            row["id"] = value(id);
            row["kind"] = value("stdio");
            if !name.trim().is_empty() {
                row["name"] = value(name);
            }
            row["enabled"] = value(true);
            row["command"] = value(command);
            modules.push(row);
        }
    }
    write_doc(path, &doc, !existed)
}

/// 从 `modules.toml` 删掉指定 id 的 `[[module]]` 行；返回是否删到了。
pub fn remove_row(path: &Path, id: &str) -> Result<bool, String> {
    let _lock = match lock_writer(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("锁定 {} 失败：{e}", path.display())),
    };
    let Some(mut doc) = load_doc(path)? else {
        return Ok(false);
    };
    let (removed, empty) = {
        let Some(modules) = doc
            .as_table_mut()
            .get_mut("module")
            .and_then(Item::as_array_of_tables_mut)
        else {
            return Ok(false);
        };
        let position = modules
            .iter()
            .position(|table| table.get("id").and_then(Item::as_str) == Some(id));
        let removed = match position {
            Some(index) => {
                modules.remove(index);
                true
            }
            None => false,
        };
        (removed, modules.is_empty())
    };
    if removed {
        if empty {
            doc.as_table_mut().remove("module");
        }
        write_doc(path, &doc, false)?;
    }
    Ok(removed)
}

fn load_doc(path: &Path) -> Result<Option<DocumentMut>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if text.trim().is_empty() {
                return Ok(Some(DocumentMut::new()));
            }
            text.parse::<DocumentMut>()
                .map(Some)
                .map_err(|error| format!("解析 {} 失败：{error}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取 {} 失败：{error}", path.display())),
    }
}

fn write_doc(path: &Path, doc: &DocumentMut, new_file: bool) -> Result<(), String> {
    let mut text = doc.to_string();
    if new_file {
        text = format!(
            "# modules.toml —— 模块装配计划（由面板「添加模块」创建）\n\
             #\n\
             # 在手写行里改完任一字段后，于面板模块页点「重载模块配置」生效（不重启 Core）。\n\n\
             {text}"
        );
    }
    publish(path, &text)
}

fn publish(path: &Path, text: &str) -> Result<(), String> {
    // 检查最终文本（含新文件头），不把解析后的值重新序列化。
    text.parse::<DocumentMut>()
        .map_err(|e| format!("无法读回生成的 {}：{e}", path.display()))?;
    toml::from_str::<toml::Table>(text)
        .map_err(|e| format!("生成的 {} 不是有效配置：{e}", path.display()))?;
    replace(path, text.as_bytes()).map_err(|e| format!("替换 {} 失败：{e}", path.display()))
}

fn sibling(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn private_options(_mode: u32) -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    options.mode(_mode);
    options
}

// 与 echo-config 共用永久的 <完整文件名>.lock；不能锁 rename 后会换掉的原文件。
fn lock_writer(path: &Path) -> io::Result<fs::File> {
    let lock = sibling(path, ".lock");
    let file = match private_options(0o600).create_new(true).open(&lock) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(&lock)?.is_file() {
                return Err(io::Error::other("锁路径不是普通文件"));
            }
            private_options(0o600).open(lock)?
        }
        result => result?,
    };
    file.lock()?;
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Err(io::Error::other("配置不是普通文件")),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    Ok(file)
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    #[cfg(unix)]
    let mode = match fs::symlink_metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o600,
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0o600,
        Err(e) => return Err(e),
    };
    #[cfg(not(unix))]
    let mode = 0o600;
    for _ in 0..64 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = sibling(path, &format!(".tmp.{}.{seq}", std::process::id()));
        let mut file = match private_options(mode).create_new(true).open(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "临时文件名耗尽",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "echo-module-package-toml-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("modules.toml")
    }

    #[test]
    fn upsert_adds_rows_and_preserves_comments_and_config() {
        let path = temp_file("upsert");
        std::fs::write(
            &path,
            "# 我的注释\n[[module]]\nid = \"echo-agent.checklist\"\nkind = \"stdio\"\nname = \"任务清单\"\nenabled = true\ncommand = \"/old/path\"\n\n[module.config]\ndata_dir = \"/tmp/checklists\"\n",
        )
        .unwrap();

        upsert_row(&path, "echo-agent.checklist", "任务清单", "/new/path").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# 我的注释"), "注释必须保留：\n{text}");
        assert!(text.contains("command = \"/new/path\""), "{text}");
        assert!(
            text.contains("data_dir = \"/tmp/checklists\""),
            "配置表必须保留：\n{text}"
        );

        upsert_row(&path, "echo-agent.other", "另一个", "/bin/other").unwrap();
        let info = find_row(&path, "echo-agent.other").unwrap().expect("row");
        assert_eq!(info.kind, "stdio");
        assert_eq!(info.name, "另一个");
        assert_eq!(info.command.as_deref(), Some("/bin/other"));
        assert!(info.enabled);

        let removed = remove_row(&path, "echo-agent.other").unwrap();
        assert!(removed);
        assert!(find_row(&path, "echo-agent.other").unwrap().is_none());
        assert!(find_row(&path, "echo-agent.checklist").unwrap().is_some());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn upsert_creates_file_when_missing() {
        let path = temp_file("create");
        upsert_row(&path, "echo-agent.demo", "演示", "/bin/demo").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[[module]]"), "{text}");
        assert!(text.contains("id = \"echo-agent.demo\""), "{text}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn remove_last_row_empties_the_array() {
        let path = temp_file("remove-last");
        upsert_row(&path, "echo-agent.demo", "演示", "/bin/demo").unwrap();
        assert!(remove_row(&path, "echo-agent.demo").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("[[module]]"),
            "最后一行删掉后不应留空表：{text}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn concurrent_registration_and_removal_keep_all_changes() {
        const N: usize = 6;
        let path = temp_file("concurrent");
        upsert_row(&path, "keep", "", "/keep").unwrap();
        for i in 0..N {
            upsert_row(&path, &format!("old-{i}"), "", "/old").unwrap();
        }
        let start = std::sync::Barrier::new(2 * N);
        std::thread::scope(|scope| {
            let (path, start) = (&path, &start);
            for i in 0..N {
                scope.spawn(move || {
                    start.wait();
                    upsert_row(path, &format!("new-{i}"), "", "/new").unwrap();
                });
                scope.spawn(move || {
                    start.wait();
                    assert!(remove_row(path, &format!("old-{i}")).unwrap());
                });
            }
        });
        let doc = load_doc(&path).unwrap().unwrap();
        assert_eq!(doc["module"].as_array_of_tables().unwrap().len(), N + 1);
        assert!(find_row(&path, "keep").unwrap().is_some());
        for i in 0..N {
            assert!(find_row(&path, &format!("new-{i}")).unwrap().is_some());
            assert!(find_row(&path, &format!("old-{i}")).unwrap().is_none());
        }
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn invalid_generated_text_never_replaces_valid_original() {
        let path = temp_file("invalid-output");
        let original = "# 保留原件\n[[module]]\nid = 'keep'\n";
        fs::write(&path, original).unwrap();
        assert!(publish(&path, "[[module]]\nid = \"unfinished").is_err());
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn edits_preserve_inline_comments_spacing_and_nested_config() {
        let path = temp_file("decor");
        let original = concat!(
            "# 手写配置\n[[module]]\nid = 'keep'\n",
            "name    =  \"\"   # 显示名\ncommand=  \"/old\"  # 入口\n",
            "enabled = false\n\n[module.config]\nports = [ 1,  2 ] # 保留\n",
            "\n[[module]]\nid = 'other'\nname='原名'\ncommand='/other'\n",
        );
        fs::write(&path, original).unwrap();
        upsert_row(&path, "keep", "显示", "/new").unwrap();
        let expected = original.replace("\"\"", "\"显示\"").replace("/old", "/new");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        upsert_row(&path, "extra", "", "/extra").unwrap();
        assert!(remove_row(&path, "extra").unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn replacement_leaves_open_reader_on_previous_version() {
        use std::io::Read;
        let path = temp_file("replace");
        let original = "[[module]]\nid = 'keep'\ncommand = \"/old\"\n";
        fs::write(&path, original).unwrap();
        let mut reader = fs::File::open(&path).unwrap();
        upsert_row(&path, "keep", "", "/new").unwrap();
        let mut previous = String::new();
        reader.read_to_string(&mut previous).unwrap();
        assert_eq!(previous, original);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            original.replace("/old", "/new")
        );
        drop(reader);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn failed_rename_cleans_staging_file() {
        let path = temp_file("rename-failure");
        fs::create_dir(&path).unwrap();
        assert!(replace(&path, b"# candidate\n").is_err());
        assert!(path.is_dir());
        let dir = path.parent().unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}

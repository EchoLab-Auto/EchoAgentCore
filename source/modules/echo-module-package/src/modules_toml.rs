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

use std::path::Path;

use toml_edit::{value, ArrayOfTables, DocumentMut, Item, Table};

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
    let existed = path.exists();
    let mut doc = match load_doc(path)? {
        Some(doc) => doc,
        None => DocumentMut::new(),
    };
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
            existing["command"] = value(command);
            let name_is_empty = existing
                .get("name")
                .and_then(Item::as_str)
                .map(|text| text.trim().is_empty())
                .unwrap_or(true);
            if name_is_empty && !name.trim().is_empty() {
                existing["name"] = value(name);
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
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
    }
    let temporary = path.with_file_name(format!(
        "{}.tmp-{}",
        path.file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "modules.toml".to_string()),
        std::process::id()
    ));
    std::fs::write(&temporary, text)
        .map_err(|error| format!("写 {} 失败：{error}", temporary.display()))?;
    std::fs::rename(&temporary, path)
        .map_err(|error| format!("替换 {} 失败：{error}", path.display()))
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
}

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{
    guard_relative_path, optional_u64, paths::workspace_root, required_str, resolve_tool_path,
};
use crate::{Tool, ToolError};

/// 临时文件清理守卫：rename 成功前 Drop 掉临时文件，避免失败留下垃圾。
struct PendingFile(Option<PathBuf>);

impl PendingFile {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 原子上写：同目录临时文件 + `rename`，避免写到一半留下截断文件。
///
/// 语义与边界：
/// - 先完整写入临时文件并 `sync_all`，最后一步才 `rename`；任何中途失败
///   都不会动原文件（旧实现 `fs::write` 会先截断再写）。
/// - 目标是符号链接时写到其真实目标：`rename` 会把链接本身替换成普通文件，
///   必须避免丢掉链接语义；悬空链接无法解析目标，明确报错。
/// - 既有文件保留权限位（Unix mode）；新建文件沿用 umask 默认权限。
/// - 非普通文件（目录/FIFO 等）拒绝，避免 rename 把设备节点替换掉。
/// - 不保留硬链接关系与扩展属性（rename 换代 inode，与常见编辑器原子保存
///   一致）；父目录必须可写（原子提交的固有限制）。
fn write_file_atomic(path: &std::path::Path, content: &str) -> Result<(), ToolError> {
    let write_target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => path.canonicalize().map_err(|e| {
            ToolError::Execution(format!("write: dangling symlink {}: {e}", path.display()))
        })?,
        Ok(_) => path.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(ToolError::Execution(format!("stat: {e}"))),
    };

    // 既有目标：必须是普通文件，且当前用户确实有写权限（只读文件应像旧版
    // 一样失败；`rename` 本身只看父目录权限，不能代替这项检查）。
    let existing_permissions = match std::fs::metadata(&write_target) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(ToolError::Execution(format!(
                    "write: not a regular file: {}",
                    write_target.display()
                )));
            }
            std::fs::OpenOptions::new()
                .write(true)
                .open(&write_target)
                .map_err(|e| ToolError::Execution(format!("write: {e}")))?;
            Some(meta.permissions())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(ToolError::Execution(format!("stat: {e}"))),
    };

    let parent = write_target
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);

    // 同目录短名临时文件（不拼原文件名，避免接近 NAME_MAX 时超长）；
    // create_new 保证并发写不会共用同一个临时文件。
    let mut temp_path: Option<PathBuf> = None;
    let mut file: Option<std::fs::File> = None;
    for attempt in 0..100u32 {
        let candidate = parent.join(format!(
            ".echo-tmp-{}-{nonce}-{attempt}",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // 既有文件先以 0600 打开，写完再恢复原权限，避免临时文件在
            // 写入过程中比目标更宽松。
            if existing_permissions.is_some() {
                options.mode(0o600);
            }
        }
        match options.open(&candidate) {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(ToolError::Execution(format!(
                    "write: cannot create temp file in {}: {e}",
                    parent.display()
                )))
            }
        }
    }
    let (Some(temp_path), Some(mut file)) = (temp_path, file) else {
        return Err(ToolError::Execution(
            "write: cannot allocate a temp file".into(),
        ));
    };
    let mut cleanup = PendingFile(Some(temp_path.clone()));

    let prepared = (|| -> std::io::Result<()> {
        if let Some(permissions) = existing_permissions {
            file.set_permissions(permissions)?;
        }
        std::io::Write::write_all(&mut file, content.as_bytes())?;
        file.sync_all()
    })();
    drop(file);
    if let Err(e) = prepared {
        return Err(ToolError::Execution(format!("write: {e}")));
    }

    std::fs::rename(&temp_path, &write_target).map_err(|e| {
        ToolError::Execution(format!(
            "write: cannot commit {}: {e}",
            write_target.display()
        ))
    })?;
    cleanup.disarm();

    // rename 的持久化依赖父目录落盘；best effort，失败不影响已写入的内容。
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

// ── WriteFileTool ──

pub struct WriteFileTool {
    workspace: PathBuf,
}

impl WriteFileTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }
    fn description(&self) -> &str {
        "Create a new file or overwrite an existing file with new content. Use this to create or update source files, config files, or documentation."
    }
    // ── 远程面声明（2026-11 S8）──
    /// 本工具是"无会话依赖的纯操作"，可被别的节点直接调用。
    fn remote_capable(&self) -> bool {
        true
    }
    /// 沙箱裁决的参数：文件系统路径（绝对路径必须落在执行端工作区根内）。
    fn path_arguments(&self) -> &'static [&'static str] {
        &["path"]
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file, relative to project root or absolute"},
                "content": {"type": "string", "description": "The full new content of the file"}
            },
            "required": ["path", "content"]
        })
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path_str = required_str(&args, "path")?;
        if path_str.is_empty() {
            return Err(ToolError::InvalidArguments("path required".into()));
        }
        // content 必须在**任何文件系统操作之前**解析：缺失/非字符串是参数
        // 错误，不能 `unwrap_or("")` 静默变成「清空文件」；合法空串保留。
        let content = required_str(&args, "content")?;
        let path = resolve_tool_path(&self.workspace, path_str);

        // 相对路径的穿越防护（创建目录**之前**，不在区外留空目录）；
        // 绝对路径是显式意图（多仓库工作流），不设限。
        if !path_str.starts_with('/') {
            guard_relative_path(&self.workspace, &path)?;
        }

        // Create parent directories if needed.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ToolError::Execution(format!("mkdir: {e}")))?;
        }
        // 创建目录后再校验一次：缩小「guard 之后、写入之前父目录被换成
        // 符号链接」的 TOCTOU 窗口（原子 rename 本身不会跟随目标链接）。
        if !path_str.starts_with('/') {
            guard_relative_path(&self.workspace, &path)?;
        }
        write_file_atomic(&path, content)?;

        let lines = content.lines().count();
        Ok(format!("wrote {} ({} lines)", path_str, lines))
    }
}

// ── EditFileTool ──

pub struct EditFileTool {
    workspace: PathBuf,
}

impl EditFileTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }
    fn description(&self) -> &str {
        "Replace lines in an existing file. Specify start_line and end_line (inclusive) to replace with new_content. Use this to make targeted edits without rewriting the entire file."
    }
    // ── 远程面声明（2026-11 S8）──
    /// 本工具是"无会话依赖的纯操作"，可被别的节点直接调用。
    fn remote_capable(&self) -> bool {
        true
    }
    /// 沙箱裁决的参数：文件系统路径（绝对路径必须落在执行端工作区根内）。
    fn path_arguments(&self) -> &'static [&'static str] {
        &["path"]
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Path to the file, relative to project root or absolute"},
                "start_line": {"type": "integer", "description": "First line to replace (1-indexed)"},
                "end_line": {"type": "integer", "description": "Last line to replace (1-indexed, inclusive)"},
                "new_content": {"type": "string", "description": "The replacement text (can be multiple lines)"}
            },
            "required": ["path", "start_line", "end_line", "new_content"]
        })
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path_str = required_str(&args, "path")?;
        if path_str.is_empty() {
            return Err(ToolError::InvalidArguments("path required".into()));
        }
        let start = optional_u64(&args, "start_line")?.unwrap_or(0) as usize;
        let end = optional_u64(&args, "end_line")?.unwrap_or(0) as usize;
        // new_content 与 write_file 的 content 同一口径：缺失/非字符串立即
        // 失败（旧实现会当成空串，等价于把目标行删掉）；合法空串仍表示
        // 「替换为空」。
        let new_content = required_str(&args, "new_content")?;

        if start == 0 || end == 0 || start > end {
            return Err(ToolError::InvalidArguments(
                "start_line and end_line required, start <= end".into(),
            ));
        }

        // 相对路径的穿越防护；绝对路径是显式意图（与 read_file 一致）。
        let path = resolve_tool_path(&self.workspace, path_str);
        if !path_str.starts_with('/') {
            guard_relative_path(&self.workspace, &path)?;
        }
        let canonical = path
            .canonicalize()
            .map_err(|e| ToolError::Execution(format!("file not found: {e}")))?;
        // 相对路径再确认 canonical 结果仍在工作区内：guard 与 canonicalize
        // 之间若符号链接被替换，这里兜住（绝对路径仍是显式意图）。
        if !path_str.starts_with('/') && !canonical.starts_with(workspace_root(&self.workspace)) {
            return Err(ToolError::Execution(
                "access denied: path outside workspace".into(),
            ));
        }

        let original = std::fs::read_to_string(&canonical)
            .map_err(|e| ToolError::Execution(format!("read: {e}")))?;
        let lines: Vec<&str> = original.lines().collect();
        let total = lines.len();
        if start > total {
            return Err(ToolError::Execution(format!(
                "start_line {start} exceeds file length {total}"
            )));
        }
        let end = end.min(total);
        // Replace lines [start-1 .. end-1] with new_content.
        let mut new_lines: Vec<String> = lines[..start.saturating_sub(1)]
            .iter()
            .map(|l| l.to_string())
            .collect();
        new_lines.extend(new_content.lines().map(|l| l.to_string()));
        new_lines.extend(lines[end..total].iter().map(|l| l.to_string()));
        write_file_atomic(&canonical, &(new_lines.join("\n") + "\n"))?;
        Ok(format!(
            "edited {}: replaced lines {}-{} ({} lines)",
            path_str, start, end, total
        ))
    }
}

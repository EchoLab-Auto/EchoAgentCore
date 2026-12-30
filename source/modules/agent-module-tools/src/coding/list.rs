use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{guard_relative_path, resolve_tool_path};
use crate::{Tool, ToolError};

// ── ListFilesTool ──

pub struct ListFilesTool {
    workspace: PathBuf,
}

impl ListFilesTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }
    fn description(&self) -> &str {
        "List files in a directory. Shows file names, sizes, and types. Use this to explore the project structure."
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
                "path": {"type": "string", "description": "Directory path, relative to project root. Default: root."}
            }
        })
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let rel = args["path"].as_str().unwrap_or(".");
        let dir = resolve_tool_path(&self.workspace, rel);
        // 相对路径穿越防护（与 read/write/edit 同一约定；绝对路径是显式
        // 意图放行）。此前 list/search 漏了这一步——`../..` 能列出区外目录。
        if !rel.starts_with('/') {
            guard_relative_path(&self.workspace, &dir)?;
        }
        if !dir.is_dir() {
            return Err(ToolError::Execution(format!("not a directory: {rel}")));
        }

        let mut entries: Vec<String> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let ft = e
                    .file_type()
                    .map(|t| {
                        if t.is_dir() {
                            "/"
                        } else if t.is_symlink() {
                            "@"
                        } else {
                            ""
                        }
                    })
                    .unwrap_or("");
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                let size_str = if ft == "/" {
                    String::new()
                } else {
                    format!("{:>8}", human_size(size))
                };
                entries.push(format!("  {}{}  {}", size_str, ft, name));
            }
        }
        entries.sort();
        Ok(format!(
            "{} ({} entries):\n{}",
            dir.display(),
            entries.len(),
            entries.join("\n")
        ))
    }
}

fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    }
}

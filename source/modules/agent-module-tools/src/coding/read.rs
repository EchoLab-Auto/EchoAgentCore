use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{guard_relative_path, optional_u64, resolve_tool_path};
use crate::{Tool, ToolError};

/// read_file 单次返回的最大行数（防 LLM 上下文爆炸）。
const READ_MAX_LINES: usize = 100_000;
/// 整读上限；超过后只允许 `start_line`/`end_line` 流式分段。
const READ_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// 分段扫描的硬上限（避免误扫超大日志/磁盘镜像）。
const READ_MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;

/// 流式读取 `[start_line, end_line]`（1-indexed，inclusive），返回
/// `(总行数, 起始行, 结束行, 带行号的行)`。
///
/// 内存只与返回段大小相关（最多 [`READ_MAX_LINES`] 行），因此 >10MB 的
/// 文件也能分段读，不必退回 bash。`end_line` 未给时读到末尾；超过
/// `start + READ_MAX_LINES - 1` 的部分按上限截断（由调用方提示）。
fn read_file_range(
    path: &std::path::Path,
    start_line: Option<u64>,
    end_line: Option<u64>,
) -> Result<(usize, usize, usize, Vec<String>), ToolError> {
    use std::io::BufRead;

    let start = match start_line {
        Some(0) => {
            return Err(ToolError::InvalidArguments(
                "start_line must be >= 1".into(),
            ))
        }
        Some(value) => value as usize,
        None => 1,
    };
    if let Some(end) = end_line {
        if (end as usize) < start {
            return Err(ToolError::InvalidArguments(format!(
                "end_line ({end}) must be >= start_line ({start})"
            )));
        }
    }
    let end_limit = end_line
        .map(|value| value as usize)
        .unwrap_or(usize::MAX)
        .min(start.saturating_add(READ_MAX_LINES - 1));

    let file =
        std::fs::File::open(path).map_err(|e| ToolError::Execution(format!("read error: {e}")))?;
    let mut total = 0usize;
    let mut lines = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let line = line.map_err(|e| ToolError::Execution(format!("read error: {e}")))?;
        total += 1;
        if total >= start && total <= end_limit {
            lines.push(format!("{:>5} │ {}", total, line));
        }
    }
    if total == 0 {
        if start != 1 {
            return Err(ToolError::Execution(format!(
                "start_line {start} exceeds file length 0"
            )));
        }
    } else if start > total {
        return Err(ToolError::Execution(format!(
            "start_line {start} exceeds file length {total}"
        )));
    }
    Ok((total, start, end_limit.min(total), lines))
}

// ── ReadFileTool ──

pub struct ReadFileTool {
    workspace: PathBuf,
}

impl ReadFileTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }
    fn description(&self) -> &str {
        "Read the contents of a file in the project. Returns the file content with line numbers. Use this to examine source code, config files, or logs."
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
                "start_line": {"type": "integer", "description": "Optional first line to read (1-indexed, inclusive). Omit to start at line 1"},
                "end_line": {"type": "integer", "description": "Optional last line to read (1-indexed, inclusive). Omit to read to the end (capped at 100000 lines)"}
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let path_str = args["path"].as_str().unwrap_or("");
        let start_line = optional_u64(&args, "start_line")?;
        let end_line = optional_u64(&args, "end_line")?;
        let path = resolve_tool_path(&self.workspace, path_str);

        // 相对路径的穿越防护；绝对路径是显式意图（与 write/edit 同一约定）。
        if !path_str.starts_with('/') {
            guard_relative_path(&self.workspace, &path)?;
        }
        let canonical = path
            .canonicalize()
            .map_err(|e| ToolError::Execution(format!("file not found: {e}")))?;

        let size = std::fs::metadata(&canonical)
            .map_err(|e| ToolError::Execution(format!("stat error: {e}")))?
            .len();
        let segmented = start_line.is_some() || end_line.is_some();
        if size > READ_MAX_SCAN_BYTES {
            return Err(ToolError::Execution(format!(
                "文件过大（{} 字节，超过 256MB 扫描上限），请用 search_code 定位或 bash 分段读取",
                size
            )));
        }
        if size > READ_MAX_BYTES && !segmented {
            return Err(ToolError::Execution(format!(
                "文件过大（{} 字节，超过 10MB 整读上限），请改用 start_line/end_line 分段读取或 search_code 定位",
                size
            )));
        }

        let (total_lines, start, end, mut lines) = if segmented {
            // 分段读：流式扫描，不把整个文件读进内存（>10MB 也可用）。
            read_file_range(&canonical, start_line, end_line)?
        } else {
            // 不传分段参数：行为与旧版一致（整读前 100000 行）。
            let content = std::fs::read_to_string(&canonical)
                .map_err(|e| ToolError::Execution(format!("read error: {e}")))?;
            let total = content.lines().count();
            let end = total.min(READ_MAX_LINES);
            let lines = content
                .lines()
                .take(READ_MAX_LINES)
                .enumerate()
                .map(|(index, line)| format!("{:>5} │ {}", index + 1, line))
                .collect();
            (total, 1usize, end, lines)
        };

        // 只有「因单次行数上限而少显示」才算截断；用户显式要求的
        // start_line/end_line 子区间不算。
        let truncated = if segmented {
            end < total_lines && end < end_line.map(|value| value as usize).unwrap_or(usize::MAX)
        } else {
            end < total_lines
        };
        if truncated {
            lines.push(format!(
                "… [内容已截断：共 {} 行，当前显示 {}-{} 行；可用 start_line/end_line 继续分段读取]",
                total_lines, start, end
            ));
        }

        let range = if segmented {
            if end >= start {
                format!(", showing {start}-{end}")
            } else {
                ", showing 0 lines".to_string()
            }
        } else {
            String::new()
        };
        let summary = format!(
            "{} ({}) {} lines{}{}",
            path_str,
            canonical.display(),
            total_lines,
            range,
            if truncated { " (truncated)" } else { "" }
        );
        Ok(format!("{summary}\n{}", lines.join("\n")))
    }
}

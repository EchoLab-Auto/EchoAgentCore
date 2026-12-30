use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{guard_relative_path, resolve_tool_path};
use crate::{Tool, ToolError};

// ── SearchCodeTool ──

pub struct SearchCodeTool {
    workspace: PathBuf,
}

impl SearchCodeTool {
    pub fn new(workspace: PathBuf) -> Self {
        Self { workspace }
    }
}

#[async_trait]
impl Tool for SearchCodeTool {
    fn name(&self) -> &str {
        "search_code"
    }
    fn description(&self) -> &str {
        "Search project source files for a pattern. Default mode is literal, case-insensitive text; set regex=true for a regular expression. Returns matching file paths and line numbers. Skips node_modules/target/.git/dist and files larger than 2MB."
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
                "pattern": {"type": "string", "description": "Literal text (default) or regular expression (regex=true) to search for. Literal search is case-insensitive"},
                "path": {"type": "string", "description": "Directory to search in (default: source/)", "default": "source"},
                "regex": {"type": "boolean", "description": "Treat pattern as a regular expression (default: false = literal). Regex mode is case-sensitive unless the pattern uses (?i)", "default": false}
            },
            "required": ["pattern"]
        })
    }
    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let pattern = args["pattern"].as_str().unwrap_or("");
        if pattern.is_empty() {
            return Err(ToolError::InvalidArguments("pattern required".into()));
        }
        if pattern.chars().count() > 4096 {
            return Err(ToolError::InvalidArguments(
                "pattern too long (max 4096 chars)".into(),
            ));
        }
        let use_regex = match args.get("regex") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "regex must be a boolean".into(),
                ))
            }
        };
        let dir_rel = match args.get("path") {
            None | Some(Value::Null) => "source",
            Some(Value::String(value)) => value.as_str(),
            Some(_) => return Err(ToolError::InvalidArguments("path must be a string".into())),
        };
        let dir = resolve_tool_path(&self.workspace, dir_rel);
        // 同 list_files：相对路径穿越防护（绝对路径按显式意图放行）。
        if !dir_rel.starts_with('/') {
            guard_relative_path(&self.workspace, &dir)?;
        }
        if !dir.exists() {
            return Err(ToolError::Execution(format!(
                "directory not found: {dir_rel}"
            )));
        }
        if !dir.is_dir() {
            return Err(ToolError::Execution(format!("not a directory: {dir_rel}")));
        }

        /// 默认字面量（沿用旧行为的大小写不敏感）；regex=true 才按正则解释。
        enum Matcher {
            Literal(String),
            Regex(regex::Regex),
        }
        impl Matcher {
            fn is_match(&self, line: &str) -> bool {
                match self {
                    Matcher::Literal(needle) => line.to_lowercase().contains(needle),
                    Matcher::Regex(regex) => regex.is_match(line),
                }
            }
        }
        let matcher = if use_regex {
            let regex = regex::RegexBuilder::new(pattern)
                .size_limit(2 * 1024 * 1024)
                .build()
                .map_err(|e| ToolError::InvalidArguments(format!("invalid regex: {e}")))?;
            Matcher::Regex(regex)
        } else {
            Matcher::Literal(pattern.to_lowercase())
        };

        const MAX_RESULTS: usize = 50;
        // 单文件上限 2MB：打包产物/生成代码不扫。
        const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
        // 只搜项目源码/配置类型（旧白名单缺 ts/tsx/js/jsx/vue）。
        const SOURCE_EXTENSIONS: &[&str] = &[
            "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "vue", "svelte", "py", "rb", "go",
            "java", "kt", "kts", "c", "h", "cc", "cpp", "cxx", "hpp", "cs", "php", "swift",
            "scala", "sh", "bash", "zsh", "sql", "html", "htm", "css", "scss", "sass", "less",
            "json", "jsonc", "toml", "yaml", "yml", "xml", "md", "markdown",
        ];
        // 构建产物/依赖目录不扫（`depth() == 0` 是用户显式指定的根，
        // 即使名字叫 target 也照搜——尊重显式 path）。
        fn is_ignored_dir(entry: &walkdir::DirEntry) -> bool {
            entry.depth() > 0
                && entry.file_type().is_dir()
                && matches!(
                    entry.file_name().to_str(),
                    Some(
                        "node_modules"
                            | "target"
                            | ".git"
                            | "dist"
                            | "build"
                            | ".next"
                            | ".venv"
                            | "__pycache__"
                            | "coverage"
                            | "vendor"
                    )
                )
        }

        let mut results: Vec<String> = Vec::new();
        let mut truncated = false;
        let mut skipped_large = 0usize;
        'walk: for entry in walkdir::WalkDir::new(&dir)
            .max_depth(10)
            .into_iter()
            .filter_entry(|entry| !is_ignored_dir(entry))
            .filter_map(|entry| entry.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let is_source = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| SOURCE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
                .unwrap_or(false);
            if !is_source {
                continue;
            }
            // 大文件（打包产物/生成代码）直接跳过；metadata 取不到也跳过。
            if entry
                .metadata()
                .map(|meta| meta.len() > MAX_FILE_BYTES)
                .unwrap_or(true)
            {
                skipped_large += 1;
                continue;
            }
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            for (index, line) in content.lines().enumerate() {
                if !matcher.is_match(line) {
                    continue;
                }
                if results.len() >= MAX_RESULTS {
                    truncated = true;
                    break 'walk;
                }
                let rel = path.strip_prefix(&self.workspace).unwrap_or(path);
                results.push(format!("{}:{}: {}", rel.display(), index + 1, line.trim()));
            }
        }

        if results.is_empty() {
            let mut message = format!("No matches found for '{}' in {}", pattern, dir_rel);
            if skipped_large > 0 {
                message.push_str(&format!("\n（已跳过 {skipped_large} 个超过 2MB 的文件）"));
            }
            Ok(message)
        } else {
            let mut summary = format!("{} matches for '{}'", results.len(), pattern);
            if truncated {
                summary.push_str(&format!(
                    " (结果已截断：仅显示前 {MAX_RESULTS} 条，请缩小 path 或使用更精确的模式)"
                ));
            }
            if skipped_large > 0 {
                summary.push_str(&format!("（跳过 {skipped_large} 个超过 2MB 的文件）"));
            }
            Ok(format!("{summary}:\n{}", results.join("\n")))
        }
    }
}

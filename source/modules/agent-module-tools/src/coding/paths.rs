use std::path::PathBuf;

use crate::ToolError;

/// Canonicalised workspace root for containment checks.
///
/// The workspace may contain symlinks (e.g. `/home/link` → `/real/project`);
/// comparing against the canonical form avoids false denials.
pub(super) fn workspace_root(workspace: &std::path::Path) -> PathBuf {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
}

/// 解析工具 `path` 参数：**绝对路径原样使用**（显式意图），相对路径相对工作区。
///
/// 约定对全部文件工具一致（2026-09-24 起 write/edit 与 read 对齐）：多仓库
/// 工作流里 agent 的工作区只覆盖一个仓库，显式绝对路径允许工作区外的读写
/// （如 agent 工作在 Core 仓库、同时要改 Panel 仓库）；相对路径必须落在
/// 工作区内——穿越防护见 [`guard_relative_path`]。
pub(crate) fn resolve_tool_path(workspace: &std::path::Path, raw: &str) -> PathBuf {
    if raw.starts_with('/') {
        PathBuf::from(raw)
    } else {
        workspace.join(raw)
    }
}

/// 相对路径的穿越防护：路径（或最近的已存在祖先）canonicalize 后必须落在
/// 工作区内，否则拒绝。**绝对路径不调用本函数**（显式意图，见
/// [`resolve_tool_path`]）。
///
/// 在创建目录**之前**调用：`../..` 逃逸不会在区外留下空目录；同时覆盖
/// 「既有符号链接指向区外」与「悬空符号链接」两种情况。
///
/// 关键点：`Path::exists()` / `canonicalize()` 都会把悬空链接当成
/// 「不存在」，旧实现因此回退到父目录（父目录在工作区内）而放行，随后
/// `fs::write` 跟随链接把内容写到区外。这里改用 `symlink_metadata` 判断
/// 节点本身是否存在：悬空链接一律拒绝（目标不可解析，无法证明落在工作区）。
pub(crate) fn guard_relative_path(
    workspace: &std::path::Path,
    path: &std::path::Path,
) -> Result<(), ToolError> {
    let root = workspace_root(workspace);

    // 1) 目标自身（symlink_metadata 不跟随链接，能区分不存在与悬空链接）。
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            canonical_guard_target(&root, path, meta.file_type().is_symlink())?;
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(ToolError::Execution(format!("cannot stat path: {e}"))),
    }

    // 2) 目标尚不存在：最近的已存在祖先必须落在工作区内。逐级用
    //    symlink_metadata 探测——父目录若是悬空链接，`exists()` 会说
    //    false，于是旧实现会一路回到工作区根而误放行。
    let mut probe = path.parent();
    while let Some(candidate) = probe {
        match std::fs::symlink_metadata(candidate) {
            Ok(meta) => {
                canonical_guard_target(&root, candidate, meta.file_type().is_symlink())?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => probe = candidate.parent(),
            Err(e) => return Err(ToolError::Execution(format!("cannot stat path: {e}"))),
        }
    }
    Err(ToolError::Execution("cannot resolve path".into()))
}

/// 解析 `path` 的 canonical 形式并判定工作区归属。
///
/// `is_symlink` 来自 `symlink_metadata`：只有节点本身是链接时，
/// `canonicalize` 的 NotFound 才意味着「悬空链接」而不是「路径不存在」。
fn canonical_guard_target(
    root: &std::path::Path,
    path: &std::path::Path,
    is_symlink: bool,
) -> Result<PathBuf, ToolError> {
    match path.canonicalize() {
        Ok(canonical) if canonical.starts_with(root) => Ok(canonical),
        Ok(_) => Err(ToolError::Execution(
            "access denied: path outside workspace".into(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && is_symlink => {
            Err(ToolError::Execution(format!(
                "access denied: dangling symlink in relative path ({} has no resolvable target)",
                path.display()
            )))
        }
        Err(e) => Err(ToolError::Execution(format!("cannot resolve path: {e}"))),
    }
}

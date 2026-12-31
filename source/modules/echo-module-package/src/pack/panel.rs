//! 面板扩展：构建只接受项目内固定位置；打包和部署共用一份遍历、路径及摘要规则。

use std::collections::BTreeSet;
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;

use fabric_package::store::sha256_file;

use crate::manifest::{
    is_sha256_hex, validate_relative_path, PackageManifest, PackagePanelUi, PanelDigests,
};

// Fabric v0.22 的 tree::Limits 是私有的。UI 预扫描需要在哈希及构造附件列表前
// 限制开销；整包（含目录、清单和二进制）仍由 Fabric 独立限制。
const MAX_ENTRIES: usize = 4096;
const MAX_FILE: u64 = 256 * 1024 * 1024;
const MAX_TOTAL: u64 = 512 * 1024 * 1024;

fn metadata(path: &Path) -> Result<Option<Metadata>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("检查 {} 失败：{e}", path.display())),
    };
    if !meta.is_dir() && !meta.is_file() {
        return Err(format!("不允许链接或特殊文件：{}", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.is_file() && meta.nlink() != 1 {
            return Err(format!("不允许硬链接：{}", path.display()));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(format!("不允许重解析点：{}", path.display()));
        }
    }
    Ok(Some(meta))
}

pub(super) fn regular_file_exists(path: &Path) -> Result<bool, String> {
    match metadata(path)? {
        Some(meta) if !meta.is_file() => Err(format!("{} 不是普通文件", path.display())),
        result => Ok(result.is_some()),
    }
}

pub(super) fn require_dir(path: &Path) -> Result<(), String> {
    if metadata(path)?.is_some_and(|meta| meta.is_dir()) {
        Ok(())
    } else {
        Err(format!("缺少普通目录：{}", path.display()))
    }
}

/// 不随意上溯查找 npm 项目，也不使用 manifest.bundle 作构建工作目录。
pub(super) fn prepare(
    crate_dir: &Path,
    workspace: &Path,
    declared: Option<PackagePanelUi>,
    build: bool,
) -> Result<Option<(PackagePanelUi, PathBuf)>, String> {
    let local = crate_dir.join("panel-ui");
    let root = workspace.join("panel-ui");
    let panel = if metadata(&local)?.is_some() {
        local
    } else if crate_dir != workspace && metadata(&root)?.is_some() {
        root
    } else if declared.is_some() {
        return Err("声明了 panel_ui，但缺少 panel-ui/dist/index.js，请先构建前端".into());
    } else {
        return Ok(None);
    };
    require_dir(&panel)?;
    let ui = declared.unwrap_or_else(|| PackagePanelUi {
        bundle: "panel-ui/index.js".into(),
        sdk_version: "1".into(),
    });
    ui.asset_dir()?;
    let dist = panel.join("dist");
    let has_package = regular_file_exists(&panel.join("package.json"))?;
    if build && has_package {
        build_frontend(&panel, run_npm)?;
    }
    require_dir(&panel)?;
    require_dir(&dist).map_err(|e| format!("{e}；需要前端产物 panel-ui/dist/index.js"))?;
    Ok(Some((ui, dist)))
}

pub(super) fn build_frontend(
    panel: &Path,
    mut npm: impl FnMut(&Path, &[&str]) -> Result<(), String>,
) -> Result<(), String> {
    let lock = regular_file_exists(&panel.join("package-lock.json"))?;
    let shrinkwrap = regular_file_exists(&panel.join("npm-shrinkwrap.json"))?;
    if !lock && !shrinkwrap {
        return Err("panel-ui 缺少 package-lock.json 或 npm-shrinkwrap.json，无法执行 npm ci；请在受信环境补齐依赖锁文件".into());
    }
    regular_file_exists(&panel.join(".npmrc"))?;
    for name in ["dist", "node_modules"] {
        let dir = panel.join(name);
        if metadata(&dir)?.is_some() {
            require_dir(&dir)?;
        }
    }
    npm(
        panel,
        &[
            "ci",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--include=dev",
        ],
    )?;
    // npm run 显式执行 build；--ignore-scripts 关闭附带的 pre/post 生命周期脚本。
    npm(panel, &["run", "build", "--ignore-scripts"])
}

fn run_npm(panel: &Path, args: &[&str]) -> Result<(), String> {
    let command = format!("npm {}", args.join(" "));
    let output = Command::new("npm")
        .current_dir(panel)
        .args(args)
        .arg("--prefix")
        .arg(panel)
        .arg("--workspaces=false")
        .output()
        .map_err(|e| format!("无法执行 {command}，请在受信构建环境安装 Node.js 和 npm：{e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail = stderr.lines().rev().take(20).collect::<Vec<_>>();
        return Err(format!(
            "panel-ui: {command} 失败（{}），请检查前端依赖和 build 脚本：\n{}",
            output.status,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    Ok(())
}

fn non_runtime(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    if lower
        .split('/')
        .any(|part| part.starts_with('.') || part == "node_modules")
    {
        return true;
    }
    let name = lower.rsplit('/').next().unwrap_or_default();
    matches!(
        name,
        "package.json" | "package-lock.json" | "npm-shrinkwrap.json" | "thumbs.db"
    ) || [
        ".map",
        ".map.gz",
        ".map.br",
        ".ts",
        ".tsx",
        ".mts",
        ".cts",
        ".jsx",
        ".vue",
        ".tsbuildinfo",
        ".log",
        ".tmp",
        ".bak",
        "~",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

fn validate_asset_path(dir: &str, rel: &str) -> Result<(), String> {
    validate_relative_path(&format!("{dir}/{rel}"), "面板资源路径")?;
    if rel.contains(['%', '#']) {
        return Err(format!("面板资源路径含 URL 转义或片段：{rel}"));
    }
    Ok(())
}

/// dist 只在打包时过滤调试文件；成包后不能忽略任何额外文件。即使在过滤
/// 目录中也检查类型、路径与条目数，不因 .map 等后缀放过链接。
fn scan(root: &Path, dir: &str, packing: bool) -> Result<PanelDigests, String> {
    require_dir(root)?;
    let mut files = PanelDigests::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![String::new()];
    let mut total = 0;
    while let Some(prefix) = pending.pop() {
        let path = root.join(&prefix);
        let children =
            fs::read_dir(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
        for child in children {
            let child = child.map_err(|e| e.to_string())?;
            let name = child
                .file_name()
                .into_string()
                .map_err(|_| "面板资源路径不是 UTF-8")?;
            let rel = format!("{prefix}{name}");
            validate_asset_path(dir, &rel)?;
            if !seen.insert(rel.to_ascii_lowercase()) {
                return Err(format!("面板资源路径冲突：{rel}"));
            }
            if seen.len() > MAX_ENTRIES {
                return Err("面板资源条目数超过上限".into());
            }
            let meta = metadata(&child.path())?.ok_or_else(|| format!("面板资源消失：{rel}"))?;
            if meta.is_dir() {
                pending.push(format!("{rel}/"));
                continue;
            }
            if non_runtime(&rel) {
                if packing {
                    continue;
                }
                return Err(format!("面板资源目录中有非运行文件：{rel}"));
            }
            if meta.len() > MAX_FILE || meta.len() > MAX_TOTAL - total {
                return Err(format!("面板资源大小超过上限：{rel}"));
            }
            total += meta.len();
            if rel == "index.js" && meta.len() == 0 {
                return Err("面板入口 index.js 为空".into());
            }
            files.insert(rel, sha256_file(&child.path())?);
        }
    }
    if !files.contains_key("index.js") {
        return Err(format!(
            "{} 缺少面板入口 index.js，请先构建前端",
            root.display()
        ));
    }
    Ok(files)
}

pub(super) fn collect_dist(dist: &Path, dir: &str) -> Result<PanelDigests, String> {
    require_dir(dist.parent().ok_or("缺少 panel-ui 目录")?)?;
    scan(dist, dir, true)
}

/// 使用原始清单的摘要表，不能从丢失扩展字段的公开结构体重新序列化。
pub(crate) fn check_panel(
    package_dir: &Path,
    manifest: &PackageManifest,
    digests: Option<&PanelDigests>,
) -> Result<Vec<PathBuf>, String> {
    let Some(ui) = &manifest.panel_ui else {
        if digests.is_some() || metadata(&package_dir.join("panel-ui"))?.is_some() {
            return Err("包内有面板资源但未声明 [panel_ui]".into());
        }
        return Ok(Vec::new());
    };
    let dir = ui.asset_dir()?;
    let mut root = package_dir.to_owned();
    for segment in dir.split('/') {
        root.push(segment);
        require_dir(&root)?;
    }
    // 即使只有 index.js 也不能在清单被删时降级成“不验证”的旧包。
    let listed = digests
        .ok_or("面板包缺少 [panel_assets] 完整性清单，请用新版 echo-module-pack 重新打包")?;
    if !listed.contains_key("index.js") || listed.len() > MAX_ENTRIES {
        return Err("[panel_assets] 缺少 index.js 或条目数超过上限".into());
    }
    for (rel, digest) in listed {
        validate_asset_path(dir, rel)?;
        if !is_sha256_hex(digest) {
            return Err(format!("面板资源 {rel} 的 sha256 格式无效"));
        }
    }
    let actual = scan(&root, dir, false)?;
    for (rel, digest) in &actual {
        let expected = listed
            .get(rel)
            .ok_or_else(|| format!("面板资源未列入 [panel_assets]：{rel}"))?;
        if digest != expected {
            return Err(format!("面板资源 sha256 不匹配：{rel}"));
        }
    }
    if let Some(missing) = listed.keys().find(|rel| !actual.contains_key(*rel)) {
        return Err(format!("面板资源缺失：{missing}"));
    }
    Ok(actual.into_keys().map(PathBuf::from).collect())
}

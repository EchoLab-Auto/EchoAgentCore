//! 把模块源码 crate 打成可分发的包：构建 → 组装包目录 → 打 tar.gz。
//!
//! ## 输入与输出
//!
//! 输入是一个**模块 crate 目录**（含 `module.toml` 与 `Cargo.toml`）：外部仓
//! 一般是 `<repo>/crates/<crate>/`。输出是 `<out>/<id>-<version>-<os>-<arch>/`
//! 包目录与同名 `.tar.gz`。
//!
//! ## 版本 / 二进制名从哪来
//!
//! 版本取自 crate 的 `Cargo.toml`（支持 `version.workspace = true`，此时读
//! workspace 根的同名配置）——模块进程握手时报的 `CARGO_PKG_VERSION` 也是它，
//! 两边必须同一个值，否则面板上"包版本"与"运行版本"对不上。
//!
//! ## 面板 UI 扩展
//!
//! 有 `panel-ui/package.json` 时，`build` 同时控制前端构建。打包时递归收集
//! `panel-ui/dist` 内的运行文件（含动态分块），把所有摘要写入 `[panel_assets]`。

use std::path::{Path, PathBuf};
use std::process::Command;

use fabric_package::manifest::{read_manifest, validate_segment};
use fabric_package::pack::{pack_files_with, PackInput};

use crate::manifest::{validate_module_id, validate_platform, validate_version, PackageManifest};

mod panel;
pub(crate) use panel::check_panel;

/// 校验包内面板资源，返回按路径排序、相对 `bundle` 父目录的所有文件（含 `index.js`）。
///
/// `bundle` 必须与包声明完全相同，并位于独立子目录。仅部署返回的文件，
/// 不要递归复制包目录。请从已发布的不可变代次读取，避免校验后被替换。
pub fn validate_panel_assets(package_dir: &Path, bundle: &str) -> Result<Vec<PathBuf>, String> {
    panel::require_dir(package_dir)?;
    let text = read_manifest(&package_dir.join("module.toml"))?;
    let (manifest, digests) = PackageManifest::parse_with_assets(&text)?;
    manifest.validate_package()?;
    if manifest.panel_ui.as_ref().map(|ui| ui.bundle.as_str()) != Some(bundle) {
        return Err("面板入口与 module.toml 的 panel_ui.bundle 不一致".into());
    }
    check_panel(package_dir, &manifest, digests.as_ref())
}

/// 打包选项。
#[derive(Debug, Clone)]
pub struct PackOptions {
    /// 模块 crate 目录（含 `module.toml` 的目录）。
    pub crate_dir: PathBuf,
    /// 输出目录（包目录与 `.tar.gz` 写在这里）。
    pub out_dir: PathBuf,
    /// 目标操作系统（`linux` / `macos` / …）。
    pub os: String,
    /// 目标架构（`x86_64` / `aarch64` / …）。
    pub arch: String,
    /// 是否构建 Rust 和前端。启用时必须由上层提供受信、受限的构建环境。
    pub build: bool,
}

/// 打包结果。
#[derive(Debug, Clone)]
pub struct PackOutput {
    /// 写进包里的包清单。
    pub manifest: PackageManifest,
    /// 包目录（`<out>/<id>-<version>-<platform>/`）。
    pub package_dir: PathBuf,
    /// tar.gz 路径。
    pub archive_path: PathBuf,
}

/// 打一个模块包。
pub fn pack_crate(options: &PackOptions) -> Result<PackOutput, String> {
    let crate_dir = options
        .crate_dir
        .canonicalize()
        .map_err(|e| format!("定位 {} 失败：{e}", options.crate_dir.display()))?;
    let crate_dir = crate_dir.as_path();
    let module_toml = crate_dir.join("module.toml");
    if !module_toml.is_file() {
        return Err(format!(
            "{} 里没有 module.toml——请指向模块 crate 目录（含 module.toml 的那一层）",
            crate_dir.display()
        ));
    }
    let mut manifest = PackageManifest::load(&module_toml)?;
    validate_module_id(&manifest.id)?;
    if manifest.name.trim().is_empty() {
        return Err(format!("{} 缺少 name", module_toml.display()));
    }

    let crate_manifest_path = crate_dir.join("Cargo.toml");
    if !panel::regular_file_exists(&crate_manifest_path)? {
        return Err(format!("缺少 {}", crate_manifest_path.display()));
    }
    let crate_manifest = read_cargo_toml(&crate_manifest_path)?;
    let package = crate_manifest
        .get("package")
        .and_then(|value| value.as_table())
        .ok_or_else(|| format!("{} 没有 [package]", crate_manifest_path.display()))?;
    let package_name = package
        .get("name")
        .and_then(|value| value.as_str())
        .ok_or_else(|| format!("{} 的 [package] 缺 name", crate_manifest_path.display()))?
        .to_string();
    let workspace_root = find_workspace_root(crate_dir)?;
    let version = resolve_version(package, &workspace_root)?;
    let bin_name = bin_name_of(&crate_manifest, &package_name);
    validate_platform(&options.os, &options.arch)?;
    validate_version(&version)?;
    validate_segment(&package_name, "package.name")?;
    validate_segment(&bin_name, "bin.name")?;

    // build=true 仅由受信构建入口使用；这里不切换用户，也不在安装时执行脚本。
    let panel = panel::prepare(
        crate_dir,
        &workspace_root,
        manifest.panel_ui.take(),
        options.build,
    )?;
    if options.build {
        cargo_build_release(&workspace_root, &package_name)?;
    }
    let built_bin = release_bin_path(&workspace_root, &bin_name);
    if !built_bin.is_file() {
        return Err(format!(
            "找不到构建产物：{}（先构建，或检查 [[bin]] 名称）",
            built_bin.display()
        ));
    }

    let (panel_ui, files, digests) = match panel {
        Some((ui, dist)) => {
            let dir = ui.asset_dir()?;
            let digests = panel::collect_dist(&dist, dir)?;
            let files = digests
                .keys()
                .map(|rel| (dist.join(rel), format!("{dir}/{rel}")))
                .collect::<Vec<_>>();
            (Some(ui), files, Some(digests))
        }
        None => (None, Vec::new(), None),
    };
    let assets: Vec<_> = files
        .iter()
        .map(|(src, dst)| (src.as_path(), dst.as_str()))
        .collect();
    manifest.version = version;
    let output = pack_files_with(
        PackInput {
            manifest: manifest.into_common(),
            binary: &built_bin,
            os: &options.os,
            arch: &options.arch,
            assets: &assets,
        },
        &options.out_dir,
        |common| {
            let package = PackageManifest::with_panel(common.clone(), panel_ui.clone());
            package.validate_package()?;
            package.into_toml_with_assets(digests)
        },
    )?;
    // Fabric 在临时目录中复制附件。不能把源文件在计算摘要与复制之间变化的包报为成功。
    if let Some(ui) = &panel_ui {
        validate_panel_assets(&output.package_dir, &ui.bundle)?;
    }
    Ok(PackOutput {
        manifest: PackageManifest::with_panel(output.manifest, panel_ui),
        package_dir: output.package_dir,
        archive_path: output.archive_path,
    })
}

fn read_cargo_toml(path: &Path) -> Result<toml::Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
    toml::from_str::<toml::Value>(&text)
        .map_err(|error| format!("解析 {} 失败：{error}", path.display()))
}

/// 只认当前 crate 或本仓的 Cargo workspace，不跨过 .git 边界查找构建脚本。
fn find_workspace_root(crate_dir: &Path) -> Result<PathBuf, String> {
    for dir in crate_dir.ancestors() {
        let cargo = dir.join("Cargo.toml");
        if panel::regular_file_exists(&cargo)?
            && read_cargo_toml(&cargo)?.get("workspace").is_some()
        {
            return Ok(dir.to_path_buf());
        }
        if dir.join(".git").try_exists().map_err(|e| e.to_string())? {
            break;
        }
    }
    Ok(crate_dir.to_path_buf())
}

fn resolve_version(
    package: &toml::map::Map<String, toml::Value>,
    workspace_root: &Path,
) -> Result<String, String> {
    match package.get("version") {
        Some(toml::Value::String(version)) => Ok(version.clone()),
        Some(toml::Value::Table(table))
            if table.get("workspace").and_then(|v| v.as_bool()) == Some(true) =>
        {
            let workspace_manifest = read_cargo_toml(&workspace_root.join("Cargo.toml"))?;
            workspace_manifest
                .get("workspace")
                .and_then(|value| value.get("package"))
                .and_then(|value| value.get("version"))
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    format!(
                        "{} 的 [workspace.package] 缺 version",
                        workspace_root.join("Cargo.toml").display()
                    )
                })
        }
        _ => Err("Cargo.toml 的 [package] 缺 version".to_string()),
    }
}

/// 二进制名：优先取 `[[bin]]` 里与包同名的那个，其次第一个 `[[bin]]`，
/// 都没有就是包名（Cargo 的缺省 `src/main.rs` 行为）。
fn bin_name_of(manifest: &toml::Value, package_name: &str) -> String {
    if let Some(bins) = manifest.get("bin").and_then(|value| value.as_array()) {
        if bins
            .iter()
            .any(|bin| bin.get("name").and_then(|name| name.as_str()) == Some(package_name))
        {
            return package_name.to_string();
        }
        if let Some(name) = bins
            .first()
            .and_then(|bin| bin.get("name"))
            .and_then(|name| name.as_str())
        {
            return name.to_string();
        }
    }
    package_name.to_string()
}

/// cargo 的 target 目录：尊重 `CARGO_TARGET_DIR`，缺省 `<workspace>/target`。
fn target_dir(workspace_root: &Path) -> PathBuf {
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => {
            let dir = PathBuf::from(dir);
            if dir.is_absolute() {
                dir
            } else {
                workspace_root.join(dir)
            }
        }
        _ => workspace_root.join("target"),
    }
}

fn release_bin_path(workspace_root: &Path, bin_name: &str) -> PathBuf {
    target_dir(workspace_root).join("release").join(bin_name)
}

fn cargo_build_release(workspace_root: &Path, package: &str) -> Result<(), String> {
    let manifest_path = workspace_root.join("Cargo.toml");
    let output = Command::new("cargo")
        .current_dir(workspace_root)
        .arg("build")
        .arg("--release")
        .arg("-p")
        .arg(package)
        .arg("--manifest-path")
        .arg(&manifest_path)
        .output()
        .map_err(|error| format!("无法启动 cargo：{error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<&str> = stderr.lines().rev().take(25).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Err(format!(
        "cargo build --release -p {package} 失败（{}）：\n{}",
        output.status,
        tail.join("\n")
    ))
}

#[cfg(test)]
mod tests;

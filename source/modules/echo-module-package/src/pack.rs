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
//! 模块仓的 `panel-ui/dist/index.js` 存在时打进包的 `panel-ui/index.js`。
//! 这里**不跑 npm build**（那需要 Node 工具链且耗时不可控）；打包工具只负责
//! 搬运已构建好的产物，构建是模块仓自己的事。

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::archive::create_tar_gz;
use crate::manifest::{
    validate_module_id, PackageManifest, PackagePanelUi, PackageTarget, PACKAGE_SCHEMA,
};
use crate::store::sha256_file;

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
    /// 是否运行 `cargo build --release`（`false` 用于已有产物时跳过构建）。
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
    let crate_dir = &options.crate_dir;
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
    let workspace_root = find_workspace_root(crate_dir);
    let version = resolve_version(package, &workspace_root)?;
    let bin_name = bin_name_of(&crate_manifest, &package_name);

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

    let platform = format!("{}-{}", options.os, options.arch);
    let dir_name = format!("{}-{}-{}", manifest.id, version, platform);
    std::fs::create_dir_all(&options.out_dir)
        .map_err(|error| format!("创建 {} 失败：{error}", options.out_dir.display()))?;
    let package_dir = options.out_dir.join(&dir_name);
    if package_dir.exists() {
        std::fs::remove_dir_all(&package_dir)
            .map_err(|error| format!("清理旧包目录 {} 失败：{error}", package_dir.display()))?;
    }

    let bin_rel = format!("bin/{platform}/{bin_name}");
    let bin_dst = package_dir.join(&bin_rel);
    if let Some(parent) = bin_dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
    }
    std::fs::copy(&built_bin, &bin_dst)
        .map_err(|error| format!("拷贝 {} 失败：{error}", built_bin.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&bin_dst, std::fs::Permissions::from_mode(0o755));
    }
    let sha256 = sha256_file(&bin_dst)?;

    let panel_ui = match find_panel_ui_dist(crate_dir) {
        Some(dist) => {
            let bundle_dst = package_dir.join("panel-ui").join("index.js");
            if let Some(parent) = bundle_dst.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
            }
            std::fs::copy(&dist, &bundle_dst)
                .map_err(|error| format!("拷贝 {} 失败：{error}", dist.display()))?;
            Some(PackagePanelUi {
                bundle: "panel-ui/index.js".to_string(),
                sdk_version: "1".to_string(),
            })
        }
        None => None,
    };

    manifest.schema = PACKAGE_SCHEMA;
    manifest.version = version;
    manifest.targets = vec![PackageTarget {
        os: options.os.clone(),
        arch: options.arch.clone(),
        entry: bin_rel,
        sha256,
    }];
    manifest.panel_ui = panel_ui;
    manifest.validate_package()?;
    std::fs::write(package_dir.join("module.toml"), manifest.to_toml()?)
        .map_err(|error| format!("写包清单失败：{error}"))?;

    let archive_path = options.out_dir.join(format!("{dir_name}.tar.gz"));
    create_tar_gz(&package_dir, &dir_name, &archive_path)?;

    Ok(PackOutput {
        manifest,
        package_dir,
        archive_path,
    })
}

fn read_cargo_toml(path: &Path) -> Result<toml::Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
    toml::from_str::<toml::Value>(&text)
        .map_err(|error| format!("解析 {} 失败：{error}", path.display()))
}

/// 从 crate 目录向上找带 `[workspace]` 的 Cargo.toml；找不到则 crate 自己就是根。
fn find_workspace_root(crate_dir: &Path) -> PathBuf {
    let mut current = Some(crate_dir);
    while let Some(dir) = current {
        let cargo = dir.join("Cargo.toml");
        if cargo.is_file() {
            if let Ok(value) = read_cargo_toml(&cargo) {
                if value.get("workspace").is_some() {
                    return dir.to_path_buf();
                }
            }
        }
        current = dir.parent();
    }
    crate_dir.to_path_buf()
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

/// 找已构建的 Panel UI 扩展产物 `<repo>/panel-ui/dist/index.js`。
fn find_panel_ui_dist(crate_dir: &Path) -> Option<PathBuf> {
    let mut current = Some(crate_dir);
    for _ in 0..4 {
        let dir = current?;
        let candidate = dir.join("panel-ui").join("dist").join("index.js");
        if candidate.is_file() {
            return Some(candidate);
        }
        current = dir.parent();
    }
    None
}

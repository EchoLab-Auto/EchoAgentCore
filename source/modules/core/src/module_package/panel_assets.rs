//! 前端发布只操作带有本安装器收据的目录。完整暂存后切换，不能用单个入口覆盖整套资源。
use super::{unique_suffix, InstallRecord};
use echo_module_package::{
    manifest::validate_module_id, pack::validate_panel_assets, store::sha256_file,
};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

const OWNER: &str = ".echo-module-assets.json";

fn expand(value: &str) -> Option<PathBuf> {
    if value.trim().is_empty() {
        return None;
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return Some(PathBuf::from(std::env::var_os("HOME")?).join(rest));
    }
    Some(value.into())
}

fn discover_static() -> Option<PathBuf> {
    let mut choices = Vec::new();
    if let Some(path) = std::env::var_os("ECHO_PANEL_STATIC_DIR").filter(|v| !v.is_empty()) {
        choices.push(path.into());
    }
    if let Some(bin) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
    {
        choices.push(bin.join("web"));
        choices.push(bin.join("panel-web"));
        if let Some(prefix) = bin.parent() {
            choices.push(prefix.join("libexec/echo-agent-panel/web"));
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        choices.push(home.join(".local/libexec/echo-agent-panel/web"));
        let cfg = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        choices.push(cfg.join("echo-agent-panel/web"));
    }
    choices.into_iter().find(|p| p.join("index.html").is_file())
}

pub(super) fn extensions_dir(config_path: &Path) -> Option<PathBuf> {
    if let Ok(v) = std::env::var("ECHO_PANEL_EXTENSIONS_DIR") {
        if let Some(path) = expand(&v) {
            return Some(path);
        }
    }
    let tree = echo_module_loader::load(&config_path.with_file_name("modules.toml")).ok()?;
    let panel = tree
        .entries
        .iter()
        .find(|e| e.id == "echo-agent.panel.web" && e.enabled)?;
    let configured = |key: &str| {
        panel
            .config
            .get(key)
            .and_then(|v| v.as_str())
            .and_then(expand)
    };
    if let Some(dir) = configured("extensions_dir") {
        return Some(dir);
    }
    let server = if let Some(path) = configured("config_file") {
        let cfg = toml::from_str::<toml::Value>(&fs::read_to_string(path).ok()?).ok()?;
        cfg.get("server").cloned()
    } else {
        None
    };
    let from_server = |key: &str| server.as_ref()?.get(key)?.as_str().and_then(expand);
    if let Some(dir) = from_server("extensions_dir") {
        return Some(dir);
    }
    let web = configured("static_dir")
        .or_else(|| from_server("static_dir"))
        .or_else(discover_static)?;
    Some(web.parent()?.join("panel-extensions"))
}

fn io_error(e: io::Error) -> String {
    format!("面板资源发布：{e}")
}

// 只接受宿主在成功发布时生成的目录及其完整文件集，不递归删除用户后来追加的资源。
fn fingerprint(root: &Path) -> Result<BTreeMap<PathBuf, String>, String> {
    let mut dirs = vec![root.to_owned()];
    let mut files = BTreeMap::new();
    while let Some(dir) = dirs.pop() {
        for child in fs::read_dir(dir).map_err(io_error)? {
            let child = child.map_err(io_error)?;
            let ty = child.file_type().map_err(io_error)?;
            let path = child.path();
            if ty.is_dir() {
                dirs.push(path);
                continue;
            }
            if !ty.is_file() {
                return Err("面板目录含链接或特殊文件".into());
            }
            let rel = path.strip_prefix(root).map_err(|e| e.to_string())?;
            if rel != Path::new(OWNER) {
                files.insert(rel.into(), sha256_file(&path)?);
            }
        }
    }
    Ok(files)
}

fn managed(root: &Path, id: &str) -> Result<bool, String> {
    validate_module_id(id)?;
    if root.is_symlink() {
        return Err("面板扩展根目录为链接".into());
    }
    let dest = root.join(id);
    if !dest.try_exists().map_err(io_error)? && !dest.is_symlink() {
        return Ok(false);
    }
    let owner = dest.join(OWNER);
    if dest.is_symlink() || !dest.is_dir() || owner.is_symlink() || !owner.is_file() {
        return Err(format!("{id} 已有非托管面板目录，拒绝覆盖或移除"));
    }
    let (saved_id, files): (String, BTreeMap<PathBuf, String>) =
        serde_json::from_slice(&fs::read(owner).map_err(io_error)?)
            .map_err(|e| format!("无效的面板部署记录：{e}"))?;
    if saved_id != id || !files.contains_key(Path::new("index.js")) || fingerprint(&dest)? != files
    {
        return Err(format!("{id} 的面板资源与部署记录不符，拒绝变更"));
    }
    Ok(true)
}

pub(super) fn preflight(config: &Path, id: &str) -> Result<PathBuf, String> {
    let root = extensions_dir(config)
        .ok_or("未找到面板扩展目录，请检查面板配置或指定 ECHO_PANEL_EXTENSIONS_DIR")?;
    managed(&root, id)?;
    Ok(root)
}

pub(super) fn install(config: &Path, package: &Path, record: &InstallRecord) -> Result<(), String> {
    let Some(bundle) = record.panel_ui.as_deref() else {
        return Ok(());
    };
    let root = preflight(config, &record.id)?;
    publish(&root, package, &record.id, bundle)
}

fn publish(root: &Path, package: &Path, id: &str, bundle: &str) -> Result<(), String> {
    validate_module_id(id)?;
    let files = validate_panel_assets(package, bundle)?;
    let entry = package.join(bundle);
    let source = entry.parent().ok_or("缺少面板资源目录")?;
    if root.is_symlink() {
        return Err("面板扩展根目录为链接".into());
    }
    fs::create_dir_all(root).map_err(io_error)?;
    let stage = root.join(format!(
        ".install-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir(&stage).map_err(io_error)?;
    let new = stage.join("new");
    let old = stage.join("old");
    let dest = root.join(id);
    let result = (|| {
        let mut digests = BTreeMap::new();
        for rel in files {
            let src = source.join(&rel);
            let dst = new.join(&rel);
            fs::create_dir_all(dst.parent().ok_or("无效的面板路径")?).map_err(io_error)?;
            fs::copy(&src, &dst).map_err(io_error)?;
            digests.insert(rel, sha256_file(&src)?);
        }
        if fingerprint(&new)? != digests {
            return Err("面板资源暂存校验失败".into());
        }
        validate_panel_assets(package, bundle)?;
        fs::write(
            new.join(OWNER),
            serde_json::to_vec(&(id, digests)).map_err(|e| e.to_string())?,
        )
        .map_err(io_error)?;
        let replace = managed(root, id)?;
        if replace {
            fs::rename(&dest, &old).map_err(io_error)?;
        }
        if let Err(e) = fs::rename(&new, &dest) {
            if replace {
                fs::rename(&old, &dest).map_err(|undo| {
                    format!("切换失败：{e}，旧界面保留在 {}：{undo}", old.display())
                })?;
            }
            return Err(io_error(e));
        }
        Ok(())
    })();
    if result.is_ok() || !old.try_exists().unwrap_or(true) {
        fs::remove_dir_all(&stage).map_err(io_error)?;
    }
    result
}

pub(super) fn uninstall(config: &Path, record: &InstallRecord) -> Result<(), String> {
    if record.panel_ui.is_none() {
        return Ok(());
    }
    let root = preflight(config, &record.id)?;
    if managed(&root, &record.id)? {
        fs::remove_dir_all(root.join(&record.id)).map_err(io_error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module_package::tests::{make_package, temp_root};
    const ID: &str = "demo.ui";
    const BUNDLE: &str = "panel-ui/index.js";

    fn package(root: &Path, rev: &str) -> PathBuf {
        let pkg = make_package(root, ID, "1.0.0");
        let ui = pkg.join("panel-ui");
        fs::create_dir_all(ui.join("assets")).unwrap();
        let chunk = format!("assets/{rev}.js");
        fs::write(ui.join("index.js"), format!("import('./{chunk}')")).unwrap();
        fs::write(ui.join(&chunk), format!("export default '{rev}'")).unwrap();
        let path = pkg.join("module.toml");
        let mut manifest = fs::read_to_string(&path).unwrap();
        manifest.push_str(&format!(
            "\n[panel_ui]\nbundle = '{BUNDLE}'\nsdk_version = '1'\n[panel_assets]\n"
        ));
        for file in ["index.js", chunk.as_str()] {
            let hash = sha256_file(&ui.join(file)).unwrap();
            manifest.push_str(&format!("'{file}' = '{hash}'\n"));
        }
        fs::write(path, manifest).unwrap();
        pkg
    }

    #[test]
    fn upgrade_publishes_all_chunks_and_preserves_live_tree_on_failure() {
        let root = temp_root("ui-upgrade");
        let extensions = root.join("extensions");
        let live = extensions.join(ID);
        let old = package(&root.join("old"), "v1");
        let new = package(&root.join("new"), "v2");
        publish(&extensions, &old, ID, BUNDLE).unwrap();
        assert!(live.join("assets/v1.js").is_file());
        publish(&extensions, &new, ID, BUNDLE).unwrap();
        assert!(!live.join("assets/v1.js").exists());
        assert_eq!(
            fs::read_to_string(live.join("assets/v2.js")).unwrap(),
            "export default 'v2'"
        );
        let before = fingerprint(&live).unwrap();
        fs::remove_file(old.join("panel-ui/assets/v1.js")).unwrap();
        assert!(publish(&extensions, &old, ID, BUNDLE).is_err());
        assert_eq!(fingerprint(&live).unwrap(), before);
        fs::write(live.join("custom.js"), "local").unwrap();
        assert!(publish(&extensions, &new, ID, BUNDLE).is_err());
        assert_eq!(fs::read_to_string(live.join("custom.js")).unwrap(), "local");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unowned_ui_is_never_replaced() {
        let root = temp_root("ui-manual");
        let extensions = root.join("extensions");
        let live = extensions.join(ID);
        fs::create_dir_all(&live).unwrap();
        fs::write(live.join("index.js"), "manual").unwrap();
        let new = package(&root, "v1");
        assert!(publish(&extensions, &new, ID, BUNDLE).is_err());
        assert_eq!(fs::read_to_string(live.join("index.js")).unwrap(), "manual");
        fs::remove_dir_all(root).unwrap();
    }
}

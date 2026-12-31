//! 安装存储：`<data>/echo-agent-core/module-store/<id>/` 下的不可变代次。
//!
//! ## 为什么单独一个目录，不放进 `echo-agent-core/modules/`
//!
//! `<data>/echo-agent-core/modules/<id>/` 已经是**模块数据目录**（`config.json`
//! / `secrets.json`，见 Core 的 `module_config`）——那是模块自己读写的东西，
//! 装进去会把"用户数据"与"程序产物"混在一起（卸载模块要不要连数据一起删？
//! 重装覆盖到一半的数据怎么办？）。所以包产物另起一个根 `module-store`：
//! 删它 = 只删程序，用户数据原样留在 `modules/` 里。
//!
//! 布局：
//!
//! ```text
//! module-store/
//!   <id>/
//!     install.json        # InstallRecord：版本 / 来源 / 入口 / sha256
//!     .pkg-sha256-<目录摘要>/   # 完整包内容（清单、入口、面板扩展等）
//!     <version>/              # 兼容旧安装，确认新入口生效后再清理
//! ```
//!
//! 由 Fabric 校验、暂存和发布。写入 install.json 不等于重载生效；
//! 只有宿主确认重载与配置、记录一致，才能调用 [`ModuleStore::prune_versions`]。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use fabric_package::store::sha256_file;
use fabric_package::store::{is_generation_name, VerifiedPackage};
use serde::{Deserialize, Serialize};

use crate::manifest::{validate_module_id, validate_version, PackageManifest};

/// 安装来源（结构化）：`kind` ∈ `dir` / `git` / `package` / `upload`。
///
/// 为什么不用一个 `"dir:/path"` 字符串：协议（`ModuleInfo.install`）要把
/// 「怎么装的」拆开给面板显示（方式 + 详情 + 分支），而 URL 里的 `@`
/// （`git@github.com:...`）让字符串解析不可靠。结构化存、按字段读。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallSource {
    /// 安装方式：`dir`（本地文件夹）/ `git`（Git 仓库）/ `package`（二进制包
    /// 路径）/ `upload`（上传的二进制包）。
    pub kind: String,
    /// 来源详情：本地路径 / 仓库 URL / 包路径 / 上传文件名。
    #[serde(default)]
    pub detail: String,
    /// git 分支 / 标签（仅 `git` 有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

impl InstallSource {
    /// 随框架发行或源码安装。
    pub fn framework(&self) -> bool {
        matches!(self.kind.as_str(), "framework_binary" | "framework_source")
    }

    /// 面板可独立更新与卸载。
    pub fn panel(&self) -> bool {
        matches!(self.kind.as_str(), "dir" | "git" | "package" | "upload")
    }

    /// 本地文件夹。
    pub fn dir(path: impl Into<String>) -> Self {
        Self {
            kind: "dir".to_string(),
            detail: path.into(),
            branch: None,
        }
    }

    /// Git 仓库（可选分支 / 标签）。
    pub fn git(url: impl Into<String>, branch: Option<String>) -> Self {
        Self {
            kind: "git".to_string(),
            detail: url.into(),
            branch: branch.filter(|branch| !branch.trim().is_empty()),
        }
    }

    /// 二进制包（Core 所在机器上的路径）。
    pub fn package(path: impl Into<String>) -> Self {
        Self {
            kind: "package".to_string(),
            detail: path.into(),
            branch: None,
        }
    }

    /// 上传的二进制包（文件名）。
    pub fn upload(name: impl Into<String>) -> Self {
        Self {
            kind: "upload".to_string(),
            detail: name.into(),
            branch: None,
        }
    }

    /// 人读描述（进度事件的 `source` 字段用）：`dir:/path` / `git:url@branch` 等。
    pub fn label(&self) -> String {
        match self.kind.as_str() {
            "git" => match &self.branch {
                Some(branch) => format!("git:{}@{}", self.detail, branch),
                None => format!("git:{}", self.detail),
            },
            other => format!("{other}:{}", self.detail),
        }
    }
}

/// 一次安装的记录（`install.json`）——面板与框架共用，归属由 source.kind 决定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRecord {
    /// 模块 id。
    pub id: String,
    /// 显示名（来自包清单）。
    #[serde(default)]
    pub name: String,
    /// 包版本。
    pub version: String,
    /// 入口二进制的绝对路径（写进 `modules.toml` 的 `command`）。
    pub entry: String,
    /// 入口二进制的 sha256。
    #[serde(default)]
    pub sha256: String,
    /// 面板扩展 bundle（相对包根）——卸载时据此清理扩展目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_ui: Option<String>,
    /// 安装来源（结构化：方式 + 详情 + 分支）。
    #[serde(default)]
    pub source: InstallSource,
    /// 安装时间（unix 秒）。
    #[serde(default)]
    pub installed_at: u64,
}

/// 仅供框架安装目录下的 agent-module-<key> 同名入口使用。
pub fn framework_record(entry: &Path) -> Result<InstallRecord, String> {
    let name = entry
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("入口名无效")?;
    let key = name
        .strip_prefix("agent-module-")
        .filter(|k| !k.is_empty())
        .ok_or("入口无模块键")?;
    let id = format!("echo-agent.{key}");
    crate::manifest::validate_module_id(&id)?;
    let origin = entry.with_extension("origin");
    let dir = entry.parent().ok_or("缺少模块目录")?;
    if !entry.is_absolute()
        || dir.file_name() != entry.file_name()
        || dir.is_symlink()
        || entry.is_symlink()
        || !entry.is_file()
        || origin.is_symlink()
        || !origin.is_file()
    {
        return Err("框架入口或来源文件无效".into());
    }
    let meta = origin.metadata().map_err(|e| e.to_string())?;
    if meta.len() > 128 {
        return Err("来源记录超长".into());
    }
    let text = std::fs::read_to_string(origin).map_err(|e| e.to_string())?;
    let mut lines = text.lines();
    let detail = entry.display().to_string();
    let source = InstallSource {
        kind: lines.next().unwrap_or_default().into(),
        detail: detail.clone(),
        branch: None,
    };
    let sha256 = lines.next().unwrap_or_default();
    if !source.framework() || lines.next().is_some() || sha256_file(entry)? != sha256 {
        return Err(format!("{id} 来源或摘要不匹配"));
    }
    let installed_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Ok(InstallRecord {
        id,
        name: name.into(),
        version: format!("sha256:{sha256}"),
        entry: detail,
        sha256: sha256.into(),
        panel_ui: None,
        source,
        installed_at,
    })
}

/// 模块包安装存储。
#[derive(Debug, Clone)]
pub struct ModuleStore {
    root: PathBuf,
}

impl ModuleStore {
    /// 以 `root` 为存储根（`<data>/echo-agent-core/module-store`）。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 存储根。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 某个模块的目录（`<root>/<id>`）。
    pub fn module_dir(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    /// 当前记录对应的包根。未登记的版本保留旧版 `<root>/<id>/<version>` 查找语义。
    pub fn version_dir(&self, id: &str, version: &str) -> PathBuf {
        self.read_record(id)
            .filter(|r| r.id == id && r.version == version && r.source.panel())
            .and_then(|r| self.record_dir(&r).ok())
            .unwrap_or_else(|| self.module_dir(id).join(version))
    }

    // 不从用户提供的版本号拼接删除目标。只接受本模块直接子目录里的真实入口。
    fn record_dir(&self, record: &InstallRecord) -> Result<PathBuf, String> {
        let dir = fs::canonicalize(self.module_dir(&record.id)).map_err(|e| e.to_string())?;
        let entry = Path::new(&record.entry);
        let actual = fs::canonicalize(entry).map_err(|e| e.to_string())?;
        if actual != entry || !actual.is_file() {
            return Err("安装记录不是实际入口".into());
        }
        let name = actual
            .strip_prefix(&dir)
            .ok()
            .and_then(|rel| rel.iter().next())
            .and_then(|part| part.to_str())
            .ok_or("入口不属于本模块")?;
        if !is_generation_name(name) && name != record.version {
            return Err("安装记录与版本目录不符".into());
        }
        Ok(dir.join(name))
    }

    /// 读 `install.json`（不存在 / 损坏 = `None`）。
    pub fn read_record(&self, id: &str) -> Option<InstallRecord> {
        validate_module_id(id).ok()?;
        let dir = self.module_dir(id);
        let path = dir.join("install.json");
        if self.root.is_symlink()
            || dir.is_symlink()
            || !fs::symlink_metadata(&path).ok()?.is_file()
        {
            return None;
        }
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str::<InstallRecord>(&text).ok()
    }

    /// 全部安装记录（按 id 排序）。
    pub fn records(&self) -> Vec<InstallRecord> {
        let Ok(read) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut out: Vec<InstallRecord> = read
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| {
                let id = entry.file_name().to_string_lossy().to_string();
                self.read_record(&id).filter(|r| r.id == id)
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// 把解包好的包目录安装进存储区；返回安装记录。
    ///
    /// 校验包清单、本平台入口及声明的全部面板资源与摘要。
    pub fn install_package(
        &self,
        package_root: &Path,
        source: InstallSource,
    ) -> Result<InstallRecord, String> {
        self.install_with_claim(package_root, source, |_| Ok(()))
    }

    /// 在校验完成、首次写入之前，按实际将写入的模块 id 申请安装权。
    pub fn install_with_claim(
        &self,
        package_root: &Path,
        source: InstallSource,
        claim: impl FnOnce(&str) -> Result<(), String>,
    ) -> Result<InstallRecord, String> {
        let verified = VerifiedPackage::open(package_root)?;
        let (manifest, digests) = PackageManifest::parse_with_assets(verified.manifest_text())?;
        manifest.validate_package()?;
        if manifest.clone().into_common() != *verified.manifest() {
            return Err("包清单的通用字段与宿主解析结果不一致".into());
        }
        crate::pack::check_panel(package_root, &manifest, digests.as_ref())?;
        let id = &manifest.id;
        let module_dir = self.module_dir(id);
        if !source.panel()
            || self.root.is_symlink()
            || module_dir.is_symlink()
            || (module_dir.try_exists().map_err(|e| e.to_string())?
                && !self
                    .read_record(id)
                    .is_some_and(|r| r.source.panel() && r.id == *id))
        {
            return Err(format!("{id} 不归面板管理，拒绝覆盖"));
        }
        claim(id)?;
        fs::create_dir_all(&module_dir)
            .map_err(|error| format!("创建 {} 失败：{error}", module_dir.display()))?;
        let published = verified.publish(&module_dir)?;
        let record = InstallRecord {
            id: published.id,
            name: published.name,
            version: published.version,
            entry: published.entry,
            sha256: published.sha256,
            panel_ui: manifest.panel_ui.clone().map(|ui| ui.bundle),
            source,
            installed_at: published.installed_at,
        };
        // Fabric 复核清单原文和二进制，不解释附件语义。只登记与 claim 前的
        // UI 清单一致的不可变副本，输入目录可能在 claim 期间被改写。
        if record.panel_ui.is_some() {
            crate::pack::check_panel(&self.record_dir(&record)?, &manifest, digests.as_ref())?;
        }
        self.save_record(&record)?;
        Ok(record)
    }

    /// 框架保留程序的生命周期；只登记核验后的入口，不复制程序或修改启用行。
    pub fn register_framework(&self, entry: &Path) -> Result<InstallRecord, String> {
        let record = framework_record(entry)?;
        let dir = self.module_dir(&record.id);
        if self.root.is_symlink() || dir.is_symlink() {
            return Err("安装目录为符号链接".into());
        }
        if dir.try_exists().map_err(|e| e.to_string())? {
            let old = self
                .read_record(&record.id)
                .ok_or("已有目录缺少有效记录，拒绝接管")?;
            if old.id != record.id || !old.source.framework() || old.entry != record.entry {
                return Err(format!("{} 已由其他安装管理，拒绝接管", record.id));
            }
            if old == record {
                return Ok(old);
            }
        } else {
            std::fs::create_dir_all(&self.root)
                .and_then(|_| std::fs::create_dir(&dir))
                .map_err(|e| e.to_string())?;
        }
        self.save_record(&record)?;
        Ok(record)
    }

    fn save_record(&self, record: &InstallRecord) -> Result<(), String> {
        let module_dir = self.module_dir(&record.id);
        let record_text = serde_json::to_string_pretty(record)
            .map_err(|error| format!("序列化安装记录失败：{error}"))?;
        let record_path = module_dir.join("install.json");
        let temporary = module_dir.join(format!(
            "install.json.tmp-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let mut file = fs::OpenOptions::new();
        file.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        let mut file = file
            .open(&temporary)
            .map_err(|e| format!("创建安装记录失败：{e}"))?;
        let written = file
            .write_all(record_text.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&temporary, &record_path));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(|e| format!("替换安装记录失败：{e}"))
    }

    /// 删除一个模块的安装目录（连同旧版本目录与 `install.json`）。
    ///
    /// 返回被删前的安装记录（没有 = `None`）。**不动**模块数据目录
    /// （`<data>/echo-agent-core/modules/<id>/` 里的配置与凭证）。
    pub fn uninstall(&self, id: &str) -> Result<Option<InstallRecord>, String> {
        crate::manifest::validate_module_id(id)?;
        let record = self.read_record(id);
        let dir = self.module_dir(id);
        if self.root.is_symlink() || dir.is_symlink() {
            return Err("安装目录为符号链接".into());
        }
        if dir.try_exists().map_err(|e| e.to_string())? {
            if !record
                .as_ref()
                .is_some_and(|r| r.id == id && r.source.panel())
            {
                return Err(format!("{id} 不归面板管理，拒绝删除"));
            }
            std::fs::remove_dir_all(&dir)
                .map_err(|error| format!("删除 {} 失败：{error}", dir.display()))?;
        }
        Ok(record)
    }

    /// 由持有安装权的宿主在确认生效后调用。按实际入口保留当前代次，
    /// 包括相同版本、不同附件或二进制的重装；未确认前不清理任何旧路径。
    pub fn prune_versions(&self, id: &str, keep_version: &str) -> Result<(), String> {
        validate_module_id(id)?;
        validate_version(keep_version)?;
        let module_dir = self.module_dir(id);
        if !module_dir.try_exists().map_err(|e| e.to_string())? {
            return Ok(());
        }
        let record = self
            .read_record(id)
            .filter(|r| r.source.panel() && r.id == id && r.version == keep_version)
            .ok_or("缺少匹配的面板安装记录，拒绝清理")?;
        let keep = self.record_dir(&record)?;
        if sha256_file(Path::new(&record.entry))? != record.sha256 {
            return Err("当前入口 sha256 与安装记录不符，拒绝清理".into());
        }
        for item in fs::read_dir(&module_dir).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            if !item.file_type().map_err(|e| e.to_string())?.is_dir()
                || Some(item.file_name().as_os_str()) == keep.file_name()
            {
                continue;
            }
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            // 旧布局只清理清单与 id、版本目录一致的包。未知目录与并发暂存不动。
            if !is_generation_name(&name)
                && !(validate_version(&name).is_ok()
                    && PackageManifest::load(&item.path().join("module.toml"))
                        .is_ok_and(|m| m.id == id && m.version == name && m.is_package()))
            {
                continue;
            }
            fs::remove_dir_all(item.path()).map_err(|e| format!("清理旧包 {name} 失败：{e}"))?;
        }
        Ok(())
    }
}

fn unique_suffix() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{host_arch, host_os, PackagePanelUi, PackageTarget, PACKAGE_SCHEMA};

    fn build_package(dir: &Path, id: &str, version: &str) -> PathBuf {
        let pkg = dir.join("pkg");
        std::fs::create_dir_all(
            pkg.join("bin")
                .join(format!("{}-{}", host_os(), host_arch())),
        )
        .unwrap();
        let entry = format!("bin/{}-{}/demo", host_os(), host_arch());
        std::fs::write(pkg.join(&entry), b"#!/bin/sh\necho hi\n").unwrap();
        let sha = sha256_file(&pkg.join(&entry)).unwrap();
        let manifest = PackageManifest {
            schema: PACKAGE_SCHEMA,
            id: id.to_string(),
            name: "演示".into(),
            version: version.to_string(),
            kind: "tool".into(),
            description: String::new(),
            author: String::new(),
            tag: "outside".into(),
            protocol: None,
            targets: vec![PackageTarget {
                os: host_os().into(),
                arch: host_arch().into(),
                entry,
                sha256: sha,
            }],
            panel_ui: Some(PackagePanelUi {
                bundle: "panel-ui/index.js".into(),
                sdk_version: "1".into(),
            }),
        };
        std::fs::create_dir_all(pkg.join("panel-ui")).unwrap();
        std::fs::write(pkg.join("panel-ui/index.js"), b"export default {}").unwrap();
        write_ui_manifest(&pkg, manifest);
        pkg
    }

    fn write_ui_manifest(pkg: &Path, manifest: PackageManifest) {
        let sha = sha256_file(&pkg.join("panel-ui/index.js")).unwrap();
        let digests = [("index.js".to_string(), sha)].into();
        let text = manifest.into_toml_with_assets(Some(digests)).unwrap();
        fs::write(pkg.join("module.toml"), text).unwrap();
    }

    #[test]
    fn install_then_uninstall_round_trip() {
        let root = std::env::temp_dir().join(format!("echo-module-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let pkg = build_package(&root, "echo-agent.demo", "0.1.0");

        let store = ModuleStore::new(root.join("store"));
        let record = store
            .install_package(&pkg, InstallSource::dir("/tmp/demo"))
            .unwrap();
        assert_eq!(record.id, "echo-agent.demo");
        assert_eq!(record.version, "0.1.0");
        assert!(Path::new(&record.entry).is_file());
        assert_eq!(record.panel_ui.as_deref(), Some("panel-ui/index.js"));
        assert_eq!(record.source.kind, "dir");
        assert_eq!(record.source.detail, "/tmp/demo");
        assert_eq!(record.source.label(), "dir:/tmp/demo");
        assert_eq!(store.records().len(), 1);

        let removed = store.uninstall("echo-agent.demo").unwrap();
        assert!(removed.is_some());
        assert!(store.read_record("echo-agent.demo").is_none());
        assert!(!store.module_dir("echo-agent.demo").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tampered_entry_is_rejected() {
        let root =
            std::env::temp_dir().join(format!("echo-module-store-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let pkg = build_package(&root, "echo-agent.demo", "0.1.0");
        let entry = format!("bin/{}-{}/demo", host_os(), host_arch());
        std::fs::write(pkg.join(&entry), b"tampered").unwrap();
        let store = ModuleStore::new(root.join("store"));
        let error = store
            .install_package(&pkg, InstallSource::upload("x.tar.gz"))
            .expect_err("sha 不符必须拒绝");
        assert!(error.contains("sha256"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn test_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "module-store-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn legacy_archive_and_record_migrate_only_after_confirmation() {
        let root = test_root();
        let id = "echo-agent.demo";
        let version = "0.1.0";
        let store = ModuleStore::new(root.join("store"));
        let legacy = store.version_dir(id, version);
        fs::create_dir_all(legacy.join("panel-ui")).unwrap();
        fs::write(legacy.join("panel-ui/index.js"), b"export default {}").unwrap();
        fs::write(legacy.join("demo"), b"hello").unwrap();
        // 旧清单缺省 schema 与 sdk_version，未经过新序列化器。
        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let text = format!(
            r#"id = "{id}"
name = "Demo"
version = "{version}"
kind = "tool"
tag = "outside"
[[target]]
os = "{}"
arch = "{}"
entry = "demo"
sha256 = "{sha}"
[panel_ui]
bundle = "panel-ui/index.js"
"#,
            host_os(),
            host_arch()
        );
        fs::write(legacy.join("module.toml"), &text).unwrap();
        let previous = fs::canonicalize(legacy.join("demo")).unwrap();
        let json = serde_json::json!({
            "id": id, "version": version, "entry": previous, "sha256": sha,
            "source": {"kind": "package", "detail": "old.tar.gz"}
        });
        fs::write(store.module_dir(id).join("install.json"), json.to_string()).unwrap();
        assert_eq!(store.read_record(id).unwrap().sha256, sha);
        assert_eq!(
            store.version_dir(id, version),
            fs::canonicalize(&legacy).unwrap()
        );
        let archive = root.join("old.tar.gz");
        crate::archive::create_tar_gz(&legacy, "demo-0.1.0", &archive).unwrap();
        let pkg = crate::archive::extract_tar_gz(&archive, &root.join("extract")).unwrap();
        let err = store
            .install_with_claim(&pkg, InstallSource::upload("old.tar.gz"), |_| {
                panic!("无 UI 摘要的旧包不能申请安装权")
            })
            .unwrap_err();
        assert!(err.contains("重新打包"), "{err}");
        assert_eq!(
            store.version_dir(id, version),
            fs::canonicalize(&legacy).unwrap()
        );
        // 用原始旧字段（仍缺省 schema / sdk_version）补齐摘要后再迁移。
        let text = format!(
            "{text}\n[panel_assets]\n\"index.js\" = \"{}\"\n",
            sha256_file(&pkg.join("panel-ui/index.js")).unwrap()
        );
        fs::write(pkg.join("module.toml"), &text).unwrap();
        let record = store
            .install_package(&pkg, InstallSource::upload("repacked.tar.gz"))
            .unwrap();
        assert_eq!(record.sha256, sha);
        assert_eq!(record.panel_ui.as_deref(), Some("panel-ui/index.js"));
        assert_eq!(
            PackageManifest::parse(&text)
                .unwrap()
                .panel_ui
                .unwrap()
                .sdk_version,
            "1"
        );
        assert_ne!(Path::new(&record.entry), previous);
        assert_eq!(fs::read(&previous).unwrap(), b"hello");
        assert_eq!(
            fs::read_to_string(store.version_dir(id, version).join("module.toml")).unwrap(),
            text
        );
        store.prune_versions(id, version).unwrap();
        assert!(!legacy.exists());
        assert!(Path::new(&record.entry).is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_version_reuses_only_identical_content_and_preserves_old_entries() {
        let root = test_root();
        let store = ModuleStore::new(root.join("store"));
        let id = "echo-agent.demo";
        let pkg = build_package(&root, id, "1.0.0");
        let install = |label| {
            store
                .install_package(&pkg, InstallSource::dir(label))
                .unwrap()
        };
        let first = install("first");
        let old_dir = store.version_dir(id, &first.version);
        let second = install("second");
        assert_eq!(first.entry, second.entry);
        assert_eq!(second.source.detail, "second");
        fs::write(pkg.join("panel-ui/index.js"), b"new UI").unwrap();
        write_ui_manifest(
            &pkg,
            PackageManifest::load(&pkg.join("module.toml")).unwrap(),
        );
        let third = install("third");
        assert_ne!(second.entry, third.entry);
        assert_eq!(second.sha256, third.sha256);
        assert_eq!(
            fs::read(old_dir.join("panel-ui/index.js")).unwrap(),
            b"export default {}"
        );
        let mut m = PackageManifest::load(&pkg.join("module.toml")).unwrap();
        let bin = pkg.join(&m.targets[0].entry);
        fs::write(&bin, b"new binary").unwrap();
        m.targets[0].sha256 = sha256_file(&bin).unwrap();
        write_ui_manifest(&pkg, m.clone());
        let fourth = install("fourth");
        assert_eq!(third.version, fourth.version);
        assert_ne!(third.entry, fourth.entry);
        assert_ne!(third.sha256, fourth.sha256);
        assert_eq!(fourth.sha256, m.targets[0].sha256);
        assert_eq!(fs::read(&first.entry).unwrap(), b"#!/bin/sh\necho hi\n");
        assert!(store.prune_versions(id, "0.9.0").is_err());
        assert!(Path::new(&third.entry).is_file());
        store.prune_versions(id, &fourth.version).unwrap();
        assert!(!Path::new(&first.entry).exists());
        assert!(!Path::new(&third.entry).exists());
        assert_eq!(fs::read(&fourth.entry).unwrap(), b"new binary");
        assert_eq!(store.records(), vec![fourth]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_paths_fail_before_claim_and_changes_during_claim_do_not_publish() {
        let root = test_root();
        let store = ModuleStore::new(root.join("store"));
        let id = "echo-agent.demo";
        let pkg = build_package(&root, id, "../escape");
        let source = || InstallSource::dir("test");
        let deny =
            |_: &str| -> Result<(), String> { panic!("校验无效时不能申请安装权") };
        assert!(store.install_with_claim(&pkg, source(), deny).is_err());
        let path = pkg.join("module.toml");
        let mut manifest = PackageManifest::load(&path).unwrap();
        manifest.version = "1.0.0".into();
        manifest.panel_ui.as_mut().unwrap().bundle = r"..\escape".into();
        write_ui_manifest(&pkg, manifest.clone());
        assert!(store.install_with_claim(&pkg, source(), deny).is_err());
        assert!(!store.root().exists());
        let pkg = build_package(&root, id, "1.0.0");
        let current = store.install_package(&pkg, source()).unwrap();
        assert!(store
            .install_with_claim(&pkg, source(), |claimed| {
                assert_eq!(claimed, id);
                fs::write(pkg.join(&manifest.targets[0].entry), b"swapped").unwrap();
                Ok(())
            })
            .is_err());
        assert_eq!(fs::read(&current.entry).unwrap(), b"#!/bin/sh\necho hi\n");
        assert_eq!(store.read_record(id), Some(current));
        assert!(store.prune_versions("../escape", "1.0.0").is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_module_dir_does_not_grant_install_or_delete_rights() {
        let root = test_root();
        let id = "echo-agent.demo";
        let pkg = build_package(&root, id, "1.0.0");
        let store = ModuleStore::new(root.join("store"));
        fs::create_dir(store.root()).unwrap();
        std::os::unix::fs::symlink(&pkg, store.module_dir(id)).unwrap();
        assert!(store
            .install_package(&pkg, InstallSource::dir("test"))
            .is_err());
        assert!(store.prune_versions(id, "1.0.0").is_err());
        assert!(store.uninstall(id).is_err());
        assert!(!pkg.join("install.json").exists());
        assert!(pkg.join("module.toml").is_file());
        fs::remove_dir_all(root).unwrap();
    }
}

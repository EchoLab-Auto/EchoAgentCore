//! 安装存储：`<data>/echo-agent-core/module-store/<id>/<version>/`。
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
//!     <version>/          # 解包出的包内容（module.toml + bin/ + panel-ui/）
//! ```
//!
//! ## 安装 = 校验 → 拷贝到暂存目录 → 原子改名
//!
//! 任何一步失败都不留半截版本目录：先拷到 `<id>/.staging-*`，成功后再 rename
//! 到 `<id>/<version>`。同版本重装时先删旧目录再改名。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::manifest::{host_arch, host_os, PackageManifest};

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

    /// 某个版本的目录（`<root>/<id>/<version>`）。
    pub fn version_dir(&self, id: &str, version: &str) -> PathBuf {
        self.module_dir(id).join(version)
    }

    /// 读 `install.json`（不存在 / 损坏 = `None`）。
    pub fn read_record(&self, id: &str) -> Option<InstallRecord> {
        let path = self.module_dir(id).join("install.json");
        let text = std::fs::read_to_string(path).ok()?;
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
    /// 校验步骤：包清单合法 → 本平台有入口 → 入口文件存在且 sha256 与清单一致。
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
        let manifest = PackageManifest::load(&package_root.join("module.toml"))?;
        manifest.validate_package()?;
        let id = manifest.id.clone();
        let target = manifest.target_for_host().cloned().ok_or_else(|| {
            format!(
                "包 {id} 没有当前平台（{}-{}）的入口；包里已有：{}",
                host_os(),
                host_arch(),
                manifest
                    .targets
                    .iter()
                    .map(|target| format!("{}-{}", target.os, target.arch))
                    .collect::<Vec<_>>()
                    .join("、")
            )
        })?;

        let entry_src = package_root.join(&target.entry);
        let entry_meta = std::fs::symlink_metadata(&entry_src)
            .map_err(|error| format!("包入口缺失：{}（{error}）", target.entry))?;
        if !entry_meta.is_file() {
            return Err(format!("包入口不是普通文件：{}", target.entry));
        }
        let actual_sha = sha256_file(&entry_src)?;
        if actual_sha != target.sha256 {
            return Err(format!(
                "包入口 sha256 不符（清单 {}，实际 {}）——包可能损坏或被改过",
                target.sha256, actual_sha
            ));
        }

        if !source.panel()
            || self
                .read_record(&id)
                .is_some_and(|r| !r.source.panel() || r.id != id)
        {
            return Err(format!("{id} 不归面板管理，拒绝覆盖"));
        }
        claim(&id)?;
        let module_dir = self.module_dir(&id);
        std::fs::create_dir_all(&module_dir)
            .map_err(|error| format!("创建 {} 失败：{error}", module_dir.display()))?;
        let staging = module_dir.join(format!(
            ".staging-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        if let Err(error) = copy_tree(package_root, &staging) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }
        let staged_entry = staging.join(&target.entry);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&staged_entry, std::fs::Permissions::from_mode(0o755));
        }
        let final_dir = self.version_dir(&id, &manifest.version);
        if final_dir.exists() {
            std::fs::remove_dir_all(&final_dir)
                .map_err(|error| format!("清理旧版本 {} 失败：{error}", final_dir.display()))?;
        }
        std::fs::rename(&staging, &final_dir).map_err(|error| {
            let _ = std::fs::remove_dir_all(&staging);
            format!("落盘 {} 失败：{error}", final_dir.display())
        })?;

        let entry = std::fs::canonicalize(final_dir.join(&target.entry))
            .unwrap_or_else(|_| final_dir.join(&target.entry));
        let record = InstallRecord {
            id: id.clone(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            entry: entry.display().to_string(),
            sha256: actual_sha,
            panel_ui: manifest.panel_ui.as_ref().map(|ui| ui.bundle.clone()),
            source,
            installed_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
        };
        self.save_record(&record)?;
        Ok(record)
    }

    /// 框架保留程序的生命周期；只登记核验后的入口，不复制程序或修改启用行。
    pub fn register_framework(&self, entry: &Path) -> Result<InstallRecord, String> {
        let record = framework_record(entry)?;
        let dir = self.module_dir(&record.id);
        if dir.is_symlink() {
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
        std::fs::write(&temporary, record_text)
            .map_err(|error| format!("写安装记录失败：{error}"))?;
        std::fs::rename(&temporary, &record_path)
            .map_err(|error| format!("替换安装记录失败：{error}"))?;
        Ok(())
    }

    /// 删除一个模块的安装目录（连同旧版本目录与 `install.json`）。
    ///
    /// 返回被删前的安装记录（没有 = `None`）。**不动**模块数据目录
    /// （`<data>/echo-agent-core/modules/<id>/` 里的配置与凭证）。
    pub fn uninstall(&self, id: &str) -> Result<Option<InstallRecord>, String> {
        crate::manifest::validate_module_id(id)?;
        let record = self.read_record(id);
        let dir = self.module_dir(id);
        if dir.exists() {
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

    /// 只保留 `keep_version`，删掉该 id 下的其它版本目录（升级成功后的清理）。
    pub fn prune_versions(&self, id: &str, keep_version: &str) -> Result<(), String> {
        let module_dir = self.module_dir(id);
        let Ok(read) = std::fs::read_dir(&module_dir) else {
            return Ok(());
        };
        for entry in read.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.file_name().and_then(|name| name.to_str()) == Some(keep_version) {
                continue;
            }
            let _ = std::fs::remove_dir_all(&path);
        }
        Ok(())
    }
}

/// 文件的 sha256（小写十六进制）。
pub fn sha256_file(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("打开 {} 失败：{error}", path.display()))?;
    let mut hasher = Sha256::new();
    // digest 0.11 起 `Sha256` 不再实现 `std::io::Write`，改成分块喂 `update`。
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|error| format!("读 {} 失败：{error}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 递归拷贝目录：只接受普通文件与目录（符号链接 / 设备文件一律拒绝）。
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| format!("创建 {} 失败：{error}", to.display()))?;
    for entry in walkdir::WalkDir::new(from).sort_by_file_name() {
        let entry = entry.map_err(|error| format!("遍历 {} 失败：{error}", from.display()))?;
        let rel = entry
            .path()
            .strip_prefix(from)
            .map_err(|error| format!("路径越界：{error}"))?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let dest = to.join(rel);
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            return Err(format!("包里不允许符号链接：{}", entry.path().display()));
        }
        if file_type.is_dir() {
            std::fs::create_dir_all(&dest)
                .map_err(|error| format!("创建 {} 失败：{error}", dest.display()))?;
        } else if file_type.is_file() {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| format!("创建 {} 失败：{error}", parent.display()))?;
            }
            std::fs::copy(entry.path(), &dest).map_err(|error| {
                format!(
                    "拷贝 {} → {} 失败：{error}",
                    entry.path().display(),
                    dest.display()
                )
            })?;
        } else {
            return Err(format!("包里不允许的文件类型：{}", entry.path().display()));
        }
    }
    Ok(())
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
    use crate::manifest::{PackagePanelUi, PackageTarget, PACKAGE_SCHEMA};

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
        std::fs::write(pkg.join("module.toml"), manifest.to_toml().unwrap()).unwrap();
        pkg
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
}

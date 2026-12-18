//! 模块包安装 / 卸载（面板「设置 → 模块 → 添加模块 / 卸载」的后端）。
//!
//! ## 一次安装要走的五步
//!
//! ```text
//! 来源 ──► 包目录 ──► 校验+落存储区 ──► 面板扩展 ──► modules.toml ──► 重载
//!  dir     （源码仓先      echo-module-package   panel-extensions/   upsert      对账
//!  git      构建打包）      ModuleStore           <id>/index.js       一行          ReloadModules
//!  tar.gz
//! ```
//!
//! 来源有三种（本地文件夹 / git 仓库 / 二进制包），后两种要先构建或解包——
//! 统一收束成「一个符合 [`echo_module_package::PackageManifest`] 的包目录」再走
//! 同一条安装路径。
//!
//! ## 为什么是后台任务 + 进度事件
//!
//! git clone 与 `cargo build --release` 可能持续数分钟。命令泵是串行的（一条
//! 命令处理完才取下一跳），若在泵里等构建完成，这段时间内面板的所有命令都会
//! 卡住。所以 [`ModulePackageService::install`] 作为后台任务执行，进度经
//! `BackendEvent::ModuleInstallProgress` 上报，结束时回 `Notice` 并重发
//! `ModulesList`。同一时刻只允许一个安装 / 卸载任务（[`AtomicBool`] 闸）。
//!
//! ## 临时目录为什么不在 `/tmp`
//!
//! 硬化过的机器常把 `/tmp` 挂成 `noexec`——而 `cargo build` 要在 target 目录
//! 里执行构建脚本 / 过程宏。临时工作区放在数据根下的 `module-tmp/`，与存储区
//! 同盘、可执行，任务结束（成功或失败）即删。
//!
//! ## 卸载删什么、不删什么
//!
//! - 删：`modules.toml` 里的 `[[module]]` 行、包存储区 `<id>/`、面板扩展目录
//!   `<extensions>/<id>/`；
//! - **不删**模块数据目录（`<data>/echo-agent-core/modules/<id>/` 里的
//!   `config.json` / `secrets.json`）——那是用户数据，重装应当还在；
//! - 内置模块（`kind = "builtin"` 或编译进 Core 的）拒绝卸载。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use agent_module_loop::process_commands::ModuleReloadFn;
use agent_module_management::protocol::{BackendEvent, ModuleSource};
use echo_module_package::archive;
use echo_module_package::manifest::{host_arch, host_os, PackageManifest};
use echo_module_package::modules_toml;
use echo_module_package::pack::{pack_crate, PackOptions};
use echo_module_package::store::{InstallRecord, InstallSource, ModuleStore};

/// 安装任务互斥闸：同一时刻只跑一个（再来的直接回一条 Notice 拒绝）。
pub struct ModulePackageService {
    config_path: PathBuf,
    store: ModuleStore,
    work_root: PathBuf,
    reload: ModuleReloadFn,
    modules: Arc<agent_module_host::ModuleHost>,
    emit: Arc<dyn Fn(BackendEvent) + Send + Sync>,
    busy: AtomicBool,
}

impl ModulePackageService {
    /// 组合根接线用构造：存储区 / 临时区从 Core 数据根推导。
    pub fn new(
        config_path: PathBuf,
        reload: ModuleReloadFn,
        modules: Arc<agent_module_host::ModuleHost>,
        emit: Arc<dyn Fn(BackendEvent) + Send + Sync>,
    ) -> Arc<Self> {
        let data_root = core_data_root();
        Self::with_roots(
            config_path,
            module_store(),
            data_root.join("module-tmp"),
            reload,
            modules,
            emit,
        )
    }

    /// 显式根目录构造（测试 / 诊断）。
    pub fn with_roots(
        config_path: PathBuf,
        store: ModuleStore,
        work_root: PathBuf,
        reload: ModuleReloadFn,
        modules: Arc<agent_module_host::ModuleHost>,
        emit: Arc<dyn Fn(BackendEvent) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            config_path,
            store,
            work_root,
            reload,
            modules,
            emit,
            busy: AtomicBool::new(false),
        })
    }

    fn modules_toml_path(&self) -> PathBuf {
        self.config_path.with_file_name("modules.toml")
    }

    /// 安装一个模块（后台任务本体：进度 / 回执 / 清单刷新都在这里发）。
    pub async fn install(self: Arc<Self>, source: ModuleSource) {
        let label = source_label(&source);
        if self.busy.swap(true, Ordering::SeqCst) {
            self.notice(
                false,
                format!("已有模块安装 / 卸载任务在进行中，{label} 的安装已忽略"),
            );
            return;
        }
        self.progress(&label, "resolve", "开始安装…", false, true);
        let result = self.install_inner(&source, &label).await;
        self.busy.store(false, Ordering::SeqCst);
        match result {
            Ok(message) => {
                self.progress(&label, "done", &message, true, true);
                self.notice(true, message);
            }
            Err(error) => {
                self.progress(&label, "done", &error, true, false);
                self.notice(false, format!("模块安装失败：{error}"));
            }
        }
        self.emit_modules_list();
    }

    /// 卸载一个模块（后台任务本体）。
    pub async fn uninstall(self: Arc<Self>, id: String) {
        if self.busy.swap(true, Ordering::SeqCst) {
            self.notice(
                false,
                format!("已有模块安装 / 卸载任务在进行中，{id} 的卸载已忽略"),
            );
            return;
        }
        let result = self.uninstall_inner(&id).await;
        self.busy.store(false, Ordering::SeqCst);
        match result {
            Ok(message) => self.notice(true, message),
            Err(error) => self.notice(false, format!("模块卸载失败：{error}")),
        }
        self.emit_modules_list();
    }

    async fn install_inner(&self, source: &ModuleSource, label: &str) -> Result<String, String> {
        std::fs::create_dir_all(&self.work_root)
            .map_err(|error| format!("创建 {} 失败：{error}", self.work_root.display()))?;
        let work = self.work_root.join(format!(
            "install-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&work)
            .map_err(|error| format!("创建 {} 失败：{error}", work.display()))?;
        let result = self.install_in_work(source, label, &work).await;
        let _ = std::fs::remove_dir_all(&work);
        result
    }

    async fn install_in_work(
        &self,
        source: &ModuleSource,
        label: &str,
        work: &Path,
    ) -> Result<String, String> {
        // ① 来源 → 包目录
        let package_dir = self.resolve_package_dir(source, work).await?;

        // ② 校验 + 落存储区
        self.progress(label, "verify", "校验包内容与 sha256…", false, true);
        let store = self.store.clone();
        let pkg = package_dir.clone();
        let install_source = install_source_of(source);
        let record =
            tokio::task::spawn_blocking(move || store.install_package(&pkg, install_source))
                .await
                .map_err(|error| format!("安装任务异常：{error}"))??;
        self.progress(
            label,
            "install",
            format!("已落盘 {} v{}", record.id, record.version),
            false,
            true,
        );

        // ③ 面板扩展（可选）
        let panel_note = self.install_panel_ui(&package_dir, &record);

        // ④ modules.toml 登记（保格式、只动这一行）
        let modules_toml = self.modules_toml_path();
        modules_toml::upsert_row(&modules_toml, &record.id, &record.name, &record.entry)?;

        // ⑤ 对账重载（起新模块 / 停旧模块 / 热替换）
        self.progress(label, "reload", "重载模块配置…", false, true);
        let reloaded = (self.reload)().await;
        // 只有重载成功后才清理旧版本目录：失败时保留旧版本，便于回退排查。
        if reloaded.is_ok() {
            let _ = self.store.prune_versions(&record.id, &record.version);
        }
        match reloaded {
            Ok(summary) => Ok(format!(
                "已安装 {} v{}{}；{summary}",
                record.id, record.version, panel_note
            )),
            Err(error) => Err(format!(
                "{} v{} 已落盘并写入 modules.toml，但重载失败：{error}",
                record.id, record.version
            )),
        }
    }

    /// 把三种来源收束成「一个包目录」。
    async fn resolve_package_dir(
        &self,
        source: &ModuleSource,
        work: &Path,
    ) -> Result<PathBuf, String> {
        match source {
            ModuleSource::Dir { path } => {
                let dir = PathBuf::from(path.trim());
                if !dir.is_dir() {
                    return Err(format!("目录不存在：{}", dir.display()));
                }
                let crate_dir = discover_crate_dir(&dir)?;
                let manifest = PackageManifest::load(&crate_dir.join("module.toml"))?;
                if manifest.is_package() {
                    // 已打包的目录：直接进入校验安装
                    let label = label_of_dir(&dir);
                    self.progress(&label, "install", "使用已打包目录", false, true);
                    Ok(crate_dir)
                } else {
                    // 源码仓：构建后打包
                    self.pack_source(&crate_dir, work).await
                }
            }
            ModuleSource::Git { url, branch } => {
                self.progress(url, "clone", format!("克隆 {url} …"), false, true);
                let clone_dir = work.join("repo");
                let url_owned = url.clone();
                let branch_owned = branch.clone();
                let clone_dir_owned = clone_dir.clone();
                let commit = tokio::task::spawn_blocking(move || {
                    git_clone(&url_owned, branch_owned.as_deref(), &clone_dir_owned)
                })
                .await
                .map_err(|error| format!("克隆任务异常：{error}"))??;
                self.progress(
                    url,
                    "clone",
                    format!("已克隆 {}（{}）", url, commit),
                    false,
                    true,
                );
                let crate_dir = discover_crate_dir(&clone_dir)?;
                self.pack_source(&crate_dir, work).await
            }
            ModuleSource::Package { path } => {
                let archive_path = PathBuf::from(path.trim());
                if !archive_path.is_file() {
                    return Err(format!("二进制包不存在：{}", archive_path.display()));
                }
                self.progress(path, "resolve", "解包二进制包…", false, true);
                let dest = work.join("extract");
                let dest_owned = dest.clone();
                tokio::task::spawn_blocking(move || {
                    archive::extract_tar_gz(&archive_path, &dest_owned)
                })
                .await
                .map_err(|error| format!("解包任务异常：{error}"))?
            }
            ModuleSource::PackageUpload { name, data } => {
                self.progress(
                    name,
                    "resolve",
                    format!("接收上传的包 {name} …"),
                    false,
                    true,
                );
                let bytes = echo_defs::attachment_store::decode_base64(data)
                    .map_err(|error| format!("上传数据解码失败：{error}"))?;
                let limit = echo_defs::attachment_store::MAX_ATTACHMENT_BYTES;
                if bytes.len() > limit {
                    return Err(format!(
                        "上传的包过大（{} 字节，上限 {limit}）",
                        bytes.len()
                    ));
                }
                let dest = work.join("extract");
                let dest_owned = dest.clone();
                tokio::task::spawn_blocking(move || {
                    archive::extract_tar_gz_bytes(&bytes, &dest_owned)
                })
                .await
                .map_err(|error| format!("解包任务异常：{error}"))?
            }
        }
    }

    /// 源码 crate → 构建 → 打包成包目录。
    async fn pack_source(&self, crate_dir: &Path, work: &Path) -> Result<PathBuf, String> {
        let out_dir = work.join("pack-out");
        let crate_dir_owned = crate_dir.to_path_buf();
        let out_owned = out_dir.clone();
        self.progress(
            &crate_dir.display().to_string(),
            "build",
            "构建模块（cargo build --release，可能需要几分钟）…",
            false,
            true,
        );
        let output = tokio::task::spawn_blocking(move || {
            pack_crate(&PackOptions {
                crate_dir: crate_dir_owned,
                out_dir: out_owned,
                os: host_os().to_string(),
                arch: host_arch().to_string(),
                build: true,
            })
        })
        .await
        .map_err(|error| format!("打包任务异常：{error}"))??;
        self.progress(
            &output.manifest.id,
            "build",
            format!("已构建 {} v{}", output.manifest.id, output.manifest.version),
            false,
            true,
        );
        Ok(output.package_dir)
    }

    /// 把包里的面板扩展拷到 Panel 的 `panel-extensions/<id>/index.js`。
    ///
    /// 找不到扩展目录时不算失败（可能是没开 Panel 的部署）：只记日志。
    fn install_panel_ui(&self, package_dir: &Path, record: &InstallRecord) -> String {
        let Some(bundle) = &record.panel_ui else {
            return String::new();
        };
        let Some(ext_root) = self.panel_extensions_dir() else {
            tracing::warn!(
                module = %record.id,
                "找不到 Panel 扩展目录；跳过面板界面安装"
            );
            return String::new();
        };
        let source = package_dir.join(bundle);
        if !source.is_file() {
            tracing::warn!(
                module = %record.id,
                bundle = %bundle,
                "包清单声明了 panel_ui，但包里没有该文件；跳过面板界面安装"
            );
            return String::new();
        }
        let target_dir = ext_root.join(&record.id);
        match std::fs::create_dir_all(&target_dir)
            .and_then(|()| std::fs::copy(&source, target_dir.join("index.js")))
        {
            Ok(_) => "（含面板界面）".to_string(),
            Err(error) => {
                tracing::warn!(
                    module = %record.id,
                    %error,
                    "面板扩展安装失败"
                );
                String::new()
            }
        }
    }

    /// Panel 的扩展产物根目录：`ECHO_PANEL_EXTENSIONS_DIR` → panel.toml 的
    /// `[server].extensions_dir` → `static_dir` 的兄弟目录 `panel-extensions`。
    fn panel_extensions_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("ECHO_PANEL_EXTENSIONS_DIR") {
            if !dir.is_empty() {
                return Some(PathBuf::from(dir));
            }
        }
        let tree = echo_module_loader::load(&self.modules_toml_path()).ok()?;
        let entry = tree
            .entries
            .iter()
            .find(|entry| entry.id == "echo-agent.panel.web")?;
        if let Some(config_file) = entry.config.get("config_file").and_then(|v| v.as_str()) {
            if let Ok(text) = std::fs::read_to_string(config_file) {
                if let Ok(value) = toml::from_str::<toml::Value>(&text) {
                    if let Some(dir) = value
                        .get("server")
                        .and_then(|server| server.get("extensions_dir"))
                        .and_then(|dir| dir.as_str())
                    {
                        if !dir.trim().is_empty() {
                            return Some(PathBuf::from(dir));
                        }
                    }
                }
            }
        }
        let static_dir = entry.config.get("static_dir").and_then(|v| v.as_str())?;
        if static_dir.trim().is_empty() {
            return None;
        }
        Path::new(static_dir)
            .parent()
            .map(|p| p.join("panel-extensions"))
    }

    async fn uninstall_inner(&self, id: &str) -> Result<String, String> {
        let modules_toml = self.modules_toml_path();
        if let Some(row) = modules_toml::find_row(&modules_toml, id)? {
            if row.kind == "builtin" {
                return Err(format!(
                    "{id} 是内置模块（modules.toml 的 kind = \"builtin\"），不能卸载"
                ));
            }
        } else if self
            .modules
            .modules_list()
            .iter()
            .any(|module| module.id == id && module.builtin)
        {
            return Err(format!("{id} 是编译进 Core 的内置模块，不能卸载"));
        }

        let record = self.store.uninstall(id)?;
        if let Some(record) = &record {
            if record.panel_ui.is_some() {
                if let Some(ext_root) = self.panel_extensions_dir() {
                    let _ = std::fs::remove_dir_all(ext_root.join(id));
                }
            }
        }
        let removed_row = modules_toml::remove_row(&modules_toml, id)?;
        if record.is_none() && !removed_row {
            return Err(format!(
                "没有找到 {id}：它既不是面板安装的模块，也不在 modules.toml 里"
            ));
        }
        let reloaded = (self.reload)().await?;
        Ok(format!("已卸载 {id}；{reloaded}"))
    }

    fn emit_modules_list(&self) {
        (self.emit)(BackendEvent::ModulesList {
            modules: self.modules.modules_list(),
        });
    }

    fn notice(&self, ok: bool, message: impl Into<String>) {
        (self.emit)(BackendEvent::Notice {
            team_id: None,
            session_id: None,
            ok,
            message: message.into(),
        });
    }

    fn progress(
        &self,
        source: &str,
        stage: &str,
        message: impl Into<String>,
        done: bool,
        ok: bool,
    ) {
        (self.emit)(BackendEvent::ModuleInstallProgress {
            source: source.to_string(),
            stage: stage.to_string(),
            message: message.into(),
            done,
            ok,
        });
    }
}

/// Core 数据根（`$XDG_DATA_HOME/echo-agent-core`，缺省 `~/.local/share/echo-agent-core`）。
///
/// 与 `module_config::modules_data_root` 同源（那是它下面的 `modules/`）。
fn core_data_root() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("echo-agent-core")
}

/// 来源的人读标签（进度事件与安装记录的 `source`）。
fn source_label(source: &ModuleSource) -> String {
    install_source_of(source).label()
}

/// 协议来源（`ModuleSource`）→ 存储区安装记录的结构化来源（`InstallSource`）。
fn install_source_of(source: &ModuleSource) -> InstallSource {
    match source {
        ModuleSource::Dir { path } => InstallSource::dir(path.clone()),
        ModuleSource::Git { url, branch } => InstallSource::git(url.clone(), branch.clone()),
        ModuleSource::Package { path } => InstallSource::package(path.clone()),
        ModuleSource::PackageUpload { name, .. } => InstallSource::upload(name.clone()),
    }
}

/// 面板安装存储（`<data>/echo-agent-core/module-store`）。
pub fn module_store() -> ModuleStore {
    ModuleStore::new(core_data_root().join("module-store"))
}

/// 已安装模块的安装信息（`ModuleInfo.install` 的投影来源）：模块 id → 安装信息。
///
/// 读存储区里的 `install.json`；没有记录（内置模块、手写 `modules.toml` 的条目）
/// 不在表里——`modules_list` 那边就是 `None`。
pub fn install_infos() -> Vec<(String, agent_module_management::protocol::ModuleInstallInfo)> {
    install_infos_from(&module_store())
}

/// 从指定存储区读安装信息（[`install_infos`] 的可测内核）。
pub fn install_infos_from(
    store: &ModuleStore,
) -> Vec<(String, agent_module_management::protocol::ModuleInstallInfo)> {
    store
        .records()
        .into_iter()
        .map(|record| {
            (
                record.id.clone(),
                agent_module_management::protocol::ModuleInstallInfo {
                    kind: record.source.kind.clone(),
                    detail: record.source.detail.clone(),
                    branch: record.source.branch.clone(),
                    installed_at: record.installed_at,
                },
            )
        })
        .collect()
}

fn label_of_dir(dir: &Path) -> String {
    format!("dir:{}", dir.display())
}

/// 在一个目录里找模块 crate（含 `module.toml` 的那一层）。
///
/// 支持三种位置：目录自己（`<dir>/module.toml`）、`<dir>/crates/*/module.toml`
/// （外部模块仓的布局）、以及 `<dir>/*/module.toml`（浅一层）。
fn discover_crate_dir(dir: &Path) -> Result<PathBuf, String> {
    if dir.join("module.toml").is_file() {
        return Ok(dir.to_path_buf());
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for pattern in ["crates", ""] {
        let base = if pattern.is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(pattern)
        };
        let Ok(read) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in read.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if path.is_dir() && path.join("module.toml").is_file() {
                found.push(path);
            }
        }
        if !found.is_empty() {
            break;
        }
    }
    found.sort();
    found.dedup();
    match found.len() {
        0 => Err(format!(
            "{} 里没有找到 module.toml（既不是模块包，也不是模块源码仓）",
            dir.display()
        )),
        1 => Ok(found.remove(0)),
        _ => Err(format!(
            "{} 里有多个模块 crate（{}），请选到具体的一个",
            dir.display(),
            found
                .iter()
                .map(|path| path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string())
                .collect::<Vec<_>>()
                .join("、")
        )),
    }
}

/// 浅克隆一个 git 仓库到 `dest`，返回 HEAD 的短提交。
fn git_clone(url: &str, branch: Option<&str>, dest: &Path) -> Result<String, String> {
    let mut command = std::process::Command::new("git");
    command.args(["clone", "--depth", "1"]);
    if let Some(branch) = branch.map(str::trim).filter(|branch| !branch.is_empty()) {
        command.args(["--branch", branch]);
    }
    command.arg("--").arg(url).arg(dest);
    let output = command
        .output()
        .map_err(|error| format!("无法启动 git：{error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(10).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(format!(
            "git clone 失败（{}）：{}",
            output.status,
            tail.join(" | ")
        ));
    }
    let head = std::process::Command::new("git")
        .arg("-C")
        .arg(dest)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default();
    Ok(if head.is_empty() {
        "unknown".to_string()
    } else {
        head
    })
}
fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_module_package::manifest::PackageTarget;
    use echo_module_package::store::sha256_file;
    use std::sync::Mutex;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "echo-module-package-core-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 造一个「已打包目录」形状的包（module.toml + 本平台入口 + sha256）。
    fn make_package(root: &Path, id: &str, version: &str) -> PathBuf {
        let pkg = root.join(format!("pkg-{id}"));
        let platform = format!("{}-{}", host_os(), host_arch());
        let bin_dir = pkg.join("bin").join(&platform);
        std::fs::create_dir_all(&bin_dir).unwrap();
        let entry_rel = format!("bin/{platform}/demo");
        std::fs::write(pkg.join(&entry_rel), b"#!/bin/sh\necho demo\n").unwrap();
        let sha = sha256_file(&pkg.join(&entry_rel)).unwrap();
        let manifest = PackageManifest {
            schema: 1,
            id: id.into(),
            name: "演示".into(),
            version: version.into(),
            kind: "tool".into(),
            description: String::new(),
            author: String::new(),
            tag: "outside".into(),
            protocol: None,
            targets: vec![PackageTarget {
                os: host_os().into(),
                arch: host_arch().into(),
                entry: entry_rel,
                sha256: sha,
            }],
            panel_ui: None,
        };
        std::fs::write(pkg.join("module.toml"), manifest.to_toml().unwrap()).unwrap();
        pkg
    }

    struct Harness {
        root: PathBuf,
        config_path: PathBuf,
        store_root: PathBuf,
        events: Arc<Mutex<Vec<BackendEvent>>>,
        reloads: Arc<std::sync::atomic::AtomicUsize>,
        service: Arc<ModulePackageService>,
    }

    fn harness(name: &str) -> Harness {
        let root = temp_root(name);
        let config_path = root.join("core.toml");
        let store_root = root.join("store");
        let events: Arc<Mutex<Vec<BackendEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let reloads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let emit = {
            let events = events.clone();
            Arc::new(move |event: BackendEvent| {
                events.lock().unwrap().push(event);
            })
        };
        let reload: ModuleReloadFn = {
            let reloads = reloads.clone();
            Arc::new(move || {
                reloads.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok("模块配置已重载".to_string()) })
            })
        };
        let modules = Arc::new(agent_module_host::ModuleHost::new());
        let service = ModulePackageService::with_roots(
            config_path.clone(),
            ModuleStore::new(store_root.clone()),
            root.join("work"),
            reload,
            modules,
            emit,
        );
        Harness {
            root,
            config_path,
            store_root,
            events,
            reloads,
            service,
        }
    }

    #[test]
    fn discover_crate_finds_layouts_and_rejects_ambiguity() {
        let root = temp_root("discover");
        let direct = root.join("direct");
        std::fs::create_dir_all(&direct).unwrap();
        std::fs::write(direct.join("module.toml"), "id = \"x\"\nname = \"x\"\n").unwrap();
        assert_eq!(discover_crate_dir(&direct).unwrap(), direct);

        let repo = root.join("repo");
        let crate_dir = repo.join("crates").join("agent-module-x");
        std::fs::create_dir_all(&crate_dir).unwrap();
        std::fs::write(crate_dir.join("module.toml"), "id = \"x\"\nname = \"x\"\n").unwrap();
        assert_eq!(discover_crate_dir(&repo).unwrap(), crate_dir);

        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(discover_crate_dir(&empty).is_err());

        let other = repo.join("crates").join("agent-module-y");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("module.toml"), "id = \"y\"\nname = \"y\"\n").unwrap();
        assert!(
            discover_crate_dir(&repo).is_err(),
            "多个 crate 必须让用户选到具体一个"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn install_dir_package_writes_row_reloads_and_reports() {
        let h = harness("install");
        let modules_toml = h.config_path.with_file_name("modules.toml");
        std::fs::write(
            &modules_toml,
            "# 用户注释\n[[module]]\nid = \"echo-agent.demo\"\nkind = \"stdio\"\nname = \"演示\"\nenabled = true\ncommand = \"/old\"\n\n[module.config]\ndata_dir = \"/keep\"\n",
        )
        .unwrap();
        let pkg = make_package(&h.root, "echo-agent.demo", "0.2.0");

        let service = h.service.clone();
        service
            .install(ModuleSource::Dir {
                path: pkg.display().to_string(),
            })
            .await;

        let record = ModuleStore::new(h.store_root.clone())
            .read_record("echo-agent.demo")
            .expect("安装记录");
        assert_eq!(record.version, "0.2.0");
        assert!(Path::new(&record.entry).is_file());
        // 安装记录存的是结构化来源（面板「安装方式」那一行的数据源）。
        assert_eq!(record.source.kind, "dir");
        assert_eq!(record.source.detail, pkg.display().to_string());
        let infos = install_infos_from(&ModuleStore::new(h.store_root.clone()));
        assert_eq!(infos.len(), 1, "{infos:?}");
        assert_eq!(infos[0].0, "echo-agent.demo");
        assert_eq!(infos[0].1.kind, "dir");
        assert_eq!(infos[0].1.detail, pkg.display().to_string());
        assert!(infos[0].1.installed_at > 0);
        let text = std::fs::read_to_string(&modules_toml).unwrap();
        assert!(text.contains("# 用户注释"), "{text}");
        assert!(text.contains("/keep"), "config 表必须保留：{text}");
        assert!(text.contains(&record.entry), "命令要指向新入口：{text}");
        assert_eq!(
            h.reloads.load(Ordering::SeqCst),
            1,
            "安装后必须触发一次重载"
        );

        let events = h.events.lock().unwrap();
        assert!(
            events.iter().any(|event| matches!(
                event,
                BackendEvent::ModuleInstallProgress {
                    done: true,
                    ok: true,
                    ..
                }
            )),
            "应有一条 done=true 的进度：{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, BackendEvent::Notice { ok: true, .. })),
            "成功要有 Notice：{events:?}"
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, BackendEvent::ModulesList { .. })));
        let _ = std::fs::remove_dir_all(&h.root);
    }

    #[tokio::test]
    async fn uninstall_removes_store_and_row() {
        let h = harness("uninstall");
        let pkg = make_package(&h.root, "echo-agent.demo", "0.2.0");
        h.service
            .clone()
            .install(ModuleSource::Dir {
                path: pkg.display().to_string(),
            })
            .await;

        h.service
            .clone()
            .uninstall("echo-agent.demo".to_string())
            .await;
        let store = ModuleStore::new(h.store_root.clone());
        assert!(store.read_record("echo-agent.demo").is_none());
        assert!(!store.module_dir("echo-agent.demo").exists());
        assert!(
            install_infos_from(&store).is_empty(),
            "卸载后安装信息必须消失"
        );
        let text = std::fs::read_to_string(h.config_path.with_file_name("modules.toml")).unwrap();
        assert!(!text.contains("echo-agent.demo"), "{text}");
        assert!(h
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, BackendEvent::Notice { ok: true, .. })));
        let _ = std::fs::remove_dir_all(&h.root);
    }

    #[tokio::test]
    async fn uninstall_refuses_builtin_module() {
        let h = harness("builtin");
        std::fs::write(
            h.config_path.with_file_name("modules.toml"),
            "[[module]]\nid = \"echo-agent.kernel\"\nkind = \"builtin\"\nname = \"内核\"\nenabled = true\n",
        )
        .unwrap();
        h.service
            .clone()
            .uninstall("echo-agent.kernel".to_string())
            .await;
        let events = h.events.lock().unwrap();
        let notice = events.iter().find_map(|event| match event {
            BackendEvent::Notice { ok, message, .. } => Some((*ok, message.clone())),
            _ => None,
        });
        let (ok, message) = notice.expect("应有 Notice");
        assert!(!ok, "{message}");
        assert!(message.contains("内置"), "{message}");
        let _ = std::fs::remove_dir_all(&h.root);
    }

    #[tokio::test]
    async fn install_then_reader_refuses_tampered_package() {
        let h = harness("tampered");
        let pkg = make_package(&h.root, "echo-agent.demo", "0.2.0");
        let platform = format!("{}-{}", host_os(), host_arch());
        std::fs::write(pkg.join(format!("bin/{platform}/demo")), b"tampered").unwrap();
        h.service
            .clone()
            .install(ModuleSource::Dir {
                path: pkg.display().to_string(),
            })
            .await;
        let events = h.events.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            BackendEvent::Notice { ok: false, message, .. } if message.contains("sha256")
        )));
        assert_eq!(h.reloads.load(Ordering::SeqCst), 0, "失败不得触发重载");
        let _ = std::fs::remove_dir_all(&h.root);
    }
}

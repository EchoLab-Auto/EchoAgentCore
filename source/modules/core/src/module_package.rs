//! 模块包安装 / 卸载（面板「设置 → 模块 → 添加模块 / 卸载」的后端）。
//!
//! 包目录 → 校验和不可变发布 → 登记配置 → 重载并核对目标 → 更新可选界面及清理旧代次。
//! 配置停用的条目只登记，不伪造运行成功，不清理旧版本。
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
//! `ModulesList`。每个服务一次只接受一个任务；同一工作根下按模块保留待恢复标记。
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
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::Arc;

mod build_policy;
mod inventory;
mod panel_assets;
pub(crate) use inventory::installations;

use crate::module_receipt::ReconcileFn;
use agent_module_management::protocol::{BackendEvent, ModuleSource};
use echo_module_package::archive;
use echo_module_package::manifest::{host_arch, host_os, PackageManifest};
use echo_module_package::modules_toml;
use echo_module_package::pack::{pack_crate, PackOptions};
use echo_module_package::store::{InstallRecord, InstallSource, ModuleStore};

/// 生命周期只属于一次请求；不能依赖来源字符串或全局的最后一条进度。
struct InstallTask {
    id: String,
    label: String,
    module_id: Option<String>,
}

impl InstallTask {
    fn new(source: &ModuleSource) -> Self {
        let label = match source {
            ModuleSource::Git { url, branch }
                if build_policy::validate_git_source(url, branch.as_deref()).is_err() =>
            {
                "git:地址无效".into()
            }
            _ => install_source_of(source).label(),
        };
        Self {
            id: format!("{}-{}", std::process::id(), unique_suffix()),
            label,
            module_id: None,
        }
    }
}

/// 安装任务互斥闸：同一时刻只跑一个（再来的直接回一条 Notice 拒绝）。
pub struct ModulePackageService {
    config_path: PathBuf,
    store: ModuleStore,
    work_root: PathBuf,
    reload: ReconcileFn,
    modules: Arc<agent_module_host::ModuleHost>,
    emit: Arc<dyn Fn(BackendEvent) + Send + Sync>,
    busy: tokio::sync::Mutex<()>,
}

impl ModulePackageService {
    /// 组合根接线用构造：存储区 / 临时区从 Core 数据根推导。
    pub fn new(
        config_path: PathBuf,
        reload: ReconcileFn,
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
        reload: ReconcileFn,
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
            busy: tokio::sync::Mutex::new(()),
        })
    }

    fn modules_toml_path(&self) -> PathBuf {
        self.config_path.with_file_name("modules.toml")
    }

    /// 安装一个模块（后台任务本体：进度 / 回执 / 清单刷新都在这里发）。
    pub async fn install(self: Arc<Self>, source: ModuleSource) {
        let mut task = InstallTask::new(&source);
        let Ok(_busy) = self.busy.try_lock() else {
            self.notice(
                false,
                format!(
                    "已有模块安装 / 卸载任务在进行中，{} 的安装已忽略",
                    task.label
                ),
            );
            return;
        };
        self.progress(&task, "resolve", "开始安装…", false, true);
        let result = self.install_inner(&source, &mut task).await;
        match result {
            Ok(message) => {
                self.progress(&task, "done", &message, true, true);
                self.notice(true, message);
            }
            Err(error) => {
                self.progress(&task, "done", &error, true, false);
                self.notice(false, format!("模块安装失败：{error}"));
            }
        }
        self.emit_modules_list();
    }

    /// 卸载一个模块（后台任务本体）。
    pub async fn uninstall(self: Arc<Self>, id: String) {
        let Ok(_busy) = self.busy.try_lock() else {
            self.notice(
                false,
                format!("已有模块安装 / 卸载任务在进行中，{id} 的卸载已忽略"),
            );
            return;
        };
        let result = self.uninstall_inner(&id).await;
        match result {
            Ok(message) => self.notice(true, message),
            Err(error) => self.notice(false, format!("模块卸载失败：{error}")),
        }
        self.emit_modules_list();
    }

    async fn install_inner(
        self: &Arc<Self>,
        source: &ModuleSource,
        task: &mut InstallTask,
    ) -> Result<String, String> {
        std::fs::create_dir_all(&self.work_root)
            .map_err(|error| format!("创建 {} 失败：{error}", self.work_root.display()))?;
        let work = self.work_root.join(format!(
            "install-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&work)
            .map_err(|error| format!("创建 {} 失败：{error}", work.display()))?;
        let result = self.install_in_work(source, task, &work).await;
        let _ = std::fs::remove_dir_all(&work);
        result
    }

    // 放在单次 work 和版本目录之外，避免清理工作区或升级时丢失标记。
    // 只用已校验的 id 命名；不存来源、错误内容或配置快照。
    fn pending_marker(&self, id: &str) -> PathBuf {
        self.work_root.join(format!("pending-{id}"))
    }

    fn recovery_hint(&self, id: &str) -> String {
        format!(
            "{id} 待恢复：请先确认无进行中的任务，核对 modules.toml 中该模块的入口、install.json、版本目录及面板扩展，修正并重载确认后再移除空标记目录 {}",
            self.pending_marker(id).display()
        )
    }

    // 同一 work_root 下不同服务也必须互斥。不要用 Drop 自动清理：任务取消时
    // spawn_blocking 仍可能在写，且重载失败可能已部分生效。
    fn claim_marker(&self, id: &str) -> Result<(), String> {
        echo_module_package::manifest::validate_module_id(id)?;
        let marker = self.pending_marker(id);
        std::fs::create_dir_all(&self.work_root)
            .and_then(|_| std::fs::create_dir(&marker))
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    format!(
                        "未重复安装或卸载：任务进行中或标记已存在；{}",
                        self.recovery_hint(id)
                    )
                } else {
                    format!(
                        "创建待恢复标记 {} 失败，未执行安装或卸载：{e}",
                        marker.display()
                    )
                }
            })
    }

    fn release_marker(&self, id: &str, outcome: &str) -> Result<(), String> {
        // 永不递归清理标记，遇到未知内容留给人工核对。
        std::fs::remove_dir(self.pending_marker(id)).map_err(|e| {
            format!(
                "{outcome}，但待恢复标记清理失败：{e}；{}",
                self.recovery_hint(id)
            )
        })
    }

    async fn install_in_work(
        self: &Arc<Self>,
        source: &ModuleSource,
        task: &mut InstallTask,
        work: &Path,
    ) -> Result<String, String> {
        // ① 来源 → 包目录
        let package_dir = self.resolve_package_dir(source, work, task).await?;

        // ② 存储层校验通过后，以同一份清单的 id 在首个写操作前占位。
        let manifest = PackageManifest::load(&package_dir.join("module.toml"))?;
        task.module_id = Some(manifest.id.clone());
        if let Some(ui) = &manifest.panel_ui {
            if ui.sdk_version != echo_defs::panel_ui::PANEL_UI_SDK_VERSION {
                return Err(format!("面板 SDK {} 与宿主不兼容", ui.sdk_version));
            }
        }
        echo_module_package::manifest::validate_module_id(&manifest.id)?;
        let previous_ui = self
            .store
            .read_record(&manifest.id)
            .filter(|r| r.panel_ui.is_some());
        if manifest.panel_ui.is_some() || previous_ui.is_some() {
            panel_assets::preflight(&self.config_path, &manifest.id)?;
        }
        let service = Arc::clone(self);
        let pkg = package_dir.clone();
        let install_source = install_source_of(source);
        self.progress(task, "verify", "校验包内容与 sha256…", false, true);
        let record = tokio::task::spawn_blocking(move || {
            if let Some(protocol) = manifest.protocol {
                let current = echo_module_host::api::PROTOCOL_VERSION;
                if !echo_module_host::api::compatible(current, protocol) {
                    return Err(format!("模块协议版本 {protocol} 不兼容（当前 {current}）"));
                }
            }
            let mut claimed = None;
            let result = service
                .store
                .install_with_claim(&pkg, install_source, |id| {
                    if id != manifest.id {
                        return Err("安装期间模块身份已改变".into());
                    }
                    service.check_owner(id, true)?;
                    service.claim_marker(id)?;
                    claimed = Some(id.to_owned());
                    Ok(())
                });
            match (result, claimed) {
                (Err(error), Some(id)) => Err(format!("{error}；{}", service.recovery_hint(&id))),
                (result, _) => result,
            }
        })
        .await
        .map_err(|e| format!("安装任务异常，请检查待恢复标记：{e}"))??;
        let pending = |e: String| {
            format!(
                "{e}；保留现有文件和配置；{}",
                self.recovery_hint(&record.id)
            )
        };
        self.progress(
            task,
            "install",
            format!("已落盘 {} v{}", record.id, record.version),
            false,
            true,
        );

        // ④ modules.toml 登记（保格式、只动这一行）
        let modules_toml = self.modules_toml_path();
        modules_toml::upsert_row(&modules_toml, &record.id, &record.name, &record.entry)
            .map_err(pending)?;

        // ⑤ 对账重载（起新模块 / 停旧模块 / 热替换）
        self.progress(task, "reload", "重载模块配置…", false, true);
        let receipt = (self.reload)().await.map_err(|error| {
            // 重载可能部分生效，且配置写锁已释放。不能据旧快照推断当前
            // 行、安装记录或 UI 的归属；不做补偿写入，也不清理任何版本。
            pending(format!("{} v{} 已落盘并写入 modules.toml，但重载失败：{error}；运行状态未确认，未回滚配置或删除文件",record.id,record.version))
        })?;
        let current = modules_toml::find_row(&modules_toml, &record.id).map_err(pending)?;
        if !current
            .as_ref()
            .is_some_and(|row| row.kind == "stdio" && row.command.as_ref() == Some(&record.entry))
            || self.store.read_record(&record.id).as_ref() != Some(&record)
        {
            return Err(pending(
                "重载期间模块入口或安装记录已改变，未清理旧版本".into(),
            ));
        }
        let disabled = current.as_ref().is_some_and(|r| !r.enabled);
        let summary = if disabled {
            receipt.disabled(&record.id).map_err(pending)?;
            "配置仍为停用，未启动或清理旧版本".to_string()
        } else {
            receipt.installed(&record).map_err(pending)?
        };
        // 停用条目再次启用时只经过重载器，安装时也要发布完整资源。
        let panel_note = if record.panel_ui.is_some() {
            panel_assets::install(
                &self.config_path,
                &self.store.version_dir(&record.id, &record.version),
                &record,
            )
            .map_err(|e| pending(format!("模块已登记，但面板界面未完整发布：{e}")))?;
            "（面板资源已发布）"
        } else {
            if let Some(previous) = previous_ui {
                panel_assets::uninstall(&self.config_path, &previous).map_err(pending)?;
            }
            ""
        };
        if disabled {
            self.release_marker(&record.id, "已登记，保留停用状态")?;
            return Ok(format!("{} 已安装{panel_note}，{summary}", record.id));
        }
        self.store
            .prune_versions(&record.id, &record.version)
            .map_err(pending)?;
        self.release_marker(&record.id, "安装和重载已成功")?;
        Ok(format!(
            "已安装 {} v{}{}；{summary}",
            record.id, record.version, panel_note
        ))
    }

    /// 把三种来源收束成「一个包目录」。
    async fn resolve_package_dir(
        &self,
        source: &ModuleSource,
        work: &Path,
        task: &InstallTask,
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
                    self.progress(task, "install", "使用已打包目录", false, true);
                    Ok(crate_dir)
                } else {
                    // 源码仓：构建后打包
                    self.pack_source(&crate_dir, work, task).await
                }
            }
            ModuleSource::Git { url, branch } => {
                build_policy::validate_git_source(url, branch.as_deref())?;
                build_policy::check_source_build()?;
                self.progress(task, "clone", format!("克隆 {url} …"), false, true);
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
                    task,
                    "clone",
                    format!("已克隆 {}（{}）", url, commit),
                    false,
                    true,
                );
                let crate_dir = discover_crate_dir(&clone_dir)?;
                self.pack_source(&crate_dir, work, task).await
            }
            ModuleSource::Package { path } => {
                let archive_path = PathBuf::from(path.trim());
                if !archive_path.is_file() {
                    return Err(format!("二进制包不存在：{}", archive_path.display()));
                }
                self.progress(task, "resolve", "解包二进制包…", false, true);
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
                    task,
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
    async fn pack_source(
        &self,
        crate_dir: &Path,
        work: &Path,
        task: &InstallTask,
    ) -> Result<PathBuf, String> {
        build_policy::check_source_build()?;
        let manifest = PackageManifest::load(&crate_dir.join("module.toml"))?;
        self.check_owner(&manifest.id, true)?;
        let out_dir = work.join("pack-out");
        let crate_dir_owned = crate_dir.to_path_buf();
        let out_owned = out_dir.clone();
        self.progress(
            task,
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
            task,
            "build",
            format!("已构建 {} v{}", output.manifest.id, output.manifest.version),
            false,
            true,
        );
        Ok(output.package_dir)
    }

    // 必须早于写包、删配置和设待恢复标记；拒绝不应留下半安装状态。
    fn check_owner(&self, id: &str, install: bool) -> Result<(), String> {
        echo_module_package::manifest::validate_module_id(id)?;
        let row = modules_toml::find_row(&self.modules_toml_path(), id)?;
        let dir = self.store.module_dir(id);
        if dir.is_symlink() {
            return Err("安装目录为符号链接".into());
        }
        // 不能通过覆盖层接管来自其他配置文件的同名条目。
        if self.modules.modules_list().iter().any(|m| {
            m.id == id
                && (m.builtin
                    || m.registration.as_deref() == Some("conflict")
                    || (!m.config_origin.is_empty() && m.config_origin != "modules.toml")
                    || (row.is_none() && m.enabled == Some(true)))
        }) {
            return Err(format!(
                "{id} 为内置模块、其他配置层条目或存在登记冲突，拒绝变更"
            ));
        }
        match self.store.read_record(id) {
            Some(r) if r.source.framework() => {
                Err(format!("{id} 由框架管理，请随框架更新，不能单独覆盖或卸载"))
            }
            Some(r)
                if r.id == id
                    && r.source.panel()
                    && inventory::valid_entry(&self.store, &r)
                    && row.as_ref().is_none_or(|v| {
                        v.kind == "stdio" && v.command.as_deref() == Some(&r.entry)
                    }) =>
            {
                Ok(())
            }
            None if install
                && row.is_none()
                && !dir.try_exists().map_err(|e| e.to_string())?
                && !self.modules.modules_list().iter().any(|m| m.id == id) =>
            {
                Ok(())
            }
            _ => Err(format!(
                "{id} 没有匹配当前入口的面板安装记录，请先核对配置和安装来源"
            )),
        }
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

        self.check_owner(id, false)?;
        if self
            .store
            .read_record(id)
            .is_some_and(|r| r.panel_ui.is_some())
        {
            panel_assets::preflight(&self.config_path, id)?;
        }
        self.claim_marker(id)?;
        let pending = |e: String| {
            format!(
                "卸载可能部分生效：{e}；未进一步清理，{}",
                self.recovery_hint(id)
            )
        };
        let record = self.store.read_record(id);
        if record.as_ref().is_some_and(|r| r.id != id)
            || (record.is_none() && self.store.module_dir(id).exists())
        {
            return Err(pending("无法确认安装目录归属".into()));
        }
        let removed_row = modules_toml::remove_row(&modules_toml, id).map_err(pending)?;
        if record.is_none() && !removed_row {
            self.release_marker(id, "未找到模块")?;
            return Err(format!(
                "没有找到 {id}：它既不是面板安装的模块，也不在 modules.toml 里"
            ));
        }
        let reloaded = (self.reload)()
            .await
            .map_err(pending)?
            .removed(id)
            .map_err(pending)?;
        // 重载成功且记录没被替换才清理文件。重载失败时保留原件供人工恢复。
        if let Some(previous) = &record {
            if modules_toml::find_row(&modules_toml, id)
                .map_err(pending)?
                .is_some()
                || self.store.read_record(id) != record
            {
                return Err(pending("重载期间配置或安装记录已改变".into()));
            }
            // 先核对 UI 归属；不能删完包才发现扩展不归当前管理器所有。
            panel_assets::uninstall(&self.config_path, previous).map_err(pending)?;
            self.store.uninstall(id).map_err(pending)?;
        }
        self.release_marker(id, "卸载和重载已成功")?;
        Ok(format!("已卸载 {id}；{reloaded}"))
    }

    fn emit_modules_list(&self) {
        // 重载发生在事务标记释放之前。结束和异常两条路径都要重新投影最终登记状态。
        self.modules
            .set_installations(inventory::snapshot(&self.store, &self.work_root));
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
        task: &InstallTask,
        stage: &str,
        message: impl Into<String>,
        done: bool,
        ok: bool,
    ) {
        (self.emit)(BackendEvent::ModuleInstallProgress {
            source: task.label.clone(),
            task_id: Some(task.id.clone()),
            module_id: task.module_id.clone(),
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

fn sync_framework(
    store: &ModuleStore,
    work: &Path,
    root: &Path,
) -> std::collections::HashSet<String> {
    let mut verified = std::collections::HashSet::new();
    if root.is_symlink() {
        return verified;
    }
    let Ok(dirs) = std::fs::read_dir(root) else {
        return verified;
    };
    for dir in dirs.flatten() {
        let entry = dir.path().join(dir.file_name());
        let Some(key) = entry
            .file_name()
            .and_then(|v| v.to_str())
            .and_then(|n| n.strip_prefix("agent-module-"))
        else {
            continue;
        };
        if !entry.with_extension("origin").is_file() {
            continue;
        }
        let marker = work.join(format!("pending-echo-agent.{key}"));
        if std::fs::create_dir_all(work)
            .and_then(|_| std::fs::create_dir(&marker))
            .is_err()
        {
            continue;
        }
        match store.register_framework(&entry) {
            Ok(r) => {
                verified.insert(r.id);
            }
            Err(error) => tracing::warn!(%error, "框架模块登记跳过"),
        }
        if let Err(error) = std::fs::remove_dir(&marker) {
            tracing::warn!(%error,"框架模块登记标记清理失败");
        }
    }
    verified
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

    pub(super) fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "echo-module-package-core-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 造一个「已打包目录」形状的包（module.toml + 本平台入口 + sha256）。
    pub(super) fn make_package(root: &Path, id: &str, version: &str) -> PathBuf {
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
        let reload: ReconcileFn = {
            let reloads = reloads.clone();
            let test_store = ModuleStore::new(store_root.clone());
            let config = config_path.with_file_name("modules.toml");
            Arc::new(move || {
                reloads.fetch_add(1, Ordering::SeqCst);
                let active = test_store.records().into_iter().find(|r| {
                    modules_toml::find_row(&config, &r.id)
                        .unwrap()
                        .is_some_and(|row| row.enabled)
                });
                Box::pin(async move { Ok(crate::module_receipt::Receipt::simulated(active)) })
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

        let before = std::fs::read_to_string(&modules_toml).unwrap();
        let id = "echo-agent.demo";
        let source = ModuleSource::Dir {
            path: pkg.display().to_string(),
        };
        let mut rejected = InstallTask::new(&source);
        assert!(h
            .service
            .install_inner(&source, &mut rejected)
            .await
            .is_err());
        // 测试夹具复用同一个事件队列。分开核对拒绝和之后的正常安装。
        let rejected_events = {
            let events = h.events.lock().unwrap();
            assert!(!events.is_empty());
            assert!(events
                .iter()
                .all(|e| matches!(e, BackendEvent::ModuleInstallProgress {
                task_id: Some(task_id), ..
            } if *task_id == rejected.id)));
            events.len()
        };
        assert!(h.service.uninstall_inner(id).await.is_err());
        assert_eq!(std::fs::read_to_string(&modules_toml).unwrap(), before);
        assert!(!h.service.pending_marker(id).exists());
        let old = h
            .service
            .store
            .install_package(&pkg, InstallSource::dir("old"))
            .unwrap();
        std::fs::write(&modules_toml, before.replace("/old", &old.entry)).unwrap();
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
        let infos = inventory::snapshot(&h.service.store, &h.service.work_root);
        assert_eq!(infos.len(), 1, "{infos:?}");
        let info = infos["echo-agent.demo"].info.as_ref().unwrap();
        assert_eq!(info.kind, "dir");
        assert_eq!(info.detail, pkg.display().to_string());
        assert!(info.installed_at > 0);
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
        let progress: Vec<_> = events[rejected_events..]
            .iter()
            .filter_map(|event| match event {
                BackendEvent::ModuleInstallProgress {
                    task_id,
                    module_id,
                    source,
                    ..
                } => Some((task_id, module_id, source)),
                _ => None,
            })
            .collect();
        assert!(progress.len() >= 4);
        assert!(progress[0].0.is_some());
        assert_ne!(progress[0].0.as_deref(), Some(rejected.id.as_str()));
        assert!(progress
            .iter()
            .all(|(task, _, source)| *task == progress[0].0 && *source == progress[0].2));
        assert_eq!(progress.last().unwrap().1.as_deref(), Some(id));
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
    async fn invalid_git_input_never_reaches_progress_or_disk() {
        let h = harness("invalid-git-source");
        h.service
            .clone()
            .install(ModuleSource::Git {
                url: "https://fixture:should-not-appear@example.invalid/repo".into(),
                branch: None,
            })
            .await;
        let events = h.events.lock().unwrap();
        assert!(!format!("{events:?}").contains("should-not-appear"));
        assert!(events.iter().any(|e| matches!(
            e,
            BackendEvent::ModuleInstallProgress {
                done: true,
                ok: false,
                ..
            }
        )));
        assert_eq!(h.reloads.load(Ordering::SeqCst), 0);
        assert!(!h.service.modules_toml_path().exists());
        std::fs::remove_dir_all(h.root).unwrap();
    }

    #[test]
    fn pending_and_corrupt_installs_are_visible_but_never_owned() {
        let h = harness("inventory-conflict");
        let id = "demo.conflict";
        let pkg = make_package(&h.root, id, "1.0.0");
        let rec = h
            .service
            .store
            .install_package(&pkg, InstallSource::dir("local"))
            .unwrap();
        h.service.claim_marker("demo.interrupted").unwrap();
        std::fs::write(&rec.entry, "changed").unwrap();
        h.service.emit_modules_list();
        let rows = h.service.modules.modules_list();
        for (name, expected) in [(id, "conflict"), ("demo.interrupted", "pending")] {
            let row = rows.iter().find(|m| m.id == name).unwrap();
            assert_eq!(row.registration.as_deref(), Some(expected));
            assert_eq!(row.can_uninstall, Some(false));
            assert!(row.install.is_none());
        }
        assert!(h.service.check_owner(id, false).is_err());
        std::fs::remove_dir_all(h.root).unwrap();
    }

    #[test]
    fn disabled_external_module_is_visible_without_a_runtime_handle() {
        let h = harness("disabled-projection");
        let id = "demo.disabled";
        let pkg = make_package(&h.root, id, "1.0.0");
        let record = h
            .service
            .store
            .install_package(&pkg, InstallSource::dir("local"))
            .unwrap();
        let host = &h.service.modules;
        host.set_config_origins([(id, "modules.toml")]);
        crate::modules_runtime::publish_entry_metadata(
            host,
            &h.config_path,
            &[echo_module_host::Definition {
                id: id.into(),
                name: id.into(),
                kind: "stdio".into(),
                enabled: false,
                command: record.entry,
                args: vec![],
                env_keys: vec![],
                error: None,
            }],
        );
        h.service.emit_modules_list();
        let rows = host.modules_list();
        let row = rows.iter().find(|m| m.id == id).unwrap();
        assert_eq!(row.registration.as_deref(), Some("disabled"));
        assert_eq!(row.manager.as_deref(), Some("panel"));
        assert_eq!(row.can_uninstall, Some(true));
        assert!(host.descriptors().is_empty());
        std::fs::remove_dir_all(h.root).unwrap();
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
            inventory::snapshot(&store, &h.service.work_root).is_empty(),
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

    #[tokio::test]
    async fn failed_reload_keeps_files_and_concurrent_edits_until_review() {
        let mut h = harness("pending-reload");
        let id = "echo-agent.demo";
        let source = ModuleSource::Dir {
            path: make_package(&h.root, id, "0.2.0").display().to_string(),
        };
        let config = h.service.modules_toml_path();
        let other = config.clone();
        let reload = std::mem::replace(
            &mut Arc::get_mut(&mut h.service).unwrap().reload,
            Arc::new(move || {
                modules_toml::upsert_row(&other, "other", "other", "/other").unwrap();
                Box::pin(async { Err("simulated failure".into()) })
            }),
        );
        let error = h
            .service
            .install_inner(&source, &mut InstallTask::new(&source))
            .await
            .unwrap_err();
        assert!(error.contains("待恢复") && error.contains("simulated failure"));
        let installed = h.service.store.read_record(id).unwrap();
        assert!(Path::new(&installed.entry).is_file());
        let before = std::fs::read(&config).unwrap();
        assert!(h
            .service
            .install_inner(&source, &mut InstallTask::new(&source))
            .await
            .unwrap_err()
            .contains("未重复"));
        assert!(h
            .service
            .uninstall_inner(id)
            .await
            .unwrap_err()
            .contains("未重复"));
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert!(Path::new(&installed.entry).is_file());
        // 模拟管理员核对后解除标记，再试正常安装。
        std::fs::remove_dir(h.service.pending_marker(id)).unwrap();
        Arc::get_mut(&mut h.service).unwrap().reload = reload;
        h.service
            .install_inner(&source, &mut InstallTask::new(&source))
            .await
            .unwrap();
        assert!(!h.service.pending_marker(id).exists());
        assert!(modules_toml::find_row(&config, "other").unwrap().is_some());
        Arc::get_mut(&mut h.service).unwrap().reload =
            Arc::new(|| Box::pin(async { Err("stop failed".into()) }));
        assert!(h
            .service
            .uninstall_inner(id)
            .await
            .unwrap_err()
            .contains("待恢复"));
        assert!(Path::new(&installed.entry).is_file());
        assert!(h.service.pending_marker(id).is_dir());
        assert!(modules_toml::find_row(&config, "other").unwrap().is_some());
        std::fs::remove_dir_all(h.root).unwrap();
    }

    #[tokio::test]
    async fn marker_excludes_other_service_and_cancel_releases_busy() {
        let mut h = harness("pending-busy");
        let id = "echo-agent.demo";
        let source = ModuleSource::Dir {
            path: make_package(&h.root, id, "0.2.0").display().to_string(),
        };
        let ready = Arc::new(tokio::sync::Notify::new());
        let signal = ready.clone();
        Arc::get_mut(&mut h.service).unwrap().reload = Arc::new(move || {
            signal.notify_one();
            Box::pin(std::future::pending())
        });
        let other = ModulePackageService::with_roots(
            h.config_path.clone(),
            h.service.store.clone(),
            h.root.join("work"),
            h.service.reload.clone(),
            h.service.modules.clone(),
            h.service.emit.clone(),
        );
        let task = tokio::spawn(h.service.clone().install(source));
        tokio::time::timeout(std::time::Duration::from_secs(5), ready.notified())
            .await
            .unwrap();
        assert!(other.claim_marker(id).is_err());
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(h.service.busy.try_lock().is_ok());
        assert!(other.claim_marker(id).is_err());
        std::fs::remove_dir_all(h.root).unwrap();
    }
    #[tokio::test]
    async fn incompatible_declared_protocol_is_rejected_before_writes() {
        let h = harness("bad-protocol");
        let id = "demo.mismatch";
        let pkg = make_package(&h.root, id, "1.0.0");
        let path = pkg.join("module.toml");
        let mut manifest = PackageManifest::load(&path).unwrap();
        manifest.protocol = Some(echo_module_host::api::PROTOCOL_VERSION + 1);
        std::fs::write(path, manifest.to_toml().unwrap()).unwrap();
        let src = ModuleSource::Dir {
            path: pkg.display().to_string(),
        };
        assert!(h
            .service
            .install_inner(&src, &mut InstallTask::new(&src))
            .await
            .unwrap_err()
            .contains("不兼容"));
        assert!(!h.service.pending_marker(id).exists());
        assert!(!h.service.store.module_dir(id).exists());
        assert!(!h.service.modules_toml_path().exists());
        std::fs::remove_dir_all(h.root).unwrap();
    }

    /// 显式指定可信的 stdio 包和隔离数据根；不使用生产配置或已安装模块。
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires ECHO_TEST_UI_PACKAGE (trusted tar.gz) and isolated XDG_DATA_HOME"]
    async fn trusted_ui_archive_lifecycle() {
        use crate::module_receipt::Receipt;
        use crate::modules_runtime::{publish_entry_metadata, start_with_specs};
        let path = std::env::var("ECHO_TEST_UI_PACKAGE").unwrap();
        let mut h = harness("ui-archive");
        let extensions = h.root.join("panel-extensions");
        std::fs::write(h.service.modules_toml_path(),format!(
            "[[module]]\nid = 'echo-agent.panel.web'\nkind = 'builtin'\nenabled = true\n[module.config]\nextensions_dir = '{}'\n",extensions.display()
        )).unwrap();
        assert_eq!(
            panel_assets::extensions_dir(&h.config_path),
            Some(extensions.clone())
        );
        let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
        assert!(data.is_absolute() && data.ends_with("isolated-ui-test"));
        let runtime = Arc::new(
            start_with_specs(&h.config_path, |_| {}, vec![])
                .await
                .unwrap(),
        );
        let rt = runtime.clone();
        let host = h.service.modules.clone();
        let cfg = h.config_path.clone();
        let known = Arc::new(Mutex::new(std::collections::HashSet::new()));
        Arc::get_mut(&mut h.service).unwrap().reload = Arc::new(move || {
            let (rt, host, cfg, known) = (rt.clone(), host.clone(), cfg.clone(), known.clone());
            Box::pin(async move {
                let out = rt.reload().await?;
                let errors = crate::builtin_modules::sync_external_gates(
                    &host,
                    &mut known.lock().unwrap(),
                    &out.view.entries,
                );
                host.set_external_modules(out.view.started.handles.clone());
                publish_entry_metadata(&host, &cfg, &out.view.entries);
                host.set_config_origins(out.origins);
                Ok(Receipt::capture(out.report, &out.view, errors))
            })
        });
        let src = ModuleSource::Package { path };
        let mut task = InstallTask::new(&src);
        h.service.install_inner(&src, &mut task).await.unwrap();
        let id = task.module_id.unwrap();
        h.service.emit_modules_list();
        let row = h
            .service
            .modules
            .modules_list()
            .into_iter()
            .find(|m| m.id == id)
            .unwrap();
        assert_eq!(row.manager.as_deref(), Some("panel"));
        assert_eq!(row.can_uninstall, Some(true));
        assert!(runtime.handle(&id).unwrap().observe().ready());
        let rec = h.service.store.read_record(&id).unwrap();
        let pkg = h.service.store.version_dir(&id, &rec.version);
        let ui = rec.panel_ui.as_deref().unwrap();
        let files = echo_module_package::pack::validate_panel_assets(&pkg, ui).unwrap();
        for rel in &files {
            let file = pkg.join(ui).parent().unwrap().join(rel);
            assert_eq!(
                sha256_file(&file).unwrap(),
                sha256_file(&extensions.join(&id).join(rel)).unwrap()
            );
        }
        h.service.uninstall_inner(&id).await.unwrap();
        assert!(!extensions.join(&id).exists());
        assert!(!h.service.store.module_dir(&id).exists());
        assert!(runtime.handle(&id).is_none());
        runtime.shutdown().await;
        println!(
            "{id}: ready, verified {} UI files, uninstalled",
            files.len()
        );
        std::fs::remove_dir_all(h.root).unwrap();
    }

    /// 用旧版 Fabric 的真实 stdio 对端，串联包发布、加载、逐目标回执与旧文件清理。
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "set FABRIC_LEGACY_PEER to the v0.21.1 echo-module-test-peer executable"]
    async fn legacy_peer_same_version_and_unrelated_failure() {
        use crate::module_receipt::Receipt;
        use crate::modules_runtime::start_with_specs;
        let peer = std::env::var_os("FABRIC_LEGACY_PEER").expect("missing old peer");
        let mut h = harness("legacy");
        let id = format!("legacy.demo.{}", std::process::id());
        let other = format!("legacy.other.{}", std::process::id());
        let path = h.service.modules_toml_path();
        modules_toml::upsert_row(&path, &other, "broken", "/nonexistent/legacy").unwrap();
        let runtime = Arc::new(
            start_with_specs(&h.config_path, |_| {}, vec![])
                .await
                .unwrap(),
        );
        let rt = runtime.clone();
        Arc::get_mut(&mut h.service).unwrap().reload = Arc::new(move || {
            let rt = rt.clone();
            Box::pin(async move {
                let out = rt.reload().await?;
                Ok(Receipt::capture(out.report, &out.view, Default::default()))
            })
        });
        let pkg = make_package(&h.root, &id, "1.0.0");
        let mp = pkg.join("module.toml");
        let mut m = PackageManifest::load(&mp).unwrap();
        let bin = pkg.join(&m.targets[0].entry);
        std::fs::copy(&peer, &bin).unwrap();
        let src = ModuleSource::Dir {
            path: pkg.display().to_string(),
        };
        let mut update = || {
            m.targets[0].sha256 = sha256_file(&bin).unwrap();
            std::fs::write(&mp, m.to_toml().unwrap()).unwrap();
        };
        update();
        let first = h
            .service
            .install_inner(&src, &mut InstallTask::new(&src))
            .await
            .unwrap();
        assert!(first.contains(&other));
        let r1 = h.service.store.read_record(&id).unwrap();
        assert!(runtime.handle(&id).unwrap().observe().ready());
        // 同一版本不同入口内容（旧对端增加事件订阅）。
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nexec '{}' --subscribe-events\n",
                Path::new(&peer).display()
            ),
        )
        .unwrap();
        update();
        h.service
            .install_inner(&src, &mut InstallTask::new(&src))
            .await
            .unwrap();
        let r2 = h.service.store.read_record(&id).unwrap();
        assert_ne!(r2.entry, r1.entry);
        assert!(!Path::new(&r1.entry).exists());
        let observation = runtime.handle(&id).unwrap().observe();
        assert!(observation.ready() && observation.subscriptions.iter().any(|s| s == "peer/ping"));
        assert!(!h.service.pending_marker(&id).exists());
        h.service.uninstall_inner(&id).await.unwrap();
        assert!(runtime.handle(&id).is_none());
        assert!(!Path::new(&r2.entry).exists());
        runtime.shutdown().await;
        for key in [&id, &other] {
            let _ = std::fs::remove_dir(crate::module_config::module_data_dir(key));
        }
        std::fs::remove_dir_all(h.root).unwrap();
    }

    #[tokio::test]
    async fn framework_receipt_lifecycle_and_ownership() {
        let h = harness("framework");
        let id = "echo-agent.demo";
        let root = h.root.join("modules");
        let dir = root.join("agent-module-demo");
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agent-module-demo");
        let sync = || sync_framework(&h.service.store, &h.service.work_root, &root);
        std::fs::write(&bin, b"one").unwrap();
        assert!(sync().is_empty());
        let receipt = |kind: &str| {
            std::fs::write(
                bin.with_extension("origin"),
                format!(
                    "{kind}\n{}\n",
                    echo_module_package::store::sha256_file(&bin).unwrap()
                ),
            )
            .unwrap()
        };
        receipt("framework_binary");
        assert!(sync().contains(id));
        let old = h.service.store.read_record(id).unwrap();
        assert!(sync().contains(id));
        assert_eq!(h.service.store.read_record(id).unwrap(), old);
        let config = h.service.modules_toml_path();
        modules_toml::upsert_row(&config, id, "demo", &old.entry).unwrap();
        let before = std::fs::read(&config).unwrap();
        assert!(h
            .service
            .uninstall_inner(id)
            .await
            .unwrap_err()
            .contains("框架"));
        let src = ModuleSource::Dir {
            path: make_package(&h.root, id, "1.0.0").display().to_string(),
        };
        assert!(h
            .service
            .install_inner(&src, &mut InstallTask::new(&src))
            .await
            .is_err());
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert!(!h.service.pending_marker(id).exists());
        std::fs::write(&bin, b"two").unwrap();
        assert!(sync().is_empty());
        receipt("framework_source");
        assert!(sync().contains(id));
        let new = h.service.store.read_record(id).unwrap();
        assert_ne!(old.sha256, new.sha256);
        assert_eq!(new.source.kind, "framework_source");
        assert!(h.service.store.uninstall(id).is_err());
        std::fs::remove_dir_all(h.root).unwrap();
    }
}

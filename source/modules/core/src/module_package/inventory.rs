//! 只在启动、重载和事务结束时读盘。入口声明不等于管理权限。
use super::{
    build_policy, core_data_root, module_store, sync_framework, InstallRecord, ModuleStore,
};
use agent_module_host::inventory::{Installation, Installations};
use agent_module_management::protocol::ModuleInstallInfo;
use echo_module_package::{manifest::validate_module_id, store::sha256_file};
use std::path::Path;

pub(crate) fn installations() -> Installations {
    snapshot(&module_store(), &core_data_root().join("module-tmp"))
}

// 安装记录丢失、文件变动或路径不属此包时，显示冲突而不是授予面板删除权限。
pub(super) fn valid_entry(store: &ModuleStore, record: &InstallRecord) -> bool {
    let entry = Path::new(&record.entry);
    let Ok(parent) = store.module_dir(&record.id).canonicalize() else {
        return false;
    };
    entry.is_absolute()
        && entry.starts_with(&parent)
        && entry.is_file()
        && entry.canonicalize().is_ok_and(|p| p == entry)
        && sha256_file(entry).is_ok_and(|sha| sha == record.sha256)
}

pub(super) fn snapshot(store: &ModuleStore, work: &Path) -> Installations {
    let verified = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("modules")))
        .map(|root| sync_framework(store, work, &root))
        .unwrap_or_default();
    let mut items = Installations::new();
    for record in store.records() {
        let ok = if record.source.framework() {
            verified.contains(&record.id) && record.entry == record.source.detail
        } else {
            record.source.panel() && valid_entry(store, &record)
        };
        let mut source = record.source;
        if source.kind == "git"
            && build_policy::validate_git_source(&source.detail, source.branch.as_deref()).is_err()
        {
            // 兼容历史记录，绝不在清单里回显可能含凭证的 URL。
            source.detail = "历史仓库地址已隐藏".into();
            source.branch = None;
        }
        items.insert(
            record.id,
            Installation {
                info: ok.then_some(ModuleInstallInfo {
                    kind: source.kind,
                    detail: source.detail,
                    branch: source.branch,
                    installed_at: record.installed_at,
                }),
                entry: record.entry,
                version: record.version,
                name: record.name,
                conflict: !ok,
                pending: false,
            },
        );
    }
    // 空记录、损坏记录与未完成的事务也可见，但不开放覆盖和卸载。
    for (root, prefix) in [(store.root(), ""), (work, "pending-")] {
        if root.is_symlink() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_prefix(prefix)) else {
                continue;
            };
            if validate_module_id(id).is_err() {
                continue;
            }
            if prefix.is_empty() {
                items.entry(id.to_owned()).or_insert_with(|| Installation {
                    conflict: true,
                    ..Default::default()
                });
            } else {
                items.entry(id.to_owned()).or_default().pending = true;
            }
        }
    }
    items
}

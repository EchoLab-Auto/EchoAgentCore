//! 管理清单：将运行注册表、已发布配置、安装记录按 id 合并。不创建可执行的占位模块。
use crate::{repo_origin, scope, MANAGEMENT_PANEL_MODULE_ID};
use agent_module_management::protocol::{ModuleInfo, ModuleInstallInfo};
use echo_module::{ModuleDescriptor, ModuleManifest, ModuleRuntime};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Default)]
pub struct Installation {
    pub info: Option<ModuleInstallInfo>,
    pub name: String,
    pub version: String,
    pub entry: String,
    pub pending: bool,
    pub conflict: bool,
}
pub type Installations = BTreeMap<String, Installation>;

#[derive(Default)]
pub(crate) struct Inventory {
    pub installed: Installations,
    pub configured: Vec<ModuleDescriptor>,
    pub origins: HashMap<String, String>,
}

impl Inventory {
    pub fn blocked(&self, id: &str) -> bool {
        self.installed
            .get(id)
            .is_some_and(|r| r.pending || r.conflict)
    }

    pub fn project(&self, mut rows: Vec<ModuleDescriptor>) -> Vec<ModuleInfo> {
        // 维持运行清单的顺序；补上没有门控壳的停用、失败条目与已安装未配置的包。
        let mut known: HashSet<_> = rows.iter().map(|d| d.id.clone()).collect();
        for d in &self.configured {
            if known.insert(d.id.clone()) {
                let mut d = d.clone();
                d.config_origin = self.origins.get(&d.id).cloned().unwrap_or_default();
                if d.enabled && d.error.is_none() {
                    d.error = Some("配置已启用，但模块尚未挂载".into());
                }
                rows.push(d);
            }
        }
        let mut output: Vec<_> = rows.into_iter().map(|d| self.row(d, true)).collect();
        for (id, r) in &self.installed {
            if known.contains(id) {
                continue;
            }
            let name = if r.name.is_empty() { id } else { &r.name };
            let manifest = ModuleManifest::builtin(id, name, &r.version, "", "")
                .with_builtin_flag(false)
                .with_tag("outside")
                .with_runtime(ModuleRuntime::Subprocess);
            let mut d = ModuleDescriptor::from(&manifest);
            d.enabled = false;
            d.command.clone_from(&r.entry);
            output.push(self.row(d, false));
        }
        output
    }

    fn row(&self, mut d: ModuleDescriptor, configured: bool) -> ModuleInfo {
        let record = self.installed.get(&d.id);
        let mut registration = if !configured {
            "unconfigured"
        } else if d.enabled {
            "active"
        } else {
            "disabled"
        };
        let mut manager = if d.builtin {
            "builtin"
        } else if !d.command.is_empty() {
            "unmanaged"
        } else {
            "unknown"
        };
        let mut install = None;
        let mut can_uninstall = false;
        if let Some(r) = record {
            let mismatch = !r.entry.is_empty() && d.command != r.entry;
            if r.pending {
                registration = "pending";
                manager = "unknown";
            } else if r.conflict || mismatch || d.builtin {
                registration = "conflict";
                if !d.builtin {
                    manager = "unknown";
                }
            } else if let Some(info) = &r.info {
                match info.kind.as_str() {
                    "framework_source" | "framework_binary" if d.command == info.detail => {
                        manager = "framework"
                    }
                    "dir" | "git" | "package" | "upload" => {
                        manager = "panel";
                        can_uninstall = !r.entry.is_empty()
                            && d.runtime == "subprocess"
                            && d.id != MANAGEMENT_PANEL_MODULE_ID
                            && configured
                            && d.config_origin == "modules.toml";
                    }
                    _ => manager = "unknown",
                }
                if manager != "unknown" {
                    install = Some(info.clone());
                    if d.version.is_empty() {
                        d.version.clone_from(&r.version);
                    }
                    if d.name == d.id && !r.name.is_empty() {
                        d.name.clone_from(&r.name);
                    }
                }
            }
        }
        let gating = scope::scope_of_kind(&d.kind).as_str().to_string();
        let repo_origin = repo_origin::of(&d.id, d.builtin).to_string();
        ModuleInfo {
            manager: Some(manager.into()),
            registration: Some(registration.into()),
            enabled: Some(d.enabled),
            can_uninstall: Some(can_uninstall),
            id: d.id,
            name: d.name,
            version: d.version,
            kind: d.kind,
            description: d.description,
            tag: d.tag,
            author: d.author,
            builtin: d.builtin,
            runtime: d.runtime,
            repo_origin,
            package: d.package,
            gating,
            error: d.error,
            config_origin: d.config_origin,
            state: d.state,
            restarts: d.restarts,
            generation: d.generation,
            source_path: d.source_path,
            command: d.command,
            args: d.args,
            env_keys: d.env_keys,
            required_services: d.required_services,
            // 真实来源：模块清单的 `provides`（模块自己声明）。
            // 此前这里读一张硬编码表（4 个模块），与真实 `provide`
            // 调用是两处独立源——新增模块没人会记得补。
            provides_services: d.provided_services,
            optional_services: d.optional_services,
            pending_services: d.pending_services,
            subscribed_events: d.subscribed_events,
            install,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: &str, enabled: bool, entry: &str) -> ModuleDescriptor {
        let manifest = ModuleManifest::builtin(id, id, "", "tool", "")
            .with_runtime(ModuleRuntime::Subprocess)
            .with_builtin_flag(false);
        let mut d = ModuleDescriptor::from(&manifest);
        d.command = entry.into();
        d.config_origin = "modules.toml".into();
        d.enabled = enabled;
        d
    }
    fn panel() -> Installation {
        Installation {
            entry: "/owned".into(),
            info: Some(ModuleInstallInfo {
                kind: "dir".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    #[test]
    fn inventory_merges_by_id_without_creating_a_runtime() {
        let mut inventory = Inventory {
            configured: vec![
                row("manual", true, "/bin/local"),
                row("disabled", false, "/owned"),
                row("broken", true, "/missing"),
            ],
            ..Default::default()
        };
        inventory
            .origins
            .insert("disabled".into(), "modules.toml".into());
        for id in ["disabled", "unconfigured", "changed", "pending"] {
            inventory.installed.insert(id.into(), panel());
        }
        inventory.installed.get_mut("pending").unwrap().pending = true;
        let rows = inventory.project(vec![
            row("manual", true, "/bin/local"),
            row("changed", true, "/other"),
        ]);
        assert_eq!(rows.len(), 6);
        let get = |id: &str| rows.iter().find(|m| m.id == id).unwrap();
        assert_eq!(get("manual").manager.as_deref(), Some("unmanaged"));
        assert_eq!(get("manual").can_uninstall, Some(false));
        assert_eq!(get("disabled").registration.as_deref(), Some("disabled"));
        assert_eq!(get("disabled").enabled, Some(false));
        assert_eq!(get("disabled").can_uninstall, Some(true));
        assert!(get("broken").error.is_some());
        assert_eq!(
            get("unconfigured").registration.as_deref(),
            Some("unconfigured")
        );
        assert_eq!(get("pending").registration.as_deref(), Some("pending"));
        assert_eq!(get("changed").registration.as_deref(), Some("conflict"));
        for id in ["pending", "changed"] {
            assert!(get(id).install.is_none());
            assert_eq!(get(id).can_uninstall, Some(false));
        }
    }
}

//! 模块重载的结构化结果。配置/调度错误属于整轮；单模块故障由目标单独判定。
use echo_module_host::{ReconcileReport, RuntimeView};
use echo_module_package::store::InstallRecord;
use std::collections::BTreeMap;
use std::sync::Arc;

pub type ReconcileFn = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Receipt, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Default)]
pub struct Receipt {
    pub report: ReconcileReport,
    // 只保留确实在提供服务的入口及其成功握手时的修订，不能用磁盘记录冒充。
    active: BTreeMap<String, (String, String)>,
    present: std::collections::BTreeSet<String>,
    // 后端声称提供界面但包里没有（或相反），都不能报完整安装成功。
    panel: BTreeMap<String, Result<(), String>>,
    pub projection_errors: BTreeMap<String, String>,
}
impl Receipt {
    pub fn capture(
        report: ReconcileReport,
        view: &RuntimeView,
        projection_errors: BTreeMap<String, String>,
    ) -> Self {
        let mut result = Self {
            report,
            projection_errors,
            ..Default::default()
        };
        result
            .present
            .extend(view.entries.iter().map(|e| e.id.clone()));
        for handle in &view.started.handles {
            let id = handle.module_id();
            result.present.insert(id.to_owned());
            for contribution in handle.contributions() {
                let echo_module_host::api::Contribution::Custom {
                    kind,
                    name,
                    payload,
                } = contribution
                else {
                    continue;
                };
                if kind != echo_defs::panel_ui::PANEL_UI_CONTRIBUTION_KIND {
                    continue;
                }
                let ui = echo_defs::panel_ui::PanelUiContribution::from_payload(&name, &payload);
                let check = if result.panel.contains_key(id)
                    || ui.id != id
                    || ui.bundle != format!("panel-extensions/{id}/index.js")
                    || ui.sdk_version != echo_defs::panel_ui::PANEL_UI_SDK_VERSION
                {
                    Err(format!("{id} 的界面声明与模块包的扩展路径或 SDK 不匹配"))
                } else {
                    crate::panel_ui::validate(&ui)
                };
                result.panel.insert(id.to_owned(), check);
            }
            let Some(entry) = view.entry(id) else {
                continue;
            };
            let Some(active) = view.active_revision(id) else {
                continue;
            };
            if entry.enabled_external()
                && handle.observe().ready()
                && view.requested_revision(id) == Some(active)
            {
                result
                    .active
                    .insert(id.into(), (entry.command.clone(), active.into()));
            }
        }
        result
    }
    pub fn summary(&self) -> String {
        let r = &self.report;
        let mut summary = format!(
            "模块配置已重载：启动 {} · 停止 {} · 热替换 {} · 重启 {} · 未变 {}",
            r.started.len(),
            r.stopped.len(),
            r.upgraded.len(),
            r.restarted.len(),
            r.unchanged.len()
        );
        let errors = r
            .failed
            .iter()
            .map(|f| format!("{}（{}）: {}", f.module_id, f.action.as_str(), f.error))
            .chain(
                self.projection_errors
                    .iter()
                    .map(|(id, e)| format!("{id}（挂载）: {e}")),
            )
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            summary.push_str(&format!(" · 失败 {}：{}", errors.len(), errors.join("；")));
        }
        summary
    }
    pub fn global(&self) -> Result<String, String> {
        if self.report.failed.is_empty() && self.projection_errors.is_empty() {
            Ok(self.summary())
        } else {
            Err(self.summary())
        }
    }
    fn check(&self, id: &str) -> Result<(), String> {
        if self.report.failed.iter().any(|f| f.module_id == id)
            || self.projection_errors.contains_key(id)
        {
            return Err(self.summary());
        }
        Ok(())
    }
    pub fn installed(&self, r: &InstallRecord) -> Result<String, String> {
        self.check(&r.id)?;
        match (r.panel_ui.is_some(), self.panel.get(&r.id)) {
            (true, Some(Ok(()))) | (false, None) => (),
            (_, Some(Err(e))) => return Err(e.clone()),
            _ => return Err(format!("{} 的界面声明与安装包内容不一致，请重新打包", r.id)),
        }
        if !self
            .active
            .get(&r.id)
            .is_some_and(|(entry, rev)| entry == &r.entry && rev == &r.sha256 && !rev.is_empty())
        {
            return Err(format!(
                "{} 新入口或修订未确认就绪，保留旧版本；{}",
                r.id,
                self.summary()
            ));
        }
        Ok(self.summary())
    }
    pub fn disabled(&self, id: &str) -> Result<(), String> {
        self.check(id)?;
        if self.active.contains_key(id) {
            return Err(format!("{id} 仍有运行中的实例"));
        }
        Ok(())
    }
    pub fn removed(&self, id: &str) -> Result<String, String> {
        self.check(id)?;
        if self.present.contains(id) {
            return Err(format!("{id} 仍在配置或运行集合，保留安装文件"));
        }
        Ok(self.summary())
    }
    #[cfg(test)]
    pub fn simulated(record: Option<InstallRecord>) -> Self {
        let mut receipt = Self::default();
        if let Some(r) = record {
            receipt.present.insert(r.id.clone());
            if r.panel_ui.is_some() {
                receipt.panel.insert(r.id.clone(), Ok(()));
            }
            receipt.active.insert(r.id, (r.entry, r.sha256));
        }
        receipt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_module_host::{ReconcileAction, ReconcileFailure};
    #[test]
    fn target_is_not_global_and_receipt_must_match_entry_and_digest() {
        let mut r = InstallRecord {
            id: "a".into(),
            name: "A".into(),
            version: "1".into(),
            entry: "/a".into(),
            sha256: "aa".into(),
            source: Default::default(),
            installed_at: 0,
            panel_ui: None,
        };
        let mut receipt = Receipt::simulated(Some(r.clone()));
        receipt.report.failed.push(ReconcileFailure {
            module_id: "b".into(),
            action: ReconcileAction::Start,
            error: "failed".into(),
        });
        assert!(receipt.global().is_err());
        assert!(receipt.installed(&r).unwrap().contains("b（start）"));
        assert!(receipt.removed("a").is_err());
        assert!(receipt.removed("b").is_err());
        assert!(receipt.removed("c").is_ok());
        r.panel_ui = Some("panel-ui/index.js".into());
        assert!(receipt.installed(&r).is_err());
        receipt.panel.insert(r.id.clone(), Ok(()));
        assert!(receipt.installed(&r).is_ok());
        r.panel_ui = None;
        assert!(receipt.installed(&r).is_err());
        receipt.panel.clear();
        r.sha256 = "bb".into();
        assert!(receipt.installed(&r).is_err());
        r.sha256 = "aa".into();
        r.entry = "/wrong".into();
        assert!(receipt.installed(&r).is_err());
        r.entry = "/a".into();
        receipt
            .projection_errors
            .insert("a".into(), "gate failed".into());
        assert!(receipt.installed(&r).is_err());
    }
}

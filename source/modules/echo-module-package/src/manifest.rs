//! 模块包清单（`module.toml`）的格式与校验。
//!
//! ## 源码仓的 `module.toml` 与包清单是同一份 schema
//!
//! 模块源码仓里的 `module.toml` 只有身份（`id` / `name` / `kind` /
//! `description` / `tag`，模块自己用 `include_str!` 读去报身份）；打包时补上
//! `version`、`[[target]]`（平台入口 + sha256）、可选的 `[panel_ui]` 与
//! `[panel_assets]`（所有 UI 文件的 sha256），成为
//! **包清单**。同一份 [`PackageManifest`] 解析两者：
//! [`PackageManifest::is_package`] 区分「已打包」（带 `[[target]]`）与「源码
//! 清单」。
//!
//! 未知字段一律忽略（源码清单里的 `builtin` / `requires` / `provides` 等
//! 进程内词汇不参与打包）：包清单只关心**怎么把二进制放上去、怎么校验**。

use std::path::Path;

use fabric_package::manifest::{self, PackageManifest as CommonManifest};
pub use fabric_package::manifest::{
    host_arch, host_os, is_sha256_hex, validate_module_id, validate_platform,
    validate_relative_path, validate_version, PackageTarget, PACKAGE_SCHEMA,
};
use serde::{Deserialize, Serialize};

/// 模块包清单（`module.toml`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WireManifest", into = "WireManifest")]
pub struct PackageManifest {
    /// 格式版本；缺省 1。
    pub schema: u32,
    /// 稳定身份：必须与模块握手时自报的 id 一致（宿主本来就会校验）。
    pub id: String,
    /// 显示名。
    pub name: String,
    /// 包版本（打包时取自 Cargo.toml；模块进程也报同一个版本）。
    pub version: String,
    /// 能力类别（宿主词汇：`tool` / `skill` / …）。
    pub kind: String,
    /// 描述。
    pub description: String,
    /// 作者。
    pub author: String,
    /// 来源标签（`outside` / `inner`）。
    pub tag: String,
    /// 模块帧协议版本（可选；安装时预检）。
    pub protocol: Option<u32>,
    /// 平台入口表：每个平台一条 `[[target]]`。
    pub targets: Vec<PackageTarget>,
    /// 面板 UI 扩展（可选）。
    pub panel_ui: Option<PackagePanelUi>,
}

// 保留 Rust 字面量构造方式。摘要表只属于包的线格式，不能靠公开结构体的
// parse → to_toml 往返保留；安装时从 Fabric 已核对的同一份原文取得它。
pub(crate) type PanelDigests = std::collections::BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
struct WireManifest {
    #[serde(flatten)]
    common: CommonManifest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    panel_ui: Option<PackagePanelUi>,
    /// 相对于 bundle 父目录的文件名 → 小写 SHA-256，含 index.js。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    panel_assets: Option<PanelDigests>,
}

impl From<WireManifest> for PackageManifest {
    fn from(wire: WireManifest) -> Self {
        Self::with_panel(wire.common, wire.panel_ui)
    }
}

impl From<PackageManifest> for WireManifest {
    fn from(value: PackageManifest) -> Self {
        Self {
            common: CommonManifest {
                schema: value.schema,
                id: value.id,
                name: value.name,
                version: value.version,
                kind: value.kind,
                description: value.description,
                author: value.author,
                tag: value.tag,
                protocol: value.protocol,
                targets: value.targets,
            },
            panel_ui: value.panel_ui,
            panel_assets: None,
        }
    }
}

/// 面板 UI 扩展的描述（可选）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackagePanelUi {
    /// 相对包根的 bundle 路径（如 `panel-ui/index.js`）。
    pub bundle: String,
    /// 面板扩展 SDK 版本（与 Panel 的 `sdk_version` 逐字比对）。
    #[serde(default = "default_sdk_version")]
    pub sdk_version: String,
}

fn default_sdk_version() -> String {
    "1".to_string()
}

impl PackagePanelUi {
    /// 先验证原始字符串，再分段；不能让 Path 先把 `//`、`./` 折叠掉。
    pub(crate) fn asset_dir(&self) -> Result<&str, String> {
        validate_relative_path(&self.bundle, "panel_ui.bundle")?;
        let dir = self
            .bundle
            .strip_suffix("/index.js")
            .ok_or("panel_ui.bundle 必须是专用 UI 子目录中的 index.js")?;
        let top = dir.split('/').next().unwrap_or_default();
        if top.eq_ignore_ascii_case("bin")
            || top.eq_ignore_ascii_case("module.toml")
            || dir.split('/').any(|part| part.starts_with('.'))
            || dir.contains(['%', '#'])
        {
            return Err("panel_ui.bundle 必须位于专用 UI 子目录".into());
        }
        if self.sdk_version.trim().is_empty() {
            return Err("panel_ui.sdk_version 不能为空".into());
        }
        Ok(dir)
    }
}

impl PackageManifest {
    pub(crate) fn with_panel(common: CommonManifest, panel_ui: Option<PackagePanelUi>) -> Self {
        Self {
            schema: common.schema,
            id: common.id,
            name: common.name,
            version: common.version,
            kind: common.kind,
            description: common.description,
            author: common.author,
            tag: common.tag,
            protocol: common.protocol,
            targets: common.targets,
            panel_ui,
        }
    }

    pub(crate) fn into_common(self) -> CommonManifest {
        WireManifest::from(self).common
    }

    /// 解析清单文本。
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str::<Self>(text).map_err(|error| format!("module.toml 解析失败：{error}"))
    }

    /// 读一个 `module.toml` 文件。
    pub fn load(path: &Path) -> Result<Self, String> {
        Self::parse(&manifest::read_manifest(path)?)
    }

    /// 序列化公开字段；不含打包时根据实际文件生成的 `[panel_assets]`。
    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|error| format!("module.toml 序列化失败：{error}"))
    }

    pub(crate) fn parse_with_assets(text: &str) -> Result<(Self, Option<PanelDigests>), String> {
        let mut wire: WireManifest =
            toml::from_str(text).map_err(|error| format!("module.toml 解析失败：{error}"))?;
        let assets = wire.panel_assets.take();
        Ok((wire.into(), assets))
    }

    pub(crate) fn into_toml_with_assets(
        self,
        assets: Option<PanelDigests>,
    ) -> Result<String, String> {
        let mut wire = WireManifest::from(self);
        wire.panel_assets = assets;
        toml::to_string(&wire).map_err(|error| format!("module.toml 序列化失败：{error}"))
    }

    /// 是否已经打过包（带 `[[target]]`）。
    pub fn is_package(&self) -> bool {
        !self.targets.is_empty()
    }

    /// 本平台的入口（找不到 = 这个包不支持当前平台）。
    pub fn target_for_host(&self) -> Option<&PackageTarget> {
        self.target_for(host_os(), host_arch())
    }

    /// 指定平台的入口。
    pub fn target_for(&self, os: &str, arch: &str) -> Option<&PackageTarget> {
        manifest::target_for(&self.targets, os, arch)
    }

    /// 按「可直接安装的包」校验：缺字段、路径越界、sha256 形状不对都拒绝。
    pub fn validate_package(&self) -> Result<(), String> {
        self.clone().into_common().validate_package()?;
        if let Some(ui) = &self.panel_ui {
            let dir = ui.asset_dir()?;
            let prefix = format!("{dir}/").to_ascii_lowercase();
            if self
                .targets
                .iter()
                .any(|target| target.entry.to_ascii_lowercase().starts_with(&prefix))
            {
                return Err("panel_ui.bundle 的专用目录不能包含平台入口".into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_package() -> PackageManifest {
        PackageManifest {
            schema: PACKAGE_SCHEMA,
            id: "echo-agent.example".into(),
            name: "示例模块".into(),
            version: "0.2.0".into(),
            kind: "tool".into(),
            description: "示例".into(),
            author: "EchoLab".into(),
            tag: "outside".into(),
            protocol: Some(1),
            targets: vec![PackageTarget {
                os: "linux".into(),
                arch: "x86_64".into(),
                entry: "bin/linux-x86_64/example".into(),
                sha256: "a".repeat(64),
            }],
            panel_ui: Some(PackagePanelUi {
                bundle: "panel-ui/index.js".into(),
                sdk_version: "1".into(),
            }),
        }
    }

    #[test]
    fn package_round_trips_through_toml() {
        let manifest = sample_package();
        let text = manifest.to_toml().expect("serialize");
        assert!(text.contains("[[target]]"), "应写出 [[target]] 表：{text}");
        assert!(text.contains("[panel_ui]"), "应写出 [panel_ui] 表：{text}");
        let parsed = PackageManifest::parse(&text).expect("parse");
        assert_eq!(parsed, manifest);
        parsed.validate_package().expect("校验通过");
    }

    #[test]
    fn source_manifest_parses_as_not_packaged() {
        let text = r#"
id = "echo-agent.checklist"
name = "任务清单"
kind = "tool"
description = "任务清单"
builtin = false
tag = "outside"
optional_requires = ["echo-agent.host.skill_registrar"]
"#;
        let manifest = PackageManifest::parse(text).expect("parse");
        assert_eq!(manifest.id, "echo-agent.checklist");
        assert_eq!(manifest.schema, PACKAGE_SCHEMA);
        assert!(!manifest.is_package());
        assert!(manifest.validate_package().is_err(), "源码清单不能直接装");
    }

    #[test]
    fn invalid_ids_and_paths_are_rejected() {
        assert!(validate_module_id("echo-agent.checklist").is_ok());
        assert!(validate_module_id("../etc").is_err());
        assert!(validate_module_id("a/b").is_err());
        assert!(validate_module_id("").is_err());

        assert!(validate_relative_path("bin/linux-x86_64/x", "entry").is_ok());
        assert!(validate_relative_path("/abs/x", "entry").is_err());
        assert!(validate_relative_path("../x", "entry").is_err());
        assert!(validate_relative_path("a/../../x", "entry").is_err());

        let mut manifest = sample_package();
        manifest.targets[0].sha256 = "xyz".into();
        assert!(manifest.validate_package().is_err());
    }
}

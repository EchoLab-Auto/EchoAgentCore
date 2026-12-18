//! 模块包清单（`module.toml`）的格式与校验。
//!
//! ## 源码仓的 `module.toml` 与包清单是同一份 schema
//!
//! 模块源码仓里的 `module.toml` 只有身份（`id` / `name` / `kind` /
//! `description` / `tag`，模块自己用 `include_str!` 读去报身份）；打包时补上
//! `version`、`[[target]]`（平台入口 + sha256）与可选的 `[panel_ui]`，成为
//! **包清单**。同一份 [`PackageManifest`] 解析两者：
//! [`PackageManifest::is_package`] 区分「已打包」（带 `[[target]]`）与「源码
//! 清单」。
//!
//! 未知字段一律忽略（源码清单里的 `builtin` / `requires` / `provides` 等
//! 进程内词汇不参与打包）：包清单只关心**怎么把二进制放上去、怎么校验**。

use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

/// 当前包清单格式版本。
pub const PACKAGE_SCHEMA: u32 = 1;

/// 当前主机的 `os` 维（与 `[[target]].os` 对齐）。
pub fn host_os() -> &'static str {
    std::env::consts::OS
}

/// 当前主机的 `arch` 维（与 `[[target]].arch` 对齐）。
pub fn host_arch() -> &'static str {
    std::env::consts::ARCH
}

/// 模块包清单（`module.toml`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageManifest {
    /// 格式版本；缺省 1。
    #[serde(default = "default_schema")]
    pub schema: u32,
    /// 稳定身份：必须与模块握手时自报的 id 一致（宿主本来就会校验）。
    pub id: String,
    /// 显示名。
    #[serde(default)]
    pub name: String,
    /// 包版本（打包时取自 Cargo.toml；模块进程也报同一个版本）。
    #[serde(default)]
    pub version: String,
    /// 能力类别（宿主词汇：`tool` / `skill` / …）。
    #[serde(default)]
    pub kind: String,
    /// 描述。
    #[serde(default)]
    pub description: String,
    /// 作者。
    #[serde(default)]
    pub author: String,
    /// 来源标签（`outside` / `inner`）。
    #[serde(default)]
    pub tag: String,
    /// 模块帧协议版本（可选；安装时预检）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<u32>,
    /// 平台入口表：每个平台一条 `[[target]]`。
    #[serde(default, rename = "target", skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<PackageTarget>,
    /// 面板 UI 扩展（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_ui: Option<PackagePanelUi>,
}

fn default_schema() -> u32 {
    PACKAGE_SCHEMA
}

/// 某个平台的包入口。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageTarget {
    /// 目标操作系统（`linux` / `macos` / `windows`）。
    pub os: String,
    /// 目标架构（`x86_64` / `aarch64`）。
    pub arch: String,
    /// 相对**包根**的入口路径（如 `bin/linux-x86_64/agent-module-checklist`）。
    pub entry: String,
    /// 入口文件的 sha256（小写十六进制，64 位）。
    #[serde(default)]
    pub sha256: String,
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

impl PackageManifest {
    /// 解析清单文本。
    pub fn parse(text: &str) -> Result<Self, String> {
        toml::from_str::<Self>(text).map_err(|error| format!("module.toml 解析失败：{error}"))
    }

    /// 读一个 `module.toml` 文件。
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("读取 {} 失败：{error}", path.display()))?;
        Self::parse(&text)
    }

    /// 序列化为 TOML 文本（打包时写包清单）。
    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|error| format!("module.toml 序列化失败：{error}"))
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
        self.targets
            .iter()
            .find(|target| target.os == os && target.arch == arch)
    }

    /// 按「可直接安装的包」校验：缺字段、路径越界、sha256 形状不对都拒绝。
    pub fn validate_package(&self) -> Result<(), String> {
        if self.schema == 0 || self.schema > PACKAGE_SCHEMA {
            return Err(format!(
                "不支持的包格式版本 {}（本机支持到 {}）",
                self.schema, PACKAGE_SCHEMA
            ));
        }
        validate_module_id(&self.id)?;
        if self.name.trim().is_empty() {
            return Err("module.toml 缺少 name".to_string());
        }
        if self.version.trim().is_empty() {
            return Err("module.toml 缺少 version".to_string());
        }
        if self.targets.is_empty() {
            return Err("module.toml 没有 [[target]] 平台入口".to_string());
        }
        for target in &self.targets {
            if target.os.trim().is_empty() || target.arch.trim().is_empty() {
                return Err("[[target]] 需要 os 与 arch".to_string());
            }
            validate_relative_path(&target.entry, "target.entry")?;
            if !is_sha256_hex(&target.sha256) {
                return Err(format!(
                    "[[target]] {}-{} 的 sha256 不是 64 位小写十六进制",
                    target.os, target.arch
                ));
            }
        }
        if let Some(ui) = &self.panel_ui {
            validate_relative_path(&ui.bundle, "panel_ui.bundle")?;
            if ui.sdk_version.trim().is_empty() {
                return Err("panel_ui.sdk_version 不能为空".to_string());
            }
        }
        Ok(())
    }
}

/// 模块 id 必须能直接当目录名：只允许字母数字与 `.` `-` `_`。
pub fn validate_module_id(id: &str) -> Result<(), String> {
    if id.trim().is_empty() {
        return Err("模块 id 不能为空".to_string());
    }
    if id == "." || id == ".." || id.len() > 128 {
        return Err(format!("模块 id `{id}` 不能用作目录名"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(format!(
            "模块 id `{id}` 含非法字符（只允许字母、数字、`.`、`-`、`_`）"
        ));
    }
    Ok(())
}

/// 包内相对路径必须是纯「正常」分段：不得绝对、不得含 `..` / 根 / 盘符。
pub fn validate_relative_path(path: &str, what: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err(format!("{what} 不能为空"));
    }
    let parsed = Path::new(path);
    if parsed.is_absolute() {
        return Err(format!("{what} 必须是相对路径：{path}"));
    }
    let mut normal = 0usize;
    for component in parsed.components() {
        match component {
            Component::Normal(_) => normal += 1,
            _ => return Err(format!("{what} 含非法路径分段：{path}")),
        }
    }
    if normal == 0 {
        return Err(format!("{what} 不是有效路径：{path}"));
    }
    Ok(())
}

/// 是否 64 位小写十六进制 sha256。
pub fn is_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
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

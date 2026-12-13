//! 模块身份（**单一真值**：`module.toml`）。
//!
//! 代码用 `include_str!` 读 `module.toml` 构造 manifest——改标题 / 描述 / id 都
//! 不必改 Rust，且 `serve.rs` 的 `manifest_claim()` 与任何未来的宿主形态读的是
//! 同一份，不会出现"面板显示一个名字、协议上报另一个"。

use echo_module::ModuleManifest;

/// 模块声明文件（身份 + 描述）。
pub const MANIFEST_TOML: &str = include_str!("../module.toml");

/// 模块清单：从 [`MANIFEST_TOML`] 解析，只把版本号留给宿主注入。
pub fn manifest(version: &str) -> ModuleManifest {
    ModuleManifest::from_toml(MANIFEST_TOML, version)
        .expect("agent-module-mcp 的 module.toml 解析失败")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MODULE_ID;

    /// `module.toml` 里的身份必须与 Rust 常量同源：两边漂移会让面板显示一个
    /// id、协议上报另一个。
    #[test]
    fn manifest_matches_module_id() {
        let manifest = manifest("0.0.0-test");
        assert_eq!(manifest.id, MODULE_ID);
        assert_eq!(manifest.kind, "tool");
    }
}

//! # echo-module-package —— 外部模块的包格式与安装存储
//!
//! 外部模块（进程外 stdio 模块）从「一个裸二进制 + 手写 `modules.toml`」升级成
//! **可分发、可校验、可安装**的包。通用清单、归档和不可变发布由 Fabric 提供。
//! 本 crate 保持旧的 CLI 和 Rust 接口，负责宿主特有的元数据、来源权限与持久化：
//!
//! | 谁 | 用什么 |
//! |---|---|
//! | 模块仓的打包工具（`echo-module-pack`） | [`pack::pack_crate`]：构建 → 组装包目录 → 打 tar.gz |
//! | Core 的安装/卸载（面板「添加模块」） | [`store::ModuleStore`]：校验清单 → 解包 → 落存储区 → 写 `modules.toml` |
//! | 测试 / 诊断 | [`manifest::PackageManifest`]、[`archive`] 的安全解包 |
//!
//! ## 包的形状
//!
//! ```text
//! <包根>/
//!   module.toml                         # 包清单（唯一真值）
//!   bin/linux-x86_64/<二进制>            # 每平台入口，见 [[target]]
//!   panel-ui/index.js                   # 可选：面板扩展入口
//!   panel-ui/...                        # 动态分块、样式、字体等运行资源
//! ```
//!
//! `module.toml` 在模块源码仓里本来就有（id / name / kind / description）；
//! 打包时补上 `version`（取 Cargo.toml）、`[[target]]`（平台入口 + sha256）与
//! 可选的 `[panel_ui]`、`[panel_assets]`（相对 UI 目录的路径 → SHA-256）。
//! 安装时核对平台入口与完整 UI 文件集及其摘要，再放进存储区
//! `<data>/echo-agent-core/module-store/<id>/.pkg-sha256-<目录摘要>/`。
//!
//! ## 边界
//!
//! 本 crate **不做**进程启动 / 重载（那是 Core 与 `agent-module-host` 的事），
//! 也不认识 `modules.toml` 的其它语义——只按 id 定位并整行增删
//! （[`modules_toml`]）。
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub use fabric_package::archive;
pub mod manifest;
pub mod modules_toml;
pub mod pack;
pub mod store;

pub use manifest::{PackageManifest, PackagePanelUi, PackageTarget};
pub use pack::{pack_crate, PackOptions, PackOutput};
pub use store::{InstallRecord, InstallSource, ModuleStore};

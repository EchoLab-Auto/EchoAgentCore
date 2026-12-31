//! `echo-module-pack`：把模块源码 crate 打成可安装的模块包。
//!
//! ```text
//! echo-module-pack --crate crates/agent-module-checklist --out dist
//! ```
//!
//! 产物：`dist/<id>-<version>-<os>-<arch>.tar.gz` 与同名包目录。包目录形状见
//! `echo-module-package` 的 crate 文档；把 `.tar.gz` 交给面板「设置 → 模块 →
//! 添加模块 → 二进制包」即可安装。

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use echo_module_package::manifest::{host_arch, host_os};
use echo_module_package::pack::{pack_crate, PackOptions};

#[derive(Debug, Parser)]
#[command(
    name = "echo-module-pack",
    version,
    about = "把模块源码 crate 打成可安装的模块包（目录 + tar.gz）"
)]
struct Cli {
    /// 模块 crate 目录（含 module.toml 与 Cargo.toml 的那一层）。
    #[arg(long = "crate", value_name = "DIR")]
    crate_dir: PathBuf,
    /// 输出目录（缺省当前目录下的 dist/）。
    #[arg(long, default_value = "dist", value_name = "DIR")]
    out: PathBuf,
    /// 目标平台，形如 `linux-x86_64`；缺省 = 当前主机。
    #[arg(long, value_name = "OS-ARCH")]
    target: Option<String>,
    /// 跳过 Cargo 和前端构建（声明 UI 时必须已有 panel-ui/dist/index.js）。
    #[arg(long)]
    no_build: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let (os, arch) = match &cli.target {
        Some(target) => match target.split_once('-') {
            Some((os, arch)) if !os.is_empty() && !arch.is_empty() => {
                (os.to_string(), arch.to_string())
            }
            _ => {
                eprintln!("error: --target 需要形如 linux-x86_64 的值，收到：{target}");
                return ExitCode::from(2);
            }
        },
        None => (host_os().to_string(), host_arch().to_string()),
    };
    let options = PackOptions {
        crate_dir: cli.crate_dir,
        out_dir: cli.out,
        os,
        arch,
        build: !cli.no_build,
    };
    match pack_crate(&options) {
        Ok(output) => {
            println!(
                "module : {} v{}",
                output.manifest.id, output.manifest.version
            );
            println!("package: {}", output.package_dir.display());
            println!("archive: {}", output.archive_path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

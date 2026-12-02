//! 真实网络下的下载验证（一次性诊断用）。
//!
//! 单测能覆盖源列表与续传的分支，但覆盖不了"这台机器此刻的网络到底能不能
//! 把 22 MB 下完"——而后者正是用户踩到的失败（`request or response body
//! error`）。这个 example 用真实设置跑一遍 `install_with_progress`，把每个
//! 阶段的进度打出来，最后报告哈希校验与自检结果。
//!
//! 用法：
//!
//! ```text
//! cargo run -p agent-module-proxy --example probe_download -- [目标目录]
//! ```

use std::path::PathBuf;
use std::time::Instant;

use agent_module_proxy::binary::{install_with_progress, InstallStep};
use agent_module_proxy::settings::Settings;

fn main() {
    let dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| std::env::temp_dir().join("echo-proxy-download-probe").display().to_string()),
    );
    std::fs::create_dir_all(&dir).expect("创建目标目录");

    let settings = Settings::default();
    println!("目标目录：{}", dir.display());
    println!("镜像设置：{:?}（空 = 内置候选）", settings.download_mirror);

    let started = Instant::now();
    let mut last_report = Instant::now();
    let outcome = install_with_progress(&settings, &dir, &mut |step| match step {
        InstallStep::Downloading { downloaded, total } => {
            // 每 500ms 打一行，别把输出刷爆。
            if last_report.elapsed().as_millis() >= 500
                || total.map(|total| downloaded >= total).unwrap_or(false)
            {
                last_report = Instant::now();
                let percent = total
                    .map(|total| format!("{:.1}%", downloaded as f64 / total as f64 * 100.0))
                    .unwrap_or_else(|| "?".into());
                println!(
                    "  下载 {percent}  {:.2} MB / {}  用时 {:?}",
                    downloaded as f64 / 1_048_576.0,
                    total
                        .map(|total| format!("{:.2} MB", total as f64 / 1_048_576.0))
                        .unwrap_or_else(|| "未知".into()),
                    started.elapsed()
                );
            }
        }
        other => println!("  阶段 {other:?}  用时 {:?}", started.elapsed()),
    });

    match outcome {
        Ok(path) => {
            println!("\n成功：{}", path.display());
            println!("总耗时：{:?}", started.elapsed());
            let meta = std::fs::metadata(&path).expect("读安装产物");
            println!("二进制大小：{:.2} MB", meta.len() as f64 / 1_048_576.0);
        }
        Err(error) => {
            println!("\n失败（{:?}）：{error}", started.elapsed());
            std::process::exit(1);
        }
    }
}

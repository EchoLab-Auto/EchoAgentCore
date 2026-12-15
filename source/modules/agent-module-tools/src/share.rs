//! `share_file`：把本机文件放进媒体库，给用户一个**可点击下载**的链接。
//!
//! # 它解决什么
//!
//! 模型能读文件、能写文件，但读到的内容只有它自己看得见——用户想看那份
//! 报告 / 日志 / 生成的 CSV，只能自己按路径去磁盘找。本工具把文件落到
//! **媒体库**（`$ECHO_MEDIA_DIR`，缺省 `~/.local/share/echo-agent-core/media`，
//! 内容哈希命名），并返回面板同源路由 `/media/<id>` 的链接：
//!
//! ```text
//! 已共享：report.pdf（12.3 KB）
//! [下载 report.pdf](/media/3f2a…c1.pdf?name=report.pdf)
//! ```
//!
//! 用户点一下就下载，文件名还是原来的（链条见下）。
//!
//! # 三个设计决定
//!
//! ## 一、落盘而不是内联
//!
//! 大文件内联进消息 = 会话文件、事件流、面板时间线全被撑爆（这是 2026-09
//! 媒体库那次改造的同一个教训：图片曾经以 data URI 贯穿全链路，单张 GIF
//! 就几 MB）。链路上只传引用，字节留在磁盘。
//!
//! ## 二、文件名走查询参数，不落 sidecar
//!
//! 媒体 id 是内容哈希，原名丢了；而下载时浏览器要的是原名。两条路：
//! 写一个 `<id>.name` 旁挂文件，还是把名字放进链接。选后者——旁挂文件在
//! SSH 上游（面板经隧道 `cat` 取文件）场景下要多取一份、还要处理两者不同步；
//! 查询参数则**自描述**：链接本身就带着名字，服务端净化后写进
//! `Content-Disposition`。
//!
//! ## 三、沙箱与敏感目录（安全）
//!
//! 相对路径按工作区根解析、禁止穿越（与 `read_file` 同一约定）；绝对路径是
//! **显式意图**，放行但过敏感目录闸门（`~/.ssh`、`~/.aws`、Core 配置目录…）：
//! 同 uid 能读到不等于该把它摆到 URL 上——这是「整文件外发」这一最直接外泄
//! 形态的卡口，与模块实例的 `send_file` 闸门同一份名单（`sensitive_local_path`）。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use echo_defs::media_store;
use echo_defs::sanitize::sensitive_local_path;
use serde_json::{json, Value};

use crate::{Tool, ToolError};

/// 单个文件落盘上限：直接取媒体库的口径（`media_store::MAX_STORED_BYTES`，3 GiB）。
///
/// 不在本文件再写一个数：两条路径（图片 / 文件）落到同一个目录，容量口径
/// 分开定义只会漂成"图片能存、文件不能"或反过来。
const MAX_BYTES: u64 = media_store::MAX_STORED_BYTES as u64;

pub struct ShareFileTool {
    /// 工作区根：相对路径的解析与穿越防护边界。
    workspace: PathBuf,
    /// 受保护目录（配置文件 / 凭据目录）：命中即拒发。
    protected: Vec<PathBuf>,
    /// 媒体库目录（`/media/<id>` 的读取方读的就是它）。
    media_dir: PathBuf,
}

impl ShareFileTool {
    pub fn new(workspace: PathBuf, protected: Vec<PathBuf>, media_dir: PathBuf) -> Self {
        Self {
            workspace,
            protected,
            media_dir,
        }
    }
}

/// 把源文件落进媒体库，返回 `(id, 字节数)`。
///
/// 流式：上限到 3 GiB，不能把整份文件读进内存——读、算哈希、写盘都由
/// `media_store::save_file_in` 一次一块地做。调用方放到 `spawn_blocking` 里跑。
fn store_file(media_dir: &Path, source: &Path, name: &str) -> Result<(String, u64), ToolError> {
    let meta = std::fs::metadata(source)
        .map_err(|e| ToolError::Execution(format!("stat error: {e}")))?;
    if meta.is_dir() {
        return Err(ToolError::Execution(
            "这是一个目录。share_file 只共享单个文件——要先打包请用 bash 压缩成 zip 再共享".into(),
        ));
    }
    if meta.len() > MAX_BYTES {
        return Err(ToolError::Execution(format!(
            "文件过大（{} 字节，上限 {} 字节）。大文件请先在 workspace 里压缩/切分",
            meta.len(),
            MAX_BYTES
        )));
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    media_store::save_file_in(media_dir, source, ext)
        .map_err(|e| ToolError::Execution(format!("落盘到媒体库失败：{e}")))
}

#[async_trait]
impl Tool for ShareFileTool {
    fn name(&self) -> &str {
        "share_file"
    }

    fn description(&self) -> &str {
        "把本机文件共享到会话里，用户可在面板聊天里点击下载（文件落到媒体库，链路上只传链接）。\
         用于：生成的报告 / 日志 / 数据文件 / 打包产物等\"用户要拿走\"的东西。\
         参数 path 相对工作区根（绝对路径也行，但配置与凭据目录会被拒）；\
         可选 name 是下载时显示的文件名（缺省取源文件名）。\
         返回一段 Markdown，含 `/media/<id>?name=…` 链接——把它原样写进回复，用户就能点。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要共享的文件路径，相对工作区根或绝对路径"
                },
                "name": {
                    "type": "string",
                    "description": "下载时显示的文件名（含扩展名；缺省取源文件名）。只影响显示名，不改内容"
                }
            },
            "required": ["path"]
        })
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let raw = args["path"].as_str().unwrap_or("").trim();
        if raw.is_empty() {
            return Err(ToolError::Execution("path 不能为空".into()));
        }
        // 与 `read_file` / `write_file` 同一套解析：`node://` 前缀在本工具
        // **不转发**（那是别的节点上的文件，本机媒体库取不到），显式拒绝。
        if raw.starts_with("node://") {
            return Err(ToolError::Execution(
                "share_file 只共享本机文件。要共享联邦节点上的文件，先用 read_file 读回内容写到本机，或在该节点上调用它的 share_file".into(),
            ));
        }
        let candidate = crate::coding::resolve_tool_path(&self.workspace, raw);
        let source = if raw.starts_with('/') {
            candidate
        } else {
            crate::coding::guard_relative_path(&self.workspace, &candidate)?;
            candidate
        };
        // 规范化后再判敏感目录：`../.ssh/x` 与符号链接都要拦在"规范化之后"，
        // 否则拦的是字面路径，绕一下就过去了。
        let resolved = source
            .canonicalize()
            .map_err(|e| ToolError::Execution(format!("文件不存在或不可读：{e}")))?;
        if let Some(hit) = sensitive_local_path(&resolved.to_string_lossy(), &self.protected) {
            return Err(ToolError::Execution(format!(
                "blocked: 文件位于受保护目录（{}），禁止外发。该目录包含本机配置/凭据，请改用其他文件。",
                hit.display()
            )));
        }

        // 显示名：给什么用什么，但只保留最后一段（防 `../` 与分隔符），
        // 空则取源文件名。
        let name = args["name"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| {
                value
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(value)
                    .to_string()
            })
            .unwrap_or_else(|| {
                resolved
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "download.bin".into())
            });

        // 3 GiB 的读 + 哈希 + 写是同步磁盘 I/O：放到阻塞线程池，别占着 runtime。
        let (id, size) = {
            let media_dir = self.media_dir.clone();
            let source = resolved.clone();
            let name = name.clone();
            tokio::task::spawn_blocking(move || store_file(&media_dir, &source, &name))
                .await
                .map_err(|e| ToolError::Execution(format!("落盘任务失败：{e}")))?
        }?;
        let href = format!(
            "{}{}?name={}",
            media_store::MEDIA_URL_PREFIX,
            id,
            urlencode(&name)
        );
        // 两行结构是刻意的：第一行给人读（哪个文件、多大），第二行给渲染器
        // （Markdown 链接）。模型原样贴进回复，面板里就是一个可点的下载链接。
        Ok(format!(
            "已共享：{name}（{}）\n[下载 {name}]({href})",
            human_size(size)
        ))
    }
}

/// 百分号编码（只保留 URL 里安全的字符）。
///
/// 不引第三方 crate：这是唯一一处编码需求，RFC 3986 的 unreserved 集合
/// 加少量子分隔符就够，而多一个依赖要多一份审计。
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 人类可读体积（与面板的 `formatBytes` 同口径：1024 进制、一位小数）。
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "echo-share-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tool(workspace: &Path, media: &Path, protected: Vec<PathBuf>) -> ShareFileTool {
        ShareFileTool::new(workspace.to_path_buf(), protected, media.to_path_buf())
    }

    #[tokio::test]
    async fn shares_workspace_file_and_keeps_original_name() {
        let ws = temp_dir("ok");
        let media = temp_dir("ok-media");
        std::fs::write(ws.join("报告 v2.md"), b"# hello").unwrap();
        let out = tool(&ws, &media, vec![])
            .execute(json!({"path": "报告 v2.md"}))
            .await
            .expect("应能共享工作区里的文件");
        assert!(out.contains("已共享：报告 v2.md"), "{out}");
        assert!(out.contains("[下载 报告 v2.md]"), "{out}");
        // 链接必须带原名的百分号编码（空格 → %20），否则下载下来叫哈希名。
        assert!(out.contains("?name=%E6%8A%A5%E5%91%8A%20v2.md"), "{out}");
        // 内容寻址：磁盘上确实多了一份，且扩展名保留。
        let id = out
            .split("/media/")
            .nth(1)
            .and_then(|rest| rest.split('?').next())
            .unwrap();
        assert!(id.ends_with(".md"), "{id}");
        assert_eq!(std::fs::read(media.join(id)).unwrap(), b"# hello");
    }

    #[tokio::test]
    async fn custom_name_overrides_display_only() {
        let ws = temp_dir("rename");
        let media = temp_dir("rename-media");
        std::fs::write(ws.join("tmp-1234.csv"), b"a,b\n1,2\n").unwrap();
        let out = tool(&ws, &media, vec![])
            .execute(json!({"path": "tmp-1234.csv", "name": "销售数据.csv"}))
            .await
            .unwrap();
        assert!(out.contains("已共享：销售数据.csv"), "{out}");
        assert!(out.contains(".csv?name="), "扩展名取自显示名：{out}");
    }

    #[tokio::test]
    async fn accepts_file_larger_than_32_mib() {
        // 旧的 32 MiB 上限已抬到 3 GiB：超过旧上限的文件要能共享。
        let ws = temp_dir("big");
        let media = temp_dir("big-media");
        let big = ws.join("大文件.bin");
        // 稀疏文件：只设长度，不真写 33 MiB 数据。
        std::fs::File::create(&big)
            .unwrap()
            .set_len(33 * 1024 * 1024)
            .unwrap();
        let out = tool(&ws, &media, vec![])
            .execute(json!({"path": "大文件.bin"}))
            .await
            .expect("超过旧 32 MiB 上限的文件应能共享");
        assert!(out.contains("已共享：大文件.bin"), "{out}");
        let id = out
            .split("/media/")
            .nth(1)
            .and_then(|rest| rest.split('?').next())
            .unwrap();
        assert_eq!(
            std::fs::metadata(media.join(id)).unwrap().len(),
            33 * 1024 * 1024
        );
    }

    #[tokio::test]
    async fn refuses_protected_dir() {
        let ws = temp_dir("guard");
        let media = temp_dir("guard-media");
        let secret = temp_dir("guard-secret");
        std::fs::write(secret.join("id_rsa"), b"PRIVATE").unwrap();
        let err = tool(&ws, &media, vec![secret.clone()])
            .execute(json!({"path": secret.join("id_rsa").to_string_lossy()}))
            .await
            .expect_err("敏感目录必须拒发");
        assert!(err.to_string().contains("受保护目录"), "{err}");
    }

    #[tokio::test]
    async fn refuses_path_traversal_outside_workspace() {
        let ws = temp_dir("escape");
        let media = temp_dir("escape-media");
        let err = tool(&ws, &media, vec![])
            .execute(json!({"path": "../../etc/passwd"}))
            .await
            .expect_err("相对路径穿越必须拒");
        // 复用 `read_file` 的穿越防护，错误文案也就照抄它（同一判据同一句话）。
        assert!(err.to_string().contains("outside workspace"), "{err}");
    }

    #[tokio::test]
    async fn refuses_directory_and_node_prefix() {
        let ws = temp_dir("dir");
        let media = temp_dir("dir-media");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        let err = tool(&ws, &media, vec![])
            .execute(json!({"path": "sub"}))
            .await
            .expect_err("目录不能共享");
        assert!(err.to_string().contains("目录"), "{err}");
        let err = tool(&ws, &media, vec![])
            .execute(json!({"path": "node://peer/x.txt"}))
            .await
            .expect_err("node:// 不转发");
        assert!(err.to_string().contains("只共享本机文件"), "{err}");
    }

    #[test]
    fn human_size_matches_panel_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(12_345_678), "11.8 MB");
    }

    #[test]
    fn urlencode_keeps_unreserved_and_escapes_separators() {
        assert_eq!(urlencode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(urlencode("a b/c.md"), "a%20b%2Fc.md");
    }
}

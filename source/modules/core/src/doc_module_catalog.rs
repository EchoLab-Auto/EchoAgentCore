//! 模块文档里的**能力清单生成**与**新鲜度门禁**。
//!
//! ## 这份文档解决什么问题
//!
//! 「`echo-agent.shell` 提供了哪些服务键？」「`RequestModulesList` 归谁处理？」
//! 此前只能翻 `module.toml` 的 `provides` / `requires`、模块源码里的
//! `with_commands(...)`、宿主 `apply_command` 的 match——三处，且没有任何机制
//! 保证翻到的就是当前二进制里的事实。
//!
//! 现在每一篇模块文档（`document/modules/*.md` 里「这个模块本身」那类）末尾有
//! 一节自动生成的**服务与命令**表，数据直接来自真实模块目录：
//! `Module::manifest()` 的 `provides` / `requires` / `optional_requires` 与
//! `Module::handled_commands()`。散文照旧手写，这张表不手写。
//!
//! ## 为什么挂到各模块文档而不是单开一篇总表
//!
//! 读者的动线是"我要改这个模块"→ 打开它的那篇。总表要求读者先知道去哪篇找
//! 索引，再跳回来；两处维护时还会漂移（指数是总表、正文是模块页）。挂在模块页
//! 里，读的人不需要记住第二个位置。
//!
//! ## 为什么生成器住在 bin crate 里（不是 `tests/`）
//!
//! 装配函数 `builtin_modules::catalog_with` 是 `pub(crate)`——它是组合根的内部
//! 知识，不该为了一份文档开成公开 API。core 又是 bin-only crate（无 `lib.rs`），
//! 集成测试链接不到它。于是生成器作为**单元测**住在 crate 内：拿到的就是启动
//! 路径用的那一份目录，零复制。
//!
//! ## 模块 ↔ 文档的对应关系从哪来
//!
//! 从 `document/modules/modules.md` 的清单表反查（`| [`id`](./x.md) |` 那一列）。
//! **不在这里另存一份映射**——那会是第二个写者，早晚与表不一致。
//!
//! ## 刷新
//!
//! ```text
//! UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core doc_module_catalog
//! ```
//!
//! 不加 `UPDATE_DOCS` 时比对失败会给出首个不同行，与本仓其它生成类文档同一口径。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use echo_module::Module;

/// 生成块起始标记（比较时按 `trim` 后的整行匹配，内容改动不影响定位）。
const BLOCK_BEGIN: &str = "<!-- 自动生成：服务与命令 开始";
const BLOCK_END: &str = "<!-- 自动生成：服务与命令 结束 -->";

/// 没有独立模块文档、且**已知为合理**的模块。
///
/// 目前只有 Panel：它的实现随 Core 发布（`external_builtin_modules`），但文档
/// 归属是 [Panel 前端](../panel/panel.md)整篇（部署形态、端口、静态产物），
/// 拆一篇"Panel 模块本身"没有读者。它也不提供任何服务键、不认领任何命令，
/// 生成为空表没有信息量。
///
/// **新增条目要走这里显式登记**，否则 `every_catalog_module_is_documented`
/// 会红——那是它的全部意义：让"新加了模块但没写文档"变成一次失败的测试，
/// 而不是一个没人发现的空洞。
const NO_MODULE_DOC_OK: [&str; 1] = ["echo-agent.panel.web"];

/// 仓库根（`<repo>/source/modules/core` 往上三层）。
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("modules/")
        .parent()
        .expect("source/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn document_dir() -> PathBuf {
    repo_root().join("document")
}

/// 本二进制里的**静态内置目录**（与启动路径同一份装配）。
///
/// 不含配置驱动的两项（平台实例、`modules.toml` 的外部条目）：它们的"存在"
/// 取决于这份部署的配置，不该写进随代码发布的文档。
fn static_catalog() -> Vec<std::sync::Arc<dyn Module>> {
    let version = env!("CARGO_PKG_VERSION");
    crate::builtin_modules::catalog_with(
        version,
        crate::external_builtin_modules(version, &crate::config::CoreSection::default()),
    )
    .expect("内置模块目录构造失败（命令域重名 / 抢了宿主保留命令）")
}

/// 一个模块的能力快照。
struct Row {
    id: String,
    provides: Vec<String>,
    requires: Vec<String>,
    optional: Vec<String>,
    commands: Vec<String>,
}

impl Row {
    /// 这一行没有任何内容可写（纯身份声明）。
    fn is_empty(&self) -> bool {
        self.provides.is_empty()
            && self.requires.is_empty()
            && self.optional.is_empty()
            && self.commands.is_empty()
    }
}

fn rows() -> Vec<Row> {
    static_catalog()
        .iter()
        .map(|module| {
            let manifest = module.manifest();
            Row {
                id: manifest.id.clone(),
                provides: manifest.provides.clone(),
                requires: manifest.requires.clone(),
                optional: manifest.optional_requires.clone(),
                commands: module.handled_commands(),
            }
        })
        .collect()
}

/// 从 `modules.md` 的清单表读「模块 id → 文档路径」（相对 `document/`）。
///
/// 表行形如 `| [`echo-agent.session`](./session.md) | Session | 进程内 | …`。
/// 只认这一种写法——它与 `doc_catalog.rs::every_module_has_a_reachable_document_link`
/// 守的是同一个形状，两处读同一列，不各自维护映射。
fn module_doc_links() -> BTreeMap<String, PathBuf> {
    let index = document_dir().join("modules/modules.md");
    let text =
        std::fs::read_to_string(&index).unwrap_or_else(|e| panic!("read {}: {e}", index.display()));
    let base = index.parent().expect("document/modules");
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_start();
        // 只认表格行，且 id 必须带反引号——散文里偶尔提到 id 不算登记。
        let Some(rest) = line.strip_prefix("| [`") else {
            continue;
        };
        let Some((id, rest)) = rest.split_once("`](") else {
            continue;
        };
        let Some((path, _)) = rest.split_once(')') else {
            continue;
        };
        // 绝对 URL（跨仓模块）没有本地文档节点，跳过。
        if path.starts_with("http") {
            continue;
        }
        out.insert(id.to_string(), normalize(&base.join(path)));
    }
    out
}

/// 去掉 `./` 与 `..`，让报错信息里的路径是干净的一串（不改变语义）。
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 单元格渲染：空 → `—`；非空 → 反引号包裹、`、` 分隔。
///
/// 排序 + 去重：manifest 里的键序是写的人当时的顺序，逐次生成会抖出无谓 diff。
fn cell(items: &[String]) -> String {
    if items.is_empty() {
        return "—".into();
    }
    let mut sorted: Vec<&String> = items.iter().collect();
    sorted.sort();
    sorted.dedup();
    sorted
        .iter()
        .map(|item| format!("`{}`", item.replace('|', "\\|")))
        .collect::<Vec<_>>()
        .join("、")
}

/// 生成一篇文档的整块（含首尾标记）。
///
/// `rows` 是**这一篇文档负责的模块**（`kernel.md` 一篇管四个 kernel 模块），
/// 按 id 排序保证跨次生成稳定。
fn render_block(rows: &mut [Row]) -> String {
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    let mut out = String::new();
    out.push_str(BLOCK_BEGIN);
    out.push_str(
        "（刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`） -->\n\n",
    );
    out.push_str("## 服务与命令\n\n");

    if rows.iter().all(Row::is_empty) {
        let subject = if rows.len() == 1 {
            format!("`{}`", rows[0].id)
        } else {
            format!("本页这 {} 个模块", rows.len())
        };
        out.push_str(&format!(
            "{subject}只声明身份：不提供也不消费任何服务键，不认领任何管理面命令。\n\n"
        ));
    } else {
        out.push_str(
            "本节由测试从真实模块目录生成（`Module::manifest()` + `Module::handled_commands()`），手改会被覆盖。\n\n",
        );
        out.push_str("| 模块 | 提供 | 硬依赖 | 软依赖 | 认领的管理面命令 |\n");
        out.push_str("| --- | --- | --- | --- | --- |\n");
        for row in rows.iter() {
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {} |\n",
                row.id,
                cell(&row.provides),
                cell(&row.requires),
                cell(&row.optional),
                cell(&row.commands),
            ));
        }
        out.push_str("\n> 空（`—`）= 这一栏没有内容。**服务键**是 `Ctx` 服务表的字符串键（不是模块 id）：硬依赖缺失 = 拒绝挂载，软依赖缺失 = 照常挂载但那一半能力不接线。**命令**是管理面 WebSocket 的 `BackendCommand` 变体名。\n\n");
    }

    out.push_str(
        "`RequestModulesList` / `RestartModule` 是**宿主自管**命令（`HOST_RESERVED_COMMANDS`）：查询与重启模块的能力不能交给被管理的一方，所以它们不出现在任何模块的行里。两者由 `agent-module-loop` 的 `ModuleAdminHost`（`process_commands`）在**命令泵最前面**处理——没有 `team_id`、不读人格状态，也不经过任何 `Agent::apply_command` 分支；数据来源是 `agent-module-host` 的 `ModuleHost::modules_list()` / `restart_module()`。\n\n",
    );
    out.push_str(BLOCK_END);
    out.push('\n');
    out
}

/// 把生成块写进一篇文档：有标记就整块替换，没有就追加到末尾。
///
/// 返回替换后的全文（不做 IO）——干净函数便于 `UPDATE_DOCS` 与比对共用同一条路径。
fn splice(current: &str, block: &str) -> String {
    let lines: Vec<&str> = current.lines().collect();
    let begin = lines.iter().position(|l| l.starts_with(BLOCK_BEGIN));
    let end = lines.iter().position(|l| l.trim_end() == BLOCK_END);
    let block_lines: Vec<&str> = block.trim_end_matches('\n').lines().collect();
    match (begin, end) {
        (Some(begin), Some(end)) if end > begin => {
            let mut out: Vec<&str> = lines[..begin].to_vec();
            out.extend(block_lines);
            out.extend_from_slice(&lines[end + 1..]);
            let mut text = out.join("\n");
            text.push('\n');
            text
        }
        _ => {
            // 首次生成：追加到文末，前面留一个空行与正文分开。
            let mut text = current.trim_end_matches('\n').to_string();
            text.push_str("\n\n");
            text.push_str(&block);
            text
        }
    }
}

/// 每篇文档负责的模块（文档路径 → 该页的模块行）。
fn blocks_by_doc() -> BTreeMap<PathBuf, Vec<Row>> {
    let links = module_doc_links();
    let mut out: BTreeMap<PathBuf, Vec<Row>> = BTreeMap::new();
    for row in rows() {
        if let Some(path) = links.get(&row.id) {
            out.entry(path.clone()).or_default().push(row);
        }
    }
    out
}

/// 生成物与磁盘一致；`UPDATE_DOCS=1` 时改写而不是失败。
fn assert_fresh(path: &Path, generated: String) {
    let current = std::fs::read_to_string(path).unwrap_or_default();
    let expected = splice(&current, &generated);
    if current == expected {
        return;
    }
    if std::env::var_os("UPDATE_DOCS").is_some() {
        std::fs::write(path, &expected).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        eprintln!("已刷新 {}", path.display());
        return;
    }
    let first_diff = current
        .lines()
        .zip(expected.lines())
        .enumerate()
        .find(|(_, (a, b))| a != b)
        .map(|(i, (a, b))| format!("第 {} 行:\n  磁盘: {a}\n  生成: {b}", i + 1))
        .unwrap_or_else(|| {
            format!(
                "行数不同（磁盘 {} / 生成 {}）",
                current.lines().count(),
                expected.lines().count()
            )
        });
    panic!(
        "{} 的「服务与命令」节已过期（{first_diff}）\n刷新：UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core",
        path.display()
    );
}

/// 每篇模块文档的「服务与命令」节都必须与真实目录一致。
#[test]
fn module_docs_list_services_and_commands() {
    let blocks = blocks_by_doc();
    assert!(!blocks.is_empty(), "没有匹配到任何模块文档，映射读坏了");
    for (path, mut rows) in blocks {
        let block = render_block(&mut rows);
        assert_fresh(&path, block);
    }
}

/// 每个内置模块都要有一篇文档承接它的能力清单。
///
/// 漏了会在这里红，而不是变成一个"面板上有、文档里查不到"的模块。
#[test]
fn every_catalog_module_is_documented() {
    let links = module_doc_links();
    let missing: Vec<String> = rows()
        .into_iter()
        .map(|row| row.id)
        .filter(|id| !links.contains_key(id) && !NO_MODULE_DOC_OK.contains(&id.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "以下模块在 document/modules/modules.md 的清单表里没有文档链接，能力清单无处落地：{missing:?}\n\
         要么给它们建一篇模块文档并在表里登记，要么在 NO_MODULE_DOC_OK 里写清为什么不需要。"
    );
}

/// 保留命令不许出现在任何模块的 `handled_commands()` 里。
///
/// 装配期已经会因此拒绝启动（`reject_reserved_commands`），这条是**文档侧的
/// 同款断言**：每篇模块文档都会印一句"这两条归宿主"，一旦真有人认领，读者会
/// 看到同一行里既写着"归我"又写着"模块不得认领"——这句话本身就成了假的。
#[test]
fn no_module_claims_a_host_reserved_command() {
    let reserved = agent_module_host::HOST_RESERVED_COMMANDS;
    for row in rows() {
        for command in &row.commands {
            assert!(
                !reserved.contains(&command.as_str()),
                "模块 {} 认领了宿主保留命令 {command}",
                row.id
            );
        }
    }
}

/// 生成块可重复施加：同一份内容刷新两次，第二次必须无变化。
///
/// 防的是拼接逻辑的手误——比如追加时不留空行、替换时多吃掉一行。没有这条，
/// `UPDATE_DOCS=1` 每跑一次就会多出一行，diff 里全是噪声。
#[test]
fn splice_is_idempotent() {
    let mut rows = vec![Row {
        id: "echo-agent.demo".into(),
        provides: vec!["demo.service".into()],
        requires: vec![],
        optional: vec![],
        commands: vec!["DemoCommand".into()],
    }];
    let block = render_block(&mut rows);
    let once = splice("# 演示\n\n正文。\n", &block);
    let twice = splice(&once, &block);
    assert_eq!(once, twice, "第二次施加生成块改变了内容");
    assert!(once.starts_with("# 演示\n\n正文。\n"), "正文被改动了");
    assert!(once.contains("`DemoCommand`"), "命令没进表");
}

/// 生成器至少覆盖到绝大多数内置模块（防止装配改动悄悄产出一张空表）。
#[test]
fn catalog_covers_every_builtin_module() {
    let ids: Vec<String> = rows().into_iter().map(|row| row.id).collect();
    assert!(
        ids.len() >= 10,
        "内置目录只有 {} 个模块，像是装配断了",
        ids.len()
    );
    for id in agent_module_host::BUILTIN_MODULE_IDS {
        assert!(
            ids.iter().any(|have| have == id),
            "BUILTIN_MODULE_IDS 里的 {id} 不在静态目录里"
        );
    }
}

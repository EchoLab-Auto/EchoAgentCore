---
prodoc: true
id: tool-catalog
title: "内置工具目录"
x: 1248
y: 1512
---

<!-- 自动生成，请勿手改：`echo-agent::tool::builtin::build_registry`） -->

# 内置工具目录

> 本文件由 `source/modules/core/tests/doc_catalog.rs` 生成并校验。
> 刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --test doc_catalog`。
> 机制说明见 [工具系统](./tools.md)；模块贡献的工具见 [模块化设计](./modules.md)。

## 工具一览

共 **22** 个内置工具，按注册名排序。

| 工具 | 分类 | 说明 |
| --- | --- | --- |
| `bash` | builtin | Run a shell (bash) command in the project workspace. Returns stdout and stderr. Use for git operations, cargo builds, fi…｜包：`echo-agent.tools.builtin` |
| `bash-exec` | builtin | Run one command inside a persistent bash session (see bash-start). Output is streamed to the Panel live **on the node th…｜包：`echo-agent.shell` |
| `bash-start` | builtin | Start a persistent background bash session. Commands run in the same shell keep state (cwd, exports, background jobs). R…｜包：`echo-agent.shell` |
| `bash-stop` | builtin | Stop and destroy a persistent bash session (kills the whole process group, including background jobs). Also available on…｜包：`echo-agent.shell` |
| `calculator` | builtin | 计算一个算术表达式，支持 + - * / ( ) 和数字。参数: expression(例如 "(2+3)*4")。｜包：`echo-agent.tools.builtin` |
| `edit_file` | builtin | Replace lines in an existing file. Specify start_line and end_line (inclusive) to replace with new_content. Use this to …｜包：`echo-agent.tools.builtin` |
| `instance_restart` | builtin | Restart a platform instance module (stop then start). Useful when it is not responding.｜包：`echo-agent.tools.builtin` |
| `instance_start` | builtin | Start a platform instance module. Use 'all' to start all configured instances.｜包：`echo-agent.tools.builtin` |
| `instance_status` | builtin | Check the status of all platform instance modules. Returns which are running, connected, or stopped.｜包：`echo-agent.tools.builtin` |
| `instance_stop` | builtin | Stop a running platform instance module. Use 'all' to stop all running instances.｜包：`echo-agent.tools.builtin` |
| `list_api_profiles` | builtin | 列出可用的模型供应商：名称 / 服务商 / 当前模型 / 可用模型清单 / 端点 / API Key 就绪状态。用于为 spawn_subagent 的 `profile` 参数挑选目标（可写 `供应商:模型` 临时指定模型；模型选择规范见…｜包：`echo-agent.tools.builtin` |
| `list_files` | builtin | List files in a directory. Shows file names, sizes, and types. Use this to explore the project structure. Path may carry…｜包：`echo-agent.tools.builtin` |
| `list_sessions` | builtin | 列出当前人格的历史会话及最近消息。只读；结果按最近活跃排序，支持 limit（默认50，最大200）。｜包：`echo-agent.tools.builtin` |
| `manage_agents` | builtin | 查看 / 新建 / 修改 / 删除本机的智能体（人格）。 action=list：列出全部智能体（含调用者自己的 id、能力名单与运行状态），返回 JSON。 action=create：新建智能体，id 必填（字母、数字、-、_）；sys…｜包：`echo-agent.tools.builtin` |
| `read_file` | builtin | Read the contents of a file in the project. Returns the file content with line numbers. Use this to examine source code,…｜包：`echo-agent.tools.builtin` |
| `read_session` | builtin | 只读查看历史会话。view=model 返回已裁剪会话历史（非在途请求）；view=audit 返回消息、工具调用/耗时及模型步骤/token/耗时。默认当前会话；limit 默认50、最大200；工具结果正文默认不返回，需 include…｜包：`echo-agent.tools.builtin` |
| `read_tool_result` | builtin | 按折叠结果的 ref 读取当前会话中的脱敏原文。offset/limit 按字符，默认 2000，最多 8000；按 next_offset 续读。历史被清理或替换后引用可能失效。｜包：`echo-agent.tools.builtin` |
| `read_url` | builtin | 读取一个网页的正文（Markdown）。当 web_search 的摘要不够、需要看原文细节（文档、安装步骤、报错信息、API 表格）时使用。参数: url(完整 http/https 地址)。｜包：`echo-agent.tools.builtin` |
| `search_code` | builtin | Search project source files for a pattern. Default mode is literal, case-insensitive text; set regex=true for a regular …｜包：`echo-agent.tools.builtin` |
| `share_file` | builtin | 把本机文件共享到会话里，用户可在面板聊天里点击下载（文件落到媒体库，链路上只传链接）。用于：生成的报告 / 日志 / 数据文件 / 打包产物等"用户要拿走"的东西。参数 path 相对工作区根（绝对路径也行，但配置与凭据目录会被拒）；可选 …｜包：`echo-agent.tools.builtin` |
| `web_search` | builtin | 搜索网页获取最新信息（新闻、天气、百科、实时数据）。参数: query(搜索关键词), max_results(可选, 默认5, 最大10)。｜包：`echo-agent.tools.builtin` |
| `write_file` | builtin | Create a new file or overwrite an existing file with new content. Use this to create or update source files, config file…｜包：`echo-agent.tools.builtin` |

## 阅读约定

- **工具**：注册名，模型看到的就是它（`echo_defs::Tool::name`）。
- **分类**：面板「工具」页的分组依据（`category`），决定默认启用与否的粒度。
- **说明**：工具自述的**截断版**（超 120 字截）。完整用法看工具描述本身、`ToolsList` 事件或面板；
  每个工具的参数 schema 与调用语义归 [工具系统](./tools.md)。
- **包**：实现该工具的 crate / 模块（`package`），用来判断「这个工具是谁提供的」。

刷新与门禁见[文档规范](../documentation-guide.md)「自动生成的文件」：改注册表后跑 `UPDATE_DOCS=1`，
否则门禁比对失败并给出首个不同行。

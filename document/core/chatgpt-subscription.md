---
prodoc: true
id: chatgpt-subscription
title: "ChatGPT 订阅接入"
x: 1248
y: 2520
---

# ChatGPT 订阅接入（`openai-chatgpt`）

> **定位**：说明 Core 如何用 ChatGPT Plus/Pro 订阅额度当作模型通道——登录流程、协议差异、事实来源与风险边界。读者：要配置或维护这条通道的人。
> 相关：[多模态输入](./multimodal.md)（`images` 字段在这条通道上的形态）、[协议与数据流](../protocol/protocol.md)（`SendMessage` 的载荷）、[配置与持久化](./config-persistence.md)。

## 一句话

`provider = "openai-chatgpt"` 的 profile 走**订阅额度**（不消耗 API 计费），
凭据是 OAuth 登录态而不是 API key。

## 登录

**从面板设置页登录（推荐）**：供应商下拉选「ChatGPT 订阅（Plus/Pro）」，登录块
就在选择器下方——点「登录 ChatGPT」，Core 回推授权链接，点「打开」或「复制」
到你自己的浏览器完成授权。回调会打到 **Core 那台** 的 1455 端口。

也可以走命令行（无面板 / 排障时）：

```bash
echo-agent-core login-chatgpt              # 起回调服务器并打印授权 URL
echo-agent-core login-chatgpt --print-url  # 只打印 URL（远端 Core 场景）
```

### 从局域网另一台机器访问面板时

`redirect_uri` 固定是 `http://localhost:1455/auth/callback`，而 **`localhost`
指浏览器所在的那台机器**。所以：

- 在**跑 Core 的机器**上开浏览器 → 直接可用
- 在**另一台机器**上开浏览器 → 浏览器跳回它自己的 1455，Core 收不到，
  页面显示「无法访问此网站」（或跳到别的程序）

**最省事的解法：把地址栏里的链接粘回面板。** 浏览器跳回你自己的
`localhost:1455` 会显示「无法访问此页面」，但**地址栏里已经带着 `code` 与
`state`**。整条复制下来，粘进设置页登录块里的输入框、点「完成登录」即可
（`SubmitChatGptLoginCode` 命令）。不需要隧道、不需要改监听地址——这是 headless
场景下 OAuth 的标准解法，`gh auth login` 这类 CLI 也是这么做的。

安全性不打折：`state` 同样逐字比对，PKCE 的 `code_verifier` 始终只在本进程内，
所以即使有人看到那条链接也换不出令牌。

此外还有两种「让回调真的落到 Core」的办法（`redirect_uri` 本身改不了：它随
OAuth client 注册，换掉会被授权服务器以 `invalid_request: redirect_uri` 拒绝
——实测过）：

**1. SSH 隧道（推荐，默认绑定即可）**

在**浏览器那台机器**上：

```bash
ssh -N -L 1455:127.0.0.1:1455 <core-host>
```

保持它开着，再去浏览器打开授权链接。`localhost:1455` 经隧道回到 Core。

**2. 局域网转发（没有 SSH 时）**

先让 Core 在局域网地址上监听：

```bash
systemctl --user edit echo-agent-core
  [Service]
  Environment=ECHO_CHATGPT_CALLBACK_BIND=0.0.0.0
systemctl --user restart echo-agent-core
```

再在**浏览器那台机器**上把本地 1455 转发到 Core 的 1455（`socat`：
`socat TCP-LISTEN:1455,fork,reuseaddr TCP:<core-host>:1455`）。登录完成后
建议把绑定改回 `127.0.0.1`——没必要长期暴露一个监听口。

安全性：回调只是一次性收授权码；换令牌需要 `code_verifier`，它只存在 Core
内存里、从不离开本机（这正是 PKCE 的用途）。同网段的人即使截获 `code` 也换
不出令牌，另有 `state` 逐字比对挡伪造回调。

两条路走同一套代码（`chatgpt::auth` + Responses 客户端）。面板侧只多三件事：
`StartChatGptLogin` / `CancelChatGptLogin` / `RequestChatGptStatus` 三条命令，
以及两个回推事件（URL 与结果）——登录**必须**由 Core 发起，因为 OAuth 回调
只能落到 Core 的端口上；在浏览器里做 OAuth 拿到的是"只在这台浏览器有效"的
令牌，而真正要用的进程在 Core 那边。

- 授权 URL 打开后完成登录，浏览器跳回 `http://localhost:1455/auth/callback`
- 令牌写入 `~/.local/share/echo-agent-core/chatgpt-auth.json`（**0600**）
- `$ECHO_CHATGPT_AUTH` 可覆盖路径；`$ECHO_MEDIA_DIR` 同族的另一个数据根
- access token 到期前 2 分钟自动用 refresh_token 续（续完立即写回）
- 回调端口 **1455 不能改**：`redirect_uri` 随 OAuth client 注册，改端口授权服务器直接拒。
  该端口也是官方 codex CLI 登录用的端口，两边同时登录会有一个绑定失败（报错里会写明）

配置示例：

```toml
[agent.api_profiles.chatgpt]
provider = "openai-chatgpt"
model = "gpt-5-codex"     # Codex 可用模型
api_key = ""              # 故意留空：凭据是登录态，不是密钥
```

## 为什么必须另写一个客户端

Core 原有的 `openai` provider 只讲 `/chat/completions`。这条通道走的是
`https://chatgpt.com/backend-api/codex/responses`——**没有 chat-completions 形态**。

三处结构差异（`agent-module-provider-llm/src/chatgpt/responses.rs`）：

| | chat/completions | Responses |
|---|---|---|
| 系统提示词 | `messages[0].role=system` | 顶层 `instructions`，不在 input 里 |
| 工具调用 | 嵌在 assistant 消息的 `tool_calls` | **独立 item** `{type:"function_call"}` |
| 工具结果 | `{role:"tool", tool_call_id}` | `{type:"function_call_output", call_id}` |

系统提示词放错位置**不会报错**——回答还像样，只是不再遵守人格与规则。
这是本文件最需要记住的一处静默失败。

## 事实来源（实测，不是推测）

端点、client_id、参数名、claim 名全部取自**官方 Codex 二进制**
（`@openai/codex-linux-x64@0.169.0`，`strings` + 关键串定位）：

| 项 | 值 |
|---|---|
| client_id | `app_EMoamEEZ73f0CkXaXp7hrann` |
| authorize | `https://auth.openai.com/oauth/authorize` |
| token / revoke | `https://auth.openai.com/oauth/token` / `oauth/revoke` |
| scope | `openid profile email offline_access` |
| 回调 | `http://localhost:1455/auth/callback` |
| 额外参数 | `id_token_add_organizations` / `codex_cli_simplified_flow` |
| account claim | `https://api.openai.com/auth` → `chatgpt_account_id` |
| API base | `https://chatgpt.com/backend-api/codex` |
| 请求头 | `chatgpt-account-id`、`originator: codex_cli_rs` |

刻意**没有**加 `OpenAI-Beta` 这类常见头：二进制里找不到，多带一个可疑头
只会更容易被判异常。

## 额度查询（面板「查额度」）

订阅通道的配额没有公开 API，走的是 Codex CLI 的内部端点：

```text
GET https://chatgpt.com/backend-api/codex/usage
Authorization: Bearer <access_token>
chatgpt-account-id: <account_id>
originator: codex_cli_rs
```

`/backend-api/wham/usage` 是同结构的备用别名，两个都失败才报错。

**401 会自动续期一次。** 本地 `expires_at_ms`（来自 token 响应的 `expires_in`）
还没到，上游也可能已回 `401 token_expired`（2026-12-20 实测：JWT 还剩 47 小时，
两个端点都 401，refresh_token 仍有效）。因此收到 401 时调
`auth::refresh_after_unauthorized` 强制续期（拿刚被拒的那份令牌去重——别的请求
刚刷过就直接用新的，不再消耗一次轮换的 refresh_token），再在原端点上重试一次。
聊天请求（`responses.rs`）同一个坑、同一处理。再 401 才报错。

解析的字段（2026-12 实测：`prolite`、已用 43%）：

| 字段 | 含义 |
|---|---|
| `rate_limit.primary_window.used_percent` | 当前窗口已用百分比 |
| `limit_window_seconds` / `reset_at` / `reset_after_seconds` | 窗口长度与重置时刻 |
| `rate_limit_reset_credits.available_count` | **重置卡**总张数 |
| `rate_limit_reset_credits.applicable_available_count` | 当前窗口可用的张数（卡分档） |
| `credits.balance` / `has_credits` | 按量付费余额（与订阅配额是两套东西） |
| `spend_control.reached` | 消费上限是否触顶 |

### 两条容易错的接线

**一、必须走实时的出口代理。** 这条端点和模型调用一样受地区限制，而
`probe.proxy_url` 是建 agent 时的快照——冷启动时必然为空。`query_api_balance`
因此先问 `Agent::proxy_resolver()`（闭包，调用时查服务键），快照只作回落。
缺了这一步的症状：面板上"额度查询失败：https://chatgpt.com/…"，而代理明明在跑。

**二、结构化明细单独一条字段。** 旧实现把配额借位进金额字段（百分比塞
`total`、套餐名塞 `currency`），`ApiBalanceResult.quota` 是后加的明细
（窗口 / 重置卡 / 付费余额），面板按它格式化；借位字段只为兼容保留。

## prompt cache 亲和（`session-id` 头）

ChatGPT 后端按 Responses 请求头的 `session-id` 决定 prompt cache 的亲和
路由（Codex CLI `core/src/client.rs` 原话：ChatGPT derives cache affinity
from the Responses session-id header）。同一对话的请求只有带同一个
session-id 才会落到同一后端，前缀缓存才命中。

- `ChatGptProvider` 构造时用 `crate::new_session_id()` 生成一个实例级
  session id；`send_with_retry` 的每个请求带 `session-id: <id>`，请求体
  的 `prompt_cache_key` 同值（Codex 两者都发）。
- 2026-12 实测：不带 → 两天命中率 17.8%（350 次里 284 次 0 命中）；同一
  请求带同一个 session-id 连发 → 第 2 次起 `cached_tokens` ≈ input 的 99%；
  只发 `prompt_cache_key` 不加头 **不生效**。
- 会话级 API 覆盖（`session_providers`）每个会话有独立 provider 实例，
  天然「一对话一 id」；persona 级共享的 provider 是所有会话共用一个 id
  （与 opencode 的 `x-opencode-session` 同口径：`ChatRequest` 不带对话
  身份）。

## 风险边界（必须知情）

1. **client_id 是 Codex CLI 的，不是发给第三方程序的**。这是全生态的普遍做法
   （Cline / Roo Code / opencode / goose 都如此），但**不是公开 API**：端点、
   校验、client 可用性都由上游单方面决定，失败形态是登录/请求直接报错。
2. **非官方用法**，没有 SLA 与支持；账号层面的风险由使用者自担。所以它做成了
   **可选 provider**，默认不启用，也不影响其它 provider。
3. **额度与 ChatGPT 客户端共享**，不是无限的第三方通道。

## 网络要求

这条通道必须能直连 `openai.com` / `chatgpt.com`。不支持的地区会得到：

```json
{"error":{"code":"unsupported_country_region_territory"}}
```

Core 把它翻译成一条**按顺序**的排查路径，而不是裸 403：

1. 面板「设置 → 代理」里的代理是否在跑、当前节点落地在哪（香港 / 中国大陆会被拒）；
2. 这条通道的 `proxy_mode`（`auto` 只让 ChatGPT 走代理，`never` 是显式直连）；
3. 只有**没装代理模块**时才需要 `ECHO_CHATGPT_PROXY`——端口以面板为准。

第 1 条排在最前是 2026-12 改的。此前这里写的是「配 `HTTPS_PROXY` 后重试」，
等于暗示"你没配代理"，而实际遇到的多半是**已经配了**：代理模块在跑，Core
却拿到一个空地址（装配早于模块挂载，见 `document/modules/proxy.md`
「为什么是闭包」）。照旧提示去设环境变量还会覆盖设备真实端口，把排查方向带偏。

## 排错

| 现象 | 原因 | 处置 |
|---|---|---|
| `ChatGPT 订阅未登录` | 没有令牌文件 | `echo-agent-core login-chatgpt` |
| `绑定 127.0.0.1:1455 失败` | 本机 codex CLI 正在登录 | 关掉它再重试 |
| `state 不匹配` | 回调被伪造 / 用了旧的 URL | 重新发起登录 |
| `HTTP 401`（续期后仍 401） | 令牌失效且 refresh 也失败 | 重新登录 |
| `unsupported_country_region_territory` | 地区限制，或代理没被用上 | 面板「设置 → 代理」看是否在跑、节点落地在哪；再确认这条通道的 `proxy_mode` 不是 `never` |
| 回答不遵守人格 | 系统提示词位置错了（回归） | 查 `build_request_body` 的单测 |
| 面板点「登录」没反应 | 面板发的命令名与 Core 注册的不一致（无载荷变体必须发裸字符串） | `typecheck-extensions` 之外，`ApiSettingsChatGpt` 测试盯住线格式 |
| 「已有登录在进行中」 | 上一次登录仍在等回调（占着 1455） | 点「取消登录」，或等它 5 分钟超时 |

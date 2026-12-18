---
prodoc: true
id: proxy
title: "出口代理（echo-agent.proxy）"
x: 948
y: 4032
---

# 出口代理（`echo-agent.proxy`）

> **定位**：说明 Core 如何自带一个出口代理——为什么需要、它托管什么、provider
> 怎么拿到代理地址、面板能改什么。读者：要配置 ChatGPT 订阅通道的人、要排查
> "通道连不上"的人、要改这一层的人。

## 为什么需要它

ChatGPT 订阅通道必须出境（`api.openai.com` / `chatgpt.com` 在境内不可达），
而其余通道（deepseek / kimi / opencode）走国内或直连更快。所以代理只服务
OpenAI 那一条——**不能**设全局 `HTTPS_PROXY`，那会把所有通道一起绕出去。

## 为什么它是一个模块

这件事此前靠三样不在仓库里的东西维持：一个手写的 systemd 单元、一个从
Clash Verge 复制配置的 shell 脚本、一个用 curl + python 挑节点的脚本。
`git ls-files` 对它们零命中，也没人知道它们什么时候失效——实测失效过两次，
每次表现都是"ChatGPT 连不上"，排查要从网络查起。

现在它是模块：设置、订阅、配置生成、进程托管、节点挑选全在进程内，
面板能看能改，代理地址经服务键供给 provider。

## 它托管什么

| 环节 | 做法 | 为什么 |
|---|---|---|
| 拉订阅 | mihomo 的 `proxy-providers`（本模块只写 URL 与 UA） | 订阅是完整 Clash 配置，自己解析要背一个 YAML 库 + 逐字段搬迁，且"正则改规则吞掉后续顶层键"已经出过一次事故 |
| 生成配置 | 每次按设置现生成（约 40 行） | 只有 5 条 OpenAI 域名规则 + `MATCH,DIRECT`；复制 500 条规则对"只给出境 ChatGPT 流量"毫无用处 |
| 挑节点 | 逐个探测 `chatgpt.com/cdn-cgi/trace` 的 `loc=` | 健康检查只看"连不连得通"，而机场线路名与真实出口经常不一致（名字写美国、实际落地 HK 会被 OpenAI 拒） |
| 进程 | `systemd-run --user --unit=... --collect` | 独立 transient 单元 → Core 重启不带走代理；`--collect` 让失败后同名可再起 |
| 二进制 | 下载 + 双重 sha256 校验 + `-v` 自检 | 这东西要以普通用户权限常驻跑；发布页不带 `.sha256` 资产，所以哈希由模块钉死 |

## provider 怎么拿到代理地址

```
agent-module-proxy  ──provide──▶  echo-agent.host.proxy
                                        │  (Arc<dyn ProxyUrlSource>)
组合根把「怎么查」包成闭包 ──▶ AgentBuilder::proxy_resolver
                                        │
                                  Agent.ports.proxy
                                        │
              Agent::build_provider ──▶ create_provider_with_lookup
                                        │
                    ProviderConfig.proxy_url（快照，仅回落）
                                        │
              ChatGptProvider::effective_proxy()  ← 每次请求现查
                                        │
                    client_now() / refresh / preflight / fetch_usage
```

优先级是 **实时代理来源 → `ProviderConfig.proxy_url` 快照 → 环境变量**
（`ECHO_CHATGPT_PROXY` → `HTTPS_PROXY`）。

### 为什么是闭包，不是一个值（2026-12 事故）

组合根建 agent 早于模块挂载（日志顺序就是 `agent supervisor ready` 在
`modules mounted` 之前，差几十毫秒），而代理地址正是 `echo-agent.proxy` 在
mount 时才登记的。于是 `AgentConfig.proxy_url` 在**冷启动时必然为空**——
ChatGPT 通道退化成直连，`auth.openai.com` 回
`403 unsupported_country_region_territory`，而面板里代理一片绿。

快照还会以第二种方式过期：面板换了代理端口并重启代理，持有旧 URL 的 client
每条连接都拨向死端口。

所以现在存的是**闭包**：`Agent` 在每次建 provider 时调用它，`ChatGptProvider`
在每次请求时调用它，地址变了就重建 client（`ClientSlot` 按地址缓存，地址没变
复用连接池）。`ProviderConfig.proxy_url` 退化成回落值——没装代理模块、
解析暂时取不到时仍然是它，行为与引入闭包之前一致。

代理没在运行时 `url()` 返回 `None`，provider 回落快照再回落环境变量——
**模块被禁用或未就绪时行为与加这个模块之前完全一致**。

## 面板能改什么

设置 → 系统 → 网络代理。状态区显示单元状态 / 当前节点 / 候选数 / 二进制 /
上次错误；操作区有下载二进制、同步订阅、重新挑节点、测试连通性、启动、停止、
重启；设置区可改订阅地址、UA、三个端口、允许地区、节点排除词、二进制路径、
单元名、两个开关。

所有写操作走 `InvokeService`（服务名 `echo-agent.proxy`，10 个方法）。阻塞
方法（下载 / 挑节点 / 启动）都在 `spawn_blocking` 里跑——命令泵是单线程事件
循环，一个 60 秒的下载卡在那里会让整个面板的其它请求一起挂住。

## 后台自愈

每 5 分钟检查一次（`auto_heal = true`，默认开）：

| 观察 | 动作 |
|---|---|
| 单元没在跑 | 重新启动它 |
| 代理组没有成员 | 同步订阅（重新生成配置并重启） |
| 当前节点探测不到 / 落地不在白名单 | 重新挑节点 |
| 一切正常 | 什么都不做 |

**为什么要连续两次才动作**：单次探测失败最常见的原因是跨境线路抖动。一次抖动
就切节点会让代理一直在换出口，而 OpenAI 对频繁变化的出口 IP 更敏感。所以
"不通"类判定要连续 2 次（约 10 分钟）才触发；唯一的例外是"单元没在跑"——那是
确定性事实，不需要确认。

首轮检查延后 60 秒：Core 启动时 `auto_start` 正在拉代理，立刻检查只会得到
"还在启动中"的假失败。

## 已知边界

- **不做全局代理**，不改系统设置，不碰 Clash Verge 的配置。
- **自愈不修"订阅本身失效"**：订阅地址过期时表现是"组没有成员 → 同步订阅 →
  还是没成员"，会一直重试并记 `last_error`。这一层要人换订阅地址。
- **间隔固定 5 分钟**，没有做进设置（要调就改 `watchdog::DEFAULT_INTERVAL`）。
- **订阅格式变化**会撞两处：`config.rs::node_filter` 的节点名识别（已支持
  emoji+`[XX]` 与中文前缀双轨）与 `settings.rs::allowed_countries`。前者认不出
  的表现是"代理组没有成员"。
- **端口冲突**：默认 17897 / 19097 / 11053。若本机还有别的 mihomo 实例
  （Clash Verge 默认 7897），改这三个值即可——`validate()` 会拒绝三个端口
  互相重复。

<!-- 自动生成：服务与命令 开始（刷新：`UPDATE_DOCS=1 cargo test -p echo-agent-core --bin echo-agent-core`） -->

## 服务与命令

本节由测试从真实模块目录生成（`Module::manifest()` + `Module::handled_commands()`），手改会被覆盖。

| 模块 | 提供 | 硬依赖 | 软依赖 | 认领的管理面命令 |
| --- | --- | --- | --- | --- |
| `echo-agent.proxy` | `echo-agent.host.proxy` | — | — | — |

> 空（`—`）= 这一栏没有内容。**服务键**是 `Ctx` 服务表的字符串键（不是模块 id）：硬依赖缺失 = 拒绝挂载，软依赖缺失 = 照常挂载但那一半能力不接线。**命令**是管理面 WebSocket 的 `BackendCommand` 变体名。

`RequestModulesList` / `RestartModule` 是**宿主自管**命令（`HOST_RESERVED_COMMANDS`）：查询与重启模块的能力不能交给被管理的一方，所以它们不出现在任何模块的行里。两者由 `agent-module-loop` 的 `ModuleAdminHost`（`process_commands`）在**命令泵最前面**处理——没有 `team_id`、不读人格状态，也不经过任何 `Agent::apply_command` 分支；数据来源是 `agent-module-host` 的 `ModuleHost::modules_list()` / `restart_module()`。

<!-- 自动生成：服务与命令 结束 -->

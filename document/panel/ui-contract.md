---
prodoc: true
id: ui-contract
title: "模块的面板 UI 契约"
x: 648
y: 7896
---

# 模块的面板 UI 契约

> **定位**：进程**外**模块（`kind = "stdio"` / `"socket"` / `"dylib"`）把自己的前端 bundle 交给面板的完整约定——payload 形状、bundle 路径规则、SDK 版本握手、扩展点清单、失败语义。读者：想给自己的模块加面板入口的模块作者（**只看这一篇就够，不必读 Core 源码**）；以及改这份契约的 Core/Panel 维护者。
> 相关：[Panel 前端](./panel.md)（面板本身的结构）、[桌面端布局](./desktop-layout.md)（入口按钮出现在哪）。

## 为什么需要契约

进程**内**模块（`kind = "builtin"`）拿得到宿主的 `PanelUiRegistrar`，直接登记即可。进程外模块拿不到，只能借框架的逃生口：

```
Contribution::Custom { kind: "panel_ui", name: <扩展 id>, payload: {...} }
```

框架只搬运、不解释（`Custom` 是"宿主自定义贡献"的官方入口）。于是 `kind` 这个字符串与 `payload` 的形状是 **Core 与模块之间的私下约定**——两侧各写一份字面量、各猜一份字段名的话，任何一边写错都表现为"面板上这个模块的入口静默消失"，没有报错。

这份契约把约定变成共用代码：常量与 payload 编解码都住在 `echo_defs::panel_ui`。

## 一、最小可用示例

```rust
use echo_defs::panel_ui::{
    PanelUiContribution, PANEL_UI_CONTRIBUTION_KIND, PANEL_UI_SDK_VERSION,
};
use echo_module_api::Contribution;

fn contributions(&self) -> Vec<Contribution> {
    let ui = PanelUiContribution {
        id: "acme.widget".to_string(),
        name: "小部件".to_string(),
        // 站点相对路径，必须是相对路径（见下）
        bundle: "panel-extensions/acme.widget/index.js".to_string(),
        sdk_version: PANEL_UI_SDK_VERSION.to_string(),
    };
    vec![
        Contribution::Custom {
            kind: PANEL_UI_CONTRIBUTION_KIND.to_string(),
            // `name` 参与 `Invoke` 寻址，与扩展 id 是同一个字符串
            name: ui.id.clone(),
            payload: ui.to_payload(),
        },
        // …其它贡献
    ]
}
```

`payload` 由 `to_payload()` 产出，**字段名写不错**；宿主侧用同一个模块的 `from_payload()` 读回来。

## 二、payload 字段

| 字段 | 类型 | 必填 | 含义 |
|---|---|---|---|
| （`Custom.name`） | string | 是 | 扩展 id，如 `echo-agent.workspace`。同一 id 只能有一份（后登记的覆盖先来的） |
| `name` | string | 否 | 展示名（设置页/诊断页用它列"已加载的 UI 模块"）。缺省回退到扩展 id |
| `bundle` | string | 是 | bundle 的**站点相对路径**，如 `panel-extensions/<扩展 id>/index.js` |
| `sdk_version` | string | 是 | 模块构建时用的 SDK 版本，见第四节 |

`id` 不在 payload 里，走 `Custom.name`：它本来就参与 `Invoke` 寻址，重复一份只会制造"两个 id 不一致"的可能。

## 三、bundle 的放置与路径

- 产物是**标准 ES bundle**（模块自己 `npm run build`），落在面板静态目录下的
  `panel-extensions/<扩展 id>/index.js`；
- 路径必须是**站点相对**：绝对 URL 会让一个被投毒的模块描述把面板变成任意脚本
  加载器（同一个理由下 `InvokeModuleOp` 被归为 Frontend-only）；
- 固定名（不带 hash）：面板在运行期 `import()` 它，带 hash 等于每次构建都要更新
  登记信息；
- UI 扩展**不在面板构建期注入**（2026-11 起）：模块 mount 时登记 URL，面板启动时
  拉清单、运行期加载。改一行 UI 不再需要重建整个面板。

## 四、SDK 版本握手

`PANEL_UI_SDK_VERSION`（当前 `"1"`）是**跨仓冻结契约**。改任何一条面板 SDK 的公开面
（导出名、组件 props、`PanelExtension` 字段）都要改它——漏改的表现是旧模块在新面板上
白屏。

判定规则：

| 位置 | 比较对象 | 不一致的后果 |
|---|---|---|
| 清单顶层 | 该 Core 的 `sdk_version` vs 面板本地版本 | **逐 core** 判：这一台 Core 的扩展全部进"失败"列表并给出可读原因，另一台若匹配则照常加载 |
| 单条贡献 | 该模块的 `sdk_version` vs 面板本地版本 | 该条进失败列表，其余照常 |

**没有"尽量兼容"**：UI 扩展在运行期加载，API 用错不会在构建期报错，只会在用户浏览器
里崩——宁可拒绝加载并说清"该模块需重新构建"。

失败在 `panelUiStatus` 里可见（`phase` = `ready` / `partial` / `failed` / `version-mismatch`
/ `unavailable`），不是"入口凭空消失"。

## 五、扩展点清单

bundle 执行时调用 `registerPanelExtension`，可提供：

| 扩展点 | 用途 |
|---|---|
| `entries` | 入口按钮（会话入口行、工具卡动作） |
| `overlays` | 覆盖层（弹层、抽屉） |
| `mainViews` | 主区视图 |
| `railCards` | 侧边栏卡片（工具没地方放的操作面板放这里） |
| `hooks` | 生命周期钩子 |

宿主不预先知道一份 UI 提供哪些扩展点——面板要等 bundle 执行完才知道。这也是
"设置页暂时没法展示'这个模块提供了什么 UI'"的原因；要补这个，得给 payload 加
`provides: [...]` 字段（增量，未做）。

## 六、卸载与失效

- 归属跟着挂载走：模块 `mount` 时登记、卸载时由 `Disposer` 撤销；
- 禁用模块 → 面板再也拿不到它的 UI 贡献 → 入口自然消失。**不需要**第二份"哪些模块
  有 UI"的清单（那种清单必然漂移）；
- 同一模块在两台上游各登记一份时：bundle 路径相同 = 同一份产物，加载一次；不同 =
  在 `failed` 里说清"两台机器版本不一致"。

## 七、模块该做什么、不该做什么

**该做**：

- 用 `echo_defs::panel_ui` 的常量与 `to_payload()`，不要自己拼字面量；
- `sdk_version` 填构建期的 `PANEL_UI_SDK_VERSION`，不要手写 `"1"`；
- bundle 路径用 `panel-extensions/<扩展 id>/index.js`（与扩展 id 一致，便于排查）。

**不该做**：

- 不要在 payload 里加 `id`（走 `Custom.name`）；
- 不要用绝对 URL 或带 hash 的文件名；
- 不要在 `sdk_version` 不匹配时"试试看能不能跑"——面板会拒绝，模块侧做什么都没用。

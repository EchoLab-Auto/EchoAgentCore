//! API 供应商与 profile 管理（API 设置面）——**宿主侧只剩状态副作用**。
//!
//! ## 分工（2026-11 S7）
//!
//! | 关注点 | 归属 |
//! |---|---|
//! | 探针配置解析、指标目标、`core.toml` 补丁、`ApiConfigUpdated` 事件装配、探针文案、测试 API 全流程 | `agent_module_provider_llm::api_admin`（模块） |
//! | 池规则（空字段继承 / 空 key 保留 / 改名连带） | `agent_module_provider_llm::admin`（模块，更早搬过） |
//! | `Agent.model.config` 的锁、provider 重建、落盘、余额/指标落库、周期任务 | 本文件（宿主） |
//!
//! 判据是"有没有状态"：纯函数与文案搬得走，`tokio::RwLock<AgentConfig>` 与
//! 网络/存储副作用搬不走。
//!
//! ## 一处口径复制与它的守卫
//!
//! [`agent_module_provider_llm::api_admin::ApiSnapshot`] ���制了 `AgentConfig`
//! 的四个解析口径。`api_snapshot_matches_agent_config` 测试守着两者同输入
//! 同输出——复制是"模块不依赖宿主配置类型"的代价，测试是这笔代价的利息。

use super::*;
use agent_module_management::protocol::{ApiQuota, ApiUsageWindow};
use agent_module_provider_llm::api_admin::{self as admin_api, ApiAdminHost, ApiSnapshot};

/// 本 agent **生效 API** 的唯一解析口径（2026-11）。
///
/// 顺序：persona 引用（`[agent.teams.<id>].api_profile`）命中 → 用该 profile；
/// 否则全局激活项（`active_api`）→ 顶层默认字段。
///
/// 返回 `(resolved, metering_key)`：`metering_key` 是计量归属名（persona 引用
/// 命中时为该 profile 名，否则为全局激活名）——provider 构建时它被烘焙进计量
/// 包装器，所以必须与解析结果一起给出，否则用量会记到别人名下。
///
/// ## 为什么要有这一处
///
/// 同一条规则此前分散在三个地方（`apply_persona_api` / `rebuild_provider` /
/// `api_config_events`），其中 `rebuild_provider` 漏了 persona 引用——于是
/// 管理面每做一次 API 变更就把该 persona 顶回全局激活项，面板仍按
/// `teams.<id>.api_profile` 显示，实际路由已经换人（2026-11 用户报障：
/// "面板显示的 provider 与实际使用的不一致"）。规则只留这一份实现，
/// 调用方各自执行副作用。
pub(crate) fn resolve_effective_api(
    mut cfg: AgentConfig,
    reference: Option<&str>,
) -> (AgentConfig, String) {
    let reference = reference.map(str::trim).filter(|name| !name.is_empty());
    if let Some(name) = reference {
        if cfg.apply_named_profile(name) {
            return (cfg, name.to_string());
        }
        // 引用悬空（profile 被删/改名）：回落全局激活项。是否告知用户由调用方
        // 决定（`apply_persona_api` 会 emit Error，重建路径不刷屏）。
    }
    cfg.apply_active_profile();
    let key = cfg.active_api.clone();
    (cfg, key)
}

/// `ApiConfigUpdated` / `ApiProfilesUpdated` 的**全局口径**：把"某个 agent 的
/// 配置快照"还原成"这台 Core 的全局供应商配置"。
///
/// ## 为什么必须还原（2026-12 用户报障）
///
/// 这两个事件由**任意人格**发出（会话级 API 变更、persona 配置保存、切换
/// provider 都走到 `emit_api_config`），而 `AgentConfig` 的顶层 API 字段在
/// `apply_persona_api` / `rebuild_provider` 之后装的是**该 persona 的生效值**。
/// 直接把这份快照塞进事件会得到"没有归属标识、数值属于某个人格"的一帧，而
/// Panel 的 `state.api` 是**设置页的全局视图**：
///
/// ```text
/// 用户设置页选中 Profile「openai」
///   → 在 base 会话里改一次 API（base 的 persona_api = "deepseek"）
///   → base 发出的 ApiConfigUpdated: active_api=openai, provider=deepseek
///   → 设置页显示「当前：deepseek / deepseek-v4-flash · Profile「openai」」
///   → 用户结论："刷新就自动切回默认 deepseek 了"（其实配置一个字节都没动）
/// ```
///
/// 实测同一台 Core 上两种视角并存：`RequestState` 快照（根 agent，无 persona
/// 引用）给的是正确的全局值，而 persona 触发的回推给的是 persona 值——同一
/// 事件类型两种语义，面板无从分辨。
///
/// ## 口径
///
/// ```text
/// 池        ← store 快照（core.toml，唯一真值）
/// 全局激活项 ← store 快照
/// 顶层默认   ← store 快照（provider / model / base_url 三个一起）
/// 生效值    ← 上面三项经 apply_active_profile 解析（**不套 persona 引用**）
/// ```
///
/// persona 的生效值**不需要**这个事件表达：Panel 已按 `会话覆盖 → teams.<id>
/// .api_profile → 全局 active_api → 顶层默认` 自己解析（`web/src/session-api.ts`）。
/// 两处各说一遍，正是 2026-11 那次"面板显示的 provider 与实际不一致"的病根。
///
/// 未接线（单测 / 启动早期，`pool` 为 `None`）时回退本 agent 快照——那是唯一
/// 拿得到的值，且此时也没有第二个视角可以打架。
pub(crate) fn resolve_global_api(
    mut cfg: AgentConfig,
    pool: Option<crate::api_pool::PoolSnapshot>,
) -> AgentConfig {
    if let Some(pool) = pool {
        cfg.api_profiles = pool.profiles;
        cfg.active_api = pool.active_api;
        // 顶层默认三件套：persona 改写过本 agent 的这几个字段，必须用磁盘真值
        // 还原，否则"全局激活项为空 → 回落顶层默认"这条路又把 persona 值漏出来。
        if !pool.default_provider.is_empty() {
            cfg.provider = pool.default_provider;
        }
        if !pool.default_model.is_empty() {
            cfg.model = pool.default_model;
        }
        if !pool.default_base_url.is_empty() {
            cfg.base_url = pool.default_base_url;
        }
    }
    // 全局激活项命中就用它（provider / model / base_url / key 同源）；
    // 未命中或池为空时保留顶层默认。
    cfg.apply_active_profile();
    cfg
}

impl Agent {
    /// Current API configuration summary (for the TUI settings form).
    pub async fn api_config(&self) -> AgentConfig {
        self.model.config.read().await.clone()
    }

    /// Emit the current API configuration to subscribers.
    ///
    /// 供应商池与全局激活项以共享 ConfigStore（core.toml）为准：发事件的
    /// 可能是任意 persona（如 SetSessionApi 之后的回推），其内存快照可能
    /// 落后于管理面——否则管理面新加的 profile 会被"看回去"，面板下拉
    /// 瞬间少项（2026-10 用户报障的连带效应）。
    pub async fn emit_api_config(&self) {
        for event in self.api_config_events().await {
            self.emit(event);
        }
    }

    /// 供应商配置快照的**事件形态**（不发，只组装）。
    ///
    /// 拆出来是为了让"面板重连的全量快照"（`RequestState`）能把这几条事件
    /// 和其它快照事件**按序装进一份列表**再一次性发出——而不是在模块里
    /// 先调一个 emit 再调另一个（顺序就成了调用顺序的副作用）。
    ///
    /// 生效值一律走 [`resolve_global_api`]：**全局口径**，与本 agent 的 persona
    /// 引用无关（见该函数的注释——这里曾经套 persona 解析，把 persona 的生效值
    /// 塞进没有归属标识的全局事件，面板于是显示"Profile 是 A、provider 是 B"）。
    pub async fn api_config_events(&self) -> Vec<BackendEvent> {
        let cfg = self.api_config().await;
        // 池 / 全局激活项 / 顶层默认取共享存储：发事件的可能是任意 persona，
        // 其内存快照可能落后于管理面，也可能已被 `apply_persona_api` 改写。
        let pool = self.api_pool_store_snapshot().await;
        let mut event_cfg = resolve_global_api(cfg.clone(), pool);
        let model = event_cfg.model.clone();
        event_cfg.system_prompt = cfg.system_prompt.clone();
        // 事件形状（谁带生效值、谁带池原样）是协议知识 → 模块里装配。
        let mut events = admin_api::api_config_events(&api_snapshot_of(&event_cfg), &model);
        // 会话级覆盖跟着一起发：Panel 要能显示"我这个会话实际走哪个 profile"。
        // 此前它自己用 localStorage 记、连上时重放——第二份真相。现在只有
        // Core 一家之言（路由依据与下发内容同源，不可能不一致）。
        //
        // **进程级**（`team_id: None`）且**跨全部人格**：Panel 对这条事件是
        // "整体替换"语义，发局部切片会让刷新后其他人格的条目连同当前会话的
        // 覆盖一起消失（2026-11 用户报障："换完会话模型一刷新就变回去"）。
        // 缺省 team_id 在 Panel 侧等于"全进程"，两侧语义由此对齐。
        events.push(BackendEvent::SessionApiOverrides {
            team_id: None,
            overrides: self.all_session_api_overrides().await,
        });
        events
    }

    /// Rebuild the LLM provider from the current config snapshot.
    ///
    /// 重建时统一包两层装饰器：计量（`llm::wrap_metering`——token 用量记录，
    /// 覆盖全部 LLM 出口，供余额/用量图表）+ 脱敏（`llm::wrap_redacting`——
    /// LLM 请求出口卡口）；同时把快照中的密钥登记进脱敏器——热更新后新密钥
    /// 立即纳入全部出口的拦截范围（幂等）。
    ///
    /// ## 为什么必须经 [`resolve_effective_api`]
    ///
    /// 这里此前无条件 `apply_active_profile()`，于是**每次 API 管理面操作**
    /// （保存 / 切换 / 删除 profile、切换 provider）都会把"引用了别的 profile"
    /// 的 persona 顶回全局激活项：面板仍按 `teams.<id>.api_profile` 显示，
    /// 实际路由却已换人——这就是"面板显示的 provider 与实际不一致"的主因
    /// （2026-11 用户报障）。声明式解析在 `apply_persona_api`，命令式重建走
    /// 这里，两条路径必须同口径。
    ///
    /// 生效模型一并写回 `active_model`：provider 是其 profile 构建的，请求
    /// 模型必须与它同源，否则覆盖端点会报 `model_not_found`。
    pub(crate) async fn rebuild_provider(&self, cfg: &AgentConfig) -> bool {
        let reference = self.model.persona_api.read().await.clone();
        let (mut resolved, metering_key) = resolve_effective_api(cfg.clone(), reference.as_deref());
        resolved.api_key = resolved.effective_api_key();
        resolved.base_url = resolved.effective_base_url();
        self.register_config_secrets(&resolved);
        match self.build_provider(&resolved) {
            Ok(p) => {
                let provider: Arc<dyn LlmProvider> = Arc::from(p);
                let provider = match self.metrics() {
                    Some(store) => crate::llm::wrap_metering(provider, store, metering_key),
                    None => provider,
                };
                let provider = match self.redactor() {
                    Some(redactor) => crate::llm::wrap_redacting(provider, redactor),
                    None => provider,
                };
                *self.model.provider.write().await = provider;
                self.set_model(resolved.model.clone()).await;
                true
            }
            Err(e) => {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message: format!("failed to build provider: {e}"),
                });
                false
            }
        }
    }

    /// 把配置快照中的全部密钥登记进脱敏器（幂等；未注入脱敏器 = no-op）。
    ///
    /// 覆盖顶层 `api_key`（已含 env 回退后的生效值）与 `api_profiles[*]`。
    /// 旧密钥保留登记——它同样敏感（例如切换 profile 后被替换的旧 key）。
    pub(crate) fn register_config_secrets(&self, cfg: &AgentConfig) {
        let Some(redactor) = self.redactor() else {
            return;
        };
        if !cfg.api_key.trim().is_empty() {
            redactor.register_secret(&cfg.api_key, "api_key");
        }
        for profile in &cfg.api_profiles {
            if !profile.api_key.trim().is_empty() {
                redactor.register_secret(&profile.api_key, &format!("api_key:{}", profile.name));
            }
        }
    }

    /// 供应商池快照：共享 ConfigStore（core.toml，管理面每次变更都会写回）
    /// 优先，读不到时回退本 agent 的配置快照（单元测试 / 未接线场景）。
    ///
    /// 为什么读共享文件而不是 `self.model.config`：配置变更命令（UpdateApiConfig /
    /// DeleteApi）在**管理面** agent 上执行，各 persona 持有的配置克隆可能
    /// 落后——而池是全局的（见 [`crate::api_pool`] 模块文档）。
    pub(crate) async fn api_pool_snapshot(&self) -> Vec<ApiProfile> {
        if let Some(snapshot) = self.api_pool_store_snapshot().await {
            return snapshot.profiles;
        }
        self.model.config.read().await.api_profiles.clone()
    }

    /// 共享存储的**完整**池快照（profiles + 全局激活项 + 顶层默认）。
    ///
    /// `None` = 未接线 / 读取失败；调用方自行回退本快照（event 发射等场景
    /// 需要 active_api 一并取共享存储口径，避免 persona 过期快照把面板里
    /// 新加的 profile「看回去」）。
    pub(crate) async fn api_pool_store_snapshot(&self) -> Option<crate::api_pool::PoolSnapshot> {
        let store = self.model.config_store.lock().await.clone()?;
        crate::api_pool::read_snapshot(&store).ok()
    }

    /// 子代理单次委派的 provider（`spawn_subagent` 的 `profile` 参数）：
    /// 按名从供应商池解析 → 构建 → 计量 + 脱敏装饰（与主 provider 同标准）。
    ///
    /// fail-closed：profile 不存在 / 缺 key / 构建失败都返回 Err（附可用
    /// 清单），由调用方经 `<subagent_event>` 回报——**不静默回退主模型**，
    /// 避免"指定了便宜模型实际烧了贵模型"的意外。
    pub(crate) async fn subagent_provider_for(
        &self,
        name: &str,
    ) -> Result<Arc<dyn LlmProvider>, String> {
        let mut config = self.model.config.read().await.clone();
        config.api_profiles = self.api_pool_snapshot().await;
        let (profile_name, _) = echo_defs::api_profile::parse_ref(name);
        if !config.api_profiles.iter().any(|p| p.name == profile_name) {
            let available: Vec<&str> = config
                .api_profiles
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            return Err(if available.is_empty() {
                format!(
                    "模型 profile「{name}」不存在（当前未配置任何供应商 profile，可在 Panel「API 设置」添加）"
                )
            } else {
                format!(
                    "模型 profile「{name}」不存在（可用: {}）",
                    available.join(", ")
                )
            });
        }
        let probe = resolve_probe_config(&config, name)?;
        if probe.api_key.trim().is_empty() {
            return Err(format!(
                "模型 profile「{name}」未配置 API Key（可在 Panel「API 设置」补填，或设置对应环境变量）"
            ));
        }
        // 安全：新 provider 登记该 profile 的密钥（幂等）；计量归属 = profile
        // 名（余额/用量图表的命名空间一致）。
        self.register_config_secrets(&probe);
        let built = self
            .build_provider(&probe)
            .map_err(|e| format!("模型 profile「{name}」provider 构建失败: {e}"))?;
        let provider: Arc<dyn LlmProvider> = Arc::from(built);
        let provider = match self.metrics() {
            Some(store) => crate::llm::wrap_metering(provider, store, profile_name),
            None => provider,
        };
        let provider = match self.redactor() {
            Some(redactor) => crate::llm::wrap_redacting(provider, redactor),
            None => provider,
        };
        Ok(provider)
    }

    /// 供应商配置变更后清掉已构建的会话级 provider 缓存。
    ///
    /// 会话级覆盖只存**引用字符串**，Provider 实例是按当时配置构建的缓存；API
    /// Key / 端点 / 模型默认值一改，旧缓存如果不清，下一次请求仍会打旧端点。
    /// 清掉后下一次 `resolve_session_route` 会按最新配置惰性重建。
    fn invalidate_session_provider_caches(&self) {
        self.model.session_providers.clear();
        self.model.session_override_failures.clear();
        if let Some(mgr) = self.registry() {
            for running in mgr.all() {
                running.agent.model.session_providers.clear();
                running.agent.model.session_override_failures.clear();
            }
        }
    }

    /// Save an API profile (or the top-level default when `name` is empty),
    /// activate it, rebuild the provider, and persist.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn update_api_config(
        &self,
        name: String,
        provider: String,
        model: String,
        base_url: String,
        api_key: String,
        thinking: Option<crate::config::ThinkingMode>,
        reasoning_effort: Option<crate::config::ReasoningEffort>,
        proxy: Option<echo_defs::proxy::ProxyMode>,
    ) {
        use agent_module_provider_llm::admin as pool;
        let mut config = self.model.config.write().await;
        // 继承基准：**当前生效**配置（`active_api` 解析后的那份）。新建
        // profile 时空字段从这里取，避免写出残缺 profile——残缺 profile
        // 单独 TestApi 必然 "provider build failed"，且极易误导用户以为
        // LLM 整体不可用。
        let defaults = {
            let mut resolved = config.clone();
            resolved.apply_active_profile();
            pool::PoolDefaults {
                provider: resolved.provider,
                model: resolved.model,
                base_url: resolved.base_url,
                api_key: resolved.api_key,
                thinking: resolved.thinking,
                reasoning_effort: resolved.reasoning_effort,
                proxy_mode: resolved.proxy_mode,
            }
        };
        let input = pool::UpsertInput {
            name: name.clone(),
            provider: provider.clone(),
            model: model.clone(),
            base_url,
            api_key,
            thinking,
            reasoning_effort,
            proxy,
        };
        // 规则在模块里（空字段继承 / 空 key 保留 / 非空 name 立即激活），
        // 宿主只执行它要求的副作用。
        let effects = if name.is_empty() {
            let mut writable = pool::PoolDefaults {
                provider: config.provider.clone(),
                model: config.model.clone(),
                base_url: config.base_url.clone(),
                api_key: config.api_key.clone(),
                thinking: config.thinking,
                reasoning_effort: config.reasoning_effort,
                proxy_mode: config.proxy_mode,
            };
            let effects = pool::update_defaults(&mut writable, &input);
            // 把改动搬回配置（视图只覆盖参与规则的那几项）。
            config.provider = writable.provider;
            config.model = writable.model;
            config.base_url = writable.base_url;
            config.api_key = writable.api_key;
            config.thinking = writable.thinking;
            config.reasoning_effort = writable.reasoning_effort;
            config.proxy_mode = writable.proxy_mode;
            effects
        } else {
            // 分离借用两个字段（不是整个 `config`）：`PoolState` 只需要池与
            // 激活指针，多借用一项都会把宿主类型带进模块。经 `DerefMut`
            // 一次拿到底再解构，避免两次 `&mut config.field` 的整锁借用冲突。
            let crate::config::AgentConfig {
                api_profiles,
                active_api,
                ..
            } = &mut *config;
            let mut state = pool::PoolState {
                profiles: api_profiles,
                active_api,
            };
            pool::upsert(&mut state, &defaults, input)
        };
        let cfg_snapshot = config.clone();
        drop(config);

        for effect in effects {
            match effect {
                pool::PoolEffect::RebuildProvider => {
                    // 生效模型由 `rebuild_provider` 与 provider 一并写回（同源）；
                    // 这里不再用入参 `model`——persona 引用了别的 profile 时，
                    // 入参属于"全局激活项"，拿它覆盖会把 persona 的模型换掉。
                    self.rebuild_provider(&cfg_snapshot).await;
                }
                pool::PoolEffect::BroadcastApiConfig => {}
                pool::PoolEffect::Notice(_)
                | pool::PoolEffect::Persist
                | pool::PoolEffect::BroadcastTeams => {}
            }
        }
        // 回执文案由模块给（它知道改的是什么），宿主只补"生效的是哪个模型"。
        //
        // 走 `Notice` 而不是 `Error`（2026-12）：这是**成功**回执。用 Error 会让
        // 面板弹一条红色 toast——"保存一个 API 配置"这种日常操作看起来像出错了。
        let label = if name.is_empty() {
            format!("default API updated: {provider} / {model}")
        } else {
            // 取**落盘后**的值：入参在"只改 base_url"这类局部更新里是空串，
            // 照抄会得到 `( / )`。
            match cfg_snapshot.api_profiles.iter().find(|p| p.name == name) {
                Some(p) => format!("API saved: {} ({} / {})", p.name, p.provider, p.model),
                None => format!("API saved: {name}"),
            }
        };
        self.emit(BackendEvent::Notice {
            team_id: None,
            session_id: None,
            ok: true,
            message: label,
        });
        // 先落盘、再广播：emit_api_config 以共享存储为准，必须等本次变更写入
        self.persist_config(&cfg_snapshot).await;
        self.invalidate_session_provider_caches();
        self.emit_api_config().await;
    }

    /// 切换到某个 profile（空 = 顶层默认）。
    ///
    /// **规则在模块里**（`agent_module_provider_llm::admin::switch`）：找不到
    /// 就明确报错、空名清空 active。宿主执行它要求的副作用（重建 provider /
    /// 落盘 / 广播）。
    pub(crate) async fn switch_api(&self, name: &str) {
        use agent_module_provider_llm::admin as pool;
        let mut config = self.model.config.write().await;
        let effects = {
            let crate::config::AgentConfig {
                api_profiles,
                active_api,
                ..
            } = &mut *config;
            pool::switch(
                &mut pool::PoolState {
                    profiles: api_profiles,
                    active_api,
                },
                name,
            )
        };
        let effects = match effects {
            Ok(effects) => effects,
            Err(message) => {
                drop(config);
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message,
                });
                return;
            }
        };
        let cfg_snapshot = config.clone();
        drop(config);

        for effect in effects {
            match effect {
                pool::PoolEffect::RebuildProvider => {
                    // 生效模型由 `rebuild_provider` 同源写回（它尊重 persona 引用）。
                    self.rebuild_provider(&cfg_snapshot).await;
                }
                pool::PoolEffect::Notice(message) => {
                    // 切成功 = 回执（`Notice`），不是错误：面板按 `ok` 选配色。
                    self.emit(BackendEvent::Notice {
                        team_id: None,
                        session_id: None,
                        ok: true,
                        message,
                    });
                }
                pool::PoolEffect::Persist
                | pool::PoolEffect::BroadcastApiConfig
                | pool::PoolEffect::BroadcastTeams => {}
            }
        }
        self.persist_config(&cfg_snapshot).await;
        self.emit_api_config().await;
    }

    /// 删除一个 profile；若删的是激活项，`active_api` 清空（回落顶层默认）。
    /// **规则在模块里**（`agent_module_provider_llm::admin::delete`）：池里本来
    /// 就没有时只回"not found"，宿主据此**不落盘、不重建 provider**（零写入）。
    pub(crate) async fn delete_api(self: &std::sync::Arc<Self>, name: &str) {
        use agent_module_provider_llm::admin as pool;
        let mut config = self.model.config.write().await;
        let effects = {
            let crate::config::AgentConfig {
                api_profiles,
                active_api,
                ..
            } = &mut *config;
            pool::delete(
                &mut pool::PoolState {
                    profiles: api_profiles,
                    active_api,
                },
                name,
            )
        };
        // 只有"真的删掉了"才需要落盘 / 重建（`delete` 在未命中时只回 Notice）。
        let removed = effects
            .iter()
            .any(|effect| matches!(effect, pool::PoolEffect::RebuildProvider));
        let cfg_snapshot = config.clone();
        drop(config);

        if !removed {
            for effect in effects {
                if let pool::PoolEffect::Notice(message) = effect {
                    self.emit(BackendEvent::Error {
                        session_id: None,
                        message,
                    });
                }
            }
            return;
        }
        self.rebuild_provider(&cfg_snapshot).await;
        // Session overrides pointing at the deleted profile must be dropped.
        self.drop_session_providers_of(name).await;
        for effect in effects {
            if let pool::PoolEffect::Notice(message) = effect {
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message,
                });
            }
        }
        self.persist_config(&cfg_snapshot).await;
        self.invalidate_session_provider_caches();
        self.emit_api_config().await;
    }

    /// Atomically rename an API profile (2026-10).
    ///
    /// Rewrites every by-name reference:
    /// 1. `[agent].api_profiles` 条目名 + `[agent].active_api`；
    /// 2. `[agent].teams[*].api_profile`（persona 引用，含未运行/禁用）；
    /// 3. 运行中 agent 的 persona 引用与计量归属（重建 provider——名字在
    ///    provider 构建时烘焙）；
    /// 4. 会话级覆盖（`session_providers` 重绑）；
    /// 5. 运行中 persona 的工作区对话引用。
    ///
    /// 一致性：先在克隆上算全新状态 → **单次落盘**（失败即中止；内存从未
    /// 提交 = 天然回滚）→ 提交内存 → 运行时传播（失败只告警——持久化已
    /// 正确，最差重启自愈）。
    ///
    /// 成功回 `ApiConfigUpdated` + `ApiProfilesUpdated`（teams 有变更时补
    /// `TeamsList`）；失败回 `Error` 且零写入。
    pub async fn rename_api(
        &self,
        from: &str,
        to: &str,
        admin: Option<&Arc<dyn crate::agent::registry::TeamAdmin>>,
    ) {
        use agent_module_provider_llm::admin as pool;
        // 命名规则在模块里（非空 / ≤128 / 无控制字符）。
        if let Err(message) = pool::validate_profile_name(to) {
            self.emit(BackendEvent::Error {
                session_id: None,
                message,
            });
            return;
        }
        let to = to.trim();

        let mut config = self.model.config.write().await;
        let old_active = config.active_api.clone();
        // 改名计划在**克隆上**算（模块给规则：源精确匹配、目标不冲突、同名
        // 幂等、连带改 active）。内存不动，直到落盘成功。
        let plan = {
            let crate::config::AgentConfig {
                api_profiles,
                active_api,
                ..
            } = &mut *config;
            pool::plan_rename(
                &pool::PoolState {
                    profiles: api_profiles,
                    active_api,
                },
                from,
                to,
            )
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(message) => {
                drop(config);
                self.emit(BackendEvent::Error {
                    session_id: None,
                    message,
                });
                return;
            }
        };
        if from == to {
            // 幂等 no-op：零写入，只回推（Panel 依赖回推收起表单）。
            drop(config);
            self.emit_api_config().await;
            return;
        }

        let mut new_cfg = config.clone();
        new_cfg.api_profiles = plan.profiles;
        new_cfg.active_api = plan.active_api;
        // teams 引用（含未运行/禁用 persona）：落盘前计算改写范围。
        // 管理面由**进程级处理器**注入（`process_commands`）——`Agent` 自己
        // 不再持有它（S4c：团队/全局配置的增删改都不经人格）。
        // 未接线（单测 / 无 manager）时按"无其他人格引用"处理：落盘照旧，
        // 只是不广播 `TeamsList`。这不是静默降级——人名引用与持久化无关。
        let changed_teams: Vec<String> = admin
            .map(|admin| admin.api_ref_owners(from))
            .unwrap_or_default();

        // 单次落盘：池 + active_api + teams 引用同一 patch（见 try_persist_rename）。
        if let Err(e) = self.try_persist_rename(&new_cfg, to, &changed_teams).await {
            drop(config);
            self.emit(BackendEvent::Error {
                session_id: None,
                message: format!("API rename failed: {e}"),
            });
            return;
        }

        // 落盘成功 → 提交内存。
        *config = new_cfg.clone();
        drop(config);
        if let Some(admin) = admin {
            admin.replace_api_refs(from, to);
        }

        // 运行时传播（持久化已正确；单点失败仅告警，重启自愈）。
        self.propagate_api_rename(from, to, &old_active, &new_cfg)
            .await;

        self.emit(BackendEvent::Error {
            session_id: None,
            message: format!("renamed API config: {from} → {to}"),
        });
        self.emit_api_config().await;
        if !changed_teams.is_empty() {
            self.emit_teams_list().await;
        }
    }

    /// 改名后的运行时传播（2026-10）：重建持旧名 provider 的包装器（计量
    /// 归属名在构建时烘焙，改名后不重建会继续按旧名记账），并重绑会话覆盖
    /// 与工作区对话引用。
    ///
    /// 只处理**运行中** agent；未运行 persona 的引用已由磁盘 patch 修正，
    /// 启用/重启后自然生效。
    async fn propagate_api_rename(
        &self,
        from: &str,
        to: &str,
        old_active: &str,
        new_cfg: &AgentConfig,
    ) {
        let active_renamed = old_active == from;
        // 1) 本 agent（管理面/进程级核心服务代理）。
        self.rebind_renamed_profile(from, to, active_renamed, new_cfg)
            .await;
        let _ = self.rebind_session_providers(from, to).await;
        // 工作区对话里的 `api_profile` 引用由模块持有 → 经命令通道传播。
        self.rename_workspace_api_refs(from, to).await;
        // 2) 全部运行中 persona（与 ClearHistory 的枚举口径一致）。
        if let Some(mgr) = self.registry() {
            for running in mgr.all() {
                let agent = &running.agent;
                agent
                    .rebind_renamed_profile(from, to, active_renamed, new_cfg)
                    .await;
                agent.rebind_session_providers(from, to).await;
                match agent.rename_workspace_api_refs_now(from, to).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        team = %running.id,
                        count = n,
                        "workspace api refs rewritten after rename"
                    ),
                    Err(e) => tracing::warn!(
                        team = %running.id,
                        error = %e,
                        "workspace api ref rewrite failed"
                    ),
                }
            }
        }
    }

    /// 改名传播到工作区对话引用（**异步入口**：只在有 tokio 运行时可用）。
    ///
    /// 分隔成两个方法是因为调用点不同：进程内传播已经在 async 上下文里
    /// （直接用 `_now`），而单 agent 入口可能不在——那里就 spawn 一份。
    async fn rename_workspace_api_refs(&self, from: &str, to: &str) {
        if let Err(error) = self.rename_workspace_api_refs_now(from, to).await {
            tracing::warn!(%error, %from, %to, "workspace api ref rewrite failed");
        }
    }

    /// 经命令通道让模块改写工作区对话里的 `api_profile` 引用，返回改写条数。
    ///
    /// 宿主不再持有 store：store 属于模块（独立仓库），宿主只能请求它改。
    async fn rename_workspace_api_refs_now(&self, from: &str, to: &str) -> Result<usize, String> {
        let host = self.module_host();
        let payload = serde_json::json!({
            "team_id": self.team_id(),
            "from": from,
            "to": to,
        });
        match host
            .dispatch_raw(
                agent_module_workspace::commands::RENAME_API_PROFILE,
                payload,
            )
            .await
        {
            None => Ok(0),
            Some(Ok(value)) => {
                Ok(value.get("changed").and_then(|v| v.as_u64()).unwrap_or(0) as usize)
            }
            Some(Err(message)) => Err(message),
        }
    }

    /// Test connectivity of an API config by sending a minimal probe request.
    ///
    /// `name` empty tests the active (top-level) config; otherwise the named
    /// profile's values are used. Emits `BackendEvent::ApiTestResult`; the
    /// active provider is never modified.
    pub(crate) async fn test_api_config(self: &std::sync::Arc<Self>, name: &str) {
        // 全流程（解析探针配置 → 探针 → 文案 → 事件）在模块里；宿主只提供
        // 「一次读取快照」与「一次探针往返」两个副作用出口。
        let host = AgentApiAdminHost::new(Arc::clone(self));
        admin_api::run_test_api(&host, name).await;
    }

    /// 刷新某条配置的**可用模型清单**（`RefreshApiModels`）。
    ///
    /// ## 三条边界
    ///
    /// 1. **只改清单**：不动 provider / base_url / key / 当前模型。刷新是
    ///    "看看这家还有哪些模型"，不是"换模型"——那条路是 `SwitchApi{"供应商:模型"}`。
    /// 2. **不重建 provider**：清单是候选项，不影响正在跑的连接。
    /// 3. **失败不写盘**：拿不到就只回 `ApiModels.error`，配置保持原样。
    ///    一次网络抖动不该把用户填过的清单清空。
    ///
    /// ## 顶层默认那一档
    ///
    /// `name` 为空时目标是"没有名字的那条默认配置"，它的清单存在
    /// `[agent].models`（不在 `api_profiles` 里）——所以走另外一条写回路径。
    pub(crate) async fn refresh_api_models(&self, name: &str) {
        use agent_module_provider_llm::admin as pool;
        // 引用可能带 `:模型`（`kimi:k3`）；刷新只关心供应商那一段。
        let (target, _) = echo_defs::api_profile::parse_ref(name);

        // 解析这一条的实际连接参数（缺字段按 provider 缺省补齐）。
        let config = self.model.config.read().await.clone();
        let probe = match resolve_probe_config(&config, &target) {
            Ok(probe) => probe,
            Err(message) => {
                self.emit(BackendEvent::ApiModels {
                    name: target,
                    models: Vec::new(),
                    error: message,
                });
                return;
            }
        };
        // 出口代理：与 provider 调用同源（实时来源优先，快照兜底）。
        let mut probe = probe;
        if let Some(resolver) = self.proxy_resolver() {
            if let Some(url) = resolver() {
                probe.proxy_url = Some(url);
            }
        }
        let provider_cfg = crate::llm::project(&probe);
        let fetched = match agent_module_provider_llm::list_models(&provider_cfg).await {
            Ok(fetched) => fetched,
            Err(error) => {
                // 失败**不落盘**：一次网络抖动不该清空用户填过的清单。
                self.emit(BackendEvent::ApiModels {
                    name: target,
                    models: Vec::new(),
                    error,
                });
                return;
            }
        };

        let (merged, persisted) = {
            let mut cfg = self.model.config.write().await;
            if target.is_empty() {
                // 顶层默认：清单存在 `[agent].models`（与 `ApiProfile::models`
                // 同义，只是这条配置没有名字）。与 `record_models` 同规则：
                // 用上游结果**替换**（上游已不提供的旧项清掉），`model` 字段不动。
                let mut replaced: Vec<String> = Vec::new();
                for model in &fetched {
                    let model = model.trim();
                    if !model.is_empty() && !replaced.iter().any(|m| m == model) {
                        replaced.push(model.to_string());
                    }
                }
                cfg.models = replaced.clone();
                (replaced, cfg.clone())
            } else {
                let crate::config::AgentConfig {
                    api_profiles,
                    active_api,
                    ..
                } = &mut *cfg;
                let mut state = pool::PoolState {
                    profiles: api_profiles,
                    active_api,
                };
                match pool::record_models(&mut state, &target, fetched.clone()) {
                    Some(_effects) => {
                        let snapshot = cfg.clone();
                        let merged = snapshot
                            .api_profiles
                            .iter()
                            .find(|p| p.name == target)
                            .map(|p| p.models.clone())
                            .unwrap_or(fetched);
                        (merged, snapshot)
                    }
                    None => {
                        drop(cfg);
                        self.emit(BackendEvent::ApiModels {
                            name: target.clone(),
                            models: Vec::new(),
                            error: format!("API config not found: {target}"),
                        });
                        return;
                    }
                }
            }
        };
        // 先落盘再广播：面板收到事件时配置已经是磁盘上的事实
        // （否则"刷新后重启又没了"这种问题只在下次启动才暴露）。
        self.persist_config(&persisted).await;
        self.emit(BackendEvent::ApiModels {
            name: target,
            models: merged,
            error: String::new(),
        });
        self.emit_api_config().await;
    }

    /// 查询 API 账户余额 / 订阅额度。
    ///
    /// `name` 空 = 全局默认配置，非空 = 该 profile；用 profile 自身的
    /// api_key / base_url 请求。按 provider 分流：
    ///
    /// - `openai-chatgpt`：调 `/backend-api/codex/usage`，把配额百分比、
    ///   套餐、重置时间塞进 `ApiBalanceResult`，**不落余额快照**（语义不同，
    ///   进了图表会被当成 CNY 金额）。
    /// - `opencode-go`：调 `/inference/go/v1/usage`，三个用量窗口（5 小时 / 周 /
    ///   月）进 `usage_windows`，同样**不落余额快照**。
    /// - 其它（DeepSeek）：走 `/user/balance`，成功落一条本地余额快照。
    pub(crate) async fn query_api_balance(&self, name: &str) {
        // 手动「查余额」与周期快照共用同一把锁（2026-10 审计 P2）：慢查询
        // 叠加本轮周期 tick 会造成同秒重复采样。
        let _snapshot_guard = self.model.balance_snapshot_lock.lock().await;
        let config = self.model.config.read().await.clone();
        let probe = match resolve_probe_config(&config, name) {
            Ok(probe) => probe,
            Err(message) => {
                self.emit_balance_fail(name, message).await;
                return;
            }
        };
        // 出口代理：**实时**来源优先，快照兜底。
        //
        // 这条路径此前只读 `probe.proxy_url`——那是建 agent 时的快照，而代理
        // 模块的 mount 晚于 agent 构造，冷启动时**必然为空**。于是「查额度」
        // 直连 `chatgpt.com` 被地区拒绝（403 unsupported_country_region_territory），
        // 面板上一句"额度查询失败"，而代理明明在跑。与 provider 调用路径同源
        // 的那个闭包（`Agent::proxy_resolver`）就是为这件事存下来的。
        let mut probe = probe;
        if let Some(resolver) = self.proxy_resolver() {
            if let Some(url) = resolver() {
                probe.proxy_url = Some(url);
            }
        }
        let is_chatgpt = probe.provider == "openai-chatgpt";
        match fetch_balance(&probe).await {
            Ok(fetched) => {
                // 成功即落快照：手动查询与周期任务共享同一数据源。
                // ChatGPT（配额）与 OpenCode Go（用量窗口）跳过——它们的"数"
                // 不是金额，进了余额图会被当成 CNY / USD。
                let is_money = fetched.quota.is_none() && fetched.windows.is_empty();
                if is_money {
                    if let Some(store) = self.metrics() {
                        store.record_balance(
                            name,
                            &fetched.currency,
                            parse_amount(&fetched.total),
                            parse_amount(&fetched.granted),
                            parse_amount(&fetched.topped_up),
                        );
                    }
                }
                let message = if is_chatgpt {
                    chatgpt_quota_summary(&fetched)
                } else if !fetched.windows.is_empty() {
                    opencode_go_usage_summary(&fetched)
                } else if fetched.available {
                    "余额已更新".into()
                } else {
                    "账户当前不可用（余额不足或已停用）".into()
                };
                let usage_windows: Vec<ApiUsageWindow> = fetched
                    .windows
                    .iter()
                    .map(|window| ApiUsageWindow {
                        id: window.id.clone(),
                        used_percent: window.used_percent,
                        reached: window.reached,
                        reset_at: window.reset_at,
                        reset_after_seconds: window.reset_after_seconds,
                    })
                    .collect();
                self.emit(BackendEvent::ApiBalanceResult {
                    name: name.into(),
                    ok: true,
                    available: fetched.available,
                    total: fetched.total,
                    granted: fetched.granted,
                    topped_up: fetched.topped_up,
                    currency: fetched.currency,
                    message,
                    quota: fetched.quota.map(|quota| ApiQuota {
                        plan_type: quota.plan_type,
                        used_percent: quota.used_percent,
                        window_seconds: quota.window_seconds,
                        reset_at: quota.reset_at,
                        reset_after_seconds: quota.reset_after_seconds,
                        reset_credits: quota.reset_credits,
                        applicable_reset_credits: quota.applicable_reset_credits,
                        credits_balance: quota.credits_balance,
                        has_credits: quota.has_credits,
                        unlimited: quota.unlimited,
                        spend_control_reached: quota.spend_control_reached,
                    }),
                    usage_windows,
                });
            }
            Err(message) => self.emit_balance_fail(name, message).await,
        }
    }

    /// 余额查询失败时发 `ApiBalanceResult{ok:false}`。
    pub(crate) async fn emit_balance_fail(&self, name: &str, message: String) {
        self.emit(BackendEvent::ApiBalanceResult {
            name: name.into(),
            ok: false,
            available: false,
            total: String::new(),
            granted: String::new(),
            topped_up: String::new(),
            currency: String::new(),
            message,
            quota: None,
            usage_windows: Vec::new(),
        });
    }

    /// 响应 `QueryApiMetrics`：返回本地积累的余额/用量序列（近 7 天窗口）。
    ///
    /// `name` 空 = 默认配置 + 全部 profile；非空 = 指定 profile。每个目标
    /// 一条 entry（暂无数据 = 空序列）。费用估算按 `[agent.pricing]` 定价表。
    pub(crate) async fn query_api_metrics(&self, name: &str) {
        let Some(store) = self.metrics() else {
            // 未接线（测试 / 旧装配）：回空表，面板按"数据积累中"处理。
            self.emit(BackendEvent::ApiMetrics {
                entries: Vec::new(),
            });
            return;
        };
        let config = self.model.config.read().await.clone();
        let names: Vec<String> = if name.is_empty() {
            metrics_targets(&config)
        } else {
            vec![name.to_string()]
        };
        let since = crate::metrics::now_ms() - crate::metrics::METRICS_WINDOW_MS;
        let mut entries = Vec::with_capacity(names.len());
        for target in names {
            let balance = store
                .balance_points(&target, since)
                .into_iter()
                .map(|point| crate::event::ApiBalancePoint {
                    ts_ms: point.ts_ms,
                    total: point.total,
                    granted: point.granted,
                    topped_up: point.topped_up,
                    currency: point.currency,
                })
                .collect();
            let mut cost_currency = String::new();
            let usage = store
                .usage_slices(&target, since)
                .into_iter()
                .map(|slice| {
                    let cost = crate::metrics::estimate_cost(
                        &config.pricing,
                        &slice.model,
                        slice.ts_ms,
                        slice.prompt_tokens,
                        slice.completion_tokens,
                        slice.cache_hit_tokens,
                    );
                    if cost_currency.is_empty() {
                        if let Some((_, currency)) = &cost {
                            cost_currency = currency.clone();
                        }
                    }
                    crate::event::ApiUsagePoint {
                        ts_ms: slice.ts_ms,
                        model: slice.model,
                        prompt_tokens: slice.prompt_tokens,
                        completion_tokens: slice.completion_tokens,
                        cache_hit_tokens: slice.cache_hit_tokens,
                        calls: slice.calls,
                        est_cost: cost.map(|(value, _)| value),
                    }
                })
                .collect();
            entries.push(crate::event::ApiMetricsEntry {
                name: target,
                balance,
                usage,
                cost_currency,
            });
        }
        self.emit(BackendEvent::ApiMetrics { entries });
    }

    /// 启动周期余额快照任务（组合根对全局管理 Agent 调用一次）。
    ///
    /// 每 `[agent].balance_snapshot_secs` 秒（默认 600；0 = 关闭；下限 30s）
    /// 对所有可查询目标（顶层默认 + 各 profile，要求 DeepSeek 端点且有 key）
    /// 调一次 `/user/balance` 落快照。失败静默（debug 日志）——面向用户的
    /// 报错由手动「查余额」路径呈现。
    pub fn start_balance_snapshot_task(self: &Arc<Self>) {
        let agent = Arc::clone(self);
        let cancel = self.turns.cancel.clone();
        tokio::spawn(async move {
            let period_secs = agent.model.config.read().await.balance_snapshot_secs;
            if period_secs == 0 {
                tracing::info!("balance snapshot task disabled (balance_snapshot_secs = 0)");
                return;
            }
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(period_secs.max(30)));
            loop {
                tokio::select! {
                    _ = interval.tick() => agent.snapshot_balances_once().await,
                    _ = cancel.cancelled() => break,
                }
            }
        });
    }

    /// 单次快照：给所有可查询目标记录一条余额快照。
    async fn snapshot_balances_once(&self) {
        let Some(store) = self.metrics() else {
            return;
        };
        // 周期任务与手动「查余额」共用锁（2026-10 审计 P2）：慢查询叠加
        // 本轮周期 tick 会造成同秒重复采样——try_lock 失败（手动查询正在
        // 进行）时跳过本轮，下个 tick 再采。
        let Ok(_snapshot_guard) = self.model.balance_snapshot_lock.try_lock() else {
            tracing::debug!("balance snapshot skipped (manual balance query in flight)");
            return;
        };
        let config = self.model.config.read().await.clone();
        let targets = metrics_targets(&config);
        // 多个 profile 时并发查询（tokio::join!）——此前串行，多 profile
        // 时一轮总耗时 = Σ（逐条查询 + 网络延迟），反而拉长本轮窗口。
        let probes: Vec<_> = targets
            .iter()
            .filter_map(|target| {
                let probe = resolve_probe_config(&config, target).ok()?;
                if deepseek_balance_endpoint(&probe.base_url).is_none()
                    || probe.effective_api_key().is_empty()
                {
                    return None;
                }
                Some((target, probe))
            })
            .collect();
        let futures = probes
            .iter()
            .map(|(_, probe)| fetch_balance(probe))
            .collect::<Vec<_>>();
        for ((target, _), result) in probes.iter().zip(futures) {
            let fetched = result.await;
            match fetched {
                Ok(fetched) => store.record_balance(
                    target,
                    &fetched.currency,
                    parse_amount(&fetched.total),
                    parse_amount(&fetched.granted),
                    parse_amount(&fetched.topped_up),
                ),
                Err(error) => {
                    tracing::debug!(target = %target, %error, "balance snapshot failed");
                }
            }
        }
    }

    /// Persist the system prompt module text to `[modules.system_prompt]`
    /// instead of `[agent]`. The API config no longer owns the system prompt.
    pub(crate) async fn persist_system_prompt_module(&self, text: &str) {
        let store = match self.model.config_store.lock().await.clone() {
            Some(s) => s,
            None => return,
        };
        let text = text.to_string();
        if let Err(error) = store.patch(|root| {
            let modules = echo_config::ensure_table(root, "modules");
            let system_prompt = echo_config::ensure_table(modules, "system_prompt");
            system_prompt.insert("text".into(), toml::Value::String(text));
            Ok(())
        }) {
            tracing::warn!(error = %error, "failed to persist system prompt module");
        }
    }

    /// Persist a config snapshot's `[agent]` section back to the TOML file
    /// through the shared [`echo_config::ConfigStore`].
    pub(crate) async fn persist_config(&self, cfg: &AgentConfig) {
        let store = match self.model.config_store.lock().await.clone() {
            Some(s) => s,
            None => return,
        };
        tracing::debug!(api_key_len = cfg.api_key.len(), "persisting agent config");
        if let Err(e) = store.patch(|root| patch_agent_table(root, cfg)) {
            tracing::warn!(error = %e, "failed to persist agent config");
            return;
        }
        tracing::info!(path = %store.path().display(), "agent config persisted");
    }

    /// 改名专用落盘：供应商池 / `active_api` / `teams[*].api_profile` 引用
    /// 在**同一次** [`ConfigStore::patch`] 内改写（write_lock + tmp→rename
    /// 原子替换）——两条写路径合一时序，杜绝"池已改名、teams 未改"的
    /// 崩溃窗口（该窗口内 persona 引用悬空、会静默回退全局默认）。
    ///
    /// 无 ConfigStore（单测 / 嵌入场景）→ `Ok`，由调用方只改内存。
    async fn try_persist_rename(
        &self,
        cfg: &AgentConfig,
        to: &str,
        changed_team_ids: &[String],
    ) -> Result<(), String> {
        let store = match self.model.config_store.lock().await.clone() {
            Some(s) => s,
            None => return Ok(()),
        };
        let to_owned = to.to_string();
        let ids = changed_team_ids.to_vec();
        store
            .patch(move |root| {
                patch_agent_table(root, cfg)?;
                // 磁盘 teams 表已由 patch_agent_table 原样带回——在此基础上
                // 只改引用名（直接改字段，避免重序列化 TeamMember 的口径分叉）。
                if let Some(agent) = root.get_mut("agent").and_then(|v| v.as_table_mut()) {
                    if let Some(teams) = agent.get_mut("teams").and_then(|v| v.as_table_mut()) {
                        for id in &ids {
                            if let Some(entry) = teams.get_mut(id).and_then(|v| v.as_table_mut()) {
                                entry.insert(
                                    "api_profile".into(),
                                    toml::Value::String(to_owned.clone()),
                                );
                            }
                        }
                    }
                }
                Ok(())
            })
            .map_err(|e| format!("persist error: {e}"))
    }
}

/// 把 `cfg` 快照序列化进 `root["agent"]`。
///
/// **补丁规则在模块里**（`agent_module_provider_llm::api_admin::patch_agent_table`）：
/// 「api_key 保留磁盘值」「teams 以磁盘为准」是 API 设置面的口径，不是宿主的。
/// 宿主只负责把它自己的配置类型序列化成表（`#[serde(skip_serializing)]` 之类
/// 的细节宿主最清楚）。
fn patch_agent_table(root: &mut toml::Table, cfg: &AgentConfig) -> Result<(), String> {
    let value = toml::Value::try_from(cfg).map_err(|e| format!("serialize agent config: {e}"))?;
    admin_api::patch_agent_table(root, value, &cfg.api_key)
}

/// 一次余额查询的结果（金额为原始字符串，如 `"1287.91"`）。
///
/// 实现归 provider 模块（[`agent_module_provider_llm::balance`]）：端点归一
/// 与响应字段是**供应商的知识**。这里只留一个适配器——把宿主的
/// `AgentConfig` 投影成模块认识的 [`agent_module_provider_llm::ProviderConfig`]。
pub(crate) use agent_module_provider_llm::balance::BalanceFetch;

/// 请求 DeepSeek `/user/balance`（15s 超时；无事件 / 记录副作用）。
pub(crate) async fn fetch_balance(probe: &AgentConfig) -> Result<BalanceFetch, String> {
    let projection = agent_module_provider_llm::ProviderConfig {
        provider: probe.provider.clone(),
        base_url: probe.effective_base_url(),
        model: probe.model.clone(),
        api_key: probe.effective_api_key(),
        thinking: probe.thinking,
        reasoning_effort: probe.reasoning_effort,
        prompt_cache: probe.prompt_cache,
        proxy_url: probe.proxy_url.clone(),
        proxy_mode: probe.proxy_mode,
    };
    agent_module_provider_llm::balance::fetch_balance(&projection).await
}

/// 把 chatgpt 通道的 `BalanceFetch`（字段被借用为配额数据）拼成人话。
///
/// 字段含义（见 `agent_module_provider_llm::balance::fetch_chatgpt_quota`）：
/// - `total` = 已用百分比
/// - `currency` = 套餐名
/// - `granted` = reset_at（Unix 秒字符串）
/// - `topped_up` = reset_after_seconds
/// - `available` = 是否还能调用
///
/// 2026-12：`quota` 明细可���后**优先用它**——它带来窗口长度、重置卡、付费
/// 余额三样前者没有的信息。旧的借用字段保留为回落（老 Core / 老前缀数据）。
fn chatgpt_quota_summary(fetched: &BalanceFetch) -> String {
    if let Some(quota) = fetched.quota.as_ref() {
        return quota_summary(quota);
    }
    let plan = if fetched.currency.is_empty() {
        "未知套餐"
    } else {
        fetched.currency.as_str()
    };
    let percent = fetched.total.as_str();
    let reset_at: i64 = fetched.granted.parse().unwrap_or(0);
    let reset_text = if reset_at > 0 {
        match chrono::DateTime::from_timestamp(reset_at, 0) {
            Some(utc) => {
                let cn = utc.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap());
                cn.format("%Y-%m-%d %H:%M").to_string()
            }
            None => format!("unix {reset_at}"),
        }
    } else {
        "未知".to_string()
    };
    let secs: u64 = fetched.topped_up.parse().unwrap_or(0);
    let countdown = if secs > 0 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if h > 0 {
            format!("（约 {h} 小时 {m} 分后）")
        } else {
            format!("（约 {m} 分钟后）")
        }
    } else {
        String::new()
    };
    if fetched.available {
        format!("ChatGPT 订阅 {plan} 已用 {percent}%，{reset_text} 重置")
    } else {
        format!("ChatGPT 订阅 {plan} 配额已用尽（{percent}%），{reset_text} 重置{countdown}")
    }
}

/// OpenCode Go 的三个用量窗口 → 人话摘要（面板把它当 tooltip）。
///
/// 例：`OpenCode Go 用量：5 小时 2%，约 4 小时 58 分后重置 · 本周 10%，约 2 天 16 小时后重置 · 本月 29%，约 8 天 14 小时后重置`
fn opencode_go_usage_summary(fetched: &BalanceFetch) -> String {
    let parts: Vec<String> = fetched
        .windows
        .iter()
        .map(|window| {
            let label = match window.id.as_str() {
                "rolling" => "5 小时",
                "weekly" => "本周",
                "monthly" => "本月",
                other => other,
            };
            let mut part = format!("{label} {}%", window.used_percent);
            if window.reached {
                part.push_str("（已达上限）");
            }
            if window.reset_after_seconds > 0 {
                part.push_str(&format!(
                    "，约 {}后重置",
                    countdown_text(window.reset_after_seconds)
                ));
            } else if window.reset_at > 0 {
                let reset = chrono::DateTime::from_timestamp(window.reset_at as i64, 0)
                    .map(|utc| {
                        utc.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                            .format("%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| format!("unix {}", window.reset_at));
                part.push_str(&format!("，{reset} 重置"));
            }
            part
        })
        .collect();
    format!("OpenCode Go 用量：{}", parts.join(" · "))
}

/// 秒 → “N 天 N 小时” / “N 小时 N 分” / “N 分”。
fn countdown_text(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    if hours >= 24 {
        format!("{} 天 {} 小时", hours / 24, hours % 24)
    } else if hours > 0 {
        format!("{hours} 小时 {minutes} 分")
    } else {
        format!("{minutes} 分")
    }
}

/// 用结构化明细拼配额摘要（人话，一行）。
///
/// 为什么不复用 [`ChatGptUsage::human_summary`]：那份活在上游模块里、不带
/// 本地时区格式化（模块不依赖 chrono 的时区表也有意为之）。这里的输入是
/// 已经投影过的 [`ApiQuota`]，格式化归宿主——它知道用户在哪。
fn quota_summary(quota: &agent_module_provider_llm::balance::BalanceQuota) -> String {
    let plan = if quota.plan_type.is_empty() {
        "未知套餐".to_string()
    } else {
        quota.plan_type.clone()
    };
    // 窗口：上游只给秒数，换算成"7 天"这类说法比 604800 好读。
    let window = if quota.window_seconds >= 86400 {
        format!("{} 天窗口，", quota.window_seconds / 86400)
    } else if quota.window_seconds > 0 {
        format!("{} 小时窗口，", quota.window_seconds / 3600)
    } else {
        String::new()
    };
    let reset_text = if quota.reset_at > 0 {
        match chrono::DateTime::from_timestamp(quota.reset_at as i64, 0) {
            Some(utc) => utc
                .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
                .format("%m-%d %H:%M")
                .to_string(),
            None => format!("unix {}", quota.reset_at),
        }
    } else {
        "未知".to_string()
    };
    let countdown = if quota.reset_after_seconds > 0 {
        let h = quota.reset_after_seconds / 3600;
        let m = (quota.reset_after_seconds % 3600) / 60;
        if h >= 24 {
            format!("（{} 天 {} 小时后）", h / 24, h % 24)
        } else {
            format!("（{h} 小时 {m} 分后）")
        }
    } else {
        String::new()
    };
    // 重置卡是配额打满时唯一的自救手段，无论有没有都要说——"0 张"本身
    // 就是答案（用户据此知道只能等窗口）。
    let cards = if quota.reset_credits > 0 {
        if quota.applicable_reset_credits == quota.reset_credits {
            format!("重置卡 {} 张", quota.reset_credits)
        } else {
            format!(
                "重置卡 {} 张（当前可用 {} 张）",
                quota.reset_credits, quota.applicable_reset_credits
            )
        }
    } else {
        "无重置卡".to_string()
    };
    let mut extras = vec![cards];
    if quota.unlimited {
        extras.push("不限量".to_string());
    }
    if quota.has_credits && !quota.credits_balance.is_empty() && quota.credits_balance != "0" {
        extras.push(format!("付费余额 {}", quota.credits_balance));
    }
    if quota.spend_control_reached {
        extras.push("已达消费上限".to_string());
    }
    let tail = extras.join(" · ");
    if quota.used_percent >= 100 || !fetched_available(quota) {
        format!(
            "ChatGPT 订阅 {plan} 配额已用尽（{}%），{window}{reset_text} 重置{countdown} · {tail}",
            quota.used_percent
        )
    } else {
        format!(
            "ChatGPT 订阅 {plan} 已用 {}%，{window}{reset_text} 重置 · {tail}",
            quota.used_percent
        )
    }
}

/// 配额是否还可调用。`used_percent < 100` 且没触顶。
///
/// 单独一个函数是为了让上面那句判断读起来是"是否可用"而不是一串比较；
/// 真正的权威是 `rate_limit.allowed`，但它没进 `ApiQuota`（面板要按
/// `available` 字段渲染，那是同一份数据）。
fn fetched_available(quota: &agent_module_provider_llm::balance::BalanceQuota) -> bool {
    !quota.spend_control_reached && quota.used_percent < 100
}

/// 宽松解析金额字符串（失败 = 0.0；不阻断快照记录）。
pub(crate) use agent_module_provider_llm::balance::parse_amount;

/// 从 base_url 推导 DeepSeek 余额查询端点。
pub(crate) use agent_module_provider_llm::balance::deepseek_balance_endpoint;

/// 「全部目标」列表：顶层默认（`""`）+ 全部 profile 名。
///
/// 顶层默认与 active profile 指向同一配置时（`active_api` 命中池中某
/// profile——空名的解析会合入该 profile），去重跳过空名，避免同一账户
/// 产生双份序列。
fn metrics_targets(config: &AgentConfig) -> Vec<String> {
    admin_api::metrics_targets(&api_snapshot_of(config))
}

/// Build the config snapshot used for a connectivity probe.
///
/// `name` empty → active (top-level) config with the active profile merged
/// in; otherwise the named profile's non-empty values override the current
/// effective config. Returns an error string when the profile does not exist
/// or the resolved config has no provider.
pub(crate) fn resolve_probe_config(
    config: &crate::config::AgentConfig,
    name: &str,
) -> Result<crate::config::AgentConfig, String> {
    let snapshot = api_snapshot_of(config);
    let probe = admin_api::resolve_probe_config(&snapshot, name)?;
    // 探针只用到 API 那几项，其余（pricing / max_tokens / 工具配置）沿用原
    // 快照——provider 构建会读它们。
    let mut out = config.clone();
    out.provider = probe.provider;
    out.model = probe.model;
    out.models = probe.models;
    out.base_url = probe.base_url;
    out.api_key = probe.api_key;
    out.thinking = probe.thinking;
    out.reasoning_effort = probe.reasoning_effort;
    Ok(out)
}

/// 宿主配置 → 模块认识的窄视图（模块不依赖 `AgentConfig`）。
pub(crate) fn api_snapshot_of(config: &AgentConfig) -> ApiSnapshot {
    ApiSnapshot {
        provider: config.provider.clone(),
        model: config.model.clone(),
        models: config.models.clone(),
        base_url: config.base_url.clone(),
        api_key: config.api_key.clone(),
        thinking: config.thinking,
        reasoning_effort: config.reasoning_effort,
        api_profiles: config.api_profiles.clone(),
        active_api: config.active_api.clone(),
        system_prompt: config.system_prompt.clone(),
    }
}

/// 窄视图 → 宿主配置（沿用 `base` 的其余字段）。
fn config_from_snapshot(base: &AgentConfig, snapshot: &ApiSnapshot) -> AgentConfig {
    let mut out = base.clone();
    out.provider = snapshot.provider.clone();
    out.model = snapshot.model.clone();
    out.models = snapshot.models.clone();
    out.base_url = snapshot.base_url.clone();
    out.api_key = snapshot.api_key.clone();
    out.thinking = snapshot.thinking;
    out.reasoning_effort = snapshot.reasoning_effort;
    out.api_profiles = snapshot.api_profiles.clone();
    out.active_api = snapshot.active_api.clone();
    out
}

/// [`ApiAdminHost`] 的宿主实现：一个 persona 视角的 API 设置副作用出口。
pub(crate) struct AgentApiAdminHost {
    agent: Arc<Agent>,
}

impl AgentApiAdminHost {
    pub(crate) fn new(agent: Arc<Agent>) -> Self {
        Self { agent }
    }
}

impl ApiAdminHost for AgentApiAdminHost {
    fn snapshot(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ApiSnapshot> + Send + '_>> {
        Box::pin(async move {
            let config = self.agent.model.config.read().await.clone();
            api_snapshot_of(&config)
        })
    }

    fn rebuild_provider<'a>(
        &'a self,
        snapshot: ApiSnapshot,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let base = self.agent.model.config.read().await.clone();
            let config = config_from_snapshot(&base, &snapshot);
            self.agent.rebuild_provider(&config).await
        })
    }

    fn persist<'a>(
        &'a self,
        snapshot: ApiSnapshot,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let base = self.agent.model.config.read().await.clone();
            let config = config_from_snapshot(&base, &snapshot);
            self.agent.persist_config(&config).await;
        })
    }

    fn probe<'a>(
        &'a self,
        snapshot: ApiSnapshot,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'a>>
    {
        Box::pin(async move {
            // 探针用**临时** provider（不碰运行中的那个）：建失败 / 超时都
            // 只影响这一次测试。
            let base = self.agent.model.config.read().await.clone();
            let probe_config = config_from_snapshot(&base, &snapshot);
            // 探针也走实时代理来源：用过期快照去探，会把"代理换了端口"
            // 报成"API Key 无效"，而面板上代理明明在跑。
            let provider = self
                .agent
                .build_provider(&probe_config)
                .map_err(|error| format!("provider build failed: {error}"))?;
            let request = ChatRequest {
                model: probe_config.model.clone(),
                messages: vec![ChatMessage::user("ping")],
                tools: None,
                temperature: Some(0.0),
                max_tokens: Some(4),
            };
            match tokio::time::timeout(std::time::Duration::from_secs(20), provider.chat(&request))
                .await
            {
                Ok(Ok(response)) => Ok(response.content.unwrap_or_default()),
                Ok(Err(error)) => Err(format!("{error}")),
                Err(_) => Err("请求超时（>20s）".into()),
            }
        })
    }

    fn emit(&self, event: BackendEvent) {
        self.agent.emit(event);
    }
}

#[cfg(test)]
mod snapshot_parity_tests {
    use super::*;

    /// 配额摘要：把明细摊成一句话，且**重置卡无论如何都要出现**。
    ///
    /// 这条守的是"用户看得懂自己还有没有救"：配额 100% 时，唯一有用的信息
    /// 是"有没有重置卡 + 什么时候自动重置"。缺了任何一项，用户只能干等或
    /// 手动去 ChatGPT 网站翻两页。
    #[test]
    fn quota_summary_surfaces_reset_cards_and_window() {
        use agent_module_provider_llm::balance::BalanceQuota;
        let quota = BalanceQuota {
            plan_type: "prolite".into(),
            used_percent: 100,
            window_seconds: 604800,
            reset_at: 1797665459,
            reset_after_seconds: 74 * 3600,
            reset_credits: 3,
            applicable_reset_credits: 3,
            credits_balance: "0".into(),
            has_credits: false,
            unlimited: false,
            spend_control_reached: false,
        };
        let text = quota_summary(&quota);
        assert!(text.contains("配额已用尽"), "{text}");
        assert!(text.contains("7 天窗口"), "{text}");
        assert!(text.contains("重置卡 3 张"), "{text}");
        assert!(text.contains("3 天 2 小时后"), "倒计时按天+小时给：{text}");

        // 卡分档且只有部分适用时，两个数都要露出来。
        let partial = BalanceQuota {
            used_percent: 43,
            reset_credits: 4,
            applicable_reset_credits: 1,
            ..quota.clone()
        };
        let text = quota_summary(&partial);
        assert!(text.contains("已用 43%"), "{text}");
        assert!(text.contains("重置卡 4 张（当前可用 1 张）"), "{text}");

        // 没有卡也必须说，空着等于让用户以为没查到。
        let none = BalanceQuota {
            reset_credits: 0,
            applicable_reset_credits: 0,
            ..quota
        };
        assert!(quota_summary(&none).contains("无重置卡"));
    }

    /// OpenCode Go 的用量摘要：三个窗口都要出现，触顶与重置倒计时都要说。
    #[test]
    fn opencode_go_usage_summary_lists_three_windows_and_resets() {
        use agent_module_provider_llm::balance::BalanceWindow;
        let fetched = BalanceFetch {
            available: false,
            windows: vec![
                BalanceWindow {
                    id: "rolling".into(),
                    used_percent: 2,
                    reached: false,
                    reset_at: 0,
                    reset_after_seconds: 4 * 3600 + 58 * 60,
                },
                BalanceWindow {
                    id: "weekly".into(),
                    used_percent: 100,
                    reached: true,
                    reset_at: 0,
                    reset_after_seconds: 2 * 86400 + 16 * 3600,
                },
                BalanceWindow {
                    id: "monthly".into(),
                    used_percent: 29,
                    reached: false,
                    reset_at: 0,
                    reset_after_seconds: 0,
                },
            ],
            ..Default::default()
        };
        let text = opencode_go_usage_summary(&fetched);
        assert!(text.contains("5 小时 2%"), "{text}");
        assert!(text.contains("约 4 小时 58 分后重置"), "{text}");
        assert!(text.contains("本周 100%（已达上限）"), "{text}");
        assert!(text.contains("约 2 天 16 小时后重置"), "{text}");
        assert!(text.contains("本月 29%"), "{text}");
    }

    /// 模块侧的 [`ApiSnapshot`] 复制了 `AgentConfig` 的四个解析口径。
    ///
    /// 这条测试守着两份实现不漂移：同一份配置喂给两边，四个解析结果必须
    /// 逐项相同。它存在的前提是"复制换来了模块不依赖宿主配置类型"，代价
    /// 由这里付利息。
    #[test]
    fn api_snapshot_matches_agent_config() {
        let mut config = AgentConfig {
            provider: "openai".into(),
            model: "top".into(),
            base_url: String::new(),
            api_key: "k".into(),
            ..Default::default()
        };
        config.api_profiles.push(ApiProfile {
            name: "p1".into(),
            provider: "deepseek".into(),
            model: "m1".into(),
            base_url: "https://example.invalid".into(),
            ..Default::default()
        });

        // 口径一：无激活 profile 时快照保持顶层值。
        let snapshot = api_snapshot_of(&config);
        assert_eq!(snapshot.effective_api_key(), config.effective_api_key());
        assert_eq!(snapshot.effective_base_url(), config.effective_base_url());
        assert_eq!(
            snapshot.active_profile().map(|p| &p.name),
            config.active_profile().map(|p| &p.name)
        );

        // 口径二：激活 profile 的非空覆盖。
        config.active_api = "p1".into();
        let snapshot = api_snapshot_of(&config);
        let mut agent_side = config.clone();
        agent_side.apply_active_profile();
        let mut module_side = snapshot.clone();
        module_side.apply_active_profile();
        assert_eq!(module_side.provider, agent_side.provider);
        assert_eq!(module_side.model, agent_side.model);
        assert_eq!(module_side.base_url, agent_side.base_url);
        assert_eq!(module_side.api_key, agent_side.api_key);
        assert_eq!(module_side.thinking, agent_side.thinking);
        assert_eq!(module_side.reasoning_effort, agent_side.reasoning_effort);
        assert_eq!(
            module_side.effective_api_key(),
            agent_side.effective_api_key()
        );
        assert_eq!(
            module_side.effective_base_url(),
            agent_side.effective_base_url()
        );

        // 口径三：探针配置解析（具名 profile 的空字段回退）。
        let host_probe = resolve_probe_config(&config, "p1").expect("host probe");
        let module_probe = admin_api::resolve_probe_config(&snapshot, "p1").expect("module probe");
        assert_eq!(host_probe.model, module_probe.model);
        assert_eq!(host_probe.base_url, module_probe.base_url);
        assert_eq!(host_probe.api_key, module_probe.api_key);

        // 口径四：指标目标列表。
        assert_eq!(
            metrics_targets(&config),
            admin_api::metrics_targets(&snapshot)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubProvider;

    #[async_trait::async_trait]
    impl crate::llm::LlmProvider for StubProvider {
        fn name(&self) -> &str {
            "stub"
        }
        fn default_model(&self) -> &str {
            "stub"
        }
        async fn chat(
            &self,
            _request: &crate::llm::ChatRequest,
        ) -> Result<crate::llm::ChatResponse, crate::llm::LlmError> {
            Err(crate::llm::LlmError::Config("stub".into()))
        }
        async fn chat_stream(
            &self,
            _request: &crate::llm::ChatRequest,
            _tx: tokio::sync::mpsc::UnboundedSender<crate::llm::ChatChunk>,
        ) -> Result<crate::llm::ChatResponse, crate::llm::LlmError> {
            Err(crate::llm::LlmError::Config("stub".into()))
        }
    }

    /// 改名单 patch：池 + active_api + teams 引用在**同一次** `store.patch`
    /// 内改写；磁盘 api_key 保留；无关 team 引用不被触碰。
    #[tokio::test]
    async fn try_persist_rename_writes_pool_and_teams_in_single_patch() {
        let tmp = std::env::temp_dir().join(format!(
            "echo-rename-patch-{}-{}.toml",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &tmp,
            "[agent]\nprovider = \"openai\"\napi_key = \"sk-top\"\nactive_api = \"alpha\"\n\n\
             [agent.teams.alice]\nname = \"Alice\"\napi_profile = \"alpha\"\n\n\
             [agent.teams.bob]\nname = \"Bob\"\napi_profile = \"beta\"\n",
        )
        .unwrap();
        let agent = Agent::new(
            Arc::new(StubProvider),
            crate::config::AgentConfig::default(),
            crate::SkillRegistry::new(),
            crate::tool::ToolRegistry::new(),
            Arc::new(echo_defs::module_instance::InstanceRegistry::new()),
        );
        agent.set_config_path(tmp.clone());

        let new_cfg = crate::config::AgentConfig {
            provider: "openai".into(),
            api_key: String::new(), // 空 = 保留磁盘值
            active_api: "gamma".into(),
            api_profiles: vec![crate::config::ApiProfile::new("gamma", "deepseek", "m1")],
            ..Default::default()
        };
        agent
            .try_persist_rename(&new_cfg, "gamma", &["alice".to_string()])
            .await
            .expect("single patch persist must succeed");

        let content = std::fs::read_to_string(&tmp).unwrap();
        assert!(
            content.contains("name = \"gamma\""),
            "pool rewritten: {content}"
        );
        assert!(
            content.contains("active_api = \"gamma\""),
            "active_api rewritten: {content}"
        );
        assert!(
            content.contains("api_key = \"sk-top\""),
            "disk api_key preserved: {content}"
        );
        assert!(
            content.contains("name = \"Alice\""),
            "unrelated team fields preserved: {content}"
        );
        assert!(
            content.contains("api_profile = \"gamma\""),
            "referencing team rewritten: {content}"
        );
        assert!(
            content.contains("api_profile = \"beta\""),
            "non-referencing team untouched: {content}"
        );
        assert!(
            !content.contains("api_profile = \"alpha\""),
            "old reference gone: {content}"
        );
        std::fs::remove_file(&tmp).ok();
    }
}

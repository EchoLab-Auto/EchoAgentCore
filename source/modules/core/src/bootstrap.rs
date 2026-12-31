//! 启动阶段：只消费已经加载的配置快照，不重读 modules.toml。
use std::{collections::HashSet, sync::Arc, time::Duration};

use agent_module_host::ModuleHost;
use anyhow::Result;
use tracing::{info, warn};

use crate::{builtin_modules, modules_runtime};

const INJECT_TIMEOUT: Duration = Duration::from_secs(2);

// 正常关机由主循环在人格收尾后处理；失败才在外层走协议 Drain。
pub(super) async fn finish(
    result: Result<()>,
    runtime: Option<Arc<modules_runtime::ModuleRuntime>>,
) -> Result<()> {
    if result.is_err() {
        if let Some(runtime) = runtime {
            runtime.shutdown().await;
        }
    }
    result
}

// 绑定接口没有返回值：校验读回的是同一实例（包括 trait object）。
pub(super) fn check_binding<T: ?Sized>(
    name: &str,
    actual: Option<Arc<T>>,
    expected: &Arc<T>,
) -> Result<()> {
    anyhow::ensure!(
        actual.is_some_and(|value| Arc::ptr_eq(&value, expected)),
        "required binding failed: {name}"
    );
    Ok(())
}

pub(super) async fn stop_workers(workers: &mut tokio::task::JoinSet<()>) {
    workers.abort_all();
    while let Some(result) = workers.join_next().await {
        if let Err(error) = result {
            if !error.is_cancelled() {
                warn!(%error, "background worker failed");
            }
        }
    }
}

// 正常退出与控制入口启动失败都要等命令泵释放所持资源。
pub(super) async fn stop_pump(pump: tokio::task::JoinHandle<()>) {
    pump.abort();
    if let Err(error) = pump.await {
        if !error.is_cancelled() {
            warn!(%error, "command pump failed");
        }
    }
}

pub(super) async fn mount_builtins(
    module_host: &ModuleHost,
    startup: modules_runtime::StartupModules,
    catalog: Vec<Arc<dyn echo_module::Module>>,
    replaced_by_external: &HashSet<String>,
) -> Result<(usize, Vec<String>)> {
    // 来源、安装信息、内置配置都必须在首次挂载前登记。
    module_host.set_config_origins(modules_runtime::config_origins(startup.tree()));
    module_host.set_installations(crate::module_package::installations());
    module_host.set_configs(modules_runtime::builtin_configs(startup.tree()));

    let planned = builtin_modules::startup_order(
        &catalog,
        modules_runtime::builtin_mount_plan(startup.tree()),
        replaced_by_external,
    )?;
    drop(startup);
    let order = planned.order;
    for diagnostic in planned.diagnostics {
        warn!(%diagnostic, "builtin mount plan");
    }
    let (registered, mounted, waiting, mount_errors) = module_host
        .mount_plan_when_ready(catalog, &order, INJECT_TIMEOUT)
        .await;
    check_mount_errors(mount_errors, waiting)?;
    Ok((registered, mounted))
}

// 运行期可由 reconcile 追平，启动期等满仍缺依赖则必须失败。
fn check_mount_errors(mut errors: Vec<String>, waiting: Vec<(String, Vec<String>)>) -> Result<()> {
    for (id, keys) in waiting {
        errors.push(format!(
            "module {id} still waiting for injected services {keys:?} after {INJECT_TIMEOUT:?}"
        ));
    }
    if !errors.is_empty() {
        return Err(anyhow::anyhow!(errors.join("; ")).context("mount builtin modules"));
    }
    Ok(())
}

/// 服务变更的一行描述（日志用；`module tree reconciled` 的 `service` 字段）。
///
/// 不直接 `{:?}` 整个 `Change`：日志里要一眼看出"哪个键、哪一层"，
/// 结构体调试格式会把这两条埋在花括号里。
fn describe_change(change: &echo_context::Change) -> String {
    match change {
        echo_context::Change::Provided { key, depth } => format!("+{key}@d{depth}"),
        echo_context::Change::Disposed { key, depth } => format!("-{key}@d{depth}"),
    }
}

pub(super) fn bind_loop(
    module_host: &Arc<ModuleHost>,
    ctx: &Arc<echo_context::Ctx>,
) -> Result<Arc<agent_module_loop::TurnRunner>> {
    // 声明式注入的**响应端**（echo-fabric-arch v0.6）：服务表的增删
    // 会沿父链广播 `Change`，这里把变化交给 `reconcile`——依赖到位的
    // pending 模块自动挂上、依赖消失的自动卸下。没有这条订阅，`inject`
    // 就只是"启动期检查一次"，而不是声明式。
    //
    // 重入由 `ModuleHost::reconcile` 内部的重入位挡住（挂载会再注册服务）；
    // 订阅本身常驻进程生命周期，故意不保存 disposer（= 不撤销）。
    {
        let host = module_host.clone();
        let sub = ctx.on_change(move |change| {
            let report = host.reconcile();
            if !report.is_noop() {
                info!(
                    service = %describe_change(&change),
                    mounted = ?report.mounted,
                    unmounted = ?report.unmounted,
                    "module tree reconciled after service change"
                );
            }
        });
        std::mem::forget(sub);
    }
    // **`loop` 服务的唯一消费者**：驱动由模块 provide（见上方注释），宿主
    // 在挂载完成后才解析它。解析失败 = 模块没装/挂载失败——**启动失败**
    // （没有驱动的 agent 只会收消息不干活，静默比崩溃难查）。
    ctx.resolve::<Arc<agent_module_loop::TurnRunner>>("loop")
        .ok_or_else(|| {
            anyhow::anyhow!(
                "`loop` 服务未提供：agent-module-loop 未挂载或挂载失败（驱动由该模块 provide）"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounting_requires_no_errors_and_no_pending_injections() {
        check_mount_errors(vec![], vec![]).unwrap();
        assert!(check_mount_errors(vec!["failed".into()], vec![]).is_err());
        let waiting = vec![
            ("a".into(), vec!["svc".into()]),
            ("b".into(), vec!["other".into()]),
        ];
        assert!(check_mount_errors(vec![], waiting.clone()).is_err());
        let err = check_mount_errors(vec!["failed".into()], waiting).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            r#"mount builtin modules: failed; module a still waiting for injected services ["svc"] after 2s; module b still waiting for injected services ["other"] after 2s"#
        );
    }

    #[test]
    fn required_binding_rejects_missing_or_different_instance() {
        let expected = Arc::new(42);
        check_binding("registry", Some(expected.clone()), &expected).unwrap();
        for actual in [None, Some(Arc::new(42))] {
            let err = check_binding("registry", actual, &expected).unwrap_err();
            assert!(err.to_string().contains("registry"));
        }
    }

    #[tokio::test]
    async fn worker_failure_does_not_skip_other_workers_before_drain() {
        let mut workers = tokio::task::JoinSet::new();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        workers.spawn(async move {
            let _guard = tx;
            std::future::pending::<()>().await;
        });
        let failed = workers.spawn(async { panic!("mock worker failure") });
        while !failed.is_finished() {
            tokio::task::yield_now().await;
        }
        stop_workers(&mut workers).await;
        assert!(workers.is_empty());
        assert!(rx.await.is_err());
    }

    #[tokio::test]
    async fn pump_is_stopped_before_rollback_continues() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let pump = tokio::spawn(async move {
            let _guard = tx;
            std::future::pending::<()>().await;
        });
        stop_pump(pump).await;
        assert!(rx.await.is_err());
    }
}

use crate::compose::Ports;
use crate::{reaper, sandbox, state::AppState};
use moatless_core::{config::Config, leader::LeaderGuard};
use moatless_loops::compose::ScheduleRunnerInputs;
use std::sync::Arc;
use tracing::info;

pub(crate) fn leader(
    k8s: &sandbox::k8s::client::K8sClient,
    config: &Config,
    name: &str,
    lease_duration_secs: i32,
) -> Arc<dyn LeaderGuard> {
    let election = sandbox::k8s::leader_election::LeaderElection::new_with_name(
        k8s,
        config.server.worker_identity.clone(),
        name.to_string(),
    )
    .with_lease_duration(lease_duration_secs);
    Arc::new(sandbox::k8s::leader_election::K8sLeaderGuard(election))
}

/// Whether this process runs the fleet's event handler.
///
/// A shadow backend sets `EVENT_HANDLER_ENABLED=false` and shares the primary's
/// database, so the primary dispatches on its behalf.
pub(crate) fn event_handler_enabled(config: &Config) -> bool {
    if !config.event_handler_enabled {
        info!("Event dispatcher disabled (EVENT_HANDLER_ENABLED=false)");
        return false;
    }
    true
}

pub(crate) fn task_reaper(
    app_state: &AppState,
    connector: Arc<dyn sandbox_proto::client::SandboxConnector>,
    k8s: sandbox::k8s::client::K8sClient,
) -> Option<reaper::TaskReaper> {
    if !app_state.config.sandbox.idle_reaper_enabled {
        info!("Task reaper disabled");
        return None;
    }
    let lease_duration_secs = i32::try_from(
        app_state
            .config
            .sandbox
            .idle_check_interval_secs
            .saturating_mul(2),
    )
    .unwrap_or(i32::MAX);
    let leader = leader(
        &k8s,
        &app_state.config,
        "moatless-task-reaper",
        lease_duration_secs,
    );
    let reaper = reaper::TaskReaper::new(
        connector,
        leader,
        app_state.messages.clone(),
        app_state.tasks.clone(),
        app_state.task_turns.clone(),
        app_state.task_events.clone(),
        app_state.sandbox.clone(),
        app_state.task_bindings.clone(),
        app_state.events.clone(),
        app_state.config.clone(),
        app_state.into(),
        k8s,
        app_state.loop_failures.clone(),
    );
    info!(
        idle_timeout_minutes = app_state.config.sandbox.idle_timeout_minutes,
        check_interval_secs = app_state.config.sandbox.idle_check_interval_secs,
        settle_after_hours = app_state.config.sandbox.settle_after_hours,
        close_after_settled_days = app_state.config.sandbox.close_after_settled_days,
        "Task reaper configured"
    );
    Some(reaper)
}

pub(crate) fn schedule_runner(
    ports: &Ports,
    app_state: &AppState,
) -> moatless_loops::loops::firing::schedule_runner::ScheduleRunner {
    ports.loop_graph.schedule_runner(ScheduleRunnerInputs {
        tasks: app_state.task_reader.clone(),
        message_send: app_state.loop_turns.clone(),
        adapters: app_state.adapters.clone(),
        task_creation: app_state.loop_task_opener.clone(),
        sandbox_waker: app_state.sandbox_waker.clone(),
        worker_id: app_state.config.server.worker_identity.clone(),
    })
}

/// Run `reconciler` every [`RECONCILE_INTERVAL`] while `leader` holds.
///
/// [`RECONCILE_INTERVAL`]: moatless_adapter_pull_request::reconcile::RECONCILE_INTERVAL
pub(crate) fn spawn_pull_request_reconcile(
    reconciler: Arc<moatless_adapter_pull_request::reconcile::PullRequestReconciler>,
    leader: Option<Arc<dyn LeaderGuard>>,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        info!("Pull request reconciliation started");
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(moatless_adapter_pull_request::reconcile::RECONCILE_INTERVAL) => {}
            }
            if let Some(guard) = &leader {
                match guard.try_acquire_or_renew().await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        tracing::warn!(%error, "Pull request reconciliation leader election failed");
                        continue;
                    }
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = reconciler.tick() => {}
            }
        }
    })
}

/// How often each replica rebuilds its workspace catalog, which bounds how
/// late it sees a repository another replica registered or removed.
const CATALOG_REBUILD_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

const DECLARED_LOOPS_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Re-resolves the Helm `loops` every [`DECLARED_LOOPS_REFRESH_INTERVAL`] on
/// every replica; see [`DeclaredLoopActivation::refresh`].
///
/// [`DeclaredLoopActivation::refresh`]: moatless_loops::loops::activation::DeclaredLoopActivation::refresh
pub(crate) fn spawn_declared_loops_refresh(
    activation: Arc<moatless_loops::loops::activation::DeclaredLoopActivation>,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(DECLARED_LOOPS_REFRESH_INTERVAL) => {}
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = activation.refresh() => {}
            }
        }
    })
}

/// Rebuilds `catalog` every [`CATALOG_REBUILD_INTERVAL`] on every replica.
pub(crate) fn spawn_workspace_catalog_rebuild(
    catalog: Arc<moatless_workspaces::workspace::catalog::WorkspaceCatalog>,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(CATALOG_REBUILD_INTERVAL) => {}
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = catalog.rebuild() => {}
            }
        }
    })
}

/// How often each replica expires Action requests nobody answered and fails
/// runs whose replica stopped. A row is closed by one conditional update, so
/// replicas sweeping together tell each Task once.
const ACTION_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const ACTION_DRAIN: std::time::Duration = std::time::Duration::from_secs(20);

/// Runs [`Actions::sweep`] every [`ACTION_SWEEP_INTERVAL`], and on shutdown
/// waits up to [`ACTION_DRAIN`] for runs in flight; a run cut off there is
/// failed by a later sweep.
///
/// [`Actions::sweep`]: moatless_tasks::action::service::Actions::sweep
pub(crate) fn spawn_action_sweep(
    actions: Arc<moatless_tasks::action::service::Actions>,
    cancel: tokio_util::sync::CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = tokio::time::sleep(ACTION_SWEEP_INTERVAL) => {}
            }
            if let Err(error) = actions.sweep().await {
                tracing::warn!(error = %moatless_core::error::causal_chain(&error), "Action sweep failed");
            }
        }
        // reason: a run still going is recorded failed by the next sweep.
        let _ = tokio::time::timeout(ACTION_DRAIN, actions.drain()).await;
    })
}

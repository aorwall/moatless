//! Resize: the ceiling, the in-place path and its fallbacks, and what the
//! stored size is left as after each.

use std::sync::Arc;

use super::super::*;
use super::harness::*;
use crate::lifecycle::dao::SandboxShape;
use crate::lifecycle::plan::ProvisionDeps;
use crate::lifecycle::{ResizeError, ResizeMethod, ResizeRequest};
use crate::sizing::{ResourceOverride, SandboxSizing};
use moatless_core::config::Config;
use moatless_ports::identity::MockCommitIdentity;
use moatless_sandbox_runtime::runtime::{InPlaceOutcome, RuntimeError};
use moatless_workspace_ports::{MockWorkspaceResolver, ResolvedWorkspace};
use moatless_workspace_types::workspace::{CeilingSource, ResourceCeiling, ResourceConfig};

fn q<T: std::str::FromStr>(value: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    value.parse().expect("quantity")
}

fn shape() -> SandboxShape {
    SandboxShape {
        workspace_id: "ws_repo-x".to_string(),
        owner_user_id: Some("user-1".to_string()),
        run_as_user_id: Some("user-1".to_string()),
        run_as_pinned: false,
        driver_user_id: None,
        reporter_user_id: None,
        public: false,
        loop_opened: false,
        branch: None,
        headless: false,
        agent_profile: None,
        node_selector: None,
        stop_when_done: false,
        token_generation: 1,
        previous_tokens_until: None,
        resource_override: None,
    }
}

fn workspace(resources: Option<ResourceConfig>) -> ResolvedWorkspace {
    ResolvedWorkspace {
        id: moatless_types::workspace::WorkspaceId::new("ws_repo-x"),
        name: "repo-x".to_string(),
        docker_image: None,
        docker_access: None,
        system_prompt: None,
        setup_commands: None,
        env_vars: None,
        resources,
        language_servers: None,
        profile: None,
        node_selector: None,
        run_as_user_id: None,
        deleted: false,
    }
}

fn sizing() -> SandboxSizing {
    let mut config = Config::test_minimal().sandbox;
    config.sandbox_resources_memory_limit = "8Gi".to_string();
    config.storage_enabled = true;
    config.default_pvc_enabled = false;
    config.resource_ceiling = Some(ResourceCeiling {
        cpu: Some(q("8")),
        memory: Some(q("32Gi")),
        storage: Some(q("100Gi")),
        docker: Some(true),
    });
    SandboxSizing::from_config(&config)
}

/// A harness whose Lifecycle knows the plan, over a Workspace with `resources`.
fn resize_harness(intent: TaskIntent, resources: Option<ResourceConfig>) -> Harness {
    with_plan(harness(intent), resources)
}

fn with_plan(mut h: Harness, resources: Option<ResourceConfig>) -> Harness {
    let store = h.store.clone();
    *store.shape.lock().expect("lock") = Some(shape());
    let mut workspaces = MockWorkspaceResolver::new();
    workspaces
        .expect_resolve()
        .returning(move |_| Ok(Some(workspace(resources.clone()))));
    let plan = ProvisionDeps::new(
        store,
        Arc::new(workspaces),
        Arc::new(MockCommitIdentity::new()),
        Default::default(),
        sizing(),
    );
    h.lifecycle = h
        .lifecycle
        .with_plan_knowledge(plan, "sandbox:latest".to_string());
    h
}

fn memory(value: &str) -> ResizeRequest {
    ResizeRequest {
        resources: ResourceOverride {
            memory: Some(q(value)),
            ..Default::default()
        },
        allow_rebuild: false,
    }
}

fn stored(h: &Harness) -> Option<ResourceOverride> {
    h.store
        .shape
        .lock()
        .expect("lock")
        .as_ref()
        .and_then(|s| s.resource_override.clone().map(|o| o.0))
}

fn log(h: &Harness) -> Vec<String> {
    h.log.lock().expect("lock").clone()
}

#[tokio::test]
async fn a_value_above_the_ceiling_is_refused_with_its_source() {
    let ceiling = ResourceConfig {
        ceiling: Some(ResourceCeiling {
            memory: Some(q("16Gi")),
            ..Default::default()
        }),
        ..Default::default()
    };
    let h = resize_harness(open_running(), Some(ceiling));
    let Err(ResizeError::CeilingExceeded(refused)) = h.lifecycle.resize("t", memory("24Gi")).await
    else {
        panic!("expected a ceiling refusal");
    };
    assert_eq!(refused.limit.as_deref(), Some("16Gi"));
    assert_eq!(refused.set_by, Some(CeilingSource::Workspace));
    assert_eq!(stored(&h), None);
    assert!(log(&h).is_empty());
}

#[tokio::test]
async fn a_memory_increase_goes_in_place_without_a_rebuild() {
    let h = resize_harness(open_running(), None);
    let out = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect("resize");
    assert_eq!(out.method, ResizeMethod::InPlace);
    assert_eq!(out.current.memory_limit, Some(q("16Gi")));
    assert_eq!(log(&h), vec!["runtime_resize_in_place"]);
    assert_eq!(stored(&h).and_then(|o| o.memory), Some(q("16Gi")));
    let payloads = h.events.payloads.lock().expect("lock").clone();
    assert_eq!(payloads.len(), 1);
    assert_eq!(
        payloads[0].lifecycle_event.as_deref(),
        Some("sandbox_resized")
    );
    assert!(
        payloads[0].message.contains("memory 8Gi → 16Gi"),
        "{}",
        payloads[0].message
    );
}

#[tokio::test]
async fn an_infeasible_resize_puts_the_old_size_back() {
    let h = resize_harness(open_running(), None);
    h.runtime
        .resize_res
        .lock()
        .expect("lock")
        .push_back(Ok(InPlaceOutcome::Infeasible));
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("infeasible");
    assert!(matches!(err, ResizeError::Infeasible), "{err:?}");
    assert_eq!(stored(&h), None);
    let reverted = vec!["runtime_resize_in_place", "runtime_resize_in_place"];
    assert_eq!(log(&h), reverted, "the old size goes back to the pod");
    assert!(h.events.payloads.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_deferred_resize_without_rebuild_is_refused_and_put_back() {
    let h = resize_harness(open_running(), None);
    h.runtime
        .resize_res
        .lock()
        .expect("lock")
        .push_back(Ok(InPlaceOutcome::Deferred));
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("refused");
    assert!(matches!(err, ResizeError::InPlaceUnavailable(_)), "{err:?}");
    assert_eq!(stored(&h), None);
    let reverted = vec!["runtime_resize_in_place", "runtime_resize_in_place"];
    assert_eq!(log(&h), reverted, "the deferred patch is taken back");
}

#[tokio::test]
async fn an_infeasible_resize_with_rebuild_moves_to_a_node_that_fits() {
    let h = resize_harness(open_running(), None);
    h.runtime
        .resize_res
        .lock()
        .expect("lock")
        .push_back(Ok(InPlaceOutcome::Infeasible));
    let request = ResizeRequest {
        allow_rebuild: true,
        ..memory("16Gi")
    };
    let out = h.lifecycle.resize("t", request).await.expect("resize");
    assert_eq!(out.method, ResizeMethod::Rebuild);
    assert_eq!(log(&h), vec!["runtime_resize_in_place", "runtime_redeploy"]);
    assert_eq!(stored(&h).and_then(|o| o.memory), Some(q("16Gi")));
}

#[tokio::test]
async fn a_refused_revert_keeps_the_new_size_stored() {
    let h = resize_harness(open_running(), None);
    h.runtime.resize_res.lock().expect("lock").extend([
        Ok(InPlaceOutcome::Deferred),
        Ok(InPlaceOutcome::Unsupported),
    ]);
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("pending");
    assert!(matches!(err, ResizeError::ResizePending), "{err:?}");
    let spec_holds = stored(&h).and_then(|o| o.memory);
    assert_eq!(spec_holds, Some(q("16Gi")), "the row matches the pod spec");
}

#[tokio::test]
async fn an_infeasible_size_is_never_kept_stored() {
    let h = resize_harness(open_running(), None);
    h.runtime.resize_res.lock().expect("lock").extend([
        Ok(InPlaceOutcome::Infeasible),
        Ok(InPlaceOutcome::Unsupported),
    ]);
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("infeasible");
    assert!(matches!(err, ResizeError::Infeasible), "{err:?}");
    assert_eq!(
        stored(&h),
        None,
        "a restart must build a pod that schedules"
    );
}

#[tokio::test]
async fn a_patch_never_sent_is_not_taken_back() {
    let h = resize_harness(open_running(), None);
    h.runtime
        .resize_res
        .lock()
        .expect("lock")
        .push_back(Ok(InPlaceOutcome::Unsupported));
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("refused");
    assert!(matches!(err, ResizeError::InPlaceUnavailable(_)), "{err:?}");
    assert_eq!(stored(&h), None);
    assert_eq!(log(&h), vec!["runtime_resize_in_place"]);
}

#[tokio::test]
async fn a_deferred_resize_with_rebuild_redeploys() {
    let h = resize_harness(open_running(), None);
    h.runtime
        .resize_res
        .lock()
        .expect("lock")
        .push_back(Ok(InPlaceOutcome::Deferred));
    let request = ResizeRequest {
        allow_rebuild: true,
        ..memory("16Gi")
    };
    let out = h.lifecycle.resize("t", request).await.expect("resize");
    assert_eq!(out.method, ResizeMethod::Rebuild);
    assert_eq!(log(&h), vec!["runtime_resize_in_place", "runtime_redeploy"]);
    assert_eq!(stored(&h).and_then(|o| o.memory), Some(q("16Gi")));
}

#[tokio::test]
async fn a_runtime_error_puts_the_old_size_back() {
    let h = resize_harness(open_running(), None);
    h.runtime
        .resize_res
        .lock()
        .expect("lock")
        .push_back(Err(RuntimeError::Infrastructure("api down".into())));
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("failed");
    assert!(matches!(err, ResizeError::Lifecycle(_)), "{err:?}");
    assert_eq!(stored(&h), None);
    let reverted = vec!["runtime_resize_in_place", "runtime_resize_in_place"];
    assert_eq!(
        log(&h),
        reverted,
        "a patch sent before the error is taken back"
    );
}

#[tokio::test]
async fn storage_on_a_pvc_sandbox_is_refused() {
    let pvc = ResourceConfig {
        pvc_enabled: Some(true),
        ..Default::default()
    };
    let h = resize_harness(open_running(), Some(pvc));
    let request = ResizeRequest {
        resources: ResourceOverride {
            storage: Some(q("20Gi")),
            ..Default::default()
        },
        allow_rebuild: true,
    };
    let err = h.lifecycle.resize("t", request).await.expect_err("refused");
    assert!(matches!(err, ResizeError::StorageNotResizable), "{err:?}");
    assert!(log(&h).is_empty());
}

#[tokio::test]
async fn storage_on_an_emptydir_needs_a_rebuild() {
    let h = resize_harness(open_running(), None);
    let mut request = ResizeRequest {
        resources: ResourceOverride {
            storage: Some(q("20Gi")),
            ..Default::default()
        },
        allow_rebuild: false,
    };
    let err = h
        .lifecycle
        .resize("t", request.clone())
        .await
        .expect_err("refused");
    assert!(matches!(err, ResizeError::InPlaceUnavailable(_)), "{err:?}");
    assert!(log(&h).is_empty());

    request.allow_rebuild = true;
    let out = h.lifecycle.resize("t", request).await.expect("resize");
    assert_eq!(out.method, ResizeMethod::Rebuild);
    assert_eq!(log(&h), vec!["runtime_redeploy"]);
}

#[tokio::test]
async fn a_repeated_resize_is_none() {
    let h = resize_harness(open_running(), None);
    h.lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect("first");
    let out = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect("second");
    assert_eq!(out.method, ResizeMethod::None);
    assert_eq!(log(&h), vec!["runtime_resize_in_place"]);
}

#[tokio::test]
async fn a_stopped_sandbox_stores_the_size_for_its_next_start() {
    let h = resize_harness(open_stopped(), None);
    let out = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect("resize");
    assert_eq!(out.method, ResizeMethod::NextStart);
    assert!(log(&h).is_empty());
    assert_eq!(stored(&h).and_then(|o| o.memory), Some(q("16Gi")));
}

#[tokio::test]
async fn a_closed_task_is_not_resized() {
    let h = resize_harness(closed_removed(), None);
    let err = h
        .lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect_err("closed");
    assert!(
        matches!(
            err,
            ResizeError::Lifecycle(LifecycleError::NotAllowed { .. })
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn resources_report_current_default_and_ceiling() {
    let h = resize_harness(open_running(), None);
    h.lifecycle
        .resize("t", memory("16Gi"))
        .await
        .expect("resize");
    let resources = h.lifecycle.resources("t").await.expect("resources");
    assert_eq!(resources.current.memory_limit, Some(q("16Gi")));
    assert_eq!(resources.workspace_default.memory_limit, Some(q("8Gi")));
    assert_eq!(
        resources.ceiling.memory.map(|b| b.source),
        Some(CeilingSource::Deployment)
    );
    assert!(!resources.uses_pvc);
}

#[tokio::test]
async fn a_task_closed_while_the_resize_waited_is_not_resized() {
    let h = with_plan(
        harness_changed_under_lock(open_running(), closed_removed()),
        None,
    );
    let result = h.lifecycle.resize("t", memory("12Gi")).await;

    assert!(matches!(
        result,
        Err(ResizeError::Lifecycle(LifecycleError::NotAllowed { .. }))
    ));
    assert!(log(&h).is_empty());
    assert_eq!(stored(&h), None);
}

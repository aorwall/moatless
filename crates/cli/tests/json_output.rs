//! `moat --json` against a stub backend newer than this CLI: a field no CLI
//! type knows still reaches the output.

#![expect(clippy::expect_used, reason = "tests fail by panicking")]

use axum::Router;
use axum::routing::get;
use serde_json::{Value, json};

const REPO_ID: &str = "0b9c3a4e-5f6d-4e7a-8b9c-0d1e2f3a4b5c";

fn a_loop() -> Value {
    json!({
        "id": "loop-1",
        "name": "triage",
        "kind": "adapter_event",
        "active": true,
        "scope": "global",
        "ownerUserId": null,
        "createdBy": "admin",
        "createdAt": "2026-12-01T00:00:00Z",
        "updatedAt": "2026-12-01T00:00:00Z",
        "configSource": "git",
        "syncedFromGit": true,
        "sourceRepositoryId": null,
        "sourceKey": null,
        "sourceConfigPath": null,
        "deleted": false,
        "executionState": "active",
        "config": {
            "workspaceId": "default",
            "routingMode": "by_subject",
            "ongoingTaskId": null,
            "taskName": null,
            "prompt": null,
            "tagIds": [],
            "skills": [],
            "runAsUserId": null,
            "agentProfile": "claude",
            "model": null,
            "closeAfterSettledDays": null,
            "settleAfterHours": null,
            "nodeSelector": null,
            "stopWhenDone": null,
            "messageBufferSeconds": null,
            "outputSchema": null,
            "fallbackToOtherAgent": false,
            "addedAfterThisCli": "config"
        },
        "source": {
            "adapterKind": "slack",
            "connectionId": "conn-1",
            "sourceMatcher": "C1",
            "extraSourceMatchers": ["C2"],
            "sourceName": null,
            "eventFilter": {},
            "adapterConfig": null,
            "allowDirectSend": false,
            "closeTaskOnClose": false,
            "notifyOnSuccess": false,
            "addedAfterThisCli": "subscription"
        },
        "addedAfterThisCli": "loop"
    })
}

fn a_repository() -> Value {
    json!({
        "remote": null,
        "id": REPO_ID,
        "name": "moatless",
        "kind": "remote",
        "defaultBranch": "main",
        "description": null,
        "provider": null,
        "scope": "global",
        "ownerUserId": null,
        "createdBy": null,
        "createdAt": null,
        "updatedAt": null,
        "addedAfterThisCli": "repository"
    })
}

/// An issue as a Sealed caller reads it, its written text wrapped.
fn a_sealed_issue() -> Value {
    let wrapped = |text| moatless_types::untrusted::wrap("linear", "eve", text);
    json!({
        "identifier": "OP-1",
        "title": wrapped("Disk pressure"),
        "state": { "name": wrapped("In Review") },
    })
}

async fn stub_backend() -> String {
    let app = Router::new()
        .route(
            "/api/v1/loops",
            get(|| async { axum::Json(json!([a_loop()])) }),
        )
        .route(
            "/api/v1/repositories/{id}",
            get(|| async { axum::Json(a_repository()) }),
        )
        .route(
            "/api/v1/linear/issues/{id}",
            get(|| async { axum::Json(json!({ "data": a_sealed_issue() })) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    format!("http://{addr}")
}

/// Runs `moat <args> --json` against `base_url` with an API key, so no
/// sandbox token or stored login on the machine is used.
async fn moat_json(base_url: &str, args: &[&str]) -> Value {
    let home = tempfile::tempdir().expect("temp home");
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_moat"))
        .args(args)
        .arg("--json")
        .env_clear()
        .env("HOME", home.path())
        .env("MOATLESS_API_URL", base_url)
        .env("MOATLESS_API_KEY", "mvk_test")
        .output()
        .await
        .expect("runs moat");
    assert!(
        output.status.success(),
        "moat {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("stdout is JSON")
}

#[tokio::test]
async fn loops_list_prints_fields_newer_than_the_cli() {
    let base_url = stub_backend().await;
    let printed = moat_json(&base_url, &["loops", "list"]).await;
    assert_eq!(printed, json!([a_loop()]));
}

#[tokio::test]
async fn repos_get_prints_fields_newer_than_the_cli() {
    let base_url = stub_backend().await;
    let printed = moat_json(&base_url, &["repos", "get", REPO_ID]).await;
    assert_eq!(printed, a_repository());
}

#[tokio::test]
async fn linear_unwrap_prints_wrapped_text_bare_and_without_it_as_sent() {
    let base_url = stub_backend().await;
    let sent = moat_json(&base_url, &["linear", "issue", "get", "OP-1"]).await;
    assert_eq!(sent, json!({ "data": a_sealed_issue() }));
    let bare = moat_json(&base_url, &["linear", "--unwrap", "issue", "get", "OP-1"]).await;
    assert_eq!(
        bare["data"],
        json!({ "identifier": "OP-1", "title": "Disk pressure", "state": { "name": "In Review" } })
    );
}

//! Background compaction against the real Codex CLI and a local Responses stub.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::agent::harness::{CodexConfig, HarnessRuntime, Input, Outcome, Signal};
use crate::credentials::recovery::CredentialFailureDetector;
use crate::init::codex_config::{ModelRoute, render_config_toml};

/// Of `gpt-5.5`'s 272k window: past the 85% start, short of the 90% stop.
const USED_TOKENS: u64 = 236_000;

/// What the stub was asked, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Step,
    Compaction,
    StepAfterCompaction,
}

fn stream(item: &Value, used: u64) -> String {
    let mut frames = String::new();
    for event in [
        json!({"type": "response.created", "response": {"id": "resp"}}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {"id": "resp", "usage": {
            "input_tokens": used, "output_tokens": 1, "total_tokens": used + 1,
        }}}),
    ] {
        let kind = event["type"].as_str().unwrap();
        writeln!(frames, "event: {kind}\ndata: {event}\n").expect("write SSE frame");
    }
    frames
}

/// Answers a step with a command until the context was compacted, and the
/// compaction only once a further step was asked for: a Codex that waited for
/// it inside the turn never gets there.
async fn answer(body: Value, asked: Arc<Mutex<Vec<Asked>>>, moved_on: Arc<Notify>) -> String {
    let has = |kind: &str| {
        body["input"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["type"] == kind))
    };
    let kind = if has("compaction_trigger") {
        Asked::Compaction
    } else if has("compaction") {
        Asked::StepAfterCompaction
    } else {
        Asked::Step
    };
    let (step, compacting) = {
        let mut asked = asked.lock().expect("asked");
        asked.push(kind);
        (asked.len(), asked.contains(&Asked::Compaction))
    };
    match kind {
        Asked::Compaction => {
            moved_on.notified().await;
            let item = json!({"type": "compaction", "id": "cmp", "encrypted_content": "ENC"});
            stream(&item, USED_TOKENS)
        }
        Asked::StepAfterCompaction => stream(
            &json!({"type": "message", "role": "assistant", "id": "msg",
                    "content": [{"type": "output_text", "text": "DONE"}]}),
            20_000,
        ),
        Asked::Step => {
            if compacting {
                moved_on.notify_one();
            }
            stream(
                &json!({"type": "function_call", "id": format!("fc-{step}"),
                        "call_id": format!("call-{step}"), "name": "exec_command",
                        "arguments": r#"{"cmd":"true"}"#}),
                USED_TOKENS,
            )
        }
    }
}

fn harness(home: &Path) -> HarnessRuntime {
    let mut config = crate::config::test_support::minimal_config();
    config.codex_cli_path = std::env::var("SANDBOX_CODEX_EXECUTABLE_PATH")
        .unwrap_or_else(|_| "/usr/local/bin/codex".to_string());
    config.workspace_dir = home.display().to_string();
    config.repo_dir.clone_from(&config.workspace_dir);
    config.home_dir.clone_from(&config.workspace_dir);
    config.codex_home_dir.clone_from(&config.workspace_dir);
    HarnessRuntime::codex(CodexConfig {
        config: Arc::new(config),
        credential_failures: CredentialFailureDetector::default(),
        trajectory: None,
    })
}

#[tokio::test]
#[ignore = "requires Codex CLI; model requests go to an isolated local stub"]
async fn codex_compacts_beside_the_turn_through_the_gateway_provider() {
    let home = tempfile::tempdir().expect("home");
    let asked = Arc::new(Mutex::new(Vec::new()));
    let moved_on = Arc::new(Notify::new());
    let app = {
        let asked = Arc::clone(&asked);
        Router::new().route(
            "/responses",
            post(move |Json(body): Json<Value>| {
                let (asked, moved_on) = (Arc::clone(&asked), Arc::clone(&moved_on));
                async move {
                    let frames = answer(body, asked, moved_on).await;
                    ([("content-type", "text/event-stream")], frames)
                }
            }),
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let token_file = home.path().join("token");
    tokio::fs::write(&token_file, "task-token")
        .await
        .expect("token");
    let route = ModelRoute {
        base_url: &format!("http://{address}"),
        token_file: &token_file,
    };
    tokio::fs::write(
        home.path().join("config.toml"),
        render_config_toml(Some(&route)),
    )
    .await
    .expect("config");

    let mut harness = harness(home.path());
    harness
        .submit(Input {
            model: Some("gpt-5.5".to_string()),
            background_compaction: true,
            ..Input::text("long", "Keep going")
        })
        .await
        .expect("submit");
    let outcome = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            if let Signal::ExecutionFinished { outcome } =
                harness.next_signal().await.expect("harness open")
            {
                return outcome;
            }
        }
    })
    .await
    .expect("the turn ran on while the compaction was open");
    server.abort();

    assert!(matches!(outcome, Outcome::Completed { .. }), "{outcome:?}");
    let asked = asked.lock().expect("asked").clone();
    assert!(asked.contains(&Asked::Compaction), "{asked:?}");
    assert_eq!(asked.last(), Some(&Asked::StepAfterCompaction), "{asked:?}");
}

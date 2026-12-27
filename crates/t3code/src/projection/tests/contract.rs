//! What the projected shapes owe the client: a thread against the client's
//! exported schema, everything around it against keys transcribed below.

use super::fixtures::*;
use super::*;
use crate::contract::assert_thread_shell;

// The contract, transcribed from `packages/contracts/src/orchestrationV2.ts`
// and `orchestration.ts` (`soaplabs/t3code@moatless-adapter`):
// `OrchestrationV2ShellSnapshot`, `OrchestrationProjectShell`, `ProjectScript`.
//
// Deliberately not derived from the projection below: a test derived from it
// can't see a field the projection forgot to emit.

const SNAPSHOT_REQUIRED: &[&str] = &[
    "schemaVersion",
    "snapshotSequence",
    "projects",
    "threads",
    "archivedThreads",
];
const SNAPSHOT_OPTIONAL: &[&str] = &["olderSettled"];

pub(super) const PROJECT_REQUIRED: &[&str] = &[
    "id",
    "title",
    "workspaceRoot",
    "defaultModelSelection",
    "scripts",
    "createdAt",
    "updatedAt",
];
// `scriptsEditable` is a fork addition to `OrchestrationProjectShell`: the
// client hides the script edit controls when it is false. Optional so an
// older web build ignores it.
pub(super) const PROJECT_OPTIONAL: &[&str] =
    &["repositoryIdentity", "projectIcon", "scriptsEditable"];

const SCRIPT_REQUIRED: &[&str] = &["id", "name", "command", "icon", "runOnWorktreeCreate"];
// `port` is a fork addition to `ProjectScript`: it stands in for upstream's
// `previewUrl`, which a Moatless script cannot carry (see the projection).
const SCRIPT_OPTIONAL: &[&str] = &[
    "previewUrl",
    "autoOpenPreview",
    "port",
    "runOnSettle",
    "stopOnSettle",
];

/// Trimmed-non-empty strings in the transcribed types above. An empty value is
/// refused by the contract exactly as a missing key would be.
pub(super) const PROJECT_NON_EMPTY: &[&str] = &["id", "title", "workspaceRoot"];
const SCRIPT_NON_EMPTY: &[&str] = &["id", "name", "command"];

const SCRIPT_ICONS: &[&str] = &["play", "test", "lint", "configure", "build", "debug"];

const THREAD_NON_EMPTY: &[&str] = &["id", "projectId", "title"];

/// Asserted here because the exported schema cannot: the client's transform
/// makes them required and trimmed only while it decodes.
const MODEL_SELECTION_NON_EMPTY: &[&str] = &["instanceId", "model"];

pub(super) fn assert_keys(value: &Value, what: &str, required: &[&str], optional: &[&str]) {
    let object = value
        .as_object()
        .unwrap_or_else(|| panic!("{what} must be an object"));
    for key in required {
        assert!(object.contains_key(*key), "{what} is missing `{key}`");
    }
    for key in object.keys() {
        assert!(
            required.contains(&key.as_str()) || optional.contains(&key.as_str()),
            "{what} emits `{key}`, which the contract does not declare"
        );
    }
}

pub(super) fn assert_non_empty(value: &Value, what: &str, keys: &[&str]) {
    for key in keys {
        let text = value[*key]
            .as_str()
            .unwrap_or_else(|| panic!("{what}.{key} must be a string"));
        assert_eq!(text, text.trim(), "{what}.{key} must be trimmed");
        assert!(!text.is_empty(), "{what}.{key} must not be empty");
    }
}

#[test]
fn the_widest_conversation_row_matches_the_clients_schema() {
    let thread = one_thread(&running_conversation("task-a", "ws-a"));

    assert_thread_shell(&thread);
    assert_non_empty(&thread, "thread", THREAD_NON_EMPTY);
    assert_non_empty(
        &thread["modelSelection"],
        "modelSelection",
        MODEL_SELECTION_NON_EMPTY,
    );
}

/// The check itself: each way a row can break the client is reported.
#[test]
fn a_row_the_client_cannot_decode_is_refused() {
    let row = one_thread(&running_conversation("task-a", "ws-a"));
    let refused = |edit: &dyn Fn(&mut Value)| {
        let mut row = row.clone();
        edit(&mut row);
        std::panic::catch_unwind(|| assert_thread_shell(&row)).is_err()
    };

    assert!(refused(&|row| {
        row.as_object_mut().unwrap().remove("itemCount");
    }));
    assert!(refused(&|row| row["status"] = json!("busy")));
    assert!(refused(&|row| row["branch"] = json!(7)));
    assert!(refused(&|row| row["someNewKey"] = json!(true)));
    assert!(refused(&|row| row["lineage"]["someNewKey"] = json!(true)));
}

#[test]
fn the_wire_shape_matches_the_contract_field_for_field() {
    let mut ws = workspace("ws-a", "Alpha");
    ws.workspace.scripts = decoded(json!([{
        "name": "dev",
        "command": "bun run dev",
        "icon": "play",
        "port": 3000
    }]));

    let snapshot = shell_snapshot_v2(&[ws], &[], &[], &AgentModelDefaults::default(), 0);
    assert_keys(&snapshot, "snapshot", SNAPSHOT_REQUIRED, SNAPSHOT_OPTIONAL);
    assert!(
        snapshot["snapshotSequence"]
            .as_i64()
            .is_some_and(|n| n >= 0)
    );
    assert!(
        snapshot["schemaVersion"].as_i64().is_some_and(|n| n > 0),
        "snapshot.schemaVersion must be a positive integer"
    );

    let project = &snapshot["projects"][0];
    assert_keys(project, "project", PROJECT_REQUIRED, PROJECT_OPTIONAL);
    assert_non_empty(project, "project", PROJECT_NON_EMPTY);

    let script = &project["scripts"][0];
    assert_keys(script, "script", SCRIPT_REQUIRED, SCRIPT_OPTIONAL);
    assert_non_empty(script, "script", SCRIPT_NON_EMPTY);
    assert!(
        SCRIPT_ICONS.contains(&script["icon"].as_str().unwrap()),
        "script.icon must be one of the contract's literals"
    );
    assert!(script["runOnWorktreeCreate"].is_boolean());
}

#[test]
fn a_projected_message_belongs_to_its_thread() {
    let projection = detail(&a_conversation());
    let thread = &projection["thread"];
    assert_non_empty(thread, "thread", THREAD_NON_EMPTY);

    let messages = projection["messages"].as_array().unwrap();
    assert!(!messages.is_empty(), "the fixture's messages must project");
    for message in messages {
        assert_eq!(message["threadId"], thread["id"]);
        assert_non_empty(message, "message", &["id"]);
    }
}

/// The shell row's run and badge fields are the shell's; the projection carries
/// the runs and requests they summarise.
#[test]
fn the_detail_row_carries_none_of_the_shells_own_fields() {
    let thread = detail(&a_conversation())["thread"].clone();
    for key in [
        "latestUserMessageAt",
        "hasActionableProposedPlan",
        "pendingRuntimeRequest",
        "latestRunId",
        "activeRunId",
        "status",
    ] {
        assert!(
            thread.get(key).is_none(),
            "the detail row must not carry the shell's `{key}`"
        );
    }
}

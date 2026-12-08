use super::*;

fn thread(id: &str) -> Value {
    json!({
        "id": id,
        "projectId": "project-1",
        "title": "A thread",
        "createdBy": "user",
        "status": "idle",
        "branch": null,
        "worktreePath": "/workspace/repo",
        "itemCount": 4,
        "visibleItemCount": 4,
        "createdAt": "2026-12-01T00:00:00.000Z",
        "updatedAt": "2026-12-01T00:00:00.000Z",
        "settledAt": null,
        "providerInstanceId": "claude",
        "modelSelection": { "instanceId": "claude", "model": "opus" },
        "providerInstanceHistory": [],
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": id },
        "visibility": "private",
        "childCount": 0
    })
}

fn project(id: &str) -> Value {
    json!({
        "id": id,
        "title": "repo",
        "workspaceRoot": "/workspace/repo",
        "defaultModelSelection": null,
        "scripts": [],
        "createdAt": "2026-11-01T00:00:00.000Z",
        "updatedAt": "2026-11-01T00:00:00.000Z"
    })
}

const COMPACT: ShellWire = ShellWire {
    compact: true,
    intern_ids: false,
};

#[test]
fn a_row_keeps_only_what_the_client_cannot_put_back() {
    let mut item = json!({ "kind": "thread.updated", "sequence": 3, "thread": thread("t-1") });
    COMPACT.stream_item(&mut item);
    assert_eq!(
        item,
        json!({
            "kind": "thread.updated",
            "sequence": 3,
            "compactShell": true,
            "thread": {
                "id": "t-1",
                "projectId": "project-1",
                "title": "A thread",
                "worktreePath": "/workspace/repo",
                "itemCount": 4,
                "createdAt": "2026-12-01T00:00:00.000Z",
                "modelSelection": { "instanceId": "claude", "model": "opus" },
                "visibility": "private",
                "childCount": 0
            }
        })
    );
}

/// Each derived field goes only when the client derives the value it held.
#[test]
fn a_derived_field_that_differs_from_its_derivation_stays() {
    let mut row = thread("t-1");
    row["providerInstanceId"] = json!("codex");
    row["visibleItemCount"] = json!(2);
    row["settledAt"] = json!("2026-12-02T00:00:00.000Z");
    row["lineage"] = json!({
        "parentThreadId": "t-0",
        "relationshipToParent": "subagent",
        "rootThreadId": "t-0"
    });
    let mut item = json!({ "kind": "thread.updated", "thread": row.clone() });
    COMPACT.stream_item(&mut item);
    let compacted = &item["thread"];
    assert_eq!(compacted["providerInstanceId"], "codex");
    assert_eq!(compacted["visibleItemCount"], 2);
    assert_eq!(compacted["settledAt"], "2026-12-02T00:00:00.000Z");
    // The baseline moved to `settledAt`, so `createdAt` no longer derives it.
    assert_eq!(compacted["updatedAt"], "2026-12-01T00:00:00.000Z");
    assert_eq!(compacted["lineage"], row["lineage"]);
}

/// A value of another type than the default is not the default: the client
/// compares strictly, and re-adding it would change the row.
#[test]
fn a_value_of_another_type_than_its_default_stays() {
    let mut row = thread("t-1");
    row["itemCount"] = json!("0");
    row["status"] = json!("running");
    let mut item = json!({ "kind": "thread.updated", "thread": row });
    COMPACT.stream_item(&mut item);
    assert_eq!(item["thread"]["itemCount"], "0");
    assert_eq!(item["thread"]["status"], "running");
}

#[test]
fn a_project_drops_its_defaults_and_its_unmoved_update() {
    let mut item = json!({ "kind": "project.updated", "project": project("p-1") });
    COMPACT.stream_item(&mut item);
    assert_eq!(
        item,
        json!({
            "kind": "project.updated",
            "compactShell": true,
            "project": {
                "id": "p-1",
                "title": "repo",
                "workspaceRoot": "/workspace/repo",
                "createdAt": "2026-11-01T00:00:00.000Z"
            }
        })
    );
}

#[test]
fn a_snapshot_drops_its_empty_arrays_and_is_marked_at_the_item() {
    let mut item = json!({
        "kind": "snapshot",
        "snapshot": {
            "snapshotSequence": 9,
            "projects": [project("p-1")],
            "threads": [thread("t-1")],
            "archivedThreads": []
        }
    });
    COMPACT.stream_item(&mut item);
    assert_eq!(item["compactShell"], true);
    let snapshot = &item["snapshot"];
    assert!(snapshot.get("archivedThreads").is_none());
    assert!(snapshot["threads"][0].get("status").is_none());
    assert!(snapshot["projects"][0].get("scripts").is_none());
}

#[test]
fn repeated_identifiers_become_indexes_into_one_table() {
    let mut snapshot = json!({
        "projects": [project("p-1")],
        "threads": [thread("t-1"), thread("t-2")],
        "archivedThreads": []
    });
    let wire = ShellWire {
        compact: false,
        intern_ids: true,
    };
    wire.shell_snapshot(&mut snapshot);
    let ids = snapshot["ids"].as_array().unwrap().clone();
    let resolve = |slot: &Value| ids[usize::try_from(slot.as_u64().unwrap()).unwrap()].clone();
    let first = &snapshot["threads"][0];
    assert_eq!(resolve(&first["projectId"]), "project-1");
    assert_eq!(resolve(&first["worktreePath"]), "/workspace/repo");
    assert_eq!(
        resolve(&snapshot["projects"][0]["workspaceRoot"]),
        "/workspace/repo"
    );
    assert_eq!(resolve(&first["modelSelection"]["model"]), "opus");
    // Seen once: the thread's id is in its lineage too, so each id repeats.
    assert_eq!(resolve(&first["id"]), "t-1");
    assert_eq!(resolve(&first["lineage"]["rootThreadId"]), "t-1");
    // Outside the interned slots, and a string seen once, stay strings.
    assert_eq!(first["title"], "A thread");
    assert_eq!(snapshot["projects"][0]["id"], "p-1");
    assert!(snapshot.get("compactShell").is_none());
}

/// A thread's own id is dropped from its lineage first, so after compaction
/// it occurs once and is not interned.
#[test]
fn interning_counts_what_compaction_left() {
    let mut item = json!({
        "kind": "snapshot",
        "snapshot": { "projects": [], "threads": [thread("t-1"), thread("t-2")], "archivedThreads": [] }
    });
    let wire = ShellWire {
        compact: true,
        intern_ids: true,
    };
    wire.stream_item(&mut item);
    let threads = &item["snapshot"]["threads"];
    assert_eq!(threads[0]["id"], "t-1");
    assert!(threads[0].get("lineage").is_none());
    // `projectId` is shared, so it is interned, into the table beside `snapshot`.
    assert_eq!(
        item["ids"][usize::try_from(threads[1]["projectId"].as_u64().unwrap()).unwrap()],
        "project-1"
    );
}

#[test]
fn a_client_that_opted_into_nothing_gets_the_rows_unchanged() {
    let original = json!({
        "kind": "snapshot",
        "snapshot": { "projects": [project("p-1")], "threads": [thread("t-1")], "archivedThreads": [] }
    });
    let mut item = original.clone();
    ShellWire::default().stream_item(&mut item);
    assert_eq!(item, original);
}

#[test]
fn an_item_that_carries_no_row_passes_through() {
    let original =
        json!({ "kind": "thread.removed", "sequence": 4, "threadId": "t-1", "location": "active" });
    let mut item = original.clone();
    ShellWire {
        compact: true,
        intern_ids: true,
    }
    .stream_item(&mut item);
    assert_eq!(item, original);
}

//! Applied as `applyShellStreamThreadPatch` does, a patch leaves the client
//! with the row a full `thread.updated` would have.

use super::*;

/// `OrchestrationV2ThreadShellPatch`'s fork-only keys. A key the contract's
/// patch does not declare is dropped by the client's decoder.
const FORK_FIELDS: [&str; 3] = ["visibility", "ownerName", "childCount"];

fn row() -> Value {
    json!({
        "id": "t-1", "title": "Fix", "status": "idle", "branch": null, "updatedAt": "1",
        "visibility": "private", "ownerName": null, "childCount": 0,
    })
}

fn updated(sequence: i64, row: &Value) -> Value {
    json!({ "kind": "thread.updated", "sequence": sequence, "location": "active", "thread": row })
}

fn holding(rows: Value) -> ShellItems {
    let mut items = ShellItems {
        wire: ShellWire {
            compact: true,
            intern_ids: true,
        },
        deltas: Some(ShellDeltas::default()),
    };
    items.stream_item(&mut json!({
        "kind": "snapshot", "snapshot": { "projects": [], "threads": rows }
    }));
    items
}

fn send(items: &mut ShellItems, mut item: Value) -> Value {
    items.stream_item(&mut item);
    item
}

#[test]
fn a_held_row_is_patched_with_the_fields_that_changed() {
    let mut items = holding(json!([row()]));
    let mut next = row();
    next["status"] = json!("running");
    next["updatedAt"] = json!("2");
    for key in FORK_FIELDS {
        next[key] = json!("changed");
    }

    let sent = send(&mut items, updated(8, &next));

    assert_eq!(sent["kind"], "thread.patched");
    assert_eq!(sent["sequence"], 8);
    assert_eq!(sent["location"], "active");
    assert_eq!(sent["threadId"], "t-1");
    assert_eq!(sent["patch"].as_object().unwrap().len(), 5);
    let mut held = row();
    for (key, value) in sent["patch"].as_object().unwrap() {
        held[key] = value.clone();
    }
    assert_eq!(held, next);

    // A default compaction would drop is a change here, so it is spelled out.
    let mut idle = next.clone();
    idle["status"] = json!("idle");
    let sent = send(&mut items, updated(9, &idle));
    assert_eq!(sent["patch"], json!({ "status": "idle" }));

    let unchanged = send(&mut items, updated(10, &idle));
    assert_eq!(unchanged, json!({ "kind": "cursor", "sequence": 10 }));
}

#[test]
fn a_row_a_patch_cannot_carry_is_sent_whole() {
    let whole = |items: &mut ShellItems, row: &Value| {
        let sent = send(items, updated(8, row));
        assert_eq!(sent["kind"], "thread.updated", "{row}");
        assert_eq!(sent["compactShell"], true);
    };
    // Never sent.
    whole(&mut holding(json!([])), &row());
    // A field that is gone.
    let mut shorter = row();
    shorter.as_object_mut().unwrap().remove("branch");
    whole(&mut holding(json!([row()])), &shorter);
    // More fields than a patch is worth.
    let mut wide = row();
    for field in 0..=MAX_PATCH_FIELDS {
        wide[format!("field{field}")] = json!(field);
    }
    whole(&mut holding(json!([row()])), &wide);
    // Taken back by a removal, or moved to the archive, and then listed again.
    let mut items = holding(json!([row()]));
    send(
        &mut items,
        json!({ "kind": "thread.removed", "threadId": "t-1" }),
    );
    whole(&mut items, &row());
    let mut archived = updated(9, &row());
    archived["location"] = json!("archive");
    assert_eq!(send(&mut items, archived)["kind"], "thread.updated");
    whole(&mut items, &row());
}

#[test]
fn a_client_that_did_not_ask_gets_the_row_whole() {
    let mut items = ShellItems::default();
    let first = send(&mut items, updated(8, &row()));
    assert_eq!(first, updated(8, &row()));
    assert_eq!(send(&mut items, updated(9, &row())), updated(9, &row()));
}

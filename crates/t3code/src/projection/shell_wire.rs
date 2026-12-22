//! The opt-in shell wire compactions: `compactShell` drops a row's default and
//! derived fields, and `compactIds` interns repeated strings into `ids`.
//!
//! The client undoes both exactly, so every rule here must match T3's
//! `packages/contracts/src/orchestrationV2ShellWire.ts`. A field this leaves in
//! place always decodes, so a rule is only ever safe to drop, never to widen.

use serde_json::Map;
use serde_json::Value;
use serde_json::json;
use std::collections::HashMap;

/// Which shell compactions a client opted into.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShellWire {
    pub(crate) compact: bool,
    pub(crate) intern_ids: bool,
}

/// The arrays of the shell snapshot, the HTTP one and the stream's alike.
const SHELL_ARRAYS: &[&str] = &["projects", "threads", "archivedThreads"];
/// The arrays of `getArchivedShellSnapshot`'s answer.
const ARCHIVED_ARRAYS: &[&str] = &["projects", "threads"];
/// The arrays of `getThreadFamily`'s answer.
const FAMILY_ARRAYS: &[&str] = &["threads"];
/// The arrays of `getOlderSettledThreads`' answer.
const OLDER_SETTLED_ARRAYS: &[&str] = &["threads", "counts"];

/// `THREAD_SHELL_WIRE_POLICY`'s `"null"` entries.
const THREAD_NULL_KEYS: &[&str] = &[
    "branch",
    "worktreePath",
    "forkedFrom",
    "activeProviderThreadId",
    "latestRunId",
    "latestRunRequestedAt",
    "latestRunStartedAt",
    "latestRunCompletedAt",
    "activeRunId",
    "activityRunStartedAt",
    "activityRunStatus",
    "lastError",
    "lastErrorClass",
    "lastErrorCode",
    "usageLimitResetAt",
    "pendingRuntimeRequest",
    "latestVisibleMessage",
    "latestUserMessageAt",
    "latestUserAuthoredMessageAt",
    "goal",
    "archivedAt",
    "settledOverride",
    "settledAt",
    "unsettledAt",
    "snoozedUntil",
    "snoozedAt",
    "limitRecovery",
    "pinnedAt",
    "autoSettleDisabledAt",
    "pinOrderKey",
    "lastVisitedAt",
    "opens",
    "titleRegeneration",
    "lastTitleRegeneration",
    "deletedAt",
];
/// `THREAD_SHELL_WIRE_POLICY`'s `"empty-array"` entries.
const THREAD_EMPTY_ARRAY_KEYS: &[&str] = &["pendingBackgroundTasks", "providerInstanceHistory"];
const PROJECT_NULL_KEYS: &[&str] = &["defaultModelSelection"];
const PROJECT_EMPTY_ARRAY_KEYS: &[&str] = &["scripts"];

/// `THREAD_SHELL_WIRE_POLICY`'s `{ default }` entries.
fn thread_value_defaults() -> [(&'static str, Value); 11] {
    [
        ("createdBy", json!("user")),
        ("creationSource", json!("web")),
        ("runtimeMode", json!("full-access")),
        ("interactionMode", json!("default")),
        ("latestRunStopRequested", json!(false)),
        ("latestRunBackgroundWake", json!(false)),
        ("blockedOnThreadWait", json!(false)),
        ("status", json!("idle")),
        ("pendingGuestMessageCount", json!(0)),
        ("hasActionableProposedPlan", json!(false)),
        ("itemCount", json!(0)),
    ]
}

const PROJECT_INTERN_KEYS: &[&str] = &["id", "workspaceRoot"];
const THREAD_INTERN_KEYS: &[&str] = &[
    "id",
    "projectId",
    "providerInstanceId",
    "branch",
    "worktreePath",
    "activeProviderThreadId",
    "latestRunId",
    "activeRunId",
];

impl ShellWire {
    /// The HTTP shell snapshot, whose arrays sit at its top level.
    pub(crate) fn shell_snapshot(self, snapshot: &mut Value) {
        self.snapshot(snapshot, None, SHELL_ARRAYS);
    }

    /// `getArchivedShellSnapshot`'s answer.
    pub(crate) fn archived_snapshot(self, snapshot: &mut Value) {
        self.snapshot(snapshot, None, ARCHIVED_ARRAYS);
    }

    /// `getThreadFamily`'s answer.
    pub(crate) fn thread_family(self, family: &mut Value) {
        self.snapshot(family, None, FAMILY_ARRAYS);
    }

    /// `getOlderSettledThreads`' answer.
    pub(crate) fn older_settled(self, page: &mut Value) {
        self.snapshot(page, None, OLDER_SETTLED_ARRAYS);
    }

    /// One `subscribeShell` item. Only a `snapshot` is interned, and only a
    /// row-carrying item is compacted; every other kind passes through.
    pub(crate) fn stream_item(self, item: &mut Value) {
        match item["kind"].as_str() {
            Some("snapshot") => self.snapshot(item, Some("snapshot"), SHELL_ARRAYS),
            Some("thread.updated") if self.compact => {
                if let Some(row) = item["thread"].as_object_mut() {
                    compact_thread(row);
                    item["compactShell"] = json!(true);
                }
            }
            Some("project.updated") if self.compact => {
                if let Some(row) = item["project"].as_object_mut() {
                    compact_project(row);
                    item["compactShell"] = json!(true);
                }
            }
            _ => {}
        }
    }

    /// Compacts then interns the container at `key`, marking `root`: the
    /// client reads the marker and `ids` off `root`, and expands in reverse.
    fn snapshot(self, root: &mut Value, key: Option<&str>, arrays: &[&str]) {
        if !root.is_object() {
            return;
        }
        if self.compact
            && let Some(container) = container(root, key)
        {
            compact_container(container, arrays);
            root["compactShell"] = json!(true);
        }
        if self.intern_ids
            && let Some(container) = container(root, key)
        {
            let ids = intern(container);
            if !ids.is_empty() {
                root["ids"] = json!(ids);
            }
        }
    }
}

fn container<'a>(root: &'a mut Value, key: Option<&str>) -> Option<&'a mut Map<String, Value>> {
    match key {
        None => root.as_object_mut(),
        Some(key) => root.get_mut(key)?.as_object_mut(),
    }
}

/// `compactSnapshotContainer`: each row, then the named arrays left empty.
fn compact_container(container: &mut Map<String, Value>, arrays: &[&str]) {
    for (key, compact) in [
        ("projects", compact_project as fn(&mut Map<String, Value>)),
        ("threads", compact_thread),
        ("archivedThreads", compact_thread),
    ] {
        let rows = container.get_mut(key).and_then(Value::as_array_mut);
        for row in rows.into_iter().flatten().filter_map(Value::as_object_mut) {
            compact(row);
        }
    }
    for key in arrays {
        if container
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            container.remove(*key);
        }
    }
}

/// Drops each field holding its policy default.
fn compact_defaults(
    row: &mut Map<String, Value>,
    null_keys: &[&str],
    value_defaults: &[(&str, Value)],
    empty_array_keys: &[&str],
) {
    for key in null_keys {
        if row.get(*key).is_some_and(Value::is_null) {
            row.remove(*key);
        }
    }
    for (key, default) in value_defaults {
        if row.get(*key) == Some(default) {
            row.remove(*key);
        }
    }
    for key in empty_array_keys {
        if row
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            row.remove(*key);
        }
    }
}

/// `compactThreadShell`. `itemCount` and the `updatedAt` baseline are read
/// before the defaults go, since the client derives from what it re-adds.
fn compact_thread(row: &mut Map<String, Value>) {
    let item_count = row.get("itemCount").and_then(Value::as_f64).unwrap_or(0.0);
    let baseline = match row.get("settledAt") {
        Some(Value::String(settled)) => Some(settled.clone()),
        _ => row
            .get("createdAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    compact_defaults(
        row,
        THREAD_NULL_KEYS,
        &thread_value_defaults(),
        THREAD_EMPTY_ARRAY_KEYS,
    );
    let instance = row
        .get("modelSelection")
        .and_then(|selection| selection.get("instanceId"))
        .and_then(Value::as_str);
    if instance.is_some() && row.get("providerInstanceId").and_then(Value::as_str) == instance {
        row.remove("providerInstanceId");
    }
    if row.get("visibleItemCount").and_then(Value::as_f64) == Some(item_count) {
        row.remove("visibleItemCount");
    }
    if baseline.is_some() && row.get("updatedAt").and_then(Value::as_str) == baseline.as_deref() {
        row.remove("updatedAt");
    }
    let id = row.get("id").cloned();
    if let Some(lineage) = row.get_mut("lineage").and_then(Value::as_object_mut) {
        for key in ["parentThreadId", "relationshipToParent"] {
            if lineage.get(key).is_some_and(Value::is_null) {
                lineage.remove(key);
            }
        }
        if id.is_some() && lineage.get("rootThreadId") == id.as_ref() {
            lineage.remove("rootThreadId");
        }
        if lineage.is_empty() {
            row.remove("lineage");
        }
    }
}

/// `compactProjectShell`.
fn compact_project(row: &mut Map<String, Value>) {
    compact_defaults(row, PROJECT_NULL_KEYS, &[], PROJECT_EMPTY_ARRAY_KEYS);
    let created = row.get("createdAt").and_then(Value::as_str);
    if created.is_some() && row.get("updatedAt").and_then(Value::as_str) == created {
        row.remove("updatedAt");
    }
}

/// `internSnapshotStrings`: every string of two or more characters that
/// occurs at least twice across the interned slots becomes its index in the
/// returned table.
fn intern(container: &mut Map<String, Value>) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    each_interned_slot(container, &mut |slot| {
        if let Value::String(text) = slot
            && text.chars().count() >= 2
        {
            *counts.entry(text.clone()).or_default() += 1;
        }
    });
    let mut ids: Vec<String> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    each_interned_slot(container, &mut |slot| {
        let Value::String(text) = slot else {
            return;
        };
        if counts.get(text.as_str()).copied().unwrap_or(0) < 2 {
            return;
        }
        let position = *index.entry(text.clone()).or_insert_with(|| {
            ids.push(text.clone());
            ids.len() - 1
        });
        *slot = json!(position);
    });
    ids
}

/// Visits exactly the slots `expandSnapshotStrings` resolves; a slot outside
/// that set would reach the client as a bare number.
fn each_interned_slot(container: &mut Map<String, Value>, visit: &mut dyn FnMut(&mut Value)) {
    for project in rows(container, "projects") {
        visit_keys(project, PROJECT_INTERN_KEYS, visit);
        if let Some(selection) = project
            .get_mut("defaultModelSelection")
            .and_then(Value::as_object_mut)
        {
            visit_keys(selection, &["instanceId", "model"], visit);
        }
    }
    for list in ["threads", "archivedThreads"] {
        for thread in rows(container, list) {
            visit_keys(thread, THREAD_INTERN_KEYS, visit);
            if let Some(selection) = thread
                .get_mut("modelSelection")
                .and_then(Value::as_object_mut)
            {
                visit_keys(selection, &["instanceId", "model"], visit);
            }
            if let Some(lineage) = thread.get_mut("lineage").and_then(Value::as_object_mut) {
                visit_keys(lineage, &["parentThreadId", "rootThreadId"], visit);
            }
            let history = thread
                .get_mut("providerInstanceHistory")
                .and_then(Value::as_array_mut);
            history.into_iter().flatten().for_each(&mut *visit);
        }
    }
    if let Some(older) = container
        .get_mut("olderSettled")
        .and_then(Value::as_object_mut)
    {
        for entry in rows(older, "counts") {
            visit_keys(entry, &["projectId"], visit);
        }
    }
    for entry in rows(container, "counts") {
        visit_keys(entry, &["projectId"], visit);
    }
}

fn rows<'a>(container: &'a mut Map<String, Value>, key: &str) -> Vec<&'a mut Map<String, Value>> {
    container
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .map_or_default(|rows| rows.iter_mut().filter_map(Value::as_object_mut).collect())
}

fn visit_keys(row: &mut Map<String, Value>, keys: &[&str], visit: &mut dyn FnMut(&mut Value)) {
    for key in keys {
        if let Some(slot) = row.get_mut(*key) {
            visit(slot);
        }
    }
}

#[cfg(test)]
#[path = "shell_wire_tests.rs"]
mod tests;

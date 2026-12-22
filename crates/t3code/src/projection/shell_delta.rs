//! `acceptShellDeltas`: a sidebar row the client already holds, sent as the
//! fields that changed, as `diffThreadShell` in T3's `ShellStream.ts` does.
//!
//! Unlike upstream, a row whose `updatedAt` alone moved is sent at once: the
//! feed already coalesces a burst, and a held-back one would never arrive.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::{Map, Value, json};

use super::ShellWire;

/// Past this many changed fields a full row costs little more.
const MAX_PATCH_FIELDS: usize = 12;

/// How one shell subscription puts its items on the wire.
#[derive(Default)]
pub(crate) struct ShellItems {
    pub(crate) wire: ShellWire,
    /// `None` for a client that did not ask for them.
    pub(crate) deltas: Option<ShellDeltas>,
}

impl ShellItems {
    /// Shapes `item`, the next one this subscription sends. Deltas first:
    /// compaction drops fields a patch compares.
    pub(crate) fn stream_item(&mut self, item: &mut Value) {
        if let Some(deltas) = &mut self.deltas {
            deltas.stream_item(item);
        }
        self.wire.stream_item(item);
    }
}

/// What each row the client holds looked like when it was last sent.
#[derive(Default)]
pub(crate) struct ShellDeltas {
    rows: HashMap<String, RowDigest>,
}

/// One row's fields as digests of name and value. A subscription keeps one per
/// listed thread, so the rows themselves are not kept.
struct RowDigest(HashMap<u64, u64>);

impl RowDigest {
    fn of(row: &Map<String, Value>) -> Self {
        Self(
            row.iter()
                .map(|(key, value)| (digest(key), digest(value)))
                .collect(),
        )
    }

    /// The fields of `row` that differ. `None` when one is gone, which a patch
    /// cannot say, or when too many differ.
    fn patch_to(&self, row: &Map<String, Value>) -> Option<Map<String, Value>> {
        let mut known = 0;
        let mut patch = Map::new();
        for (key, value) in row {
            let before = self.0.get(&digest(key));
            known += usize::from(before.is_some());
            if before != Some(&digest(value)) {
                patch.insert(key.clone(), value.clone());
            }
        }
        (known == self.0.len() && patch.len() <= MAX_PATCH_FIELDS).then_some(patch)
    }
}

impl ShellDeltas {
    /// Replaces a `thread.updated` item with a `thread.patched`, or with a
    /// `cursor` when nothing in its row changed, and remembers what the
    /// client holds after it. Every other item is left as it is.
    fn stream_item(&mut self, item: &mut Value) {
        match item["kind"].as_str() {
            Some("snapshot") => {
                self.rows = item["snapshot"]["threads"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|row| Some((id_of(row)?, RowDigest::of(row.as_object()?))))
                    .collect();
            }
            Some("thread.removed") => {
                if let Some(id) = item["threadId"].as_str() {
                    self.rows.remove(id);
                }
            }
            Some("thread.updated") => {
                if let Some(smaller) = self.updated(item) {
                    *item = smaller;
                }
            }
            _ => {}
        }
    }

    fn updated(&mut self, item: &Value) -> Option<Value> {
        let id = id_of(&item["thread"])?;
        if item["location"] != "active" {
            // The client takes an archived row out of the list patches apply to.
            self.rows.remove(&id);
            return None;
        }
        let row = item["thread"].as_object()?;
        let before = self.rows.insert(id.clone(), RowDigest::of(row))?;
        let patch = before.patch_to(row)?;
        Some(if patch.is_empty() {
            json!({ "kind": "cursor", "sequence": item["sequence"] })
        } else {
            json!({
                "kind": "thread.patched",
                "sequence": item["sequence"],
                "location": item["location"],
                "threadId": id,
                "patch": patch
            })
        })
    }
}

fn id_of(row: &Value) -> Option<String> {
    row["id"].as_str().map(str::to_string)
}

fn digest(value: &(impl Hash + ?Sized)) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
#[path = "shell_delta_tests.rs"]
mod tests;

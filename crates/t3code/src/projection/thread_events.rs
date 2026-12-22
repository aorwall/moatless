//! What moved between two projections of one V2 thread, as the domain events
//! the client's reducer (`applyOrchestrationV2ProjectionEvent`) applies.
//!
//! An event replaces or adds a record and never removes one, so a move that
//! takes a record away, or puts one where the client would not, has no events:
//! [`ThreadBaseline::advance`] says so and the caller sends a snapshot.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use serde_json::Value;

use super::compact::BodyRecords;
use super::v2_provider::{is_unfinished, run_of_attempt};

/// The projection's record arrays with the event each record travels as, in
/// the order one move sends them: a record before the turn items that repeat
/// its body, and a run after the items that need it still unfinished.
const RECORDS: [(&str, &str); 13] = [
    ("messages", "message.updated"),
    ("checkpoints", "checkpoint.captured"),
    ("subagents", "subagent.updated"),
    (TURN_ITEMS, "turn-item.updated"),
    ("runs", "run.updated"),
    ("attempts", "run-attempt.updated"),
    ("nodes", "node.updated"),
    ("providerSessions", "provider-session.updated"),
    ("providerThreads", "provider-thread.updated"),
    ("providerTurns", "provider-turn.updated"),
    ("runtimeRequests", "runtime-request.updated"),
    ("plans", "plan.updated"),
    ("contextHandoffs", "context-handoff.updated"),
];

const TURN_ITEMS: &str = "turnItems";

/// The arrays whose order the client reads. It appends a record it does not
/// know, so a new one may only come last.
const ORDERED: [&str; 2] = ["messages", "runs"];

/// Records restamped with the projection's own `updatedAt` on every move,
/// which nothing reads. Compared without it, they are sent only when they
/// change.
const RESTAMPED: [&str; 2] = ["providerSessions", "providerThreads"];

/// The records that follow other Tasks, so can differ between two projections
/// at one head.
const FOLLOWS_OTHER_TASKS: [&str; 2] = ["subagent", "thread_created"];

/// Why a move is answered with a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoEvents {
    /// The subscriber's baseline is not known.
    UnknownBaseline,
    /// A record left the thread, as a rewind or a taken queued send does.
    Removed(&'static str),
    /// A record belongs before ones the client holds.
    OutOfOrder(&'static str),
    /// The client may not hold the record's neighbours.
    OutsideWindow(&'static str),
    /// More events than one move has sequences for.
    TooMany,
}

impl NoEvents {
    /// The bounded `reason` label of `THREAD_MOVES`.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::UnknownBaseline => "unknown_baseline",
            Self::Removed(_) => "removed",
            Self::OutOfOrder(_) => "out_of_order",
            Self::OutsideWindow(_) => "outside_window",
            Self::TooMany => "too_many",
        }
    }
}

/// One change, as the `type` and `payload` of its event.
#[derive(Debug)]
pub(crate) struct ThreadChange {
    pub(crate) kind: &'static str,
    pub(crate) payload: Value,
}

/// What one subscriber's client holds of a thread, by digest rather than by
/// record: one is kept for as long as the thread is open.
pub(crate) struct ThreadBaseline {
    records: HashMap<&'static str, Records>,
    /// The client was sent a bounded window, so it drops a turn item it reads
    /// as unloaded history.
    partial: bool,
}

#[derive(Default)]
struct Records {
    order: Vec<String>,
    by_id: HashMap<String, Held>,
}

struct Held {
    /// `None` when what the client holds is not known to match.
    digest: Option<u64>,
    /// Whether the client was sent this record at all.
    sent: bool,
    ordinal: i64,
    /// A run still unfinished, or a provider turn with a usage reading.
    marked: bool,
    /// See [`run_of`].
    run: Option<String>,
}

impl ThreadBaseline {
    /// A client holding the whole of `projection`.
    pub(crate) fn of(projection: &Value) -> Self {
        let records = RECORDS
            .iter()
            .map(|(key, _)| (*key, Records::of(key, array(&projection[*key]))))
            .collect();
        Self {
            records,
            partial: false,
        }
    }

    /// Narrows this to a client that was sent `window` of the projection.
    pub(crate) fn bounded_to(&mut self, window: &Value) {
        self.partial = true;
        for (key, records) in &mut self.records {
            let kept: HashSet<&str> = array(&window[*key]).iter().filter_map(id_of).collect();
            for (id, held) in &mut records.by_id {
                held.sent = kept.contains(id.as_str());
            }
        }
    }

    /// Marks this as read from the head the client is at rather than sent to
    /// it: what follows other Tasks may differ, so the next move sends it.
    pub(crate) fn unverified(mut self, projection: &Value) -> Self {
        let turn_items = array(&projection[TURN_ITEMS])
            .iter()
            .filter(|item| {
                item["type"]
                    .as_str()
                    .is_some_and(|kind| FOLLOWS_OTHER_TASKS.contains(&kind))
            })
            .filter_map(id_of);
        let subagents = array(&projection["subagents"]).iter().filter_map(id_of);
        let sessions = array(&projection["providerSessions"])
            .iter()
            .filter_map(id_of);
        let following = turn_items
            .map(|id| (TURN_ITEMS, id))
            .chain(subagents.map(|id| ("subagents", id)))
            .chain(sessions.map(|id| ("providerSessions", id)));
        for (key, id) in following {
            let held = self
                .records
                .get_mut(key)
                .and_then(|records| records.by_id.get_mut(id));
            if let Some(held) = held.filter(|held| held.sent) {
                held.digest = None;
            }
        }
        self
    }

    /// The changes that take this client to `projection`, and moves the
    /// baseline there. `truncated` says older messages were left out of it.
    ///
    /// On an error the caller sends a snapshot and starts again from
    /// [`Self::of`]. The thread always comes last, so a move is never empty.
    pub(crate) fn advance(
        &mut self,
        projection: &Value,
        truncated: bool,
        dedupe_bodies: bool,
        limit: usize,
    ) -> Result<Vec<ThreadChange>, NoEvents> {
        let mut next = Self::of(projection);
        next.partial = self.partial;
        // A run still going with a queued send behind it is no edge: its end
        // would never reach the client.
        let edge = truncated
            .then(|| edge_run(projection))
            .flatten()
            .filter(|run| !self.run_is_unfinished(run));
        let mut changes = Vec::new();
        let mut bodies = BodyRecords::default();
        let cut = truncated.then(|| Cut {
            floor: window_floor(projection),
            runs: array(&projection["runs"])
                .iter()
                .filter_map(id_of)
                .collect(),
        });
        for (key, kind) in RECORDS {
            let (Some(held), Some(now)) = (self.records.get(key), next.records.get_mut(key)) else {
                continue;
            };
            held.check_removals(key, now, cut.as_ref())?;
            if ORDERED.contains(&key) {
                held.check_order(key, now)?;
            }
            let newest = held.by_id.values().map(|held| held.ordinal).max();
            for record in array(&projection[key]) {
                let Some((id, entry)) =
                    id_of(record).and_then(|id| Some((id, now.by_id.get_mut(id)?)))
                else {
                    continue;
                };
                match held.by_id.get(id) {
                    Some(before) if before.digest == entry.digest => {
                        entry.sent = before.sent;
                        continue;
                    }
                    Some(before)
                        if key != "checkpoints"
                            && edge.is_some()
                            && run_of(key, record) == edge =>
                    {
                        entry.sent = before.sent;
                        continue;
                    }
                    Some(before) if !before.sent && key != TURN_ITEMS => {
                        return Err(NoEvents::OutsideWindow(key));
                    }
                    None if key == TURN_ITEMS && self.partial => {
                        let last = newest.is_none_or(|newest| entry.ordinal > newest);
                        let run = record["runId"].as_str();
                        if !last && !run.is_some_and(|run| self.run_is_unfinished(run)) {
                            return Err(NoEvents::OutsideWindow(key));
                        }
                    }
                    _ => {}
                }
                let mut payload = record.clone();
                if dedupe_bodies {
                    bodies.add(key, record);
                    if key == TURN_ITEMS {
                        bodies.dedupe(&mut payload);
                    }
                }
                changes.push(ThreadChange { kind, payload });
            }
        }
        if changes.len() >= limit {
            return Err(NoEvents::TooMany);
        }
        changes.push(ThreadChange {
            kind: "thread.metadata-updated",
            payload: projection["thread"].clone(),
        });
        *self = next;
        Ok(changes)
    }

    /// Whether the client holds `run_id` as a run still going, whose items it
    /// takes wherever they sort.
    fn run_is_unfinished(&self, run_id: &str) -> bool {
        self.records
            .get("runs")
            .and_then(|runs| runs.by_id.get(run_id))
            .is_some_and(|run| run.marked && run.sent)
    }
}

/// Where a window that left older messages out now begins.
struct Cut<'a> {
    /// See [`window_floor`].
    floor: i64,
    /// The runs still in it.
    runs: HashSet<&'a str>,
}

impl Records {
    fn of(key: &str, records: &[Value]) -> Self {
        let mut held = Self::default();
        for record in records {
            let Some(id) = id_of(record) else { continue };
            held.order.push(id.to_string());
            held.by_id.insert(
                id.to_string(),
                Held {
                    digest: Some(digest(key, record)),
                    sent: true,
                    ordinal: record["ordinal"].as_i64().unwrap_or(0),
                    marked: match key {
                        "runs" => is_unfinished(record),
                        "providerTurns" => record.get("tokenUsage").is_some(),
                        _ => false,
                    },
                    run: run_of(key, record).map(str::to_string),
                },
            );
        }
        held
    }

    /// Refuses a record that is gone from `now`, unless the window that slid
    /// past it is why: a client keeps what it was sent, so those stay.
    ///
    /// `cut` is `None` for a transcript read whole.
    fn check_removals(
        &self,
        key: &'static str,
        now: &Self,
        cut: Option<&Cut<'_>>,
    ) -> Result<(), NoEvents> {
        let mut surviving = false;
        for id in &self.order {
            let Some(held) = self.by_id.get(id) else {
                continue;
            };
            let Some(after) = now.by_id.get(id) else {
                let slid_past = cut.is_some_and(|cut| match key {
                    TURN_ITEMS => held.ordinal < cut.floor,
                    // Only a window's leading rows can have slid past.
                    "messages" | "runs" => !surviving,
                    "subagents" => false,
                    // A run still there lost its own record by reopening.
                    _ => held
                        .run
                        .as_deref()
                        .is_none_or(|run| !cut.runs.contains(run)),
                });
                if slid_past {
                    continue;
                }
                return Err(NoEvents::Removed(key));
            };
            surviving = true;
            // The client keeps a usage reading its update came without.
            if key == "providerTurns" && held.marked && !after.marked && cut.is_none() {
                return Err(NoEvents::Removed(key));
            }
        }
        Ok(())
    }

    /// Refuses a record that moved among the ones the client holds, or a new
    /// one that is not after them all.
    fn check_order(&self, key: &'static str, now: &Self) -> Result<(), NoEvents> {
        let mut held = self.order.iter().filter(|id| now.by_id.contains_key(*id));
        let known = now.order.iter().filter(|id| self.by_id.contains_key(*id));
        let new_from = now
            .order
            .iter()
            .position(|id| !self.by_id.contains_key(id))
            .unwrap_or(now.order.len());
        let appended = now.order[new_from..]
            .iter()
            .all(|id| !self.by_id.contains_key(id));
        if appended && known.into_iter().all(|id| held.next() == Some(id)) {
            Ok(())
        } else {
            Err(NoEvents::OutOfOrder(key))
        }
    }
}

/// The run a sliding window has reached the inside of: its first messages are
/// gone, so its start and prompt read differently on every move although
/// nothing in it changed. `None` when that run is the newest one.
fn edge_run(projection: &Value) -> Option<&str> {
    let runs = array(&projection["runs"]);
    let first = runs.first().and_then(id_of)?;
    (runs.len() > 1).then_some(first)
}

/// The run `record` is the only one of its kind for. `None` for a plan's node,
/// which leaves the window with its plan while the run stays.
fn run_of<'a>(key: &str, record: &'a Value) -> Option<&'a str> {
    match key {
        "runs" => id_of(record),
        "nodes" if record["countsForRun"] != true => None,
        "checkpoints" | "attempts" | "nodes" => record["runId"].as_str(),
        "providerTurns" => record["runAttemptId"].as_str().and_then(run_of_attempt),
        _ => None,
    }
}

/// The ordinal of the oldest message in the timeline, below which a window
/// that left messages out holds nothing for certain.
fn window_floor(projection: &Value) -> i64 {
    array(&projection[TURN_ITEMS])
        .iter()
        .filter(|item| item.get("messageId").is_some())
        .filter_map(|item| item["ordinal"].as_i64())
        .min()
        .unwrap_or(0)
}

fn digest(key: &str, record: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    match record.as_object() {
        Some(fields) if RESTAMPED.contains(&key) => fields
            .iter()
            .filter(|(name, _)| *name != "updatedAt")
            .for_each(|field| field.hash(&mut hasher)),
        _ => record.hash(&mut hasher),
    }
    hasher.finish()
}

fn id_of(record: &Value) -> Option<&str> {
    record["id"].as_str()
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

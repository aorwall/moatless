//! A client that applies [`ThreadBaseline::advance`]'s changes holds what a
//! fresh projection says, checked through [`Client`], which mirrors the
//! reducer in `packages/client-runtime/src/state/orchestrationV2Projection.ts`.

use super::fixtures::*;
use super::*;
use crate::projection::{NoEvents, ThreadBaseline, ThreadChange, bound_projection};

const LIMIT: usize = 1_024;

/// What one client holds, and whether it was sent a bounded window.
struct Client {
    projection: Value,
    latest_ordinal: Option<i64>,
}

fn array_key(kind: &str) -> &'static str {
    match kind {
        "message.updated" => "messages",
        "checkpoint.captured" => "checkpoints",
        "subagent.updated" => "subagents",
        "turn-item.updated" => "turnItems",
        "run.updated" => "runs",
        "run-attempt.updated" => "attempts",
        "node.updated" => "nodes",
        "provider-session.updated" => "providerSessions",
        "provider-thread.updated" => "providerThreads",
        "provider-turn.updated" => "providerTurns",
        "runtime-request.updated" => "runtimeRequests",
        "plan.updated" => "plans",
        "context-handoff.updated" => "contextHandoffs",
        other => panic!("{other} is no event the client applies to a record"),
    }
}

fn upsert(records: &mut Value, record: Value) {
    let records = records.as_array_mut().unwrap();
    match records.iter_mut().find(|held| held["id"] == record["id"]) {
        Some(held) => *held = record,
        None => records.push(record),
    }
}

impl Client {
    fn whole(projection: &Value) -> Self {
        Self {
            projection: projection.clone(),
            latest_ordinal: None,
        }
    }

    fn apply(&mut self, changes: Vec<ThreadChange>) {
        for ThreadChange { kind, mut payload } in changes {
            match kind {
                "thread.metadata-updated" => self.projection["thread"] = payload,
                "turn-item.updated" => {
                    if payload["textOmitted"] == true {
                        let message = self.projection["messages"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|message| message["id"] == payload["messageId"])
                            .expect("an omitted body is in a record the client holds");
                        payload["text"] = message["text"].clone();
                        payload.as_object_mut().unwrap().remove("textOmitted");
                    }
                    self.apply_turn_item(payload);
                }
                kind => upsert(&mut self.projection[array_key(kind)], payload),
            }
        }
    }

    /// `upsertVisibleTurnItem`, with `shouldDropMissingPartialTurnItem`.
    fn apply_turn_item(&mut self, item: Value) {
        let ordinal = item["ordinal"].as_i64().unwrap();
        let rows = self.projection["visibleTurnItems"].as_array_mut().unwrap();
        let known = rows.iter().any(|row| row["sourceItemId"] == item["id"]);
        let running = self.projection["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|run| run["id"] == item["runId"] && run["status"] == "running");
        if let Some(latest) = self.latest_ordinal
            && !known
            && !running
            && ordinal <= latest
        {
            return;
        }
        let rows = self.projection["visibleTurnItems"].as_array_mut().unwrap();
        rows.retain(|row| row["sourceItemId"] != item["id"]);
        let place = rows
            .iter()
            .position(|row| row["item"]["ordinal"].as_i64().unwrap() > ordinal)
            .unwrap_or(rows.len());
        rows.insert(
            place,
            json!({
                "position": 0, "visibility": "local", "sourceThreadId": item["threadId"],
                "sourceItemId": item["id"], "item": item,
            }),
        );
        for (position, row) in rows.iter_mut().enumerate() {
            row["position"] = json!(position);
        }
        upsert(&mut self.projection["turnItems"], item);
    }

    fn assert_holds(&self, fresh: &Value) {
        for key in ["thread", "messages", "runs", "visibleTurnItems"] {
            assert_eq!(self.projection[key], fresh[key], "{key}");
        }
        for (key, value) in fresh.as_object().unwrap() {
            let Some(records) = value.as_array().filter(|_| key != "visibleTurnItems") else {
                continue;
            };
            assert_eq!(by_id(&self.projection[key]), by_id(value), "{key}");
            assert_eq!(
                self.projection[key].as_array().unwrap().len(),
                records.len()
            );
        }
    }
}

/// The records in id order, without the `updatedAt` that provider sessions
/// and threads are restamped with.
fn by_id(records: &Value) -> Vec<Value> {
    let mut records = records.as_array().unwrap().clone();
    records.sort_by_key(|record| record["id"].as_str().map(str::to_string));
    for record in &mut records {
        if record.get("driver").is_some() {
            record.as_object_mut().unwrap().remove("updatedAt");
        }
    }
    records
}

fn running(updated: i64) -> Conversation {
    let started = at(0);
    Conversation {
        created_at_db: Some(started),
        updated_at: Some(at(updated)),
        turn_started_at: Some(started),
        sandbox_started_at: Some(started),
        sandbox_updated_at: Some(started),
        latest_user_message_at: Some(started),
        latest_queued_message_at: None,
        ..running_conversation("task-a", "ws-a")
    }
}

fn in_turn(mut message: TranscriptMessage, turn: i32) -> TranscriptMessage {
    message.entry.turn_number = Some(turn);
    message
}

fn command(message_uuid: &str, ordinal: i32, output: Option<&str>) -> Activity {
    let mut activity = call(
        message_uuid,
        i64::from(ordinal),
        ordinal,
        &format!("call-{message_uuid}-{ordinal}"),
        "Bash",
        json!({ "command": "cargo build" }),
    );
    match output {
        Some(output) => activity.payload["result"] = json!(output),
        None => activity.status = ActivityStatus::InProgress,
    }
    activity
}

/// Applies the move to `next` and answers how many turn items it carried.
fn step(client: &mut Client, held: &mut ThreadBaseline, next: &Value) -> usize {
    let changes = held.advance(next, false, true, LIMIT).expect("events");
    let items = changes
        .iter()
        .filter(|change| change.kind == "turn-item.updated")
        .count();
    client.apply(changes);
    client.assert_holds(next);
    items
}

#[test]
fn a_running_turn_arrives_as_its_changed_records_alone() {
    let ask = message(1, MessageType::User, "Fix the build");
    let reply = message(4, MessageType::Assistant, "Looking.");
    let first = detail_of(
        running(1),
        &transcript(vec![ask.clone()], vec![command("msg-2", 1, None)]),
    );
    let mut client = Client::whole(&first);
    let mut held = ThreadBaseline::of(&first);

    // The call returns.
    let returned = command("msg-2", 1, Some("Compiling"));
    let next = detail_of(
        running(2),
        &transcript(vec![ask.clone()], vec![returned.clone()]),
    );
    assert_eq!(step(&mut client, &mut held, &next), 1);

    // The agent says something, and calls again with the same message, which
    // sorts the call before text the client already holds.
    let said = vec![ask.clone(), reply.clone()];
    let next = detail_of(
        running(3),
        &transcript(said.clone(), vec![returned.clone()]),
    );
    assert_eq!(step(&mut client, &mut held, &next), 1);
    let activities = vec![returned, command("msg-4", 1, None)];
    let next = detail_of(running(4), &transcript(said, activities.clone()));
    assert_eq!(step(&mut client, &mut held, &next), 1);

    // An edit of both messages.
    let edited = vec![
        message(1, MessageType::User, "Fix the build, please"),
        message(4, MessageType::Assistant, "Looking now."),
    ];
    let next = detail_of(running(5), &transcript(edited.clone(), activities.clone()));
    assert_eq!(step(&mut client, &mut held, &next), 2);

    // The turn ends.
    let mut ended = running(6);
    ended.turn_status = Some("completed".to_string());
    ended.turn_ended_at = Some(at(6));
    let next = detail_of(
        ended.clone(),
        &transcript(edited.clone(), activities.clone()),
    );
    step(&mut client, &mut held, &next);

    // The head moves for something no record shows.
    ended.updated_at = Some(at(7));
    let next = detail_of(ended, &transcript(edited, activities));
    let changes = held.advance(&next, false, true, LIMIT).unwrap();
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0].kind, "thread.metadata-updated");
}

/// A Write says whether it created its file only once it returns.
#[test]
fn an_open_thread_is_sent_the_operation_a_returned_write_names() {
    let write = |result: Option<&str>| {
        let mut call = call(
            "msg-2",
            1,
            1,
            "write-1",
            "Write",
            json!({ "file_path": "/w/a.txt", "content": "a" }),
        );
        match result {
            Some(result) => call.payload["result"] = json!(result),
            None => call.status = ActivityStatus::InProgress,
        }
        call
    };
    let ask = message(1, MessageType::User, "Write it");
    let projection = |updated: i64, call: Activity| {
        detail_of(running(updated), &transcript(vec![ask.clone()], vec![call]))
    };
    let writing = projection(1, write(None));
    let mut client = Client::whole(&writing);
    let mut held = ThreadBaseline::of(&writing);
    let created = projection(2, write(Some("File created successfully at: /w/a.txt")));
    assert_eq!(step(&mut client, &mut held, &created), 1);
    let operation = created["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|item| item.get("operation"));
    assert_eq!(operation, Some(&json!("create")));
}

#[test]
fn a_body_travels_once_only_when_its_message_moves_too() {
    let ask = message(1, MessageType::User, "Fix the build");
    let first = detail_of(running(1), &transcript(vec![ask.clone()], vec![]));
    let said = vec![ask, message(4, MessageType::Assistant, "Done.")];
    let next = detail_of(running(2), &transcript(said, vec![]));
    let text = |dedupe| {
        let mut held = ThreadBaseline::of(&first);
        let changes = held.advance(&next, false, dedupe, LIMIT).unwrap();
        let item = changes
            .into_iter()
            .find(|change| change.kind == "turn-item.updated")
            .unwrap();
        (
            item.payload["text"].clone(),
            item.payload.get("textOmitted").cloned(),
        )
    };
    assert_eq!(text(true), (json!(""), Some(json!(true))));
    assert_eq!(text(false), (json!("Done."), None));
}

#[test]
fn a_record_that_leaves_has_no_event() {
    let turns = vec![
        in_turn(message(1, MessageType::User, "One"), 2),
        in_turn(message(2, MessageType::User, "Two"), 3),
    ];
    let first = detail_of(running(1), &transcript(turns.clone(), vec![]));

    // A rewind to turn 2, and a tool call withdrawn from a turn that stays.
    let mut rewound = running(2);
    rewound.turn_number = Some(2);
    let next = detail_of(rewound, &transcript(turns[..1].to_vec(), vec![]));
    let refused = ThreadBaseline::of(&first).advance(&next, false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::Removed("messages"));

    let with_call = detail_of(
        running(1),
        &transcript(turns.clone(), vec![command("msg-2", 1, None)]),
    );
    let refused = ThreadBaseline::of(&with_call).advance(&first, false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::Removed("turnItems"));

    // The run of an owed send is replaced by the turn that takes it.
    let mut owed = message(3, MessageType::User, "Three");
    owed.entry.turn_number = None;
    owed.entry.held = true;
    let queued = detail_of(
        running(1),
        &transcript([turns.clone(), vec![owed]].concat(), vec![]),
    );
    let mut taken = running(2);
    taken.turn_number = Some(4);
    let messages = [
        turns,
        vec![in_turn(message(3, MessageType::User, "Three"), 4)],
    ]
    .concat();
    let next = detail_of(taken, &transcript(messages, vec![]));
    let refused = ThreadBaseline::of(&queued).advance(&next, false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::Removed("runs"));
}

#[test]
fn a_message_that_arrives_among_older_ones_has_no_event() {
    let of = |ids: &[i32]| {
        let messages = ids
            .iter()
            .map(|id| message(*id, MessageType::Assistant, "Said"))
            .collect();
        detail_of(running(1), &transcript(messages, vec![]))
    };
    let refused = ThreadBaseline::of(&of(&[1, 3])).advance(&of(&[1, 2, 3]), false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::OutOfOrder("messages"));
}

#[test]
fn more_changes_than_a_move_has_sequences_for_are_a_snapshot() {
    let first = detail_of(running(1), &transcript(vec![], vec![]));
    let said = (1..=4)
        .map(|id| message(id, MessageType::Assistant, "Said"))
        .collect();
    let next = detail_of(running(2), &transcript(said, vec![]));
    let refused = ThreadBaseline::of(&first).advance(&next, false, true, 8);
    assert_eq!(refused.unwrap_err(), NoEvents::TooMany);
}

/// The window holds a fixed number of messages, so each new one pushes the
/// oldest out: a client keeps that one, and nothing else is sent again.
#[test]
fn a_window_that_slides_sends_only_what_is_new() {
    let messages: Vec<TranscriptMessage> = (1..=12)
        .map(|id| {
            let kind = if id % 3 == 1 {
                MessageType::User
            } else {
                MessageType::Assistant
            };
            in_turn(message(id, kind, &format!("Text {id}")), (id - 1) / 3 + 1)
        })
        .collect();
    let mut conversation = running(1);
    conversation.turn_number = Some(4);
    let window = |from: usize, to: usize| {
        let activities = vec![
            command("msg-1", 1, Some("ok")),
            command("msg-11", 1, Some("ok")),
        ]
        .into_iter()
        .filter(|activity| {
            messages[from..to]
                .iter()
                .any(|message| Some(&message.uuid) == activity.message_uuid.as_ref())
        })
        .collect();
        detail_of(
            conversation.clone(),
            &transcript(messages[from..to].to_vec(), activities),
        )
    };
    let first = window(0, 10);
    let mut client = Client::whole(&first);
    let mut held = ThreadBaseline::of(&first);
    for slide in 1..=2 {
        let next = window(slide, 10 + slide);
        let changes = held.advance(&next, true, true, LIMIT).expect("events");
        let sent: Vec<&str> = changes
            .iter()
            .filter_map(|change| change.payload["id"].as_str())
            .filter(|id| id.starts_with("msg-"))
            .collect();
        assert_eq!(sent, [format!("msg-{}", 10 + slide)]);
        assert!(
            !changes
                .iter()
                .any(|change| change.kind == "run.updated" && change.payload["ordinal"] == 1),
            "the run the window is leaving did not change"
        );
        client.apply(changes);
    }
    // All twelve messages: the two the server dropped are still held.
    assert_eq!(client.projection["messages"].as_array().unwrap().len(), 12);
    let rows = client.projection["visibleTurnItems"].as_array().unwrap();
    let fresh = window(2, 12);
    let fresh = fresh["visibleTurnItems"].as_array().unwrap();
    let tail: Vec<&Value> = rows[rows.len() - fresh.len()..]
        .iter()
        .map(|row| &row["item"])
        .collect();
    assert_eq!(
        tail,
        fresh.iter().map(|row| &row["item"]).collect::<Vec<_>>()
    );

    // Without the window as the reason, the same loss is a removal.
    let refused = ThreadBaseline::of(&first).advance(&window(1, 11), false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::Removed("messages"));
}

#[test]
fn the_oldest_run_of_a_cut_window_still_ends_and_reopens() {
    let mut owed = message(3, MessageType::User, "Next");
    owed.entry.turn_number = None;
    owed.entry.held = true;
    let messages = vec![
        in_turn(message(1, MessageType::Assistant, "Working"), 3),
        in_turn(message(2, MessageType::Assistant, "Still working"), 3),
        owed,
    ];
    let status = |updated: i64, status: &str| {
        let mut conversation = running(updated);
        conversation.turn_status = Some(status.to_string());
        conversation.turn_ended_at =
            (status != "active").then(|| "2026-07-01T11:00:00Z".parse().unwrap());
        detail_of(conversation, &transcript(messages.clone(), vec![]))
    };
    let first = status(1, "active");
    assert_eq!(first["runs"][0]["status"], "running");
    assert_eq!(first["runs"][1]["status"], "queued");

    for (turn, run) in [("stopped", "interrupted"), ("completed", "completed")] {
        let mut client = Client::whole(&first);
        let mut held = ThreadBaseline::of(&first);
        let ended = status(2, turn);
        assert_eq!(ended["runs"][0]["status"], run);
        client.apply(held.advance(&ended, true, true, LIMIT).expect("events"));
        client.assert_holds(&ended);

        // What the ending added goes with it, which no event says.
        let refused = held.advance(&status(3, "active"), true, true, LIMIT);
        assert!(matches!(refused, Err(NoEvents::Removed(_))), "{turn}");
    }
}

fn todo(message_uuid: &str, message_id: i64) -> Activity {
    let mut plan = activity(
        message_uuid,
        message_id,
        1,
        ActivityKind::PlanUpdated,
        "Plan",
    );
    plan.payload = json!({ "plan": [{ "step": "first", "status": "inProgress" }] });
    plan
}

#[test]
fn a_plan_leaves_a_cut_window_while_its_run_stays() {
    let messages: Vec<TranscriptMessage> = (1..=5)
        .map(|id| in_turn(message(id, MessageType::Assistant, "Working"), 3))
        .collect();
    let first = detail_of(
        running(1),
        &transcript(
            messages[..4].to_vec(),
            vec![todo("msg-1", 1), todo("msg-3", 3)],
        ),
    );
    let next = detail_of(
        running(2),
        &transcript(messages[1..].to_vec(), vec![todo("msg-3", 3)]),
    );
    assert_eq!(first["runs"][0]["id"], next["runs"][0]["id"]);
    assert_eq!(first["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(next["nodes"].as_array().unwrap().len(), 2);

    let mut held = ThreadBaseline::of(&first);
    held.advance(&next, true, true, LIMIT).expect("events");
}

#[test]
fn a_plan_of_the_oldest_run_of_a_cut_window_is_still_superseded() {
    let messages = vec![
        in_turn(message(1, MessageType::Assistant, "Done"), 2),
        in_turn(message(2, MessageType::Assistant, "Working"), 3),
    ];
    let plans = vec![todo("msg-1", 1), todo("msg-2", 2)];
    let first = detail_of(
        running(1),
        &transcript(messages.clone(), plans[..1].to_vec()),
    );
    let next = detail_of(running(2), &transcript(messages, plans));

    let mut client = Client::whole(&first);
    let changes = ThreadBaseline::of(&first)
        .advance(&next, true, true, LIMIT)
        .expect("events");
    client.apply(changes);
    client.assert_holds(&next);
}

#[test]
fn a_run_that_reopens_as_another_leaves_the_window_has_no_event() {
    let messages: Vec<TranscriptMessage> = [(1, 2), (2, 3), (3, 3)]
        .map(|(id, turn)| in_turn(message(id, MessageType::Assistant, "Text"), turn))
        .to_vec();
    let mut ended = running(1);
    ended.turn_status = Some("completed".to_string());
    ended.turn_ended_at = Some("2026-07-01T11:00:00Z".parse().unwrap());
    let first = detail_of(ended, &transcript(messages.clone(), vec![]));
    let next = detail_of(running(2), &transcript(messages[1..].to_vec(), vec![]));
    assert_eq!(first["runs"].as_array().unwrap().len(), 2);
    assert_eq!(next["runs"].as_array().unwrap().len(), 1);

    let refused = ThreadBaseline::of(&first).advance(&next, true, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::Removed("checkpoints"));
}

/// A long thread, its first turn long over, and the bounded client opening it.
fn long_thread(late: bool, edited: bool) -> Value {
    let messages = (1..=40)
        .map(|id| {
            let text = if edited && id == 1 { "Edited" } else { "Text" };
            in_turn(message(id, MessageType::User, text), id)
        })
        .collect();
    let mut conversation = running(1);
    conversation.turn_number = Some(40);
    let mut activities = vec![command("msg-40", 1, None)];
    if late {
        activities.insert(0, command("msg-2", 1, Some("late")));
    }
    detail_of(conversation, &transcript(messages, activities))
}

fn bounded_client(projection: &Value) -> (Client, ThreadBaseline) {
    let mut held = ThreadBaseline::of(projection);
    let mut window = projection.clone();
    let bounds = bound_projection(&mut window, 0, false);
    assert!(bounds.has_more_history);
    held.bounded_to(&window);
    let client = Client {
        projection: window,
        latest_ordinal: bounds
            .latest_local_turn_ordinal
            .and_then(|ordinal| i64::try_from(ordinal).ok()),
    };
    (client, held)
}

#[test]
fn a_bounded_client_is_sent_a_snapshot_for_what_it_would_drop_or_misplace() {
    let first = long_thread(false, false);

    let (_, mut held) = bounded_client(&first);
    let refused = held.advance(&long_thread(true, false), false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::OutsideWindow("turnItems"));

    let (_, mut held) = bounded_client(&first);
    let refused = held.advance(&long_thread(false, true), false, true, LIMIT);
    assert_eq!(refused.unwrap_err(), NoEvents::OutsideWindow("messages"));

    // A client that holds the whole thread takes both.
    let next = long_thread(true, true);
    let mut client = Client::whole(&first);
    let changes = ThreadBaseline::of(&first)
        .advance(&next, false, true, LIMIT)
        .expect("events");
    client.apply(changes);
    client.assert_holds(&next);
}

#[test]
fn a_bounded_client_follows_the_running_turn() {
    let first = long_thread(false, false);
    let (mut client, mut held) = bounded_client(&first);
    let rows = client.projection["visibleTurnItems"]
        .as_array()
        .unwrap()
        .len();

    let messages = (1..=40)
        .map(|id| in_turn(message(id, MessageType::User, "Text"), id))
        .collect();
    let mut conversation = running(2);
    conversation.turn_number = Some(40);
    let activities = vec![command("msg-40", 1, Some("ok")), command("msg-40", 2, None)];
    let next = detail_of(conversation, &transcript(messages, activities));
    let changes = held.advance(&next, false, true, LIMIT).expect("events");
    client.apply(changes);

    let held_rows = client.projection["visibleTurnItems"].as_array().unwrap();
    assert_eq!(held_rows.len(), rows + 1, "the second call is new");
    let fresh = next["visibleTurnItems"].as_array().unwrap();
    for (held, fresh) in held_rows.iter().rev().zip(fresh.iter().rev()) {
        assert_eq!(held["item"], fresh["item"]);
    }
}

/// Another Task's row can move without this thread's head, so a client that
/// resumed at the head is sent those records once.
#[test]
fn a_resumed_client_is_sent_what_follows_other_tasks() {
    let current = detail_of(running(1), &a_conversation());
    let mut held = ThreadBaseline::of(&current).unverified(&current);
    let kinds = |changes: Vec<ThreadChange>| -> Vec<&'static str> {
        changes.iter().map(|change| change.kind).collect()
    };
    let first = held.advance(&current, false, true, LIMIT).unwrap();
    assert_eq!(
        kinds(first),
        ["provider-session.updated", "thread.metadata-updated"]
    );
    let second = held.advance(&current, false, true, LIMIT).unwrap();
    assert_eq!(kinds(second), ["thread.metadata-updated"]);
}

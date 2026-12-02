//! Tests for the row mapping in `mapping.rs`.

use super::*;

fn context() -> BlockContext<'static> {
    BlockContext {
        task_id: "task-1",
        message_uuid: "msg-1",
        parent_uuid: None,
        message_type: MessageType::Assistant,
        block_index: 3,
        source: "msg-1",
        source_block: 3,
    }
}

/// The single row a block wrote, for the blocks that join none.
fn only(row: BlockRow) -> ActivityRow {
    let BlockRow::Activities(mut rows) = row else {
        panic!("expected activity rows, got {row:?}");
    };
    assert_eq!(rows.len(), 1, "this block joins no second row");
    rows.remove(0)
}

/// The rows a block wrote, in the order it wrote them: the call first, then
/// whatever is joined to it.
fn rows(row: BlockRow) -> Vec<ActivityRow> {
    let BlockRow::Activities(rows) = row else {
        panic!("expected activity rows, got {row:?}");
    };
    rows
}

#[test]
fn a_text_block_lands_on_the_message_it_arrived_on() {
    assert_eq!(
        map_block(context(), &json!({ "type": "text", "text": "hello" })),
        BlockRow::Text(TextPart {
            message_uuid: "msg-1".into(),
            block_index: 3,
            text: "hello".into(),
        })
    );
}

#[test]
fn empty_text_says_nothing() {
    assert_eq!(
        map_block(context(), &json!({ "type": "text", "text": "" })),
        BlockRow::None
    );
}

/// Only `user` and `assistant` text survives, because that is the
/// exclusion both readers already apply on every read.
#[test]
fn text_on_a_row_nobody_said_is_not_stored() {
    for dropped in [MessageType::System, MessageType::Result, MessageType::Error] {
        let context = BlockContext {
            message_type: dropped,
            ..context()
        };
        assert_eq!(
            map_block(context, &json!({ "type": "text", "text": "hello" })),
            BlockRow::None,
            "{dropped} text is dropped by both readers already"
        );
    }
}

#[test]
fn a_tool_use_starts_a_call_in_progress() {
    let activity = only(map_block(
        context(),
        &json!({
            "type": "tool_use",
            "id": "tu-1",
            "name": "Bash",
            "input": { "command": "ls -la" }
        }),
    ));
    assert_eq!(activity.activity_id, "msg-1:3");
    assert_eq!(activity.kind, ActivityKind::ToolCall);
    assert_eq!(activity.status, ActivityStatus::InProgress);
    assert_eq!(activity.tool_use_id.as_deref(), Some("tu-1"));
    assert_eq!(activity.summary, "Bash");
    assert!(!activity.is_error);
    assert_eq!(activity.payload["itemType"], "command_execution");
    assert_eq!(activity.payload["status"], "inProgress");
    assert_eq!(activity.payload["command"], "ls -la");
    assert_eq!(activity.payload["data"]["toolCallId"], "tu-1");
    assert_eq!(activity.payload["input"]["command"], "ls -la");
}

#[test]
fn a_tool_use_with_no_id_is_dropped_whole() {
    assert_eq!(
        map_block(context(), &json!({ "type": "tool_use", "name": "Bash" })),
        BlockRow::None
    );
}

#[test]
fn a_result_completes_the_call_it_names() {
    assert_eq!(
        map_block(
            context(),
            &json!({ "type": "tool_result", "tool_use_id": "tu-1", "content": "done" })
        ),
        BlockRow::ToolOutcome(ToolOutcome {
            task_id: "task-1".into(),
            tool_use_id: "tu-1".into(),
            status: ActivityStatus::Completed,
            result: json!("done"),
            // Not the block's to carry — the caller attaches it.
            typed_result: None,
            is_error: false,
        })
    );
}

#[test]
fn an_errored_result_fails_the_call() {
    let BlockRow::ToolOutcome(outcome) = map_block(
        context(),
        &json!({
            "type": "tool_result",
            "tool_use_id": "tu-1",
            "content": "boom",
            "is_error": true
        }),
    ) else {
        panic!("a tool_result is an outcome");
    };
    assert_eq!(outcome.status, ActivityStatus::Failed);
    assert!(outcome.is_error);
}

#[test]
fn a_result_naming_no_call_answers_nothing() {
    assert_eq!(
        map_block(context(), &json!({ "type": "tool_result", "content": "x" })),
        BlockRow::None
    );
}

/// The outcome carries the result whole; the cut copy is `detail`, beside
/// it.
#[test]
fn a_long_result_is_kept_uncapped() {
    let long = "x".repeat(10_000);
    let BlockRow::ToolOutcome(outcome) = map_block(
        context(),
        &json!({ "type": "tool_result", "tool_use_id": "tu-1", "content": long }),
    ) else {
        panic!("a tool_result is an outcome");
    };
    assert_eq!(outcome.result.as_str().map(str::len), Some(10_000));
}

#[test]
fn the_detail_beside_it_is_cut_and_marked() {
    let cut = detail(&json!("x".repeat(10_000))).expect("visible output");
    assert!(cut.starts_with(&"x".repeat(DETAIL_LIMIT)));
    assert!(cut.ends_with("… truncated"));
    assert!(cut.len() < DETAIL_LIMIT + 32);
}

#[test]
fn a_short_result_is_its_own_detail() {
    assert_eq!(detail(&json!("done")).as_deref(), Some("done"));
}

/// A multi-byte character straddling the limit is not sliced through.
#[test]
fn the_cut_lands_on_a_character_boundary() {
    let cut = detail(&json!("é".repeat(DETAIL_LIMIT))).expect("visible output");
    assert!(cut.ends_with("… truncated"));
}

#[test]
fn a_result_with_no_visible_output_previews_nothing() {
    assert_eq!(detail(&json!({ "structured": true })), None);
}

/// A tool result comes back as a bare string for most tools and as a block
/// list for the ones that return structured output.
#[test]
fn a_structured_result_previews_its_text_block() {
    let structured = json!([
        { "type": "image", "source": {} },
        { "type": "text", "text": "3 files changed" }
    ]);
    assert_eq!(detail(&structured).as_deref(), Some("3 files changed"));
}

#[test]
fn thinking_stores_its_label_and_the_thought() {
    for kind in ["thinking", "redacted_thinking"] {
        let activity = only(map_block(
            context(),
            &json!({ "type": kind, "thinking": "a private thought" }),
        ));
        assert_eq!(activity.kind, ActivityKind::Thinking);
        assert_eq!(activity.summary, THINKING_SUMMARY);
        assert_eq!(
            activity.payload,
            json!({ "summary": THINKING_SUMMARY, "text": "a private thought" })
        );
    }
}

#[test]
fn a_long_thought_is_cut_on_a_character_boundary() {
    let long = "é".repeat(THINKING_TEXT_MAX_BYTES);
    let activity = only(map_block(
        context(),
        &json!({ "type": "thinking", "thinking": long }),
    ));
    let text = activity.payload["text"].as_str().unwrap();
    assert!(text.len() <= THINKING_TEXT_MAX_BYTES);
    assert_eq!(activity.payload["truncated"], json!(true));
}

/// The four `UNRENDERED_BLOCK_TYPES`, and one type nothing has ever seen.
/// Two of the four are thinking, which has a row; the other two become
/// nothing.
#[test]
fn a_block_this_conversation_does_not_store_is_silent() {
    for unstored in [
        "server_tool_use",
        "web_search_tool_result",
        "image",
        "a_new_sdk_block",
    ] {
        assert_eq!(
            map_block(context(), &json!({ "type": unstored })),
            BlockRow::None,
            "{unstored} is a gap in this projection, not a fault"
        );
    }
}

/// The identity a per-block event produces must equal the identity the same
/// block produces inside a whole assembled array — that is what makes
/// redelivery in either shape a no-op.
#[test]
fn a_block_has_the_same_identity_whichever_shape_it_arrived_in() {
    let whole = map_content(
        BlockContext {
            block_index: 0,
            source_block: 0,
            ..context()
        },
        &json!([
            { "type": "text", "text": "first" },
            { "type": "tool_use", "id": "tu-1", "name": "Bash" },
            { "type": "thinking" }
        ]),
    );
    let per_block = map_content(
        BlockContext {
            block_index: 2,
            source_block: 2,
            ..context()
        },
        &json!([{ "type": "thinking" }]),
    );

    assert_eq!(whole.text[0].block_index, 0);
    assert_eq!(whole.activities[0].activity_id, "msg-1:1");
    assert_eq!(whole.activities[1].activity_id, "msg-1:2");
    assert_eq!(per_block.activities[0].activity_id, "msg-1:2");
}

#[test]
fn a_message_written_as_a_bare_string_is_still_text() {
    let write = map_content(context(), &json!("just text"));
    assert_eq!(write.text.len(), 1);
    assert_eq!(write.text[0].text, "just text");
}

#[test]
fn a_subagents_activity_carries_the_call_that_spawned_it() {
    let context = BlockContext {
        parent_uuid: Some("agent-tool-1"),
        ..context()
    };
    let activity = only(map_block(
        context,
        &json!({ "type": "tool_use", "id": "tu-1", "name": "Bash" }),
    ));
    assert_eq!(activity.parent_uuid.as_deref(), Some("agent-tool-1"));
}

// ── joined rows ─────────────────────────────────────────────────

/// The panel is derived from a row of its own; the call is still stored as
/// a call, so every tool renderer still finds it where it always was.
#[test]
fn a_question_is_stored_as_a_call_and_as_the_question_it_asked() {
    let written = rows(map_block(
        context(),
        &json!({
            "type": "tool_use",
            "id": "tu-1",
            "name": QUESTION_TOOL,
            "input": { "questions": [{
                "question": "Which store?",
                "header": "Storage",
                "multiSelect": true,
                "options": [
                    { "label": "Postgres", "description": "The one already deployed." },
                    { "label": "Redis" },
                ],
            }] }
        }),
    ));

    assert_eq!(written.len(), 2);
    assert_eq!(written[0].kind, ActivityKind::ToolCall);
    assert_eq!(written[0].activity_id, "msg-1:3");

    let asked = &written[1];
    assert_eq!(asked.kind, ActivityKind::UserInputRequested);
    assert_eq!(asked.activity_id, "msg-1:3:user-input");
    // The joined row happened at the block the call is, not after it.
    assert_eq!(asked.ordinal, written[0].ordinal);
    assert_eq!(asked.payload["requestId"], "tu-1");
    // Only the call names the call: `(task_id, tool_use_id)` is unique, so
    // a joined row that repeated it would reject the whole write.
    assert_eq!(written[0].tool_use_id.as_deref(), Some("tu-1"));
    assert!(asked.tool_use_id.is_none());
    let question = &asked.payload["questions"][0];
    // The id *is* the question text: that is the key the CLI looks an
    // answer up by, so a synthetic one answers nothing.
    assert_eq!(question["id"], "Which store?");
    assert_eq!(question["header"], "Storage");
    assert_eq!(question["multiSelect"], true);
    assert_eq!(
        question["options"][0]["description"],
        "The one already deployed."
    );
    // The client's parser drops an option with no description, and the API
    // shape leaves it optional, so the label stands in for one.
    assert_eq!(question["options"][1]["description"], "Redis");
}

/// A question with no header still has to parse, so one is filled in.
#[test]
fn a_question_with_no_header_is_numbered() {
    let written = rows(map_block(
        context(),
        &json!({
            "type": "tool_use",
            "id": "tu-1",
            "name": QUESTION_TOOL,
            "input": { "questions": [
                { "question": "First?", "options": [{ "label": "Yes" }] },
                { "question": "Second?", "options": [{ "label": "Yes" }] },
            ] }
        }),
    ));
    let questions = &written[1].payload["questions"];
    assert_eq!(questions[0]["header"], "Question 1");
    assert_eq!(questions[1]["header"], "Question 2");
}

/// Nothing to ask means no panel to derive. The call is still a call.
#[test]
fn a_question_that_asked_nothing_joins_no_row() {
    for input in [json!({}), json!({ "questions": [] })] {
        let written = rows(map_block(
            context(),
            &json!({
                "type": "tool_use", "id": "tu-1", "name": QUESTION_TOOL, "input": input
            }),
        ));
        assert_eq!(written.len(), 1, "only the call itself");
    }
}

/// A proposed plan parks the run on a call only an answer releases, and the
/// answer panel is the one surface that can send one — so the plan is
/// asked, not merely shown.
#[test]
fn a_proposed_plan_asks_whether_to_approve_it() {
    let written = rows(map_block(
        context(),
        &json!({
            "type": "tool_use",
            "id": "tu-1",
            "name": PLAN_TOOL,
            "input": { "plan": "1. Do the thing" }
        }),
    ));
    assert_eq!(written.len(), 2);
    let asked = &written[1];
    assert_eq!(asked.kind, ActivityKind::UserInputRequested);
    assert_eq!(asked.payload["requestId"], "tu-1");
    let options = &asked.payload["questions"][0]["options"];
    assert_eq!(options[0]["label"], PLAN_APPROVE);
    assert_eq!(options[1]["label"], PLAN_REJECT);
}

/// Both plan trackers carry a three-state status per step, and *in
/// progress* is the state a plan panel exists to show.
#[test]
fn a_plan_tracker_keeps_each_steps_own_state() {
    let claude = rows(map_block(
        context(),
        &json!({
            "type": "tool_use",
            "id": "tu-1",
            "name": TODO_TOOL,
            "input": { "todos": [
                { "content": "first", "status": "completed" },
                { "content": "second", "status": "in_progress" },
                { "content": "third", "status": "pending" },
            ] }
        }),
    ));
    let codex = rows(map_block(
        context(),
        &json!({
            "type": "tool_use",
            "id": "tu-1",
            "name": CODEX_TOOL_TODO_LIST,
            "input": { "items": [
                { "text": "first", "completed": true, "status": "completed" },
                { "text": "second", "completed": false, "status": "inProgress" },
                { "text": "third", "completed": false, "status": "pending" },
            ] }
        }),
    ));

    let expected = json!([
        { "step": "first", "status": "completed" },
        { "step": "second", "status": "inProgress" },
        { "step": "third", "status": "pending" },
    ]);
    for written in [claude, codex] {
        assert_eq!(written.len(), 2);
        assert_eq!(written[1].kind, ActivityKind::PlanUpdated);
        assert_eq!(written[1].activity_id, "msg-1:3:plan");
        assert_eq!(written[1].payload["plan"], expected);
        assert!(written[1].tool_use_id.is_none());
    }
}

/// An entry that states no status says only done or not done, and that is
/// all it is read as.
#[test]
fn a_step_with_no_status_falls_back_to_its_boolean() {
    assert_eq!(step_status(&json!({ "completed": true })), "completed");
    assert_eq!(step_status(&json!({ "completed": false })), "pending");
    assert_eq!(step_status(&json!({})), "pending");
}

/// An empty tracker is a panel with nothing in it.
#[test]
fn an_empty_plan_joins_no_row() {
    let written = rows(map_block(
        context(),
        &json!({
            "type": "tool_use", "id": "tu-1", "name": TODO_TOOL, "input": { "todos": [] }
        }),
    ));
    assert_eq!(written.len(), 1);
}

/// `(task_id, tool_use_id)` is unique, and one Message's rows write in one
/// transaction — so naming a call twice would persist none of the Message,
/// taking the prose and calls down with the panel.
#[test]
fn one_message_names_each_call_at_most_once() {
    let write = map_content(
        context(),
        &json!([
            { "type": "text", "text": "on it" },
            { "type": "tool_use", "id": "tu-1", "name": TODO_TOOL, "input": { "todos": [
                { "content": "first", "status": "pending" },
            ] } },
            { "type": "tool_use", "id": "tu-2", "name": QUESTION_TOOL, "input": { "questions": [
                { "question": "Which store?", "options": [{ "label": "Postgres" }] },
            ] } },
            { "type": "tool_use", "id": "tu-3", "name": PLAN_TOOL, "input": { "plan": "1. Go" } },
            { "type": "tool_use", "id": "tu-4", "name": "Bash" },
        ]),
    );

    let named: Vec<&str> = write
        .activities
        .iter()
        .filter_map(|activity| activity.tool_use_id.as_deref())
        .collect();
    assert_eq!(named, ["tu-1", "tu-2", "tu-3", "tu-4"]);
    // The panels are still derived, and still joined by `requestId`.
    assert_eq!(write.activities.len(), 7);
}

/// Every other call is one row, as it always was.
#[test]
fn an_ordinary_call_joins_nothing() {
    let written = rows(map_block(
        context(),
        &json!({ "type": "tool_use", "id": "tu-1", "name": "Bash" }),
    ));
    assert_eq!(written.len(), 1);
}

/// `requestId` joins both rows; the `tool_use_id` column stays empty, same
/// as a joined row's, since the answer settles the call via the outcome
/// beside it.
#[test]
fn an_answer_is_stored_against_the_call_it_answers() {
    let resolved = user_input_resolved(
        "task-1",
        "msg-9",
        "tu-1",
        &json!({ "Which store?": "Postgres" }),
    );
    assert_eq!(resolved.kind, ActivityKind::UserInputResolved);
    assert_eq!(resolved.activity_id, "msg-9:0:user-input-resolved");
    assert!(resolved.tool_use_id.is_none());
    assert_eq!(resolved.payload["requestId"], "tu-1");
    assert_eq!(resolved.payload["answers"]["Which store?"], "Postgres");
}

/// The meter shows a count with no percentage rather than a percentage of a
/// guess, so a reading with no maximum carries none.
#[test]
fn a_context_window_reading_carries_a_maximum_only_when_one_was_reported() {
    let known = context_window_updated("evt-1", "task-1", 1_000, Some(200_000));
    assert_eq!(known.kind, ActivityKind::ContextWindowUpdated);
    assert_eq!(known.activity_id, "evt-1");
    assert_eq!(known.payload["usedTokens"], 1_000);
    assert_eq!(known.payload["maxTokens"], 200_000);
    assert!(known.message_uuid.is_none());

    let unknown = context_window_updated("evt-2", "task-1", 1_000, None);
    assert!(unknown.payload.get("maxTokens").is_none());
}

/// The set is closed in code: a kind that round-trips through the column is
/// one this build knows, and one it does not is a compile error rather than
/// a row nothing can read.
#[test]
fn every_kind_round_trips_through_the_column() {
    use std::str::FromStr;
    for kind in ActivityKind::ALL {
        assert_eq!(
            ActivityKind::from_str(kind.as_str()),
            Ok(*kind),
            "{} round-trips",
            kind.as_str()
        );
    }
}

fn sandbox_payload(lifecycle_event: Option<&str>) -> SandboxEventPayload {
    SandboxEventPayload {
        lifecycle_event: lifecycle_event.map(str::to_string),
        ..SandboxEventPayload::default()
    }
}

#[test]
fn a_sandbox_status_is_identified_by_its_event() {
    let activity = sandbox_activity(
        "evt-1",
        "task-1",
        "ready",
        false,
        &sandbox_payload(Some("pod_ready")),
    );
    assert_eq!(activity.activity_id, "evt-1");
    assert_eq!(activity.kind, ActivityKind::SandboxStatus);
    assert_eq!(activity.summary, "Ready");
    assert!(activity.message_uuid.is_none());
    assert!(!activity.is_error);
}

/// A stall the run recovers from is the third severity: an amber warning,
/// not a status and not a fatal error.
#[test]
fn a_sandbox_stall_is_a_warning() {
    let activity = sandbox_activity(
        "evt-slow",
        "task-1",
        "initializing",
        false,
        &sandbox_payload(Some("startup_slow")),
    );
    assert_eq!(activity.kind, ActivityKind::SandboxWarning);
    assert_eq!(activity.summary, "Slow startup");
    assert_eq!(activity.status, ActivityStatus::Completed);
    assert!(!activity.is_error, "a warning is not an error on the row");
}

#[test]
fn a_sandbox_error_is_labelled_and_flagged_from_its_lifecycle_event() {
    let mut payload = sandbox_payload(Some("container_oom_killed"));
    payload.message = "Out of memory (OOMKilled)".to_string();
    payload.exit_code = Some(137);
    payload.terminated_reason = Some("OOMKilled".to_string());
    payload.node_name = Some("ip-10-0-0-1".to_string());
    let activity = sandbox_activity("evt-2", "task-1", "error", true, &payload);
    assert_eq!(activity.kind, ActivityKind::SandboxError);
    assert_eq!(activity.summary, "Out of memory");
    assert_eq!(activity.status, ActivityStatus::Failed);
    assert!(activity.is_error);
    // Message first, then one line per present field in `buildChips` order.
    assert_eq!(
        activity.payload["detail"],
        "Out of memory (OOMKilled)\nnode ip-10-0-0-1\nexit 137\nreason OOMKilled"
    );
}

#[test]
fn a_resize_and_resource_pressure_read_as_status_and_warning() {
    assert_eq!(
        lifecycle_descriptor("sandbox_resized"),
        Some(("Resized", Severity::Status))
    );
    assert_eq!(
        lifecycle_descriptor("resource_pressure"),
        Some(("Resource pressure", Severity::Warning))
    );
    let mut resized = sandbox_payload(Some("sandbox_resized"));
    resized.message = "memory 8Gi → 16Gi (in place)".to_string();
    let activity = sandbox_activity("evt-r", "task-1", "ready", false, &resized);
    assert_eq!(activity.summary, "Resized");
    assert_eq!(activity.kind, ActivityKind::SandboxStatus);
    assert_eq!(activity.payload["detail"], "memory 8Gi → 16Gi (in place)");

    let mut evicted = sandbox_payload(Some("pod_evicted"));
    evicted.disruption_reason = Some("Evicted".to_string());
    evicted.resource_cause = Some("workspace_volume".to_string());
    let activity = sandbox_activity("evt-e", "task-1", "initializing", false, &evicted);
    assert_eq!(activity.kind, ActivityKind::SandboxWarning);
    assert_eq!(
        activity.payload["detail"],
        "cause Evicted\nresource workspace volume"
    );
}

/// A `pod_scheduled` reading composes its node and its pending duration
/// into the detail, the compact duration format and all.
#[test]
fn a_scheduled_reading_composes_node_and_pending_into_its_detail() {
    let mut payload = sandbox_payload(Some("pod_scheduled"));
    payload.message = "Scheduled onto a node".to_string();
    payload.node_name = Some("i-0040f860ad3bd3487".to_string());
    payload.pending_seconds = Some(37);
    let activity = sandbox_activity("evt-s", "task-1", "initializing", false, &payload);
    assert_eq!(activity.summary, "Scheduled");
    assert_eq!(activity.kind, ActivityKind::SandboxStatus);
    assert_eq!(
        activity.payload["detail"],
        "Scheduled onto a node\nnode i-0040f860ad3bd3487\npending 37s"
    );
}

/// `lifecycle_descriptor` names one event of each severity; the coarse
/// fallback and the unknown-slug fallback both take the event's error-ness.
#[test]
fn the_lifecycle_vocabulary_and_its_fallbacks() {
    assert_eq!(
        lifecycle_descriptor("pod_ready"),
        Some(("Ready", Severity::Status))
    );
    assert_eq!(
        lifecycle_descriptor("startup_slow"),
        Some(("Slow startup", Severity::Warning))
    );
    assert_eq!(
        lifecycle_descriptor("container_oom_killed"),
        Some(("Out of memory", Severity::Error))
    );
    assert_eq!(lifecycle_descriptor("brand_new_slug"), None);

    // No `lifecycleEvent` and no message: labelled from the coarse status,
    // severity from the sub-type's error-ness.
    let coarse = sandbox_activity("e", "task-1", "initializing", false, &sandbox_payload(None));
    assert_eq!(coarse.summary, "Initializing");
    assert_eq!(coarse.kind, ActivityKind::SandboxStatus);
    let coarse_error = sandbox_activity("e", "task-1", "error", true, &sandbox_payload(None));
    assert_eq!(coarse_error.summary, "Error");
    assert_eq!(coarse_error.kind, ActivityKind::SandboxError);

    // An unknown slug renders as itself, spaced, at the sub-type's severity.
    let unknown = sandbox_activity(
        "e",
        "task-1",
        "initializing",
        false,
        &sandbox_payload(Some("brand_new_slug")),
    );
    assert_eq!(unknown.summary, "brand new slug");
    assert_eq!(unknown.kind, ActivityKind::SandboxStatus);
}

/// The Sandbox's init publishes its steps under one sub-type, told apart
/// only by message. Labelling by sub-type collapsed them into one
/// `Initializing` after another, dropping the rest.
#[test]
fn each_init_step_is_its_own_row_labelled_by_what_it_says() {
    let step = |message: &str| {
        let mut payload = sandbox_payload(None);
        payload.message = message.to_string();
        sandbox_activity("evt", "task-1", "initializing", false, &payload)
    };

    let cloned = step("Cloned repository moatless (main)");
    assert_eq!(cloned.summary, "Cloned repository moatless (main)");
    assert_eq!(cloned.kind, ActivityKind::SandboxStatus);
    // The label is the message, so the detail does not say it twice.
    assert!(cloned.payload.get("detail").is_none());

    let steps = [
        "Fetched credentials from backend",
        "Configured git authentication",
        "Cloned repository moatless (main)",
        "Workspace setup complete",
    ];
    let summaries: Vec<String> = steps.iter().map(|m| step(m).summary).collect();
    assert_eq!(
        summaries, steps,
        "no two steps share a label to collapse on"
    );
}

/// A message that only repeats what the vocabulary already named is still a
/// detail line — the two differ, and the fields ride under it as before.
#[test]
fn a_named_event_keeps_its_message_as_detail() {
    let mut payload = sandbox_payload(Some("pod_scheduled"));
    payload.message = "Scheduled onto a node".to_string();
    let activity = sandbox_activity("evt", "task-1", "initializing", false, &payload);
    assert_eq!(activity.summary, "Scheduled");
    assert_eq!(activity.payload["detail"], "Scheduled onto a node");
}

#[test]
fn compact_durations_read_the_way_the_frontend_writes_them() {
    assert_eq!(format_duration_seconds(37), "37s");
    assert_eq!(format_duration_seconds(364), "6m 4s");
    assert_eq!(format_duration_seconds(120), "2m");
    assert_eq!(format_duration_seconds(4_800), "1h 20m");
    assert_eq!(format_duration_seconds(3_600), "1h");
    assert_eq!(format_duration_seconds(-5), "0s");
}

#[test]
fn item_type_claims_only_the_two_shapes_with_a_renderer() {
    assert_eq!(item_type("Bash"), "command_execution");
    assert_eq!(item_type("BashOutput"), "command_execution");
    assert_eq!(item_type("Edit"), "file_change");
    assert_eq!(item_type("Write"), "file_change");
    assert_eq!(item_type("NotebookEdit"), "file_change");
    assert_eq!(item_type("Grep"), "dynamic_tool_call");
    assert_eq!(item_type("mcp__linear__search"), "dynamic_tool_call");
}

#[test]
fn result_text_reads_a_string_or_the_first_text_part() {
    assert_eq!(result_text(&json!("plain")), Some("plain"));
    assert_eq!(
        result_text(&json!([
            { "type": "image" },
            { "type": "text", "text": "structured" }
        ])),
        Some("structured")
    );
    assert_eq!(result_text(&json!({ "shape": "unknown" })), None);
}

#[test]
fn kind_and_status_round_trip_through_their_columns() {
    for kind in [
        ActivityKind::ToolCall,
        ActivityKind::Thinking,
        ActivityKind::SandboxStatus,
        ActivityKind::SandboxError,
    ] {
        assert_eq!(kind.as_str().parse::<ActivityKind>(), Ok(kind));
    }
    assert!("run_outcome".parse::<ActivityKind>().is_err());
}

#[test]
fn an_empty_write_is_one_nothing_needs_a_transaction_for() {
    assert!(ConversationWrite::default().is_empty());
    let write = map_content(context(), &json!([{ "type": "image" }]));
    assert!(write.is_empty());
}

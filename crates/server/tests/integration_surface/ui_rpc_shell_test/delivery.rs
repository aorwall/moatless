//! Delivery: a watching client sees a turn change.
//!
//! The snapshot is a listing read at a position; everything that happens after
//! it reaches the client as stream events off the change feed. These tests
//! drive the real writers — the turn-number allocator and the gRPC ingress —
//! rather than inserting change records by hand, because a record written by a
//! test helper proves only that the helper works. What is asserted is what a
//! client watching the feed is handed.

use super::feed::{delivered, ingress, one_row, recorded_after, start_turn, watcher, watching};
use super::harness::{defaults, head, reads, viewer};
use super::seeding::{seed_live_project, seed_task, unfollow};
use moatless_t3code::ShellFeed;
use moatless_t3code::ShellOmissions;
use moatless_t3code::shell_snapshot;
use moatless_t3code::shell_subscription;
use moatless_types::access_control::ScopeContext;
use serde_json::Value;
use sqlx::PgPool;

#[sqlx::test]
async fn starting_a_turn_moves_the_row_in_a_watching_client(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_task(&pool, "t-live", "user-1", Some("ws-live")).await;

    let viewer = viewer("user-1");
    let mut feed = watching(&pool, &viewer).await;

    assert!(delivered(&pool, &mut feed, &viewer).await.is_empty());

    start_turn(&pool, "t-live", "run-1").await;

    let event = one_row(&pool, &mut feed, &viewer).await;
    assert_eq!(event["thread"]["id"], "t-live");
    assert_eq!(event["thread"]["projectId"], "ws-live");
    assert_eq!(
        event["thread"]["status"], "running",
        "a turn that just started is running"
    );
}

#[sqlx::test]
async fn every_way_a_turn_ends_moves_the_row(pool: PgPool) {
    seed_live_project(&pool).await;

    // Five Moatless endings onto T3's four states. `stopped` is a person
    // cutting a turn short, which T3 calls `interrupted`; Moatless's own
    // `interrupted` is the Sandbox going away mid-turn, which is still going to
    // carry on, so T3 keeps hearing `running`.
    let endings: &[(&str, &str, &str, &str)] = &[
        ("t-completed", "taskTurn", "completed", "completed"),
        ("t-agent-completed", "agent", "completed", "completed"),
        ("t-error", "agent", "error", "failed"),
        ("t-stopped", "agent", "stopped", "interrupted"),
        ("t-interrupted", "taskTurn", "turn_interrupted", "running"),
    ];

    let viewer = viewer("user-1");
    for (task_id, event_type, sub_type, expected) in endings {
        seed_task(&pool, task_id, "user-1", Some("ws-live")).await;
        let turn = start_turn(&pool, task_id, "run-1").await;

        // Watch from *after* the start, so the only change the feed can carry
        // is the ending itself.
        let mut feed = watching(&pool, &viewer).await;
        ingress(&pool, task_id, turn, event_type, sub_type).await;

        let event = one_row(&pool, &mut feed, &viewer).await;
        assert_eq!(
            event["thread"]["id"], *task_id,
            "{event_type}.{sub_type} delivered someone else's row"
        );
        assert_eq!(
            event["thread"]["status"], *expected,
            "{event_type}.{sub_type} should reach the client as `{expected}`"
        );
    }
}

#[sqlx::test]
async fn a_burst_on_one_conversation_delivers_one_row(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_task(&pool, "t-live", "user-1", Some("ws-live")).await;
    start_turn(&pool, "t-live", "run-1").await;

    let viewer = viewer("user-1");
    let mut feed = watching(&pool, &viewer).await;
    let watched_from = reads(&pool).listing_head().await.unwrap().position;

    // Four state moves on one conversation between two polls: a new run's turn
    // is allocated, the pod goes away, the run resumes, the turn completes.
    let turn = start_turn(&pool, "t-live", "run-2").await;
    ingress(&pool, "t-live", turn, "taskTurn", "turn_interrupted").await;
    ingress(&pool, "t-live", turn, "taskTurn", "active").await;
    ingress(&pool, "t-live", turn, "agent", "completed").await;

    // The premise: four changes really were recorded. Without this the
    // coalescing assertion below would also pass against a writer that recorded
    // one change in four, which is a different bug and not this one's fix.
    assert_eq!(recorded_after(&pool, watched_from).await, 4);

    let event = one_row(&pool, &mut feed, &viewer).await;
    assert_eq!(event["thread"]["id"], "t-live");

    // The row is re-read whole at the burst's last position, so it carries the
    // end state and not the state of whichever change was collapsed last.
    assert_eq!(event["thread"]["status"], "completed");
    assert_eq!(
        event["sequence"],
        watched_from + 4,
        "the delivered row stands in for every change up to the burst's last"
    );
}

#[sqlx::test]
async fn a_change_reaches_only_the_clients_whose_listing_holds_it(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_task(&pool, "t-mine", "user-1", Some("ws-live")).await;
    // Not readable: someone else's private conversation.
    seed_task(&pool, "t-theirs", "user-2", Some("ws-live")).await;
    // Readable but not followed — the listing's other filter, and the one a
    // re-read keyed only on access would let through.
    seed_task(&pool, "t-unfollowed", "user-1", Some("ws-live")).await;
    unfollow(&pool, "user-1", "t-unfollowed").await;

    let viewer = viewer("user-1");
    let mut feed = watching(&pool, &viewer).await;
    let watched_from = reads(&pool).listing_head().await.unwrap().position;

    start_turn(&pool, "t-theirs", "run-1").await;
    start_turn(&pool, "t-unfollowed", "run-1").await;
    start_turn(&pool, "t-mine", "run-1").await;

    // All three turns recorded a change — the feed is filtering, not empty.
    assert_eq!(recorded_after(&pool, watched_from).await, 3);

    let event = one_row(&pool, &mut feed, &viewer).await;
    assert_eq!(
        event["thread"]["id"], "t-mine",
        "only what is in this viewer's own listing is delivered"
    );

    // And the cursor moved past the change that was not theirs, rather than
    // stalling on it.
    assert!(delivered(&pool, &mut feed, &viewer).await.is_empty());
}

#[sqlx::test]
async fn a_caught_up_watcher_is_told_nothing(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_task(&pool, "t-live", "user-1", Some("ws-live")).await;

    let viewer = viewer("user-1");
    let mut feed = watching(&pool, &viewer).await;
    let turn = start_turn(&pool, "t-live", "run-1").await;
    one_row(&pool, &mut feed, &viewer).await;

    // Re-delivering the same event changes no row, so nothing is recorded and
    // nothing is sent: the dispatcher re-applies every event the ingress
    // already committed, and a client that saw one row per re-application would
    // see the sidebar move for work that had already finished.
    ingress(&pool, "t-live", turn, "agent", "completed").await;
    one_row(&pool, &mut feed, &viewer).await;
    ingress(&pool, "t-live", turn, "agent", "completed").await;

    assert!(delivered(&pool, &mut feed, &viewer).await.is_empty());
}

/// A poll that fails after reading its change records still delivers them on
/// the next poll: the cursor advances only once the conversation read succeeds.
#[sqlx::test]
async fn a_poll_that_fails_after_reading_its_changes_delivers_them_on_the_next_one(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_task(&pool, "t-live", "user-1", Some("ws-live")).await;
    let viewer = viewer("user-1");
    let (mut feed, mut held) = watcher(&pool, &viewer).await;
    let turn = start_turn(&pool, "t-live", "run-1").await;
    one_row(&pool, &mut feed, &viewer).await;

    // The conversation re-read fails.
    let watched_from = head(&pool).await.position;
    ingress(&pool, "t-live", turn, "agent", "completed").await;
    assert_eq!(
        recorded_after(&pool, watched_from).await,
        1,
        "the premise failed: nothing was recorded for the failed poll to lose"
    );
    let refused = feed
        .poll(&reads(&pool).refusing_the_row_read(), &defaults(), &viewer)
        .await;
    assert!(
        refused.is_err(),
        "the premise failed: the read did not fail"
    );

    let row = one_row(&pool, &mut feed, &viewer).await;
    assert_eq!(row["thread"]["id"], "t-live");
    assert_eq!(
        row["thread"]["status"], "completed",
        "the turn ending was recorded, read, and then dropped by the poll that \
         failed after moving past it"
    );
    held.apply(&row);
}

#[sqlx::test]
async fn each_delivery_carries_a_position_past_the_one_before_it(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_task(&pool, "t-live", "user-1", Some("ws-live")).await;

    let viewer = viewer("user-1");
    let snapshot = shell_snapshot(
        &reads(&pool),
        &defaults(),
        &viewer,
        ShellOmissions::default(),
    )
    .await
    .unwrap();
    let mut feed = ShellFeed::resuming_from(snapshot.identity.clone(), snapshot.sequence)
        .holding(snapshot.thread_ids(), snapshot.project_ids());

    let turn = start_turn(&pool, "t-live", "run-1").await;
    let started = one_row(&pool, &mut feed, &viewer).await;
    ingress(&pool, "t-live", turn, "agent", "completed").await;
    let finished = one_row(&pool, &mut feed, &viewer).await;

    // The client discards anything at or below the position it holds, so a
    // delivery that did not advance past the snapshot's would be dropped in
    // silence and the row would never move.
    let started = started["sequence"].as_i64().unwrap();
    let finished = finished["sequence"].as_i64().unwrap();
    assert!(
        started > snapshot.sequence,
        "the start was delivered at {started}, at or below the snapshot's {}",
        snapshot.sequence
    );
    assert!(finished > started);
    assert_eq!(
        finished,
        reads(&pool).listing_head().await.unwrap().position,
        "the last delivery sits at the position the deployment has reached"
    );
}

/// `t-settled-00` to `t-settled-{count - 1}`, the last settled longest ago; a
/// trimmed shell keeps the first 25.
async fn seed_settled(pool: &PgPool, count: i32) {
    for n in 0..count {
        let task = format!("t-settled-{n:02}");
        seed_task(pool, &task, "user-1", Some("ws-live")).await;
        sqlx::query(
            "UPDATE task_follows SET settled_override = 'settled',
                    settled_at = now() - make_interval(days => $2)
             WHERE task_id = $1",
        )
        .bind(&task)
        .bind(n)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// A client that left older settled threads for later may hold one it paged
/// in, so the feed still moves such a row, and takes it back.
#[sqlx::test]
async fn a_thread_a_trimmed_shell_left_out_still_moves_and_is_taken_back(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_settled(&pool, 26).await;
    let viewer = viewer("user-1");
    let omit = ShellOmissions {
        older_settled: true,
    };
    let snapshot = shell_snapshot(&reads(&pool), &defaults(), &viewer, omit)
        .await
        .unwrap();
    let listed = snapshot.thread_ids();
    assert_eq!(listed.len(), 25);
    assert!(!listed.contains(&"t-settled-25".to_string()));
    let mut feed = ShellFeed::resuming_from(snapshot.identity.clone(), snapshot.sequence)
        .holding(snapshot.held_ids(), snapshot.project_ids())
        .omitting(omit);

    start_turn(&pool, "t-settled-25", "run-1").await;
    let moved = one_row(&pool, &mut feed, &viewer).await;
    assert_eq!(moved["thread"]["id"], "t-settled-25");

    unfollow(&pool, "user-1", "t-settled-25").await;
    let items = delivered(&pool, &mut feed, &viewer).await;
    assert_eq!(items.len(), 1, "{items:#?}");
    assert_eq!(items[0]["kind"], "thread.removed");
    assert_eq!(items[0]["threadId"], "t-settled-25");
}

const TRIMMED: ShellOmissions = ShellOmissions {
    older_settled: true,
};

async fn relate(pool: &PgPool, from: &str, to: &str, relation: &str) {
    sqlx::query(
        "INSERT INTO task_relations (id, from_task_id, to_task_id, relation_type, context)
         VALUES ($1, $1, $2, $3, '{}')",
    )
    .bind(from)
    .bind(to)
    .bind(relation)
    .execute(pool)
    .await
    .unwrap();
}

/// A feed for a client that just received the trimmed listing.
async fn watching_trimmed(pool: &PgPool, viewer: &ScopeContext) -> ShellFeed {
    let head = head(pool).await;
    shell_subscription(
        &reads(pool),
        &defaults(),
        viewer,
        &head.identity,
        None,
        TRIMMED,
    )
    .await
    .unwrap()
    .feed
}

/// `items` are one row each for `child` and then its `parent`.
fn assert_rows(items: &[Value], child: &str, parent: &str) {
    let rows: Vec<_> = items
        .iter()
        .map(|item| (&item["kind"], &item["thread"]["id"]))
        .collect();
    let updated = Value::from("thread.updated");
    assert_eq!(
        rows,
        [
            (&updated, &Value::from(child)),
            (&updated, &Value::from(parent))
        ]
    );
}

/// A child, spawned or forked, brings the parent the trimmed shell left out as
/// a row of its own each time it moves, without a fresh listing.
#[sqlx::test]
async fn a_child_that_moves_again_brings_its_left_out_parent(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_settled(&pool, 27).await;
    seed_task(&pool, "t-fork", "user-1", Some("ws-live")).await;
    relate(&pool, "t-settled-25", "t-settled-26", "created_by").await;
    relate(&pool, "t-fork", "t-settled-26", "forked_from").await;
    let viewer = viewer("user-1");

    for child in ["t-settled-25", "t-fork"] {
        let mut feed = watching_trimmed(&pool, &viewer).await;
        let turn = start_turn(&pool, child, "run-1").await;
        let items = delivered(&pool, &mut feed, &viewer).await;
        assert_rows(&items, child, "t-settled-26");

        ingress(&pool, child, turn, "agent", "completed").await;
        let items = delivered(&pool, &mut feed, &viewer).await;
        assert_rows(&items, child, "t-settled-26");
    }
}

/// The child moved while the client was away, so by now it keeps its parent
/// listed, but the client's own copy was cut before that.
#[sqlx::test]
async fn a_resumed_client_gets_the_parent_of_a_child_that_moved_meanwhile(pool: PgPool) {
    seed_live_project(&pool).await;
    seed_settled(&pool, 27).await;
    relate(&pool, "t-settled-25", "t-settled-26", "created_by").await;
    let viewer = viewer("user-1");
    let held = head(&pool).await;

    start_turn(&pool, "t-settled-25", "run-1").await;
    let resumed = shell_subscription(
        &reads(&pool),
        &defaults(),
        &viewer,
        &held.identity,
        Some(held.position),
        TRIMMED,
    )
    .await
    .unwrap();

    assert_rows(&resumed.values, "t-settled-25", "t-settled-26");
}

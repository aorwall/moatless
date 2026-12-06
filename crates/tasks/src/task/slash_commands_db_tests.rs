//! PostgreSQL tests for the reported slash commands.

use moatless_types::agent::Harness;
use sqlx::PgPool;

use super::{ReportedSlashCommand, SlashCommandReports};
use crate::task::test_support::seed_bare_task;

fn command(name: &str) -> ReportedSlashCommand {
    ReportedSlashCommand {
        name: name.to_string(),
        description: format!("{name} it"),
        argument_hint: String::new(),
    }
}

#[sqlx::test]
async fn a_task_lists_its_own_report_and_a_draft_the_newest_of_its_user(pool: PgPool) {
    seed_bare_task(&pool, "task-a", "open").await;
    seed_bare_task(&pool, "task-b", "open").await;
    let reports = SlashCommandReports::new(pool.clone());
    reports
        .record("task-a", Harness::ClaudeCode, &[command("old")])
        .await
        .expect("record a");
    reports
        .record("task-b", Harness::ClaudeCode, &[command("new")])
        .await
        .expect("record b");

    let own = reports
        .for_workspace("ws_repo-x", Some("task-a"), "user-1")
        .await
        .expect("read");
    assert_eq!(own, vec![(Harness::ClaudeCode, vec![command("old")])]);

    let draft = reports
        .for_workspace("ws_repo-x", None, "user-1")
        .await
        .expect("read");
    assert_eq!(draft, vec![(Harness::ClaudeCode, vec![command("new")])]);

    let stranger = reports
        .for_workspace("ws_repo-x", None, "user-2")
        .await
        .expect("read");
    assert!(stranger.is_empty(), "{stranger:?}");
}

#[sqlx::test]
async fn a_later_report_replaces_the_earlier_one(pool: PgPool) {
    seed_bare_task(&pool, "task-a", "open").await;
    let reports = SlashCommandReports::new(pool.clone());
    for name in ["first", "second"] {
        reports
            .record("task-a", Harness::ClaudeCode, &[command(name)])
            .await
            .expect("record");
    }

    let listed = reports
        .for_workspace("ws_repo-x", Some("task-a"), "user-1")
        .await
        .expect("read");
    assert_eq!(listed, vec![(Harness::ClaudeCode, vec![command("second")])]);
}

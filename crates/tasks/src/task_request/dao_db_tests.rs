//! PostgreSQL tests for a task request's rows, from request to a held answer.

use sqlx::PgPool;

use super::*;
use crate::task::test_support::{make_task_row, seed_task};
use moatless_types::activity::{AnswerReleaseOutcome, TaskRequestOutcome};
use moatless_workspaces::test_support::make_repository_row;

async fn seed(pool: &PgPool) {
    let repo = make_repository_row("repo-1", "user-1");
    moatless_workspaces::compose::seed_repository(pool, &repo)
        .await
        .expect("seed repo");
    for task_id in ["req-1", "prod-1"] {
        seed_task(pool, &make_task_row(task_id, "user-1"))
            .await
            .expect("seed task");
    }
}

async fn requested(pool: &PgPool) -> RequestRow {
    let request_id = Uuid::new_v4();
    let asked = TaskRequested {
        request_id: request_id.to_string(),
        workspace: "prod-logs".to_string(),
        message: "Why did checkout fail?".to_string(),
        reason: String::new(),
        requested_by: "bot".to_string(),
    };
    create(pool, request_id, "req-1", &asked).await.unwrap();
    find(pool, request_id).await.unwrap().unwrap()
}

fn approved(row: &RequestRow) -> TaskRequestAnswered {
    TaskRequestAnswered {
        request_id: row.request_id.to_string(),
        outcome: TaskRequestOutcome::Approved,
        answered_by: "approver".to_string(),
        answered_by_login: "ada".to_string(),
        task_id: Some("prod-1".to_string()),
    }
}

fn held(row: &RequestRow, turn_number: i32) -> AnswerHeld {
    AnswerHeld {
        answer_id: Uuid::new_v4().to_string(),
        request_id: row.request_id.to_string(),
        requester_task_id: "req-1".to_string(),
        turn_number,
    }
}

#[sqlx::test]
async fn one_approver_claims_a_request_and_its_approval_opens_the_link(pool: PgPool) {
    seed(&pool).await;
    let row = requested(&pool).await;
    assert_eq!(row.status, "pending");

    assert!(claim(&pool, row.request_id).await.unwrap());
    assert!(
        !claim(&pool, row.request_id).await.unwrap(),
        "a second approver loses"
    );
    assert!(
        record_answer(&pool, &row, Answering::Claimed, &approved(&row), 8)
            .await
            .unwrap()
    );
    assert!(
        !record_answer(&pool, &row, Answering::Claimed, &approved(&row), 8)
            .await
            .unwrap(),
        "an approval is recorded once"
    );

    let open = open_for_target(&pool, "prod-1").await.unwrap().unwrap();
    assert_eq!(open.request_id, row.request_id);
    assert_eq!(open.answered_by.as_deref(), Some("approver"));
    assert!(open.open_target(Utc::now()).is_some());
}

#[sqlx::test]
async fn an_unclaimed_request_can_be_claimed_again(pool: PgPool) {
    seed(&pool).await;
    let row = requested(&pool).await;
    assert!(claim(&pool, row.request_id).await.unwrap());
    unclaim(&pool, row.request_id).await.unwrap();
    assert!(claim(&pool, row.request_id).await.unwrap());
}

#[sqlx::test]
async fn a_stale_claim_can_be_claimed_or_declined_again(pool: PgPool) {
    seed(&pool).await;
    let row = requested(&pool).await;
    assert!(claim(&pool, row.request_id).await.unwrap());
    let declined = TaskRequestAnswered {
        outcome: TaskRequestOutcome::Declined,
        task_id: None,
        ..approved(&row)
    };
    assert!(
        !record_answer(&pool, &row, Answering::Unanswered, &declined, 8)
            .await
            .unwrap(),
        "a live claim holds off a decline"
    );

    sqlx::query("UPDATE task_requests SET claimed_at = now() - interval '6 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        claim(&pool, row.request_id).await.unwrap(),
        "a stale claim is taken over"
    );
    sqlx::query("UPDATE task_requests SET claimed_at = now() - interval '6 minutes'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        record_answer(&pool, &row, Answering::Unanswered, &declined, 8)
            .await
            .unwrap()
    );
}

#[sqlx::test]
async fn a_turn_is_held_once_and_decided_once(pool: PgPool) {
    seed(&pool).await;
    let row = requested(&pool).await;
    claim(&pool, row.request_id).await.unwrap();
    record_answer(&pool, &row, Answering::Claimed, &approved(&row), 8)
        .await
        .unwrap();

    let first = held(&row, 1);
    assert!(
        hold(&pool, &first, "prod-1", "The p99 was 4s")
            .await
            .unwrap()
    );
    assert!(
        !hold(&pool, &held(&row, 1), "prod-1", "again")
            .await
            .unwrap(),
        "a redelivered completion holds nothing more"
    );

    let stored = find_held(&pool, Uuid::parse_str(&first.answer_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.text, "The p99 was 4s");
    let decided = AnswerReleased {
        answer_id: first.answer_id.clone(),
        outcome: AnswerReleaseOutcome::Withheld,
        decided_by: "approver".to_string(),
        decided_by_login: "ada".to_string(),
        link_ended: true,
    };
    assert!(decide(&pool, &stored, &decided).await.unwrap());
    assert!(!decide(&pool, &stored, &decided).await.unwrap());
    assert!(
        open_for_target(&pool, "prod-1").await.unwrap().is_none(),
        "withholding and ending closes the link"
    );
}

#[sqlx::test]
async fn a_closed_requester_ends_the_link(pool: PgPool) {
    seed(&pool).await;
    assert!(!is_closed_or_settled(&pool, "req-1").await.unwrap());
    sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 'req-1'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(is_closed_or_settled(&pool, "req-1").await.unwrap());
}

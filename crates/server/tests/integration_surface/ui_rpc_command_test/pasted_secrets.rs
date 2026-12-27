//! Saving a pasted key as a task secret: who may, what a taken name does, and
//! that a joined Task, whose sandbox could not use it, is refused.

use super::*;
use moatless_tasks::secret_request::error::SecretRequestError;
use moatless_tasks::secret_request::service::{Answer, NewSecretRequest, PastedSecret};
use moatless_types::secret::{SecretLifetime, SecretScope};

fn pasted(key: &str, value: &str, replace: bool) -> PastedSecret {
    PastedSecret {
        key: key.to_string(),
        value: value.to_string(),
        lifetime: SecretLifetime::Turn,
        replace,
    }
}

async fn save(
    pool: &PgPool,
    user_id: &str,
    task_id: &str,
    pasted: PastedSecret,
) -> Result<(), SecretRequestError> {
    test_app_state(pool.clone())
        .secret_requests
        .save_pasted(&viewer(user_id), task_id, pasted)
        .await
}

/// The key and value of the one secret `task_id` holds, as a use reads them.
async fn held(pool: &PgPool, task_id: &str, key: &str) -> Vec<(String, String)> {
    moatless_backend::compose::compose(pool.clone(), &common::test_config(), None)
        .task_secrets
        .take(task_id, USER_1, &[key.to_string()], Some(1))
        .await
        .expect("the secret is on the task")
}

#[sqlx::test]
async fn a_pasted_key_is_replaced_only_when_the_person_asks(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-paste", USER_1).await;

    save(&pool, USER_1, "t-paste", pasted("API_KEY", "first", false))
        .await
        .expect("saved");
    let taken = save(&pool, USER_1, "t-paste", pasted("API_KEY", "second", false)).await;
    assert!(
        matches!(taken, Err(SecretRequestError::KeyTaken(_))),
        "{taken:?}"
    );
    assert_eq!(
        held(&pool, "t-paste", "API_KEY").await,
        [("API_KEY".to_string(), "first".to_string())]
    );

    save(&pool, USER_1, "t-paste", pasted("API_KEY", "second", true))
        .await
        .expect("replaced");
    assert_eq!(
        held(&pool, "t-paste", "API_KEY").await,
        [("API_KEY".to_string(), "second".to_string())]
    );
    let inbox: i64 = sqlx::query_scalar("SELECT count(*) FROM task_inbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(inbox, 0, "saving sends the agent nothing");
}

#[sqlx::test]
async fn only_someone_who_can_change_the_task_saves_a_pasted_key(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-private", USER_1).await;
    sqlx::query("UPDATE tasks SET visibility = 'private' WHERE task_id = 't-private'")
        .execute(&pool)
        .await
        .unwrap();
    seed_public_task(&pool, "t-public", USER_1).await;

    for task_id in ["t-private", "t-unsent"] {
        let refused = save(&pool, USER_2, task_id, pasted("API_KEY", "v", false)).await;
        assert!(
            matches!(refused, Err(SecretRequestError::TaskNotFound(_))),
            "{task_id}: {refused:?}"
        );
    }
    save(&pool, USER_2, "t-public", pasted("API_KEY", "v", false))
        .await
        .expect("anyone may change a public task");
    assert_eq!(held(&pool, "t-public", "API_KEY").await.len(), 1);
}

#[sqlx::test]
async fn a_name_or_a_task_that_could_never_use_the_key_is_refused(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-founder", USER_1).await;
    seed_task(&pool, "t-joined", USER_1).await;
    sqlx::query(
        "INSERT INTO sandboxes (sandbox_id, workspace_id, owner_user_id, agent_profile)
         VALUES ('t-founder', $1, $2, 'claude-code') ON CONFLICT (sandbox_id) DO NOTHING",
    )
    .bind(WS)
    .bind(USER_1)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE tasks SET sandbox_id = 't-founder' WHERE task_id = 't-joined'")
        .execute(&pool)
        .await
        .unwrap();

    for (task_id, key, value) in [
        ("t-founder", "api_key", "made-up-value"),
        // A client that sent the value as the name must not see it echoed.
        ("t-founder", "made-up-value", "made-up-value"),
        ("t-founder", "GITHUB_TOKEN", "made-up-value"),
        ("t-founder", "DATABASE_URL", "made-up-value"),
        ("t-founder", "MY_PAT", "ghp_made-up-value"),
        ("t-founder", "API_KEY", "  "),
        ("t-joined", "API_KEY", "made-up-value"),
    ] {
        let refused = save(&pool, USER_1, task_id, pasted(key, value, false)).await;
        let Err(SecretRequestError::BadRequest(message)) = refused else {
            panic!("{task_id} {key}: {refused:?}");
        };
        assert!(!message.contains("made-up-value"), "{message}");
    }

    for (key, value, says) in [
        (
            "DATABASE_URL",
            "made-up-value",
            "a name Moatless sets itself",
        ),
        ("GITHUB_TOKEN", "made-up-value", "a platform credential"),
        ("MY_KEY", "sk-ant-made-up", "no task secret can hold one"),
    ] {
        let refused = save(&pool, USER_1, "t-founder", pasted(key, value, false)).await;
        let Err(SecretRequestError::BadRequest(message)) = refused else {
            panic!("{key}: {refused:?}");
        };
        assert!(message.contains(says), "{message}");
    }
}

async fn secrets_on(pool: &PgPool, task_id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM secrets WHERE task_id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn close(pool: &PgPool, task_id: &str) {
    let closed = moatless_backend::compose::compose(pool.clone(), &common::test_config(), None)
        .tasks
        .update_status_if_not_closed(task_id, TaskStatus::Closed, &viewer(USER_1))
        .await
        .unwrap();
    assert!(closed);
}

#[sqlx::test]
async fn a_closed_task_takes_no_secret(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-closed", USER_1).await;
    let requests = test_app_state(pool.clone()).secret_requests;
    requests
        .request(
            &viewer(USER_1),
            "t-closed",
            NewSecretRequest {
                key: "API_KEY".to_string(),
                scope: SecretScope::Task,
                kind: None,
                lifetime: None,
                label: None,
                reason: String::new(),
            },
        )
        .await
        .expect("asked");
    let activity_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT activity_id FROM conversation_activities \
          WHERE task_id = 't-closed' AND kind = 'secret_requested'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    close(&pool, "t-closed").await;

    let saved = save(&pool, USER_1, "t-closed", pasted("OTHER_KEY", "v", false)).await;
    assert!(
        matches!(saved, Err(SecretRequestError::TaskClosed)),
        "{saved:?}"
    );
    for save_to_user in [false, true] {
        let answered = requests
            .answer(
                &viewer(USER_1),
                "alice",
                "t-closed",
                activity_id,
                Answer::Save {
                    value: "v".to_string(),
                    save_to_user,
                    lifetime: None,
                },
            )
            .await;
        assert!(
            matches!(answered, Err(SecretRequestError::TaskClosed)),
            "{answered:?}"
        );
    }
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM secrets")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

/// The save's first read still sees the Task open, so only the lock it takes
/// before writing notices the close.
#[sqlx::test]
async fn a_close_that_commits_first_refuses_the_save(pool: PgPool) {
    seed_project(&pool, USER_1).await;
    seed_task(&pool, "t-closing", USER_1).await;
    for replace in [false, true] {
        sqlx::query("UPDATE tasks SET status = 'open' WHERE task_id = 't-closing'")
            .execute(&pool)
            .await
            .unwrap();
        let mut closing = pool.begin().await.unwrap();
        sqlx::query("UPDATE tasks SET status = 'closed' WHERE task_id = 't-closing'")
            .execute(&mut *closing)
            .await
            .unwrap();
        let saving = {
            let pool = pool.clone();
            tokio::spawn(async move {
                save(&pool, USER_1, "t-closing", pasted("API_KEY", "v", replace)).await
            })
        };
        while !saving.is_finished() {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                  WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            tokio::task::yield_now().await;
        }
        closing.commit().await.unwrap();

        let saved = saving.await.unwrap();
        assert!(
            matches!(saved, Err(SecretRequestError::TaskClosed)),
            "replace {replace}: {saved:?}"
        );
        assert_eq!(secrets_on(&pool, "t-closing").await, 0);
    }
}

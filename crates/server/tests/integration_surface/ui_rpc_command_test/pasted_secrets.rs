//! Saving a pasted key as a task secret: who may, what a taken name does, and
//! that a joined Task, whose sandbox could not use it, is refused.

use super::*;
use moatless_tasks::secret_request::error::SecretRequestError;
use moatless_tasks::secret_request::service::PastedSecret;
use moatless_types::secret::SecretLifetime;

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

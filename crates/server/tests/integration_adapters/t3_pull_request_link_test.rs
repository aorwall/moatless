//! `thread.pull-request.link` reads the pull request as the caller before it
//! binds, over the GitHub stub of its parent module.

use super::*;

/// `user-b` holds no GitHub token for `acme/private`, and the stub answers no
/// read of its pull request.
#[sqlx::test]
async fn a_t3_link_to_an_unread_pull_request_writes_no_binding(pool: PgPool) {
    use moatless_t3code::ports::{ThreadCommandSink, ThreadPullRequestRef};

    let user_b = "user-b";
    let task_b = "task-b-private";
    compose::seed_repository(&pool, &make_repository_row("repo-1", user_b))
        .await
        .expect("seed repository");
    task_fixtures::seed_task(&pool, &make_task_row(task_b, user_b))
        .await
        .expect("seed task");
    let (base_url, _github_requests) = request_counting_github_stub().await;
    let state = stubbed_replica(&pool, &base_url);

    moatless_backend::t3code::backend::AppStateCommands(state.clone())
        .link_pull_request(
            &moatless_types::access_control::ScopeContext::user(user_b),
            ThreadPullRequestRef {
                task_id: task_b.into(),
                host: "github.com".into(),
                repository: "acme/private".into(),
                number: 7,
            },
        )
        .await
        .expect_err("the link refuses a pull request its caller cannot read");

    let followers: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM task_bindings
           WHERE task_id = $1 AND active AND watching
             AND adapter_kind = 'github' AND subject_kind = 'pull_request'
             AND subject_key = 'github:github.com/acme/private#7'
             AND metadata->>'bind_reason' = 'follower'"#,
    )
    .bind(task_b)
    .fetch_one(&pool)
    .await
    .expect("count follower bindings");
    assert_eq!(followers, 0);

    let comment = serde_json::json!({
        "action": "created",
        "repository": {
            "full_name": "acme/private",
            "owner": { "login": OWNER },
        },
        "sender": { "login": "octocat" },
        "issue": {
            "number": 7,
            "pull_request": { "url": "https://api.github.com/repos/acme/private/pulls/7" },
        },
        "comment": {
            "id": 9700,
            "body": "secret review",
            "user": { "login": "octocat" },
            "html_url": "https://github.com/acme/private/pull/7#issuecomment-1",
        },
    });
    assert_eq!(
        deliver(&state, "issue_comment", "delivery-unread-link", &comment).await,
        StatusCode::OK
    );
    let pool_for_check = pool.clone();
    run_worker_until(&state, Duration::from_secs(30), async || {
        matches!(
            status_of(&pool_for_check, GITHUB_PR_MESSAGE, "delivery-unread-link").await,
            Some((ref status, _)) if status == "succeeded" || status == "failed"
        )
    })
    .await;

    let received: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM task_inbox WHERE task_id = $1 AND text LIKE '%secret review%'",
    )
    .bind(task_b)
    .fetch_one(&pool)
    .await
    .expect("count inbox messages");
    assert_eq!(
        received, 0,
        "the comment reached the Task of a user who cannot read the pull request"
    );
}

/// The read a T3 link makes first passes for a caller GitHub answers.
#[sqlx::test]
async fn a_t3_link_to_a_readable_pull_request_binds_the_task(pool: PgPool) {
    use moatless_t3code::ports::{ThreadCommandSink, ThreadPullRequestRef};

    let task_id = "task-readable";
    compose::seed_repository(&pool, &make_repository_row("repo-1", TASK_USER))
        .await
        .expect("seed repository");
    task_fixtures::seed_task(&pool, &make_task_row(task_id, TASK_USER))
        .await
        .expect("seed task");
    common::seed_github_token(&pool, TASK_USER).await;
    let (base_url, github_requests) = request_counting_github_stub().await;
    let state = stubbed_replica(&pool, &base_url);

    moatless_backend::t3code::backend::AppStateCommands(state.clone())
        .link_pull_request(
            &moatless_types::access_control::ScopeContext::user(TASK_USER),
            ThreadPullRequestRef {
                task_id: task_id.into(),
                host: "github.com".into(),
                repository: REPO_FULL_NAME.into(),
                number: 42,
            },
        )
        .await
        .expect("the link binds a pull request its caller reads");

    assert!(
        github_requests
            .lock()
            .await
            .iter()
            .any(|request| request.method == "GET" && request.uri == "/repos/acme/widgets/pulls/42"),
        "the link read the pull request first"
    );
    let followers: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM task_bindings
           WHERE task_id = $1 AND active AND watching
             AND subject_key = $2 AND metadata->>'bind_reason' = 'follower'"#,
    )
    .bind(task_id)
    .bind(SUBJECT_KEY)
    .fetch_one(&pool)
    .await
    .expect("count follower bindings");
    assert_eq!(followers, 1);
}

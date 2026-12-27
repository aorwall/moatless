use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};

use super::*;

type Responder = fn(&Value) -> Value;

/// A GraphQL endpoint answering each request's variables with `respond`, and
/// the variables every request carried.
async fn graphql_stub(respond: Responder) -> (GithubPrApi, Arc<Mutex<Vec<Value>>>) {
    async fn handle(
        State((respond, seen)): State<(Responder, Arc<Mutex<Vec<Value>>>)>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let variables = body["variables"].clone();
        let data = respond(&variables);
        seen.lock().unwrap().push(variables);
        Json(json!({ "data": data }))
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/graphql", post(handle))
        .with_state((respond, seen.clone()));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client =
        super::super::api::http_client(moatless_core::config::HttpConfig::default().github);
    (
        GithubPrApi::new(client, "ghp_test", format!("http://{address}")),
        seen,
    )
}

fn actor(login: &str) -> Value {
    json!({ "__typename": "User", "login": login, "avatarUrl": null, "name": null })
}

fn comment(id: &str, at: &str) -> Value {
    json!({ "id": id, "body": id, "createdAt": at, "lastEditedAt": null, "url": null, "author": actor("alice") })
}

fn page(has_next: bool, cursor: &str) -> Value {
    json!({ "hasNextPage": has_next, "endCursor": cursor })
}

fn two_page_activity(variables: &Value) -> Value {
    let pr = if variables["head"] == json!(true) {
        json!({
            "author": actor("alice"),
            "reviewRequests": { "nodes": [
                { "requestedReviewer": { "__typename": "Team", "combinedSlug": "acme/core", "name": "Core", "avatarUrl": null } },
                { "requestedReviewer": { "__typename": "User", "login": "bob", "name": "Bob", "avatarUrl": null } },
            ] },
            "latestReviews": { "nodes": [{ "author": actor("bob") }, { "author": actor("carol") }] },
            "commits": { "nodes": [{ "commit": {
                "oid": "abc", "messageHeadline": "Add widgets", "committedDate": "2026-10-01T08:00:00Z",
                "additions": 3, "deletions": 1,
                "authors": { "nodes": [{ "name": "Alice", "avatarUrl": null, "user": { "login": "alice" } }, { "name": "Dan", "avatarUrl": null, "user": null }] }
            } }] },
            "comments": { "totalCount": 2, "pageInfo": page(true, "c1"), "nodes": [comment("ic-2", "2026-10-01T12:00:00Z")] },
            "reviews": { "pageInfo": page(false, "r1"), "nodes": [
                { "id": "rv-empty", "body": "", "state": "COMMENTED", "submittedAt": "2026-10-01T10:00:00Z", "lastEditedAt": null, "url": null, "author": actor("bob") },
                { "id": "rv-ok", "body": "", "state": "APPROVED", "submittedAt": "2026-10-01T11:00:00Z", "lastEditedAt": null, "url": null, "author": actor("carol") },
                { "id": "rv-pending", "body": "draft", "state": "PENDING", "submittedAt": null, "lastEditedAt": null, "url": null, "author": actor("bob") },
            ] },
            "reviewThreads": { "pageInfo": page(false, "t1"), "nodes": [{
                "id": "th-1", "isResolved": false, "isOutdated": false, "path": "src/lib.rs", "line": 4, "diffSide": "LEFT",
                "comments": { "totalCount": 3, "pageInfo": page(true, "tc1"), "nodes": [comment("rc-1", "2026-10-01T09:00:00Z")] }
            }] }
        })
    } else {
        json!({
            "comments": { "totalCount": 2, "pageInfo": page(false, "c2"), "nodes": [comment("ic-1", "2026-10-01T07:00:00Z")] }
        })
    };
    json!({ "repository": { "pullRequest": pr } })
}

#[tokio::test]
async fn activity_pages_only_the_connections_with_more_to_give() {
    let (api, seen) = graphql_stub(two_page_activity).await;
    let activity = read_activity(&api, "acme", "app", 7).await.unwrap();

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1]["head"], json!(false));
    assert_eq!(seen[1]["commentsAfter"], json!("c1"));
    assert_eq!(seen[1]["withReviews"], json!(false));
    assert_eq!(seen[1]["withThreads"], json!(false));

    let ids: Vec<&str> = activity
        .remarks
        .iter()
        .map(|remark| remark.id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["ic-1", "rc-1", "rv-ok", "ic-2"],
        "oldest first, empty and pending reviews dropped"
    );
    assert_eq!(
        activity.remarks[1].kind,
        PullRequestRemarkKind::ReviewComment
    );
    assert_eq!(activity.remarks[1].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(
        activity.remarks[2].review_state.as_deref(),
        Some("APPROVED")
    );
    // The thread holds two comments beyond its first page.
    assert_eq!(activity.remark_count, 6);
    assert!(activity.remarks_truncated);
    assert!(!activity.review_threads_truncated);

    let thread = &activity.review_threads[0];
    assert_eq!(thread.side, DiffSide::Left);
    assert_eq!(thread.comment_count, 3);
    assert_eq!(thread.next_comments_cursor.as_deref(), Some("tc1"));

    let reviewers: Vec<&str> = activity
        .reviewers
        .iter()
        .map(|actor| actor.login.as_str())
        .collect();
    assert_eq!(reviewers, ["acme/core", "bob", "carol"]);
    let authors: Vec<&str> = activity.commits[0]
        .authors
        .iter()
        .map(|actor| actor.login.as_str())
        .collect();
    assert_eq!(authors, ["alice", "Dan"]);
    assert_eq!(activity.author.unwrap().login, "alice");
}

fn thread_on_another_pull_request(_: &Value) -> Value {
    json!({ "node": {
        "pullRequest": { "number": 8, "repository": { "nameWithOwner": "acme/app" } },
        "comments": { "pageInfo": page(false, "x"), "nodes": [comment("rc-9", "2026-10-01T09:00:00Z")] }
    } })
}

#[tokio::test]
async fn a_thread_of_another_pull_request_is_refused() {
    let (api, _) = graphql_stub(thread_on_another_pull_request).await;
    let error = read_thread_comments(&api, "acme", "app", 7, "th-9", Some("tc1"))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("not on acme/app#7"), "{error}");
}

fn status(_: &Value) -> Value {
    json!({ "repository": { "pullRequest": {
        "labels": { "nodes": [{ "name": "bug", "color": "d73a4a" }] },
        "reviewRequests": { "nodes": [{ "requestedReviewer": { "__typename": "Bot", "login": "copilot", "avatarUrl": null } }] },
        "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": { "nodes": [
            { "__typename": "CheckRun", "name": "test", "status": "IN_PROGRESS", "conclusion": null, "detailsUrl": "https://ci/1", "title": null },
            { "__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "TIMED_OUT", "detailsUrl": null, "title": "Lint" },
            { "__typename": "StatusContext", "context": "deploy", "state": "SUCCESS", "targetUrl": "https://deploy", "description": "Deployed" },
        ] } } } }] }
    } } })
}

#[tokio::test]
async fn status_reads_labels_reviewers_and_checks() {
    let (api, _) = graphql_stub(status).await;
    let status = read_status(&api, "acme", "app", 7).await.unwrap();
    assert_eq!(status.labels[0].color.as_deref(), Some("d73a4a"));
    assert!(status.requested_reviewers[0].is_bot);
    let checks: Vec<(&str, PullRequestCheckStatus)> = status
        .checks
        .iter()
        .map(|check| (check.name.as_str(), check.status))
        .collect();
    assert_eq!(
        checks,
        [
            ("test", PullRequestCheckStatus::Pending),
            ("lint", PullRequestCheckStatus::Failure),
            ("deploy", PullRequestCheckStatus::Success),
        ]
    );
    assert_eq!(status.checks[2].description.as_deref(), Some("Deployed"));
}

/// As GitHub answered for elastic/kibana#312466 while it was queued.
fn queued_status(_: &Value) -> Value {
    json!({ "repository": { "pullRequest": {
        "isInMergeQueue": true,
        "mergeQueueEntry": { "state": "MERGEABLE", "position": 2 },
        "autoMergeRequest": null,
        "mergeStateStatus": "UNKNOWN",
        "mergeQueueRemovals": { "nodes": [] }
    } } })
}

/// As GitHub answered for rust-lang/cargo#17964 once the queue had merged it.
fn dequeued_status(_: &Value) -> Value {
    json!({ "repository": { "pullRequest": {
        "isInMergeQueue": false,
        "mergeQueueEntry": null,
        "mergeQueueRemovals": { "nodes": [{
            "id": "RFMQE_lADOAQnScc8AAAABqx1LFM8AAAAJWuVUyw",
            "createdAt": "2026-12-21T22:10:35Z",
            "reason": "merged"
        }] }
    } } })
}

#[tokio::test]
async fn status_reads_the_place_in_the_merge_queue() {
    let (api, _) = graphql_stub(queued_status).await;
    let status = read_status(&api, "acme", "app", 7).await.unwrap();
    assert_eq!(
        status.merge_queue,
        Some(MergeQueueEntry {
            state: MergeQueueState::Mergeable,
            position: 2,
        })
    );
    assert_eq!(status.merge_queue_removal, None);
}

#[tokio::test]
async fn status_reads_the_last_removal_from_the_merge_queue() {
    let (api, _) = graphql_stub(dequeued_status).await;
    let status = read_status(&api, "acme", "app", 7).await.unwrap();
    assert_eq!(status.merge_queue, None);
    assert_eq!(
        status.merge_queue_removal,
        Some(MergeQueueRemoval {
            id: "RFMQE_lADOAQnScc8AAAABqx1LFM8AAAAJWuVUyw".into(),
            removed_at: "2026-12-21T22:10:35Z".into(),
            reason: Some("merged".into()),
        })
    );
}

#[test]
fn each_merge_queue_state_has_t3s_name() {
    let state = |name: &str| {
        serde_json::from_value::<RawMergeQueue>(json!({
            "isInMergeQueue": true,
            "mergeQueueEntry": { "state": name, "position": 1 },
        }))
        .unwrap()
        .entry()
        .map(|entry| entry.state.as_str())
    };
    assert_eq!(state("QUEUED"), Some("queued"));
    assert_eq!(state("AWAITING_CHECKS"), Some("awaiting-checks"));
    assert_eq!(state("MERGEABLE"), Some("mergeable"));
    assert_eq!(state("UNMERGEABLE"), Some("unmergeable"));
    assert_eq!(state("LOCKED"), Some("locked"));
    assert_eq!(state("SOMETHING_NEW"), None);
}

fn hidden(mut remark: Value) -> Value {
    remark["isMinimized"] = json!(true);
    remark
}

fn review(id: &str, login: &str) -> Value {
    json!({ "id": id, "body": id, "state": "APPROVED", "submittedAt": "2026-10-01T10:00:00Z", "lastEditedAt": null, "url": null, "author": actor(login) })
}

fn thread(id: &str, total: u64, more: bool, comments: Vec<Value>) -> Value {
    json!({
        "id": id, "isResolved": false, "isOutdated": false, "path": "src/lib.rs", "line": 4, "diffSide": "RIGHT",
        "comments": { "totalCount": total, "pageInfo": page(more, "tc1"), "nodes": comments }
    })
}

/// As GitHub answers it: a hidden comment is still counted, and hiding a
/// thread's first comment leaves its replies unmarked.
fn partly_hidden_activity(_: &Value) -> Value {
    let at = "2026-10-01T09:00:00Z";
    json!({ "repository": { "pullRequest": {
        "author": actor("alice"),
        "latestReviews": { "nodes": [
            { "author": actor("spammer"), "isMinimized": true },
            { "author": actor("carol"), "isMinimized": false },
        ] },
        "comments": { "totalCount": 2, "pageInfo": page(false, "c1"), "nodes": [comment("ic-shown", at), hidden(comment("ic-hidden", at))] },
        "reviews": { "pageInfo": page(false, "r1"), "nodes": [review("rv-shown", "carol"), hidden(review("rv-hidden", "spammer"))] },
        "reviewThreads": { "pageInfo": page(false, "t1"), "nodes": [
            thread("th-replied", 2, false, vec![hidden(comment("rc-parent", at)), comment("rc-reply", at)]),
            thread("th-gone", 1, false, vec![hidden(comment("rc-only", at))]),
        ] }
    } } })
}

#[tokio::test]
async fn hidden_remarks_are_left_out_and_not_counted_as_unread() {
    let (api, _) = graphql_stub(partly_hidden_activity).await;
    let activity = read_activity(&api, "acme", "app", 7).await.unwrap();

    let ids: Vec<&str> = activity
        .remarks
        .iter()
        .map(|remark| remark.id.as_str())
        .collect();
    assert_eq!(ids, ["ic-shown", "rc-reply", "rv-shown"]);
    assert_eq!(activity.remark_count, 3);
    assert!(!activity.remarks_truncated);

    let threads: Vec<(&str, u64)> = activity
        .review_threads
        .iter()
        .map(|thread| (thread.id.as_str(), thread.comment_count))
        .collect();
    assert_eq!(
        threads,
        [("th-replied", 1)],
        "a thread left empty is dropped"
    );

    let reviewers: Vec<&str> = activity
        .reviewers
        .iter()
        .map(|actor| actor.login.as_str())
        .collect();
    assert_eq!(reviewers, ["carol"]);
}

/// Two threads whose first page is all hidden: one goes on with a visible
/// comment two pages later, the other with nothing.
fn hidden_first_pages(variables: &Value) -> Value {
    let at = "2026-10-01T09:00:00Z";
    let thread_page = |more, cursor, nodes: Vec<Value>| {
        json!({ "node": {
            "pullRequest": { "number": 7, "repository": { "nameWithOwner": "acme/app" } },
            "comments": { "pageInfo": page(more, cursor), "nodes": nodes }
        } })
    };
    match (variables["threadId"].as_str(), variables["cursor"].as_str()) {
        (Some("th-late"), Some("tc1")) => {
            thread_page(true, "tc2", vec![hidden(comment("rc-2", at))])
        }
        (Some("th-late"), Some("tc2")) => thread_page(true, "tc3", vec![comment("rc-3", at)]),
        (Some("th-gone"), Some("tc1")) => {
            thread_page(false, "tc2", vec![hidden(comment("rc-6", at))])
        }
        (None, None) => json!({ "repository": { "pullRequest": {
            "reviewThreads": { "pageInfo": page(false, "t1"), "nodes": [
                thread("th-late", 4, true, vec![hidden(comment("rc-1", at))]),
                thread("th-gone", 2, true, vec![hidden(comment("rc-5", at))]),
            ] }
        } } }),
        asked => panic!("unexpected read of {asked:?}"),
    }
}

#[tokio::test]
async fn a_thread_is_read_on_until_a_comment_that_is_not_hidden() {
    let (api, _) = graphql_stub(hidden_first_pages).await;
    let activity = read_activity(&api, "acme", "app", 7).await.unwrap();

    assert_eq!(activity.review_threads.len(), 1);
    let thread = &activity.review_threads[0];
    assert_eq!(thread.id, "th-late");
    assert_eq!(thread.comments[0].id, "rc-3");
    assert_eq!(thread.comment_count, 2);
    assert_eq!(thread.next_comments_cursor.as_deref(), Some("tc3"));
    assert_eq!(activity.remark_count, 2, "one shown, one not yet read");
}

fn partly_hidden_thread(_: &Value) -> Value {
    let at = "2026-10-01T09:00:00Z";
    json!({ "node": {
        "pullRequest": { "number": 7, "repository": { "nameWithOwner": "acme/app" } },
        "comments": { "pageInfo": page(false, "x"), "nodes": [hidden(comment("rc-1", at)), comment("rc-2", at)] }
    } })
}

#[tokio::test]
async fn a_thread_page_says_how_many_hidden_comments_it_left_out() {
    let (api, _) = graphql_stub(partly_hidden_thread).await;
    let page = read_thread_comments(&api, "acme", "app", 7, "th-1", Some("tc1"))
        .await
        .unwrap();
    assert_eq!(page.comments.len(), 1);
    assert_eq!(page.comments[0].id, "rc-2");
    assert_eq!(page.hidden_count, 1);
}

/// The stubs above answer whatever is asked, so only this notices a query
/// that stopped asking.
#[test]
fn every_remark_is_read_with_whether_it_is_hidden() {
    assert_eq!(ACTIVITY_QUERY.matches("isMinimized").count(), 4);
    assert_eq!(THREAD_COMMENTS_QUERY.matches("isMinimized").count(), 1);
}

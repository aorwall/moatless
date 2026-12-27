use moatless_types::pull_request_conversation::{
    DiffSide, MergeMethod, PullRequestAction, PullRequestWrite, ReviewPosition, ReviewVerdict,
};
use serde_json::json;

use super::{WriteInput, WriteMethod};

fn input(body: serde_json::Value) -> WriteInput {
    let mut value = json!({ "projectId": "ws-1", "repository": "acme/app", "number": 7 });
    value
        .as_object_mut()
        .unwrap()
        .extend(body.as_object().unwrap().clone());
    serde_json::from_value(value).expect("the input decodes")
}

#[test]
fn a_write_still_names_its_pull_request() {
    let input = input(json!({ "body": "hi" }));
    assert_eq!(
        input.reference.target(),
        Some(crate::pull_request_review::NamedPullRequest {
            project_id: "ws-1".to_string(),
            host: None,
            repository: "acme/app".to_string(),
            number: 7,
        })
    );
}

#[test]
fn a_review_anchors_each_comment_on_its_side() {
    let write = input(json!({
        "verdict": "approve",
        "body": "",
        "comments": [
            { "path": "a.rs", "position": { "kind": "deleted", "oldLine": 4 }, "body": "gone" },
            {
                "path": "b.rs",
                "position": { "kind": "context", "oldLine": 3, "newLine": 5, "side": "right" },
                "startPosition": { "kind": "added", "newLine": 2 },
                "body": "range",
            },
        ],
    }))
    .into_write(WriteMethod::SubmitReview)
    .unwrap();
    let PullRequestWrite::SubmitReview {
        verdict, comments, ..
    } = write
    else {
        panic!("expected a review");
    };
    assert_eq!(verdict, ReviewVerdict::Approve);
    assert_eq!(
        comments[0].position,
        ReviewPosition {
            line: 4,
            side: DiffSide::Left
        }
    );
    assert_eq!(
        comments[1].position,
        ReviewPosition {
            line: 5,
            side: DiffSide::Right
        }
    );
    assert_eq!(
        comments[1].start,
        Some(ReviewPosition {
            line: 2,
            side: DiffSide::Right
        })
    );
}

#[test]
fn an_action_carries_its_method() {
    let merge = input(json!({ "action": "merge", "mergeMethod": "squash" }))
        .into_write(WriteMethod::RunAction)
        .unwrap();
    assert_eq!(
        merge,
        PullRequestWrite::Action(PullRequestAction::Merge {
            method: MergeMethod::Squash,
            expected_head: None,
        })
    );
    let update = input(json!({ "action": "update-branch", "updateMethod": "rebase" }))
        .into_write(WriteMethod::RunAction)
        .unwrap();
    assert_eq!(
        update,
        PullRequestWrite::Action(PullRequestAction::UpdateBranch { rebase: true })
    );
}

#[test]
fn an_action_this_backend_does_not_serve_is_refused() {
    for action in ["revert", "approve-workflows"] {
        assert!(
            input(json!({ "action": action }))
                .into_write(WriteMethod::RunAction)
                .is_err()
        );
    }
    assert!(
        input(json!({ "action": "merge", "mergeMethod": "fast-forward" }))
            .into_write(WriteMethod::RunAction)
            .is_err()
    );
}

#[test]
fn a_team_reviewer_is_requested_by_its_slug() {
    let write = input(json!({
        "reviewers": [{ "id": "alice", "kind": "user" }, { "id": "acme/core", "kind": "team" }],
        "requested": true,
    }))
    .into_write(WriteMethod::RequestReviewers)
    .unwrap();
    assert_eq!(
        write,
        PullRequestWrite::RequestReviewers {
            users: vec!["alice".into()],
            teams: vec!["core".into()],
            requested: true,
        }
    );
}

#[test]
fn an_empty_comment_is_refused() {
    assert!(
        input(json!({ "body": "" }))
            .into_write(WriteMethod::Comment)
            .is_err()
    );
}

#[test]
fn a_merge_and_a_review_name_the_head_they_were_made_on() {
    let head = "0123abcdef";
    let action = |action: &str| {
        input(json!({ "action": action, "expectedHeadSha": head }))
            .into_write(WriteMethod::RunAction)
            .unwrap()
    };
    let method = MergeMethod::Merge;
    let expected_head = Some(head.to_string());
    assert_eq!(
        action("merge"),
        PullRequestWrite::Action(PullRequestAction::Merge {
            method,
            expected_head: expected_head.clone(),
        })
    );
    assert_eq!(
        action("enable-auto-merge"),
        PullRequestWrite::Action(PullRequestAction::EnableAutoMerge {
            method,
            expected_head: expected_head.clone(),
        })
    );
    let review = input(json!({ "verdict": "approve", "expectedHeadSha": head }))
        .into_write(WriteMethod::SubmitReview)
        .unwrap();
    assert_eq!(
        review,
        PullRequestWrite::SubmitReview {
            verdict: ReviewVerdict::Approve,
            body: String::new(),
            comments: Vec::new(),
            expected_head,
        }
    );
}

#[test]
fn a_head_that_is_no_commit_id_is_refused_rather_than_left_unpinned() {
    for head in ["", "abc", "main"] {
        assert!(
            input(json!({ "action": "merge", "expectedHeadSha": head }))
                .into_write(WriteMethod::RunAction)
                .is_err()
        );
    }
}

/// The merge went through, so an unreadable pull request afterwards is an
/// answer without a summary, which the client follows with a read of its own.
#[tokio::test]
async fn an_action_is_made_even_when_the_pull_request_cannot_be_read_after_it() {
    let mut host = crate::pull_request_list::tests::ProjectRepositories::new(|_| {
        Ok(vec!["acme/app".to_string()])
    });
    host.login = Some("alice");
    let answer = super::run_action(
        &crate::pull_request_review::ReviewPorts {
            conversations: &crate::dao::MockConversationDao::new(),
            workspaces: &crate::workspace_listing::MockWorkspaceListing::new(),
            bound: &crate::ports::MockBoundPullRequestSource::new(),
            host: &host,
        },
        &moatless_types::access_control::ScopeContext::user("user-1".to_string()),
        &crate::pull_request_review::PullRequestTarget {
            project_id: "ws-1",
            host: None,
            repository: "acme/app",
            number: 7,
        },
        PullRequestAction::Close,
    )
    .await
    .expect("the action was made");
    assert_eq!(answer, serde_json::Value::Null);
    assert_eq!(host.written.load(std::sync::atomic::Ordering::SeqCst), 1);
}

//! `pullRequests.invalidate`: Refresh on the pull request page.

use super::fixtures::*;
use super::*;
use crate::pull_request_list::tests::ProjectRepositories;

/// The pull requests whose reads `payload` expired. The viewer's `ws-1` places
/// `acme/app` alone.
async fn expired(payload: Value) -> Vec<String> {
    let host = Arc::new(ProjectRepositories::new(|_| {
        Ok(vec!["acme/app".to_string()])
    }));
    let mut state = state();
    state.pull_request_reviews = host.clone();
    let output = connection()
        .exchange(
            &request("1", "pullRequests.invalidate", payload),
            &state,
            &viewer(),
        )
        .await;
    assert_eq!(output.frames[0]["exit"]["_tag"], "Success", "{output:?}");
    host.expired.lock().unwrap().clone()
}

#[tokio::test]
async fn a_refresh_expires_the_pull_request_it_names() {
    let reference = json!({ "projectId": "ws-1", "repository": "acme/app", "number": 7 });
    assert_eq!(
        expired(json!({ "reference": reference })).await,
        ["acme/app#7"]
    );
    // Which files the viewer has ticked off is no read of the host's.
    let ticked = json!({ "reference": reference, "filesViewedOnly": true });
    assert!(expired(ticked).await.is_empty());
    assert!(expired(json!({})).await.is_empty());
}

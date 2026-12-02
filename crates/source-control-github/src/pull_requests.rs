use async_trait::async_trait;
use moatless_ports::source_control::{
    NewPullRequest, PostedComment, PullRequest, PullRequestEdit, PullRequests, SourceControlError,
};
use moatless_source_control::pulls::{WireComment, WirePullRequest, edit_body};
use moatless_source_control::rest::{Method, Rest, http_client};
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::SourceControlRepo;
use serde_json::json;

const JSON: &str = "application/vnd.github+json";

/// GitHub's REST pull requests.
pub struct GithubPullRequests {
    rest: Rest,
    api_base: String,
}

impl GithubPullRequests {
    /// Writes through `api_base`, which has no trailing slash.
    pub fn new(timeouts: HttpTimeouts, api_base: &str) -> Result<Self, reqwest::Error> {
        let client = http_client(timeouts, moatless_core::USER_AGENT, None)?;
        Ok(Self {
            rest: Rest::new(client, "GitHub", "Bearer"),
            api_base: api_base.to_string(),
        })
    }

    fn pulls(&self, repo: &SourceControlRepo) -> String {
        format!(
            "{}/repos/{}/{}/pulls",
            self.api_base,
            repo.owner(),
            repo.name()
        )
    }
}

/// A write answered 404: the repository or pull request is not one `token`
/// can see.
pub(crate) fn unseen(repo: &SourceControlRepo) -> SourceControlError {
    SourceControlError::RepositoryForbidden {
        host: repo.host().to_string(),
        owner: repo.owner().to_string(),
        repo: repo.name().to_string(),
    }
}

#[async_trait]
impl PullRequests for GithubPullRequests {
    async fn create(
        &self,
        repo: &SourceControlRepo,
        pull_request: &NewPullRequest,
        token: &str,
    ) -> Result<PullRequest, SourceControlError> {
        let created: Option<WirePullRequest> = self
            .rest
            .write_json(
                Method::POST,
                &self.pulls(repo),
                JSON,
                token,
                &json!({
                    "title": pull_request.title,
                    "body": pull_request.body,
                    "head": pull_request.head,
                    "base": pull_request.base,
                    "draft": pull_request.draft,
                }),
            )
            .await?;
        created.map(Into::into).ok_or_else(|| unseen(repo))
    }

    async fn get(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        token: Option<&str>,
    ) -> Result<Option<PullRequest>, SourceControlError> {
        let pr: Option<WirePullRequest> = self
            .rest
            .get_json(&format!("{}/{number}", self.pulls(repo)), JSON, token)
            .await?;
        Ok(pr.map(Into::into))
    }

    async fn list_by_head(
        &self,
        repo: &SourceControlRepo,
        head: &str,
        token: &str,
    ) -> Result<Vec<PullRequest>, SourceControlError> {
        let url = format!(
            "{}?state=open&per_page=100&head={}",
            self.pulls(repo),
            urlencoding::encode(&format!("{}:{head}", repo.owner()))
        );
        let pulls: Vec<WirePullRequest> = self
            .rest
            .get_json(&url, JSON, Some(token))
            .await?
            .ok_or_else(|| unseen(repo))?;
        let full_name = repo.to_string();
        let mut pulls: Vec<PullRequest> = pulls
            .into_iter()
            .filter(|pr| pr.heads(&full_name, head))
            .map(Into::into)
            .collect();
        pulls.sort_by_key(|pr| std::cmp::Reverse(pr.number));
        Ok(pulls)
    }

    async fn edit(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        edit: &PullRequestEdit,
        token: &str,
    ) -> Result<PullRequest, SourceControlError> {
        let edited: Option<WirePullRequest> = self
            .rest
            .write_json(
                Method::PATCH,
                &format!("{}/{number}", self.pulls(repo)),
                JSON,
                token,
                &edit_body(edit),
            )
            .await?;
        edited.map(Into::into).ok_or_else(|| unseen(repo))
    }

    async fn comment(
        &self,
        repo: &SourceControlRepo,
        number: u64,
        body: &str,
        token: &str,
    ) -> Result<PostedComment, SourceControlError> {
        let url = format!(
            "{}/repos/{}/{}/issues/{number}/comments",
            self.api_base,
            repo.owner(),
            repo.name()
        );
        let posted: Option<WireComment> = self
            .rest
            .write_json(Method::POST, &url, JSON, token, &json!({ "body": body }))
            .await?;
        posted.map(Into::into).ok_or_else(|| unseen(repo))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::extract::{Path, Query, State};
    use axum::http::HeaderMap;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use moatless_ports::source_control::PullRequestState;
    use serde_json::Value;

    use super::*;

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    fn pull(number: u64, head: &str, full_name: &str) -> Value {
        json!({
            "number": number, "title": "Add it", "body": "Why", "state": "open",
            "draft": false, "html_url": format!("https://github.com/{full_name}/pull/{number}"),
            "head": {"ref": head, "repo": {"full_name": full_name}},
            "base": {"ref": "main"}, "user": {"login": "octocat"},
        })
    }

    async fn stub() -> (GithubPullRequests, Seen) {
        let seen: Seen = Arc::default();
        async fn create(
            State(seen): State<Seen>,
            headers: HeaderMap,
            Json(body): Json<Value>,
        ) -> Json<Value> {
            let auth = headers["authorization"].to_str().unwrap().to_string();
            seen.lock().unwrap().push((auth, body));
            Json(pull(7, "feature", "acme/widgets"))
        }
        async fn list(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
            assert_eq!(query["head"], "acme:feature");
            assert_eq!(query["state"], "open");
            Json(json!([
                pull(3, "feature", "acme/widgets"),
                pull(4, "feature", "fork/widgets"),
                pull(9, "feature", "acme/widgets"),
            ]))
        }
        async fn one(Path((_, _, number)): Path<(String, String, u64)>) -> Json<Value> {
            let mut pr = pull(number, "feature", "acme/widgets");
            pr["state"] = json!("closed");
            pr["merged"] = json!(true);
            Json(pr)
        }
        async fn edit(State(seen): State<Seen>, Json(body): Json<Value>) -> Json<Value> {
            seen.lock().unwrap().push(("edit".into(), body));
            Json(pull(7, "feature", "acme/widgets"))
        }
        async fn comment(Json(body): Json<Value>) -> Json<Value> {
            assert_eq!(body["body"], "hello");
            Json(
                json!({"id": 55, "html_url": "https://github.com/acme/widgets/pull/7#issuecomment-55"}),
            )
        }
        let app = Router::new()
            .route("/repos/acme/widgets/pulls", post(create).get(list))
            .route("/repos/{owner}/{repo}/pulls/{number}", get(one).patch(edit))
            .route("/repos/acme/widgets/issues/7/comments", post(comment))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let timeouts = HttpTimeouts {
            connect: Duration::from_secs(5),
            total: Duration::from_secs(5),
        };
        (GithubPullRequests::new(timeouts, &base).unwrap(), seen)
    }

    fn repo() -> SourceControlRepo {
        SourceControlRepo::github("acme", "widgets")
    }

    #[tokio::test]
    async fn a_pull_request_is_opened_as_the_token() {
        let (prs, seen) = stub().await;
        let new = NewPullRequest {
            title: "Add it".into(),
            body: "Why".into(),
            head: "feature".into(),
            base: "main".into(),
            draft: true,
        };
        let created = prs.create(&repo(), &new, "tok").await.unwrap();
        assert_eq!(created.number, 7);
        assert_eq!(created.state, PullRequestState::Open);
        let (auth, body) = seen.lock().unwrap()[0].clone();
        assert_eq!(auth, "Bearer tok");
        assert_eq!(body["draft"], true);
        assert_eq!(body["head"], "feature");
    }

    #[tokio::test]
    async fn the_head_listing_keeps_this_repositorys_branch_newest_first() {
        let (prs, _) = stub().await;
        let found = prs.list_by_head(&repo(), "feature", "tok").await.unwrap();
        let numbers: Vec<u64> = found.iter().map(|pr| pr.number).collect();
        assert_eq!(numbers, [9, 3]);
    }

    #[tokio::test]
    async fn a_read_reports_merged_and_an_edit_sends_only_what_it_names() {
        let (prs, seen) = stub().await;
        let pr = prs.get(&repo(), 7, Some("tok")).await.unwrap().unwrap();
        assert_eq!(pr.state, PullRequestState::Merged);
        let edit = PullRequestEdit {
            title: Some("New".into()),
            ..PullRequestEdit::default()
        };
        prs.edit(&repo(), 7, &edit, "tok").await.unwrap();
        assert_eq!(seen.lock().unwrap()[0].1, json!({"title": "New"}));
        let comment = prs.comment(&repo(), 7, "hello", "tok").await.unwrap();
        assert_eq!(comment.id, 55);
    }
}

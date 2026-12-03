#![cfg(feature = "db-tests")]
#![expect(clippy::unwrap_used, reason = "tests fail by panicking")]
//! `moat pr create` in a Forgejo checkout: the pull request opens through the
//! driver's `pull_requests` facet and binds to the task under the host's
//! instance connection.

use crate::common;

use std::sync::Arc;

use async_trait::async_trait;
use moatless_api_schemas::pull_requests::CreatePullRequestRequest;
use moatless_backend::pull_requests::PullRequestService;
use moatless_ports::source_control::{
    BranchList, DirectoryEntry, DriverFactory, InlineComment, MockProviderCredentials,
    NewInlineComment, NewPullRequest, OrganizationListing, OrganizationRepository, PostedComment,
    PostedInlineComment, PullRequest, PullRequestEdit, PullRequestState, PullRequests,
    ReactionTarget, SourceControl, SourceControlDriver, SourceControlError, WatchFingerprint,
};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::ScopeContext;
use moatless_types::source_control::{Definition, SourceControlProviderKind, SourceControlRepo};
use moatless_workspace_types::repository::RepositoryRemote;
use moatless_workspaces::compose;
use sqlx::{PgPool, Row};

const HOST: &str = "git.example.com";

/// Serves the one host: the default branch is `main`, the pull request opens
/// as #7, and the token is the caller's own.
struct FakeForgejo(Definition);

#[async_trait]
impl DriverFactory for FakeForgejo {
    fn definition(&self) -> &Definition {
        &self.0
    }

    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
        let mut credentials = MockProviderCredentials::new();
        credentials.expect_token().returning(|actor, _| {
            assert_eq!(actor.user_id(), "user-1");
            assert_eq!(actor.workspace_id(), None, "no workspace pin");
            Ok("user-token".into())
        });
        Ok(SourceControlDriver {
            definition: self.0.clone(),
            host: host.to_string(),
            source_control: Arc::new(MainBranch),
            pull_requests: Some(Arc::new(OpensSeven)),
            pull_request_reviews: None,
            events: None,
            credentials: Arc::new(credentials),
        })
    }
}

struct OpensSeven;

#[async_trait]
impl PullRequests for OpensSeven {
    async fn create(
        &self,
        _: &SourceControlRepo,
        new: &NewPullRequest,
        token: &str,
    ) -> Result<PullRequest, SourceControlError> {
        assert_eq!(token, "user-token");
        assert_eq!(new.base, "main");
        assert!(new.body.contains("Moatless task:"), "{}", new.body);
        Ok(PullRequest {
            number: 7,
            title: new.title.clone(),
            body: Some(new.body.clone()),
            state: PullRequestState::Open,
            draft: false,
            html_url: format!("https://{HOST}/acme/api/pulls/7"),
            head_ref: new.head.clone(),
            base_ref: new.base.clone(),
            author: Some("ada".into()),
        })
    }
    async fn get(
        &self,
        _: &SourceControlRepo,
        _: u64,
        _: Option<&str>,
    ) -> Result<Option<PullRequest>, SourceControlError> {
        unreachable!("only create is called")
    }
    async fn list_by_head(
        &self,
        _: &SourceControlRepo,
        _: &str,
        _: &str,
    ) -> Result<Vec<PullRequest>, SourceControlError> {
        unreachable!("the create succeeds")
    }
    async fn edit(
        &self,
        _: &SourceControlRepo,
        _: u64,
        _: &PullRequestEdit,
        _: &str,
    ) -> Result<PullRequest, SourceControlError> {
        unreachable!("only create is called")
    }
    async fn comment(
        &self,
        _: &SourceControlRepo,
        _: u64,
        _: &str,
        _: &str,
    ) -> Result<PostedComment, SourceControlError> {
        unreachable!("only create is called")
    }
    async fn review_comment(
        &self,
        _: &SourceControlRepo,
        _: u64,
        _: &NewInlineComment,
        _: &str,
    ) -> Result<PostedInlineComment, SourceControlError> {
        unreachable!("only create is called")
    }
    async fn inline_comment(
        &self,
        _: &SourceControlRepo,
        _: u64,
        _: Option<u64>,
        _: u64,
        _: &str,
    ) -> Result<Option<InlineComment>, SourceControlError> {
        unreachable!("only create is called")
    }
    async fn react(
        &self,
        _: &SourceControlRepo,
        _: ReactionTarget,
        _: &str,
        _: &str,
    ) -> Result<(), SourceControlError> {
        unreachable!("only create is called")
    }
    async fn watch_fingerprint(
        &self,
        _: &SourceControlRepo,
        _: u64,
        _: &str,
    ) -> Result<Option<WatchFingerprint>, SourceControlError> {
        unreachable!("only create is called")
    }
}

struct MainBranch;

#[async_trait]
impl SourceControl for MainBranch {
    async fn default_branch(
        &self,
        _: &SourceControlRepo,
        token: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        assert_eq!(token, Some("user-token"));
        Ok(Some("main".into()))
    }
    async fn repository_readable(
        &self,
        _: &SourceControlRepo,
        _: Option<&str>,
    ) -> Result<bool, SourceControlError> {
        unreachable!()
    }
    async fn list_directory(
        &self,
        _: &SourceControlRepo,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SourceControlError> {
        unreachable!()
    }
    async fn symlink_target(
        &self,
        _: &SourceControlRepo,
        _: &str,
        _: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        unreachable!()
    }
    async fn read_file(
        &self,
        _: &SourceControlRepo,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<Option<String>, SourceControlError> {
        unreachable!()
    }
    async fn branch_head(
        &self,
        _: &SourceControlRepo,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<String, SourceControlError> {
        unreachable!()
    }
    async fn archive(
        &self,
        _: &SourceControlRepo,
        _: &str,
        _: Option<&str>,
        _: usize,
    ) -> Result<Option<Vec<u8>>, SourceControlError> {
        unreachable!()
    }
    async fn list_branches(
        &self,
        _: &SourceControlRepo,
        _: &str,
    ) -> Result<BranchList, SourceControlError> {
        unreachable!()
    }
    async fn check_access(&self, _: &SourceControlRepo, _: &str) -> Result<(), SourceControlError> {
        unreachable!()
    }
    async fn list_owner_repositories(
        &self,
        _: &str,
        _: &str,
    ) -> Result<OrganizationListing, SourceControlError> {
        unreachable!()
    }
    async fn owner_repository(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<Option<OrganizationRepository>, SourceControlError> {
        unreachable!()
    }
}

#[sqlx::test]
async fn a_forgejo_pull_request_opened_for_a_task_is_bound_to_it(pool: PgPool) {
    let mut repository = common::make_repository_row("repo-fj", "user-1");
    repository.provider = Some(SourceControlProviderKind::Forgejo);
    repository.remote = Some(RepositoryRemote {
        url: format!("https://{HOST}/acme/api.git"),
        host_repo: Some(SourceControlRepo::new(
            SourceControlProviderKind::Forgejo,
            HOST,
            "acme",
            "api",
        )),
    });
    compose::seed_repository(&pool, &repository).await.unwrap();
    let task = common::make_task_row("t-fj", "user-1");
    moatless_tasks::task::test_support::seed_task(&pool, &task)
        .await
        .unwrap();
    let mut state = common::test_app_state(pool.clone());
    state.source_control = Arc::new(SourceControlDrivers::new([Arc::new(FakeForgejo(
        moatless_source_control_forgejo::definition(),
    ))
        as Arc<dyn DriverFactory>]));

    let created = <PullRequestService as axum::extract::FromRef<_>>::from_ref(&state)
        .create(
            &ScopeContext::user("user-1"),
            "repo-fj",
            CreatePullRequestRequest {
                title: "Fix it".into(),
                body: Some("Body".into()),
                head: "fix".into(),
                base: None,
                draft: false,
                task_id: Some("t-fj".into()),
                close_task_on_close: false,
            },
        )
        .await
        .unwrap();

    assert_eq!(created.pull_request.number, 7);
    assert_eq!(created.pull_request.provider, "forgejo");
    let binding_id = created.binding_id.unwrap();
    let row = sqlx::query(
        "SELECT b.task_id, b.adapter_kind, b.subject_kind, b.subject_key, \
                b.destination_config ->> 'url' AS url, c.external_account_id \
         FROM task_bindings b JOIN adapter_connections c ON c.id = b.connection_id \
         WHERE b.id = $1",
    )
    .bind(&binding_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.get::<String, _>("task_id"), "t-fj");
    assert_eq!(row.get::<String, _>("adapter_kind"), "forgejo");
    assert_eq!(row.get::<String, _>("subject_kind"), "pull_request");
    assert_eq!(
        row.get::<String, _>("subject_key"),
        format!("forgejo:{HOST}/acme/api#7")
    );
    assert_eq!(
        row.get::<String, _>("url"),
        format!("https://{HOST}/acme/api/pulls/7")
    );
    assert_eq!(row.get::<String, _>("external_account_id"), HOST);
}

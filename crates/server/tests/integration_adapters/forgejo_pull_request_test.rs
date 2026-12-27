#![cfg(feature = "db-tests")]
#![expect(clippy::unwrap_used, reason = "tests fail by panicking")]
//! `moat pr` in a Forgejo checkout: the pull request opens through the
//! driver's `pull_requests` facet and binds to the task under the host's
//! instance connection, and a write passes the Workspace's policy and goes out
//! as the instance bot crediting the driver. A bind on the generic Binding
//! route reads the pull request through the same driver first.

use crate::common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_api_schemas::pull_requests::{CreatePullRequestRequest, PullRequestCommentRequest};
use moatless_backend::pull_requests::PullRequestService;
use moatless_ports::identity::AppWriteToken;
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

/// Each comment posted, as `(body, token)`.
type Posted = Arc<Mutex<Vec<(String, String)>>>;

/// Serves the one host: the default branch is `main`, the pull request opens
/// as #7, and the token is the caller's own. With `bot`, the instance bot
/// writes for the caller, crediting `ada`.
struct FakeForgejo {
    definition: Definition,
    bot: bool,
    posted: Posted,
}

impl FakeForgejo {
    fn drivers(bot: bool) -> (Arc<SourceControlDrivers>, Posted) {
        let posted = Posted::default();
        let factory = Arc::new(Self {
            definition: moatless_source_control_forgejo::definition(),
            bot,
            posted: posted.clone(),
        }) as Arc<dyn DriverFactory>;
        (Arc::new(SourceControlDrivers::new([factory])), posted)
    }
}

#[async_trait]
impl DriverFactory for FakeForgejo {
    fn definition(&self) -> &Definition {
        &self.definition
    }

    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
        let mut credentials = MockProviderCredentials::new();
        credentials.expect_token().returning(|actor, _| {
            assert_eq!(actor.user_id(), "user-1");
            Ok("user-token".into())
        });
        let bot = self.bot;
        credentials.expect_write_token().returning(move |_, _| {
            Ok(bot.then(|| AppWriteToken {
                token: "bot-token".into(),
            }))
        });
        credentials
            .expect_credited_login()
            .returning(|_| Ok(Some(("user-1".into(), "ada".into()))));
        credentials
            .expect_profile_link()
            .returning(|login| format!("[@{login}](https://{HOST}/{login})"));
        Ok(SourceControlDriver {
            definition: self.definition.clone(),
            host: host.to_string(),
            source_control: Arc::new(MainBranch),
            pull_requests: Some(Arc::new(OpensSeven(self.posted.clone()))),
            pull_request_reviews: None,
            events: None,
            credentials: Arc::new(credentials),
            policy: Arc::new(moatless_source_control_forgejo::ForgejoPolicy::new(host)),
        })
    }
}

struct OpensSeven(Posted);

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
        number: u64,
        token: Option<&str>,
    ) -> Result<Option<PullRequest>, SourceControlError> {
        assert_eq!(token, Some("user-token"));
        // Forgejo answers a pull request its reader cannot see as absent.
        Ok((number == 7).then(|| PullRequest {
            number: 7,
            title: "Fix it".into(),
            body: None,
            state: PullRequestState::Open,
            draft: false,
            html_url: format!("https://{HOST}/acme/api/pulls/7"),
            head_ref: "fix".into(),
            base_ref: "main".into(),
            author: Some("ada".into()),
        }))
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
        number: u64,
        body: &str,
        token: &str,
    ) -> Result<PostedComment, SourceControlError> {
        self.0
            .lock()
            .unwrap()
            .push((body.to_string(), token.to_string()));
        Ok(PostedComment {
            id: 70,
            html_url: format!("https://{HOST}/acme/api/pulls/{number}#issuecomment-70"),
        })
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

/// Seeds `repo-fj` on acme/api, and the task `t-fj` in `workspace_id`.
async fn seed(pool: &PgPool, workspace_id: &str) {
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
    compose::seed_repository(pool, &repository).await.unwrap();
    let mut task = common::make_task_row("t-fj", "user-1");
    task.workspace_id = Some(workspace_id.to_string());
    moatless_tasks::task::test_support::seed_task(pool, &task)
        .await
        .unwrap();
}

async fn comment(
    pool: PgPool,
    bot: bool,
    task_id: Option<&str>,
) -> (Result<u64, AdapterError>, Posted) {
    let mut state = common::test_app_state(pool);
    let (drivers, posted) = FakeForgejo::drivers(bot);
    state.source_control = drivers;
    let commented = <PullRequestService as axum::extract::FromRef<_>>::from_ref(&state)
        .comment(
            &ScopeContext::user("user-1"),
            "repo-fj",
            7,
            PullRequestCommentRequest {
                body: "Fixed.".into(),
                task_id: task_id.map(str::to_string),
            },
            None,
            None,
        )
        .await
        .map(|posted| posted.id);
    (commented, posted)
}

#[sqlx::test]
async fn a_task_comment_goes_out_as_the_instance_bot_crediting_its_driver(pool: PgPool) {
    seed(&pool, "ws-fj").await;
    common::seed_workspace_placing(&pool, "ws-fj", "repo-fj", "user-1");

    let (commented, posted) = comment(pool, true, Some("t-fj")).await;

    assert_eq!(commented.unwrap(), 70);
    let posted = posted.lock().unwrap().clone();
    let [(body, token)] = posted.as_slice() else {
        panic!("one comment posted: {posted:?}");
    };
    assert_eq!(token, "bot-token");
    assert!(
        body.starts_with("Fixed.") && body.contains(&format!("[@ada](https://{HOST}/ada)")),
        "{body}"
    );
}

#[sqlx::test]
async fn a_person_s_own_comment_goes_out_as_them_not_the_bot(pool: PgPool) {
    seed(&pool, "ws-fj").await;

    let (commented, posted) = comment(pool, true, None).await;

    assert_eq!(commented.unwrap(), 70);
    let posted = posted.lock().unwrap().clone();
    assert_eq!(posted, [("Fixed.".to_string(), "user-token".to_string())]);
}

#[sqlx::test]
async fn a_task_comment_on_a_repository_its_workspace_does_not_place_is_refused(pool: PgPool) {
    seed(&pool, "ws-elsewhere").await;
    common::seed_workspace(&pool, "ws-elsewhere", "user-1");

    let (commented, posted) = comment(pool, true, Some("t-fj")).await;

    assert!(
        matches!(
            commented,
            Err(AdapterError::Shared(SharedAdapterError::AccessDenied(_)))
        ),
        "{commented:?}"
    );
    assert!(posted.lock().unwrap().is_empty(), "nothing reached Forgejo");
}

#[sqlx::test]
async fn a_forgejo_pull_request_opened_for_a_task_is_bound_to_it(pool: PgPool) {
    seed(&pool, "ws-fj").await;
    common::seed_workspace_placing(&pool, "ws-fj", "repo-fj", "user-1");
    let mut config = common::test_config();
    common::declare_forgejo(&mut config, "fj", HOST);
    let mut state = common::test_app_state_with_config(pool.clone(), config, false);
    state.source_control = FakeForgejo::drivers(false).0;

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
            None,
        )
        .await
        .unwrap();

    assert_eq!(created.pull_request.number, 7);
    assert_eq!(created.pull_request.provider, "forgejo");
    let binding_id = created.binding_id.unwrap();
    let row = sqlx::query(
        "SELECT b.task_id, b.adapter_kind, b.subject_kind, b.subject_key, \
                b.destination_config ->> 'url' AS url, b.connection_id \
         FROM task_bindings b WHERE b.id = $1",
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
    assert_eq!(row.get::<String, _>("connection_id"), "fj");
}

/// The read the generic Binding route makes first, as `AppState` wires it.
async fn check_bind(
    pool: PgPool,
    pull_request_key: &str,
) -> Result<serde_json::Value, AdapterError> {
    use moatless_loops::bindings::creation::PullRequestReadCheck;
    let mut state = common::test_app_state(pool);
    state.source_control = FakeForgejo::drivers(false).0;
    let check = <Arc<dyn PullRequestReadCheck> as axum::extract::FromRef<_>>::from_ref(&state);
    let pull_request =
        moatless_types::pull_request_key::parse_pull_request_key(pull_request_key).unwrap();
    check
        .check(&ScopeContext::user("user-1"), "t-fj", &pull_request)
        .await
}

#[sqlx::test]
async fn a_bind_on_a_forgejo_pull_request_its_caller_reads_passes(pool: PgPool) {
    seed(&pool, "ws-fj").await;

    let destination = check_bind(pool, &format!("forgejo:{HOST}/acme/api#7"))
        .await
        .unwrap();

    assert_eq!(
        destination,
        serde_json::json!({
            "provider": "forgejo",
            "host": HOST,
            "owner": "acme",
            "repo": "api",
            "pr_number": 7,
            "url": format!("https://{HOST}/acme/api/pulls/7"),
        })
    );
}

#[sqlx::test]
async fn a_bind_on_a_forgejo_pull_request_the_host_does_not_answer_is_refused(pool: PgPool) {
    seed(&pool, "ws-fj").await;

    let checked = check_bind(pool, &format!("forgejo:{HOST}/acme/private#8")).await;

    assert!(
        matches!(
            checked,
            Err(AdapterError::Shared(SharedAdapterError::NotFound(_)))
        ),
        "{checked:?}"
    );
}

/// No driver serves GitHub here, so a GitHub key is refused rather than
/// skipped.
#[sqlx::test]
async fn a_bind_on_a_host_with_no_pull_request_driver_is_refused(pool: PgPool) {
    seed(&pool, "ws-fj").await;

    let checked = check_bind(pool, "github:github.com/acme/private#7").await;

    assert!(checked.is_err(), "{checked:?}");
}

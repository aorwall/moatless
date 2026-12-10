//! The Forgejo driver against a real Forgejo when `FORGEJO_E2E_HOST` is set
//! (`scripts/forgejo-test-instance.sh start` prints it), and against
//! `support::fake` otherwise. Both hold the same seeded repository.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests fail by panicking"
)]

mod support {
    pub mod fake;
}

use std::sync::Arc;
use std::time::Duration;

use moatless_core::git_provider::GitProviderError;
use moatless_ports::identity::{GitHostTokenError, MockGitHostTokenIssuer};
use moatless_ports::source_control::{
    DirectoryEntry, DirectoryEntryKind, DriverFactory, NewPullRequest, PolicyScope,
    PullRequestEdit, PullRequestReviews, PullRequestState, PullRequests, SourceControl,
    SourceControlError, SourceControlPolicy, repo_key,
};
use moatless_source_control_forgejo::{
    ForgejoClient, ForgejoDriverFactory, ForgejoHostConfig, ForgejoJobLogs, ForgejoPolicy,
    ForgejoPullRequestReviews, ForgejoPullRequests, ForgejoSourceControl, HostConfigs,
    InstanceBots, WebSignIn,
};
use moatless_types::access_control::Actor;
use moatless_types::http::HttpTimeouts;
use moatless_types::pull_request_conversation::{
    MergeMethod, PullRequestAction, PullRequestListQuery, PullRequestWrite,
};
use moatless_types::source_control::{
    PolicyCapability, SourceControlProviderKind, SourceControlRepo,
};
use support::fake::{self, Version};

const TIMEOUTS: HttpTimeouts = HttpTimeouts {
    connect: Duration::from_secs(5),
    total: Duration::from_secs(30),
};

/// One Forgejo holding the seeded repository, and a token that reads it.
struct Target {
    host: String,
    ca_pem: String,
    token: String,
    /// The instance bot's, who may push.
    bot_token: String,
    /// A collaborator's who may read but not push.
    reader_token: String,
    /// The reader's, scoped to `read:repository` alone.
    repository_token: String,
    repo: SourceControlRepo,
    branches: usize,
    /// Kept so the fake's port stays bound for the test.
    _fake: Option<fake::FakeForgejo>,
}

impl Target {
    async fn new() -> Self {
        if let Ok(host) = std::env::var("FORGEJO_E2E_HOST") {
            let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} unset"));
            let repo = var("FORGEJO_E2E_REPO");
            let (owner, name) = repo
                .split_once('/')
                .expect("FORGEJO_E2E_REPO is owner/name");
            return Self {
                repo: forgejo_repo(&host, owner, name),
                ca_pem: std::fs::read_to_string(var("FORGEJO_E2E_CA")).unwrap(),
                token: var("FORGEJO_E2E_TOKEN"),
                bot_token: var("FORGEJO_E2E_BOT_TOKEN"),
                reader_token: var("FORGEJO_E2E_READER_TOKEN"),
                repository_token: var("FORGEJO_E2E_REPOSITORY_TOKEN"),
                branches: var("FORGEJO_E2E_BRANCHES").parse().unwrap(),
                host,
                _fake: None,
            };
        }
        let fake = fake::start(Version::Reports("15.0.12+gitea-1.22.0")).await;
        Self {
            host: fake.host.clone(),
            ca_pem: fake.ca_pem.clone(),
            token: fake::TOKEN.to_string(),
            bot_token: fake::BOT_TOKEN.to_string(),
            reader_token: fake::READER_TOKEN.to_string(),
            repository_token: fake::REPOSITORY_TOKEN.to_string(),
            repo: forgejo_repo(&fake.host, fake::OWNER, fake::REPO),
            branches: fake::BRANCHES,
            _fake: Some(fake),
        }
    }

    fn client(&self) -> ForgejoClient {
        ForgejoClient::new(&self.host, TIMEOUTS, Some(&self.ca_pem)).unwrap()
    }

    fn source_control(&self) -> ForgejoSourceControl {
        ForgejoSourceControl::new(self.client(), TIMEOUTS.total)
    }

    fn missing(&self) -> SourceControlRepo {
        forgejo_repo(&self.host, self.repo.owner(), "no-such-repository")
    }
}

fn forgejo_repo(host: &str, owner: &str, name: &str) -> SourceControlRepo {
    SourceControlRepo::new(SourceControlProviderKind::Forgejo, host, owner, name)
}

fn factory(ca_pem: String) -> ForgejoDriverFactory {
    factory_with(ca_pem, MockGitHostTokenIssuer::new(), None)
}

/// A factory whose tokens are `tokens` and whose every host's bot is `bot`.
fn factory_with(
    ca_pem: String,
    tokens: MockGitHostTokenIssuer,
    bot: Option<&'static str>,
) -> ForgejoDriverFactory {
    let configs: HostConfigs = Arc::new(move |_host| {
        let ca_bundle_pem = Some(ca_pem.clone());
        Box::pin(async move {
            Ok(Some(ForgejoHostConfig {
                ca_bundle_pem,
                web_sign_in: None,
            }))
        })
    });
    let bots: InstanceBots =
        Arc::new(move |_host| Box::pin(async move { Ok(bot.map(str::to_string)) }));
    ForgejoDriverFactory::new(TIMEOUTS, TIMEOUTS.total, Arc::new(tokens), configs, bots)
}

#[tokio::test]
async fn a_private_repository_reads_only_with_its_token() {
    let target = Target::new().await;
    let sc = target.source_control();
    assert!(
        sc.repository_readable(&target.repo, Some(target.token.as_str()))
            .await
            .unwrap()
    );
    assert!(!sc.repository_readable(&target.repo, None).await.unwrap());
    assert!(
        !sc.repository_readable(&target.missing(), Some(target.token.as_str()))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_directory_lists_its_symlinks_and_directories() {
    let target = Target::new().await;
    let sc = target.source_control();
    let entries = sc
        .list_directory(
            &target.repo,
            ".agents/skills",
            None,
            Some(target.token.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(
        entries,
        Some(vec![DirectoryEntry {
            name: "review".into(),
            kind: DirectoryEntryKind::Symlink,
        }])
    );
    let entries = sc
        .list_directory(
            &target.repo,
            ".claude/skills",
            Some("main"),
            Some(target.token.as_str()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(entries[0].kind, DirectoryEntryKind::Directory);
    let none = sc
        .list_directory(
            &target.repo,
            "no/such/dir",
            None,
            Some(target.token.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(none, None);
}

#[tokio::test]
async fn a_symlink_reads_its_target() {
    let target = Target::new().await;
    let sc = target.source_control();
    let link = sc
        .symlink_target(
            &target.repo,
            ".agents/skills/review",
            Some(target.token.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(link.as_deref(), Some("../../.claude/skills/review"));
}

#[tokio::test]
async fn a_file_reads_raw_and_a_missing_one_is_none() {
    let target = Target::new().await;
    let sc = target.source_control();
    let skill = sc
        .read_file(
            &target.repo,
            ".claude/skills/review/SKILL.md",
            Some("main"),
            Some(target.token.as_str()),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(skill.starts_with("---\nname: review\n"), "{skill}");
    let missing = sc
        .read_file(
            &target.repo,
            "no-such-file",
            None,
            Some(target.token.as_str()),
        )
        .await
        .unwrap();
    assert_eq!(missing, None);
}

#[tokio::test]
async fn an_archive_is_a_gzip_within_its_bound() {
    let target = Target::new().await;
    let sc = target.source_control();
    let archive = sc
        .archive(&target.repo, "main", Some(target.token.as_str()), 10 << 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(archive[..2], [0x1f, 0x8b]);
    let too_large = sc
        .archive(&target.repo, "main", Some(target.token.as_str()), 1)
        .await;
    assert!(
        matches!(too_large, Err(SourceControlError::TooLarge { .. })),
        "{too_large:?}"
    );
}

#[tokio::test]
async fn branches_are_read_across_every_page() {
    let target = Target::new().await;
    let sc = target.source_control();
    let list = sc.list_branches(&target.repo, &target.token).await.unwrap();
    assert_eq!(list.default_branch.as_deref(), Some("main"));
    assert_eq!(list.branches.len(), target.branches);
    assert!(list.branches.iter().any(|b| b == "main"));
    assert!(
        list.branches
            .iter()
            .any(|b| b == &format!("feature-{}", target.branches - 1))
    );
    let forbidden = sc.list_branches(&target.missing(), &target.token).await;
    assert!(
        matches!(
            forbidden,
            Err(SourceControlError::RepositoryForbidden { .. })
        ),
        "{forbidden:?}"
    );
}

#[tokio::test]
async fn an_owner_lists_its_repositories_as_an_organization_or_a_user() {
    let target = Target::new().await;
    let sc = target.source_control();
    let org = sc
        .list_owner_repositories(target.repo.owner(), &target.token)
        .await
        .unwrap();
    assert!(org.complete);
    let listed = org
        .repositories
        .iter()
        .find(|repo| repo.name == target.repo.name())
        .expect("the seeded repository is listed");
    assert_eq!(listed.owner_login.as_deref(), Some(target.repo.owner()));
    assert_eq!(listed.default_branch.as_deref(), Some("main"));
    assert!(!listed.archived);
    assert!(
        listed.html_url.ends_with(&format!("/{}", target.repo)),
        "{}",
        listed.html_url
    );

    let one = sc
        .owner_repository(target.repo.owner(), target.repo.name(), &target.token)
        .await
        .unwrap();
    assert_eq!(one.as_ref(), Some(listed));
    let none = sc
        .owner_repository(target.repo.owner(), "no-such-repository", &target.token)
        .await
        .unwrap();
    assert_eq!(none, None);

    let user = sc
        .list_owner_repositories("moatless-admin", &target.token)
        .await
        .unwrap();
    assert!(user.complete);
    let missing = sc
        .list_owner_repositories("no-such-account", &target.token)
        .await;
    assert!(
        matches!(missing, Err(SourceControlError::Status { status: 404, .. })),
        "{missing:?}"
    );
}

#[tokio::test]
async fn a_token_scoped_to_repositories_lists_an_organization_through_search() {
    let target = Target::new().await;
    let sc = target.source_control();
    let listing = sc
        .list_owner_repositories(target.repo.owner(), &target.repository_token)
        .await
        .unwrap();
    assert!(listing.complete);
    let names: Vec<_> = listing
        .repositories
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(names, [target.repo.name()]);
    assert_eq!(
        listing.repositories[0].owner_login.as_deref(),
        Some(target.repo.owner())
    );
}

#[tokio::test]
async fn access_is_checked_against_the_repository() {
    let target = Target::new().await;
    let sc = target.source_control();
    sc.check_access(&target.repo, &target.token).await.unwrap();
    let denied = sc.check_access(&target.missing(), &target.token).await;
    assert!(
        matches!(denied, Err(SourceControlError::RepositoryForbidden { .. })),
        "{denied:?}"
    );
}

#[tokio::test]
async fn the_client_reads_version_user_and_token_validity() {
    let target = Target::new().await;
    let client = target.client();
    let version = client.version().await.unwrap().expect("a version");
    assert!(
        moatless_source_control_forgejo::ForgejoVersion::parse(&version)
            .is_some_and(|v| v >= moatless_source_control_forgejo::MINIMUM_VERSION),
        "{version}"
    );
    let user = client.user(&target.token).await.unwrap().expect("a user");
    assert!(!user.login.is_empty());
    assert_eq!(client.user("not-a-token").await.unwrap(), None);
    client.validate_token(&target.token).await.unwrap();
    let rejected = client.validate_token("not-a-token").await;
    assert!(
        matches!(&rejected, Err(GitProviderError::Rejected { status, .. }) if status.as_u16() == 401),
        "{rejected:?}"
    );
    let (owner, name) = (target.repo.owner(), target.repo.name());
    client
        .check_repo_access(&target.token, owner, name)
        .await
        .unwrap();
    let hidden = client
        .check_repo_access(&target.token, owner, "no-such-repository")
        .await;
    assert!(
        matches!(hidden, Err(GitProviderError::RepositoryForbidden { .. })),
        "{hidden:?}"
    );
}

#[tokio::test]
async fn the_factory_builds_a_driver_for_the_running_version() {
    let target = Target::new().await;
    let driver = factory(target.ca_pem.clone())
        .build(&target.host)
        .await
        .unwrap();
    assert_eq!(driver.host, target.host);
    assert!(driver.definition.capabilities.actions_api);
    assert!(
        driver
            .source_control
            .repository_readable(&target.repo, Some(target.token.as_str()))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_task_writes_as_the_instance_bot_only_where_its_driver_can_push() {
    let target = Target::new().await;
    let mut tokens = MockGitHostTokenIssuer::new();
    let by_user = [
        ("driver", target.token.clone()),
        ("bot", target.bot_token.clone()),
        ("reader", target.reader_token.clone()),
    ];
    tokens.expect_token().returning(move |actor, _| {
        by_user
            .iter()
            .find(|(user, _)| *user == actor.user_id())
            .map(|(_, token)| token.clone())
            .ok_or_else(|| GitHostTokenError::NoCredential {
                actor: actor.clone(),
                provider: SourceControlProviderKind::Forgejo,
                host: None,
            })
    });
    tokens.expect_linked_login().returning(|_, _| Ok(None));
    let driver = factory_with(target.ca_pem.clone(), tokens, Some("bot"))
        .build(&target.host)
        .await
        .unwrap();
    let credentials = &driver.credentials;
    let repo = &target.repo;

    let written = credentials.write_token(&Actor::of("driver"), repo).await;
    assert_eq!(
        written.unwrap().map(|t| t.token),
        Some(target.bot_token.clone())
    );
    let refused = credentials.write_token(&Actor::of("reader"), repo).await;
    assert!(
        matches!(refused, Err(GitHostTokenError::Forbidden { .. })),
        "{refused:?}"
    );
    for own in [
        Actor::of("bot"),
        Actor::of("nobody"),
        Actor::of("driver").on_behalf_of(Some("person")),
    ] {
        assert_eq!(
            credentials.write_token(&own, repo).await.unwrap(),
            None,
            "{own}"
        );
    }

    let author = credentials
        .commit_author(&Actor::of("driver"), repo)
        .await
        .unwrap()
        .expect("the bot authors the driver's commits");
    let bot = target
        .client()
        .user(&target.bot_token)
        .await
        .unwrap()
        .unwrap()
        .login;
    assert!(author.is_bot);
    assert_eq!(author.login, bot);
    assert_eq!(author.email, Some(format!("{bot}@noreply.localhost")));
}

#[tokio::test]
async fn the_factory_refuses_a_forgejo_older_than_the_minimum() {
    // Forgejo numbered its releases 1.18 to 1.21 before 7.0, as Gitea does.
    let fake = fake::start(Version::Reports("1.21.11-1")).await;
    let refused = factory(fake.ca_pem.clone()).build(&fake.host).await;
    assert!(
        matches!(&refused, Err(SourceControlError::UnsupportedVersion { found, .. }) if found == "1.21.11-1"),
        "{:?}",
        refused.err()
    );
}

#[tokio::test]
async fn the_factory_narrows_what_a_version_does_not_serve() {
    for version in [
        Version::Reports("10.0.3+gitea-1.22.0"),
        // Gitea's own numbering: accepted, gated as an unknown Forgejo.
        Version::Gitea("1.22.6"),
        Version::SignInRequired,
    ] {
        let fake = fake::start(version).await;
        let driver = factory(fake.ca_pem.clone())
            .build(&fake.host)
            .await
            .unwrap();
        assert!(!driver.definition.capabilities.actions_api);
        assert!(driver.definition.capabilities.auto_merge);
    }
}

#[tokio::test]
async fn a_host_whose_certificate_is_not_trusted_is_unreachable() {
    let fake = fake::start(Version::Reports("15.0.12")).await;
    let client = ForgejoClient::new(&fake.host, TIMEOUTS, None).unwrap();
    let refused = client.version().await;
    assert!(
        matches!(refused, Err(SourceControlError::Transport { .. })),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_branch_head_reads_the_default_branch_when_none_is_named() {
    let target = Target::new().await;
    let sc = target.source_control();
    let token = Some(target.token.as_str());
    assert_eq!(
        sc.default_branch(&target.repo, token)
            .await
            .unwrap()
            .as_deref(),
        Some("main")
    );
    assert_eq!(
        sc.default_branch(&target.missing(), token).await.unwrap(),
        None
    );
    let head = sc.branch_head(&target.repo, None, token).await.unwrap();
    assert_eq!(head.len(), 40, "{head}");
    assert!(head.bytes().all(|b| b.is_ascii_hexdigit()), "{head}");
    assert_eq!(
        sc.branch_head(&target.repo, Some("main"), token)
            .await
            .unwrap(),
        head
    );
    let missing = sc
        .branch_head(&target.repo, Some("no-such-branch"), token)
        .await;
    assert!(
        matches!(missing, Err(SourceControlError::Status { status: 404, .. })),
        "{missing:?}"
    );
}

/// The head `scripts/forgejo-test-instance.sh` commits on, so a pull request
/// from it has changes.
const PR_HEAD: &str = "feature-1";

#[tokio::test]
async fn a_pull_request_is_opened_found_by_head_edited_and_commented_on() {
    let target = Target::new().await;
    let prs = ForgejoPullRequests::new(target.client());
    let (repo, token) = (&target.repo, target.token.as_str());
    let new = NewPullRequest {
        title: "Driver test".into(),
        body: "Opened by the driver test.".into(),
        head: PR_HEAD.into(),
        base: "main".into(),
        draft: false,
    };
    // A rerun against the same instance finds the one an earlier run opened.
    let pr = match prs.create(repo, &new, token).await {
        Ok(pr) => pr,
        Err(e) => prs
            .list_by_head(repo, PR_HEAD, token)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("{e}")),
    };
    assert_eq!(pr.state, PullRequestState::Open);
    assert_eq!(pr.head_ref, PR_HEAD);
    assert_eq!(pr.base_ref, "main");
    assert!(
        pr.html_url.ends_with(&format!(
            "/{}/{}/pulls/{}",
            repo.owner(),
            repo.name(),
            pr.number
        )),
        "{}",
        pr.html_url
    );

    let again = prs.create(repo, &new, token).await;
    assert!(
        matches!(again, Err(SourceControlError::Status { status: 409, .. })),
        "{again:?}"
    );
    let draft = NewPullRequest {
        draft: true,
        ..new.clone()
    };
    assert!(matches!(
        prs.create(repo, &draft, token).await,
        Err(SourceControlError::Unsupported { .. })
    ));

    let found = prs.list_by_head(repo, PR_HEAD, token).await.unwrap();
    assert_eq!(
        found.iter().map(|p| p.number).collect::<Vec<_>>(),
        [pr.number]
    );
    assert!(
        prs.list_by_head(repo, "feature-2", token)
            .await
            .unwrap()
            .is_empty()
    );

    let edit = PullRequestEdit {
        title: Some("Driver test, edited".into()),
        ..PullRequestEdit::default()
    };
    let edited = prs.edit(repo, pr.number, &edit, token).await.unwrap();
    assert_eq!(edited.title, "Driver test, edited");
    let read = prs
        .get(repo, pr.number, Some(token))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.title, "Driver test, edited");
    assert_eq!(read.body.as_deref(), Some("Opened by the driver test."));
    assert_eq!(prs.get(repo, 999_999, Some(token)).await.unwrap(), None);

    let comment = prs
        .comment(repo, pr.number, "A comment.", token)
        .await
        .unwrap();
    assert!(comment.id > 0);
    assert!(
        comment.html_url.contains("issuecomment"),
        "{}",
        comment.html_url
    );
}

#[tokio::test]
async fn the_factory_serves_pull_requests() {
    let target = Target::new().await;
    let driver = factory(target.ca_pem.clone())
        .build(&target.host)
        .await
        .unwrap();
    assert!(driver.pull_requests.is_some());
}

/// Each of `count` seeded heads opened as a pull request on a fresh fake,
/// which alone holds more than one listing page.
async fn fake_with_pulls(count: usize) -> (fake::FakeForgejo, ForgejoClient, SourceControlRepo) {
    let fake = fake::start(Version::Reports("15.0.12+gitea-1.22.0")).await;
    let client = ForgejoClient::new(&fake.host, TIMEOUTS, Some(&fake.ca_pem)).unwrap();
    let repo = forgejo_repo(&fake.host, fake::OWNER, fake::REPO);
    let prs = ForgejoPullRequests::new(client.clone());
    for n in 1..=count {
        let new = NewPullRequest {
            title: format!("Pull {n}"),
            body: String::new(),
            head: format!("feature-{n}"),
            base: "main".into(),
            draft: false,
        };
        prs.create(&repo, &new, fake::TOKEN).await.unwrap();
    }
    (fake, client, repo)
}

#[tokio::test]
async fn a_listing_resumes_mid_page_and_across_pages_without_a_repeat() {
    let (_fake, client, repo) = fake_with_pulls(52).await;
    let reviews = ForgejoPullRequestReviews::new(client);
    let query = PullRequestListQuery {
        state: "open".into(),
        ..Default::default()
    };
    let mut seen = Vec::new();
    let mut cursors = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = reviews
            .list(&repo, &query, 30, cursor.as_deref(), fake::TOKEN)
            .await
            .unwrap();
        seen.extend(page.items.iter().map(|item| item.number));
        cursors.push(page.next_cursor.clone());
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(cursors, [Some("1:30".to_string()), None]);
    let expected: Vec<u64> = (1..=52).rev().collect();
    assert_eq!(seen, expected);

    // A page boundary hands back the next page, not a past-the-end index.
    let full = reviews
        .list(&repo, &query, 50, None, fake::TOKEN)
        .await
        .unwrap();
    assert_eq!(full.next_cursor.as_deref(), Some("2:0"));
}

#[tokio::test]
async fn an_author_naming_no_account_lists_nothing() {
    let (_fake, client, repo) = fake_with_pulls(1).await;
    let reviews = ForgejoPullRequestReviews::new(client);
    let by = |author: &str| PullRequestListQuery {
        state: "open".into(),
        author: Some(author.into()),
        ..Default::default()
    };
    let nobody = reviews
        .list(&repo, &by("nobody"), 10, None, fake::TOKEN)
        .await
        .unwrap();
    assert!(nobody.items.is_empty());
    assert!(nobody.next_cursor.is_none());
    let author = reviews
        .list(&repo, &by("moatless-admin"), 10, None, fake::TOKEN)
        .await
        .unwrap();
    assert_eq!(author.items.len(), 1);
}

#[tokio::test]
async fn a_merge_whose_branch_deletion_fails_still_merged() {
    let (_fake, client, repo) = fake_with_pulls(1).await;
    let reviews = ForgejoPullRequestReviews::new(client.clone());
    reviews
        .write(
            &repo,
            1,
            &PullRequestWrite::Action(PullRequestAction::Merge(MergeMethod::Squash)),
            fake::TOKEN,
        )
        .await
        .unwrap();
    let pr = ForgejoPullRequests::new(client)
        .get(&repo, 1, Some(fake::TOKEN))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pr.state, PullRequestState::Merged);
}

/// The method, API-relative path and body the policy is asked about, sent to
/// the instance as `token` once it allows them.
struct Request<'a> {
    method: &'a str,
    path: String,
    body: serde_json::Value,
}

impl Request<'_> {
    fn decide(&self, host: &str, scope: &PolicyScope) -> Result<(), &'static str> {
        ForgejoPolicy::new(host)
            .check_rest(
                scope,
                self.method,
                &self.path,
                Some(self.body.to_string().as_bytes()),
            )
            .map_err(|refusal| refusal.rule)
    }

    async fn send(&self, target: &Target, token: &str) -> serde_json::Value {
        #[expect(
            clippy::disallowed_methods,
            reason = "a test client: connect_timeout and timeout are set below"
        )]
        let builder = reqwest::Client::builder();
        let client = builder
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .add_root_certificate(reqwest::Certificate::from_pem(target.ca_pem.as_bytes()).unwrap())
            .build()
            .unwrap();
        let response = client
            .request(
                self.method.parse().unwrap(),
                format!("https://{}/api/v1{}", target.host, self.path),
            )
            .header("Authorization", format!("token {token}"))
            .json(&self.body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(
            status.is_success(),
            "{} {}: {status} {text}",
            self.method,
            self.path
        );
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
    }
}

/// Each rule the policy holds an approving review and a merge to names the
/// route the instance really approves and merges through.
#[tokio::test]
async fn an_approving_review_and_a_merge_pass_only_with_their_capability() {
    let target = Target::new().await;
    // The fake serves no reviews; this runs against the container alone.
    if target._fake.is_some() {
        return;
    }
    // A repository of its own: a branch in the seeded one would change the
    // count `branches_are_read_across_every_page` reads while both run.
    let owner = target.repo.owner();
    let name = format!("policy-{}", chrono::Utc::now().timestamp_millis());
    let repo_path = format!("/repos/{owner}/{name}");
    Request {
        method: "POST",
        path: format!("/orgs/{owner}/repos"),
        body: serde_json::json!({ "name": name, "auto_init": true, "default_branch": "main" }),
    }
    .send(&target, &target.token)
    .await;
    let bot = Request {
        method: "GET",
        path: "/user".into(),
        body: serde_json::Value::Null,
    }
    .send(&target, &target.bot_token)
    .await;
    Request {
        method: "PUT",
        path: format!(
            "{repo_path}/collaborators/{}",
            bot["login"].as_str().unwrap()
        ),
        body: serde_json::json!({ "permission": "write" }),
    }
    .send(&target, &target.token)
    .await;
    Request {
        method: "POST",
        path: format!("{repo_path}/contents/policy.md"),
        body: serde_json::json!({
            "branch": "main",
            "new_branch": "change",
            "content": "cG9saWN5Cg==",
            "message": "A change for the policy test",
        }),
    }
    .send(&target, &target.token)
    .await;
    let opened = Request {
        method: "POST",
        path: format!("{repo_path}/pulls"),
        body: serde_json::json!({ "title": "Policy test", "head": "change", "base": "main" }),
    }
    .send(&target, &target.token)
    .await;
    let number = opened["number"].as_u64().unwrap();

    let mut scope = PolicyScope::default();
    scope.place(&repo_key(&target.host, owner, &name), Some("main"));
    let approve = Request {
        method: "POST",
        path: format!("{repo_path}/pulls/{number}/reviews"),
        body: serde_json::json!({ "event": "APPROVED", "body": "Approved by the policy test." }),
    };
    let merge = Request {
        method: "POST",
        path: format!("{repo_path}/pulls/{number}/merge"),
        body: serde_json::json!({ "Do": "squash" }),
    };
    let auto_merge = Request {
        method: "POST",
        path: format!("{repo_path}/pulls/{number}/merge"),
        body: serde_json::json!({ "Do": "squash", "merge_when_checks_succeed": true }),
    };
    assert_eq!(approve.decide(&target.host, &scope), Err("approve"));
    assert_eq!(merge.decide(&target.host, &scope), Err("merge"));
    assert_eq!(auto_merge.decide(&target.host, &scope), Err("merge"));

    scope.grant([PolicyCapability::Approve, PolicyCapability::Merge]);
    assert_eq!(approve.decide(&target.host, &scope), Ok(()));
    assert_eq!(merge.decide(&target.host, &scope), Ok(()));
    // The bot, not the pull request's author, who may not approve their own.
    let review = approve.send(&target, &target.bot_token).await;
    assert_eq!(review["state"], "APPROVED", "{review}");
    merge.send(&target, &target.token).await;
    let merged = Request {
        method: "GET",
        path: format!("{repo_path}/pulls/{number}"),
        body: serde_json::Value::Null,
    }
    .send(&target, &target.token)
    .await;
    assert_eq!(merged["merged"], true, "{merged}");
}

/// A Forgejo reviews facet whose bot signs in with `password`.
fn reviews_signing_in(target: &Target, password: &str) -> ForgejoPullRequestReviews {
    let job_logs = ForgejoJobLogs::new(
        target.client(),
        TIMEOUTS,
        Some(&target.ca_pem),
        WebSignIn {
            token: target.bot_token.clone(),
            password: password.to_string(),
        },
    )
    .unwrap();
    ForgejoPullRequestReviews::new(target.client()).with_job_logs(Arc::new(job_logs))
}

fn job_url(target: &Target, repo: &str) -> String {
    format!(
        "https://{}/{}/{repo}/actions/runs/100/jobs/0",
        target.host,
        target.repo.owner()
    )
}

#[tokio::test]
async fn a_check_log_is_read_by_the_signed_in_bot_for_a_reader() {
    let target = Target::new().await;
    if target._fake.is_none() {
        return;
    }
    let reviews = reviews_signing_in(&target, fake::BOT_PASSWORD);
    let url = job_url(&target, target.repo.name());
    for _ in 0..2 {
        let log = reviews
            .check_log(&target.repo, &url, &target.reader_token)
            .await
            .unwrap();
        assert_eq!(log, fake::JOB_LOG);
    }
}

#[tokio::test]
async fn a_check_log_signs_in_again_once_the_session_expires() {
    let target = Target::new().await;
    let Some(fake) = &target._fake else {
        return;
    };
    let reviews = reviews_signing_in(&target, fake::BOT_PASSWORD);
    let url = job_url(&target, target.repo.name());
    reviews
        .check_log(&target.repo, &url, &target.reader_token)
        .await
        .unwrap();
    fake.expire_sessions();
    let again = reviews
        .check_log(&target.repo, &url, &target.reader_token)
        .await
        .unwrap();
    assert_eq!(again, fake::JOB_LOG);
}

#[tokio::test]
async fn a_check_log_is_refused_to_a_caller_who_cannot_read_the_repository() {
    let target = Target::new().await;
    if target._fake.is_none() {
        return;
    }
    let reviews = reviews_signing_in(&target, fake::BOT_PASSWORD);
    let url = job_url(&target, target.repo.name());
    let refused = reviews
        .check_log(&target.repo, &url, "not-a-token")
        .await
        .unwrap_err();
    assert!(
        matches!(refused, SourceControlError::Unauthorized { .. }),
        "{refused:?}"
    );
    let elsewhere = reviews
        .check_log(&target.repo, &job_url(&target, "other"), &target.token)
        .await
        .unwrap_err();
    assert!(
        elsewhere
            .to_string()
            .contains("is not a Forgejo Actions job of"),
        "{elsewhere}"
    );
}

#[tokio::test]
async fn a_wrong_bot_password_says_the_bot_could_not_sign_in() {
    let target = Target::new().await;
    if target._fake.is_none() {
        return;
    }
    let reviews = reviews_signing_in(&target, "wrong");
    let url = job_url(&target, target.repo.name());
    let error = reviews
        .check_log(&target.repo, &url, &target.token)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("could not sign in"), "{error}");
}

#[tokio::test]
async fn a_host_whose_bot_has_no_password_says_how_to_give_it_one() {
    let target = Target::new().await;
    let reviews = ForgejoPullRequestReviews::new(target.client());
    let url = job_url(&target, target.repo.name());
    let error = reviews
        .check_log(&target.repo, &url, &target.token)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("passwordSecretRef"), "{error}");
}

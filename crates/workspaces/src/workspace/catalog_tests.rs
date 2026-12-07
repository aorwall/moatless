use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use moatless_core::declared_workspaces::DeclaredWorkspaces;
use moatless_types::access_control::{Scope, ScopeContext};
use moatless_types::store::StoreError;
use moatless_workspace_types::config::{WorkspaceConfig, WorkspaceDefaults};

use super::{AccountLookup, WorkspaceCatalog};
use crate::plugin::declared::DeclaredActivations;
use crate::repository::dao::MockRepositoryDao;
use crate::repository::models::Repository;
use crate::test_support::make_repository_row;
use crate::workspace::dao::WorkspaceDao;
use crate::workspace::models::WorkspaceSource;

struct Accounts(HashMap<String, String>);

#[async_trait]
impl AccountLookup for Accounts {
    async fn account_id(&self, key: &str) -> Result<Option<String>, StoreError> {
        Ok(self.0.get(key).cloned())
    }
}

fn global(id: &str) -> Repository {
    Repository {
        scope: Scope::Global,
        owner_user_id: None,
        ..make_repository_row(id, "admin")
    }
}

fn entry(json: serde_json::Value) -> WorkspaceConfig {
    serde_json::from_value(json).unwrap()
}

async fn catalog(
    repositories: Vec<Repository>,
    entries: Vec<WorkspaceConfig>,
    accounts: &[(&str, &str)],
) -> WorkspaceCatalog {
    let mut dao = MockRepositoryDao::new();
    dao.expect_list_all()
        .returning(move |_| Ok(repositories.clone()));
    let accounts = accounts
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let catalog = WorkspaceCatalog::new(
        DeclaredWorkspaces {
            defaults: WorkspaceDefaults {
                docker_image: Some("img:1".into()),
                ..WorkspaceDefaults::default()
            },
            entries,
        },
        DeclaredActivations::default(),
        Arc::new(dao),
        Arc::new(Accounts(accounts)),
        None,
    );
    catalog.try_rebuild(false).await.unwrap();
    catalog
}

fn system() -> ScopeContext {
    #[expect(clippy::disallowed_methods, reason = "a test reads every Workspace")]
    ScopeContext::system()
}

#[tokio::test]
async fn every_repository_gets_a_default_built_from_the_defaults() {
    let mine = make_repository_row("r2", "user-1");
    let catalog = catalog(vec![global("r1"), mine], vec![], &[]).await;

    let default = catalog.get("ws_repo_r1").unwrap();
    assert_eq!(default.workspace.name, "repo-r1");
    assert_eq!(default.workspace.docker_image.as_deref(), Some("img:1"));
    assert_eq!(default.workspace.source, WorkspaceSource::Deployment);
    assert_eq!(
        default.workspace.source_repository_id.as_deref(),
        Some("r1")
    );
    assert_eq!(default.repos[0].repository_id, "r1");

    let private = catalog.get("ws_repo_r2").unwrap();
    assert_eq!(private.workspace.scope, Scope::User);
    assert_eq!(private.workspace.owner_user_id.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn a_replacing_entry_takes_the_default_and_its_old_ids() {
    let catalog = catalog(
        vec![global("r1")],
        vec![entry(serde_json::json!({
            "key": "app", "replacesDefault": true, "previousIds": ["ws_old"],
            "repos": [{"url": "https://github.com/test/r1"}], "profile": "nonprod"
        }))],
        &[],
    )
    .await;

    assert!(
        catalog
            .find_by_id("ws_repo_r1", &system())
            .await
            .unwrap()
            .is_some_and(|w| w.id == "ws_app"),
        "the replaced default's id resolves to the entry"
    );
    assert_eq!(catalog.get("ws_old").unwrap().workspace.id, "ws_app");
    assert_eq!(catalog.list(&system()).await.unwrap().len(), 1);
    assert_eq!(
        catalog.get("ws_app").unwrap().config.profile.as_deref(),
        Some("nonprod")
    );
    assert_eq!(
        catalog.renamed(),
        [
            ("ws_old".to_string(), "ws_app".to_string()),
            ("ws_repo_r1".to_string(), "ws_app".to_string()),
        ]
    );
}

#[tokio::test]
async fn a_replacing_entry_with_several_repos_takes_its_primarys_default() {
    let catalog = catalog(
        vec![global("r1"), global("r2")],
        vec![entry(serde_json::json!({
            "key": "app", "replacesDefault": true,
            "repos": [
                {"url": "https://github.com/test/r1"},
                {"url": "https://github.com/test/r2", "primary": true}
            ]
        }))],
        &[],
    )
    .await;

    assert_eq!(catalog.get("ws_repo_r2").unwrap().workspace.id, "ws_app");
    assert_eq!(
        catalog.get("ws_repo_r1").unwrap().workspace.id,
        "ws_repo_r1"
    );
}

#[tokio::test]
async fn an_owner_makes_an_entry_private_and_places_their_own_repository() {
    let catalog = catalog(
        vec![make_repository_row("r9", "u-albert")],
        vec![entry(serde_json::json!({
            "key": "bench", "owner": {"identity": "google|1"},
            "runAs": {"bot": {"appKey": "ops"}},
            "repos": [{"url": "https://github.com/test/r9", "branch": "feat"}]
        }))],
        &[("google|1", "u-albert"), ("github_app|bot:ops", "u-bot")],
    )
    .await;

    let bench = catalog.get("ws_bench").unwrap();
    assert_eq!(bench.workspace.scope, Scope::User);
    assert_eq!(bench.workspace.owner_user_id.as_deref(), Some("u-albert"));
    assert_eq!(bench.workspace.run_as_user_id.as_deref(), Some("u-bot"));
    assert_eq!(bench.repos[0].branch.as_deref(), Some("feat"));
}

#[tokio::test]
async fn an_entry_it_cannot_resolve_is_left_out_until_a_rebuild_can() {
    let catalog = catalog(
        vec![global("r1")],
        vec![
            entry(serde_json::json!({
                "key": "lost", "repos": [{"url": "https://github.com/test/unregistered"}]
            })),
            entry(serde_json::json!({"key": "orphan", "owner": {"identity": "google|404"}})),
            entry(serde_json::json!({"key": "blank"})),
        ],
        &[],
    )
    .await;

    let skipped: Vec<String> = catalog.skipped().into_iter().map(|s| s.key).collect();
    assert_eq!(skipped, ["lost", "orphan"]);
    assert!(catalog.get("ws_lost").is_none());
    assert!(catalog.get("ws_blank").unwrap().repos.is_empty());
}

#[tokio::test]
async fn a_repository_lists_its_primary_placements_first() {
    let catalog = catalog(
        vec![global("r1"), global("r2")],
        vec![
            entry(serde_json::json!({
                "key": "multi",
                "repos": [{"url": "https://github.com/test/r2"}, {"url": "https://github.com/test/r1"}]
            })),
            entry(serde_json::json!({
                "key": "lead", "repos": [{"url": "https://github.com/test/r1"}]
            })),
        ],
        &[],
    )
    .await;

    let ids: Vec<String> = catalog
        .find_by_repository("r1")
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(ids, ["ws_repo_r1", "ws_lead", "ws_multi"]);
}

/// The rows `checkout_mount_names` names, primary first, with each
/// repository's name and remote.
#[tokio::test]
async fn checkout_placements_come_primary_first_with_their_repository() {
    let catalog = catalog(
        vec![global("r1"), global("r2")],
        vec![entry(serde_json::json!({
            "key": "multi",
            "repos": [
                {"url": "https://github.com/test/r1", "mountName": "one"},
                {"url": "https://github.com/test/r2", "primary": true}
            ]
        }))],
        &[],
    )
    .await;

    let rows = catalog
        .find_checkout_placements(&["ws_multi".to_string()])
        .await
        .unwrap();

    let placed: Vec<(&str, &str, Option<&str>, bool)> = rows
        .iter()
        .map(|row| {
            (
                row.repository_id.as_str(),
                row.remote_url.as_str(),
                row.mount_name.as_deref(),
                row.is_primary,
            )
        })
        .collect();
    assert_eq!(
        placed,
        [
            ("r2", "https://github.com/test/r2.git", None, true),
            ("r1", "https://github.com/test/r1.git", Some("one"), false),
        ]
    );
}

#[tokio::test]
async fn a_user_reads_only_what_their_scope_admits() {
    let catalog = catalog(
        vec![global("r1"), make_repository_row("r2", "user-2")],
        vec![],
        &[],
    )
    .await;
    let ctx = ScopeContext::new("user-1".to_string(), false);

    let listed: Vec<String> = catalog
        .list(&ctx)
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    assert_eq!(listed, ["ws_repo_r1"]);
    assert!(
        catalog
            .find_by_id("ws_repo_r2", &ctx)
            .await
            .unwrap()
            .is_none()
    );
}

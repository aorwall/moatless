//! Integration tests for the stored side of plugin skills.
//!
//! The point of storing skills at all is that they outlive the process that
//! read them out of git, so these run against a real database rather than the
//! in-memory stub used by the sync unit tests.

use crate::plugin::dao::{PgPluginDao, PluginDao};
use crate::plugin::models::{Plugin, PluginSkill};
use sqlx::PgPool;
use uuid::Uuid;

fn plugin(id: &str) -> Plugin {
    Plugin {
        id: id.to_string(),
        name: format!("plugin-{id}"),
        git_url: format!("https://github.com/acme/{id}"),
        provider: moatless_workspace_types::repository::SourceControlProviderKind::Github,
        synced_version: None,
        synced_at: None,
        disabled_at: None,
        created_at: None,
        updated_at: None,
    }
}

/// A plugin row, as `reconcile_declared` would have written it.
async fn seed(pool: &PgPool, row: &Plugin) {
    sqlx::query("INSERT INTO plugins (id, name, git_url, provider) VALUES ($1, $2, $3, $4)")
        .bind(&row.id)
        .bind(&row.name)
        .bind(&row.git_url)
        .bind(row.provider.as_str())
        .execute(pool)
        .await
        .expect("seed plugin");
}

fn skill(plugin_id: &str, name: &str) -> PluginSkill {
    PluginSkill {
        plugin_id: plugin_id.to_string(),
        name: name.to_string(),
        description: format!("does {name}"),
        path: format!("skills/{name}/SKILL.md"),
    }
}

#[sqlx::test]
async fn stored_skills_outlive_the_reader_that_fetched_them(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    seed(&pool, &plugin("p1")).await;

    dao.replace_skills(
        "p1",
        Some("sha-1".to_string()),
        &[skill("p1", "build-check"), skill("p1", "code-review")],
    )
    .await
    .expect("store skills");

    // A second DAO over the same database stands in for the next process:
    // nothing is carried over in memory.
    let reader = PgPluginDao(pool);
    let stored = reader.list_skills("p1").await.expect("read skills");

    assert_eq!(
        stored.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["build-check", "code-review"],
        "skills come back by name, from storage rather than from git"
    );
    assert_eq!(
        stored.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
        vec!["skills/build-check/SKILL.md", "skills/code-review/SKILL.md"],
        "the path is what a listing points an edit at, so it has to survive the process too"
    );
    assert_eq!(
        reader
            .find_by_id("p1")
            .await
            .expect("find")
            .expect("row")
            .synced_version,
        Some("sha-1".to_string()),
        "the version is what a later sync compares against to avoid a fetch"
    );
}

#[sqlx::test]
async fn a_resync_replaces_the_previous_snapshot_rather_than_adding_to_it(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    seed(&pool, &plugin("p1")).await;

    dao.replace_skills(
        "p1",
        Some("sha-1".to_string()),
        &[skill("p1", "build-check"), skill("p1", "retired")],
    )
    .await
    .expect("first sync");

    dao.replace_skills(
        "p1",
        Some("sha-2".to_string()),
        &[skill("p1", "build-check"), skill("p1", "added")],
    )
    .await
    .expect("second sync");

    let stored = dao.list_skills("p1").await.expect("read skills");
    assert_eq!(
        stored.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["added", "build-check"],
        "a skill deleted upstream must disappear here too, or it stays \
         selectable forever"
    );
}

#[sqlx::test]
async fn skills_are_scoped_to_their_own_plugin(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    seed(&pool, &plugin("p1")).await;
    seed(&pool, &plugin("p2")).await;

    dao.replace_skills("p1", Some("a".to_string()), &[skill("p1", "shared-name")])
        .await
        .expect("store p1 skills");
    dao.replace_skills("p2", Some("b".to_string()), &[skill("p2", "shared-name")])
        .await
        .expect("store p2 skills");

    // Two plugins may legitimately hold a skill of the same name; the primary
    // key is (plugin_id, name), so neither sync clobbers the other.
    assert_eq!(dao.list_skills("p1").await.expect("p1").len(), 1);
    assert_eq!(dao.list_skills("p2").await.expect("p2").len(), 1);

    dao.replace_skills("p1", Some("c".to_string()), &[])
        .await
        .expect("empty p1");
    assert!(dao.list_skills("p1").await.expect("p1").is_empty());
    assert_eq!(
        dao.list_skills("p2").await.expect("p2").len(),
        1,
        "one plugin's resync must not touch another's skills"
    );
}

// ---- Activation records ----

/// A real user row: an activation record's `user_id` is a foreign key, so a
/// personal record cannot be written for somebody who does not exist.
fn declared(name: &str, url: &str) -> moatless_core::config::DeclaredPlugin {
    moatless_core::config::DeclaredPlugin {
        name: name.to_string(),
        git_url: url.to_string(),
        provider: moatless_core::config::plugin_provider_default(),
        activation: None,
        skills: Default::default(),
    }
}

#[sqlx::test]
async fn reconcile_updates_a_changed_url_in_place(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    dao.reconcile_declared(&[declared("general", "https://github.com/acme/general")])
        .await
        .expect("first reconcile");
    let general = dao.list_all().await.expect("list")[0].clone();
    dao.replace_skills(
        &general.id,
        Some("sha-1".to_string()),
        &[skill(&general.id, "a")],
    )
    .await
    .expect("store skills");

    dao.reconcile_declared(&[declared("general", "https://github.com/acme/moved")])
        .await
        .expect("second reconcile");

    let stored = dao.list_all().await.expect("list");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, general.id, "a changed url keeps the row");
    assert_eq!(stored[0].git_url, "https://github.com/acme/moved");
    assert_eq!(stored[0].disabled_at, None);
    assert_eq!(stored[0].synced_version, None, "the next read refetches");
    assert!(
        dao.list_skills(&general.id)
            .await
            .expect("skills")
            .is_empty(),
        "an unreadable new url must not keep serving the old repository's skills"
    );
}

/// Declares `general` and stores a skill, then reconciles with an empty list.
async fn declared_then_removed(dao: &PgPluginDao) -> Plugin {
    dao.reconcile_declared(&[declared("general", "https://github.com/acme/general")])
        .await
        .expect("declare");
    let general = dao.list_all().await.expect("list")[0].clone();
    dao.replace_skills(
        &general.id,
        Some("sha-1".to_string()),
        &[skill(&general.id, "a")],
    )
    .await
    .expect("store skills");
    dao.reconcile_declared(&[]).await.expect("remove");
    general
}

#[sqlx::test]
async fn a_removed_plugin_is_disabled_and_keeps_its_skills(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    let general = declared_then_removed(&dao).await;

    let stored = dao
        .find_by_id(&general.id)
        .await
        .expect("read")
        .expect("kept");
    assert!(stored.disabled_at.is_some());
    assert_eq!(dao.list_skills(&general.id).await.expect("skills").len(), 1);

    let plugins = plugins_over(pool, everyone_on("general"), Vec::new()).await;
    let (picked, removed) =
        crate::plugin::activation::resolve_with_deselected_for(&plugins, None, None)
            .await
            .expect("resolve");
    assert!(picked.is_empty(), "a disabled plugin delivers no skills");
    assert_eq!(
        removed.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        vec![general.id.as_str()],
        "a sandbox already holding it is told to remove it"
    );
}

#[sqlx::test]
async fn reconcile_takes_over_a_same_named_row_and_disables_an_undeclared_one(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    let mut general = plugin("p1");
    general.name = "general".to_string();
    seed(&pool, &general).await;
    seed(&pool, &plugin("p2")).await;

    dao.reconcile_declared(&[declared("general", &general.git_url)])
        .await
        .expect("reconcile");

    let stored = dao.find_by_id("p1").await.expect("read").expect("kept");
    assert_eq!(stored.disabled_at, None, "taking the row over keeps its id");
    let undeclared = dao.find_by_id("p2").await.expect("read").expect("kept");
    assert!(undeclared.disabled_at.is_some());
}

/// Resolves the one sign-in key `key` to `id`.
struct OneAccount {
    key: &'static str,
    id: Uuid,
}

#[async_trait::async_trait]
impl crate::workspace::catalog::AccountLookup for OneAccount {
    async fn account_id(
        &self,
        key: &str,
    ) -> Result<Option<String>, moatless_types::store::StoreError> {
        Ok((key == self.key).then(|| self.id.to_string()))
    }
}

fn everyone_on(plugin: &str) -> Vec<moatless_core::config::DeclaredPlugin> {
    let mut declared = declared(plugin, &format!("https://github.com/acme/{plugin}"));
    declared.activation = Some(moatless_types::plugin::DeclaredActivationFlags {
        enabled: true,
        always: false,
        frontload: false,
    });
    vec![declared]
}

/// `Plugins` over `pool`, with a catalog rebuilt from `plugins` and `users`,
/// resolving `google|1` to [`PERSON`].
async fn plugins_over(
    pool: PgPool,
    plugins: Vec<moatless_core::config::DeclaredPlugin>,
    users: Vec<moatless_types::user::DeclaredUser>,
) -> crate::plugin::Plugins {
    let catalog = crate::workspace::catalog::WorkspaceCatalog::new(
        moatless_core::declared_workspaces::DeclaredWorkspaces::default(),
        crate::plugin::declared::DeclaredActivations::new(&plugins, &users),
        std::sync::Arc::new(crate::repository::dao::PgRepositoryDao(pool.clone())),
        std::sync::Arc::new(OneAccount {
            key: "google|1",
            id: PERSON,
        }),
        None,
    );
    catalog.rebuild().await;
    crate::plugin::Plugins::new(
        std::sync::Arc::new(PgPluginDao(pool)),
        std::sync::Arc::new(catalog),
    )
}

const PERSON: Uuid = Uuid::from_u128(7);

#[sqlx::test]
async fn a_person_declared_in_auth_users_gets_their_frontloaded_skill(pool: PgPool) {
    let dao = PgPluginDao(pool.clone());
    let general = declared("general", "https://github.com/acme/general");
    dao.reconcile_declared(std::slice::from_ref(&general))
        .await
        .expect("declare");
    let id = dao.list_all().await.expect("list")[0].id.clone();
    dao.replace_skills(&id, None, &[skill(&id, "prefs"), skill(&id, "linear")])
        .await
        .expect("store skills");
    let person: moatless_types::user::DeclaredUser = serde_json::from_value(serde_json::json!({
        "identity": "google|1",
        "plugins": {"general": {"skills": {"prefs": {"enabled": true, "frontload": true}}}}
    }))
    .expect("entry");
    let plugins = plugins_over(pool, vec![general], vec![person]).await;

    let theirs = crate::plugin::activation::resolve_for(&plugins, Some(PERSON), None)
        .await
        .expect("resolve");
    let someone_else =
        crate::plugin::activation::resolve_for(&plugins, Some(Uuid::from_u128(8)), None)
            .await
            .expect("resolve");

    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].1.names, vec!["prefs"]);
    assert_eq!(theirs[0].1.frontloaded, vec!["prefs"]);
    assert!(someone_else.is_empty(), "nobody else declared it");
}

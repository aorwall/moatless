//! Mirror configured GitHub organizations into the global registry.
//!
//! Every repository an organization owns is registered, which gives it its
//! default Workspace, and one GitHub reports archived, disabled, transferred
//! or deleted is soft-deleted.
//!
//! A repository is the organization's when its remote's host owner is the
//! organization, whoever registered it.

use std::collections::HashSet;
use std::sync::Arc;

use tracing::info;

use moatless_core::config::WorkspaceSyncConfig;
use moatless_core::db::DbPool;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::source_control::{
    OrganizationListing, OrganizationRepository, SourceControlError,
};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::{Actor, Scope, ScopeContext};
use moatless_types::source_control::{GITHUB_HOST, SourceControlAccount};
use moatless_workspace_types::repository::{RepositoryKind, SourceControlProviderKind};

use super::error::RepositoryError;
use super::models::{Repository, RepositoryPatch};
use super::operations::Repositories;
use super::remote::normalize_remote_url;
use super::schemas::CreateRepositoryRequest;
use crate::workspace::git_sync::GitSyncService;

/// What `GET /repos/{owner}/{name}` says about a repository a listing left out.
#[derive(Debug, PartialEq, Eq)]
enum Unlisted {
    Gone(&'static str),
    /// Still live under the organization, or GitHub's answer proves nothing.
    Kept(String),
}

/// What one organization's listing asks of the registry.
#[derive(Default)]
pub(crate) struct OrgPlan {
    pub(crate) register: Vec<OrganizationRepository>,
    /// A known repository whose default branch or description GitHub reports
    /// differently.
    pub(crate) refresh: Vec<(String, RepositoryPatch)>,
    /// Known repositories the listing reports archived or disabled.
    pub(crate) remove: Vec<String>,
    /// Known repositories the listing leaves out, as `(id, owner, name)`. A
    /// listing can omit a live repository, so each is confirmed before it is
    /// removed.
    pub(crate) unlisted: Vec<(String, String, String)>,
}

/// What one organization's sync did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OrgSyncSummary {
    pub registered: usize,
    pub refreshed: usize,
    pub removed: usize,
    /// Unlisted repositories kept because GitHub did not confirm them gone,
    /// with why.
    pub kept: Vec<(String, String)>,
    /// Repositories a write failed for, with the error.
    pub failed: Vec<(String, String)>,
}

/// Decide what `listed` asks of `known`, every live repository the registry
/// holds.
///
/// Only a global, GitHub-hosted repository whose host owner is `org` is
/// compared, so a user's own registration of an organization repository is
/// never refreshed or removed.
pub(crate) fn plan(org: &str, listed: &[OrganizationRepository], known: &[Repository]) -> OrgPlan {
    let ours: Vec<&Repository> = known
        .iter()
        .filter(|r| r.scope == Scope::Global)
        .filter(|r| {
            r.remote
                .as_ref()
                .and_then(|remote| remote.host_repo.as_ref())
                .is_some_and(|host| {
                    host.host() == GITHUB_HOST && host.owner().eq_ignore_ascii_case(org)
                })
        })
        .collect();
    let url_key = |r: &Repository| {
        r.remote
            .as_ref()
            .map(|remote| normalize_remote_url(&remote.url))
    };

    let mut plan = OrgPlan::default();
    let mut listed_keys = HashSet::new();
    for repo in listed {
        let key = normalize_remote_url(&repo.html_url);
        listed_keys.insert(key.clone());
        let existing = ours
            .iter()
            .find(|r| url_key(r).as_deref() == Some(key.as_str()));
        if repo.archived {
            plan.remove.extend(existing.map(|r| r.id.clone()));
            continue;
        }
        let Some(existing) = existing else {
            // A user's own registration keeps the repository private to them
            // rather than gaining a global twin.
            if !known
                .iter()
                .any(|r| url_key(r).as_deref() == Some(key.as_str()))
            {
                plan.register.push(repo.clone());
            }
            continue;
        };
        let changed = |stored: &Option<String>, reported: &Option<String>| {
            reported.as_ref().is_some_and(|r| !r.is_empty()) && stored != reported
        };
        let patch = RepositoryPatch {
            default_branch: changed(&existing.default_branch, &repo.default_branch)
                .then(|| repo.default_branch.clone()),
            description: changed(&existing.description, &repo.description)
                .then(|| repo.description.clone()),
            ..RepositoryPatch::default()
        };
        if patch.default_branch.is_some() || patch.description.is_some() {
            plan.refresh.push((existing.id.clone(), patch));
        }
    }
    plan.unlisted = ours
        .iter()
        .filter(|r| url_key(r).is_none_or(|key| !listed_keys.contains(&key)))
        .filter_map(|r| {
            let host = r.remote.as_ref()?.host_repo.as_ref()?;
            Some((
                r.id.clone(),
                host.owner().to_string(),
                host.name().to_string(),
            ))
        })
        .collect();
    plan
}

/// Judge `GET /repos/{owner}/{name}`'s answer for an unlisted repository.
///
/// A 404 keeps the row, deliberately: a token that lost access to a private
/// repository gets the same 404 as for a deleted one, and a removal is never
/// restored. GitHub redirects a rename, so another `name` means renamed.
fn judge_unlisted(
    org: &str,
    name: &str,
    answer: Result<Option<OrganizationRepository>, SourceControlError>,
) -> Unlisted {
    match answer {
        Ok(None) => Unlisted::Kept("404: deleted, or hidden from the token".to_string()),
        Ok(Some(repo)) => {
            if repo.archived {
                Unlisted::Gone("archived")
            } else if repo
                .owner_login
                .as_ref()
                .is_some_and(|owner| !owner.eq_ignore_ascii_case(org))
            {
                Unlisted::Gone("transferred")
            } else if !repo.name.eq_ignore_ascii_case(name) {
                Unlisted::Gone("renamed")
            } else {
                Unlisted::Kept("GitHub still serves it; the listing left it out".to_string())
            }
        }
        Err(e) => Unlisted::Kept(e.to_string()),
    }
}

/// Syncs the configured organizations' repositories into the registry.
pub struct OrgSync {
    repositories: Arc<Repositories>,
    git_sync: Arc<GitSyncService>,
    db: DbPool,
    git_host_tokens: Arc<dyn GitHostTokenIssuer>,
    drivers: Arc<SourceControlDrivers>,
    orgs: Vec<String>,
    /// Whose GitHub credential lists the organizations, and who is recorded as
    /// each registration's creator, so `DefaultBranchWatch` reads it with the
    /// same credential.
    acting_user_id: String,
}

impl OrgSync {
    /// `None` when `config` names no organization.
    pub(crate) fn new(
        repositories: Arc<Repositories>,
        git_sync: Arc<GitSyncService>,
        db: DbPool,
        git_host_tokens: Arc<dyn GitHostTokenIssuer>,
        drivers: Arc<SourceControlDrivers>,
        config: &WorkspaceSyncConfig,
    ) -> Option<Self> {
        let acting_user_id = config.github_org_sync_user_id.clone()?;
        if config.github_orgs.is_empty() {
            return None;
        }
        Some(Self {
            repositories,
            git_sync,
            db,
            git_host_tokens,
            drivers,
            orgs: config.github_orgs.clone(),
            acting_user_id,
        })
    }

    /// The organizations this sync lists, in configured order.
    pub fn orgs(&self) -> &[String] {
        &self.orgs
    }

    /// List `org` and apply the [`plan`] it yields.
    ///
    /// A listing that fails changes nothing, and an incomplete one removes
    /// nothing it left out.
    pub async fn sync_org(&self, org: &str) -> Result<OrgSyncSummary, RepositoryError> {
        let token = self.token(org).await?;
        let listing = self.list(org, &token).await?;
        #[expect(clippy::disallowed_methods, reason = "the org sync acts for no caller")]
        let system = ScopeContext::system();
        let known = self.repositories.list_all(&system).await?;
        let mut plan = plan(org, &listing.repositories, &known);

        let mut summary = OrgSyncSummary::default();
        for (id, owner, name) in std::mem::take(&mut plan.unlisted) {
            let verdict = if listing.complete {
                self.confirm_unlisted(org, &owner, &name, &token).await
            } else {
                Unlisted::Kept("the account's listing shows public repositories only".to_string())
            };
            match verdict {
                Unlisted::Gone(why) => {
                    info!(org, repository_id = %id, why, "An unlisted repository is gone");
                    plan.remove.push(id);
                }
                Unlisted::Kept(why) => summary.kept.push((id, why)),
            }
        }

        let admin = ScopeContext::admin(&self.acting_user_id);
        for repo in plan.register {
            match self.register(&admin, &repo).await {
                Ok(true) => summary.registered += 1,
                Ok(false) => {}
                Err(e) => summary.failed.push((repo.html_url, e.to_string())),
            }
        }
        for (id, patch) in plan.refresh {
            match self.repositories.store().update(&id, &patch, &system).await {
                Ok(_) => summary.refreshed += 1,
                Err(e) => summary.failed.push((id, e.to_string())),
            }
        }
        for id in plan.remove {
            let deleted = super::mutations::delete_repository(
                self.repositories.store(),
                &self.db,
                &system,
                id.clone(),
            )
            .await;
            match deleted {
                Ok(()) => {
                    info!(org, repository_id = %id, "Removed a repository the organization no longer has");
                    summary.removed += 1;
                }
                Err(e) => summary.failed.push((id, e.to_string())),
            }
        }
        Ok(summary)
    }

    async fn confirm_unlisted(&self, org: &str, owner: &str, name: &str, token: &str) -> Unlisted {
        let answer = match self.github().await {
            Ok(driver) => {
                driver
                    .source_control
                    .owner_repository(owner, name, token)
                    .await
            }
            Err(e) => Err(e),
        };
        judge_unlisted(org, name, answer)
    }

    /// The GitHub driver: `github_orgs` names GitHub organizations only.
    async fn github(
        &self,
    ) -> Result<Arc<moatless_ports::source_control::SourceControlDriver>, SourceControlError> {
        self.drivers
            .for_host(SourceControlProviderKind::Github, GITHUB_HOST)
            .await
    }

    /// Register `repo` as a global repository, which syncs its Workspaces.
    ///
    /// Returns `false` without writing when the registry holds a soft-deleted
    /// global row for it: a repository an administrator removed, or one this
    /// sync removed when it was archived, stays removed.
    async fn register(
        &self,
        admin: &ScopeContext,
        repo: &OrganizationRepository,
    ) -> Result<bool, RepositoryError> {
        let key = normalize_remote_url(&repo.html_url);
        if self
            .repositories
            .store()
            .exists_by_normalized_remote_url_including_deleted(&key, Scope::Global, None)
            .await?
        {
            return Ok(false);
        }
        super::mutations::create_repository(
            self.repositories.store(),
            &self.git_sync,
            admin,
            CreateRepositoryRequest {
                name: repo.name.clone(),
                kind: RepositoryKind::Remote,
                remote_url: Some(repo.html_url.clone()),
                default_branch: repo.default_branch.clone(),
                description: repo.description.clone().filter(|d| !d.is_empty()),
                provider: Some(SourceControlProviderKind::Github),
                scope: Some(Scope::Global),
            },
        )
        .await?;
        info!(url = %repo.html_url, "Registered a GitHub organization repository");
        Ok(true)
    }

    async fn token(&self, org: &str) -> Result<String, RepositoryError> {
        self.git_host_tokens
            .token(
                &Actor::of(&self.acting_user_id),
                &SourceControlAccount::Github {
                    owner: org.to_string(),
                    repository: None,
                },
            )
            .await
            .map_err(|e| RepositoryError::ProviderError(format!("no GitHub token for {org}: {e}")))
    }

    /// Every repository `org` owns.
    async fn list(&self, org: &str, token: &str) -> Result<OrganizationListing, RepositoryError> {
        self.github()
            .await
            .map_err(super::config_reader::provider_error)?
            .source_control
            .list_owner_repositories(org, token)
            .await
            .map_err(super::config_reader::provider_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::remote::resolve_remote;

    fn listed(name: &str) -> OrganizationRepository {
        OrganizationRepository {
            name: name.to_string(),
            html_url: format!("https://github.com/acme/{name}"),
            archived: false,
            owner_login: Some("acme".to_string()),
            default_branch: Some("main".to_string()),
            description: None,
        }
    }

    fn known(id: &str, url: &str, scope: Scope) -> Repository {
        Repository {
            id: id.to_string(),
            name: id.to_string(),
            kind: RepositoryKind::Remote,
            remote: Some(resolve_remote(
                Some(SourceControlProviderKind::Github),
                url.to_string(),
            )),
            default_branch: Some("main".to_string()),
            description: None,
            provider: Some(SourceControlProviderKind::Github),
            scope,
            owner_user_id: None,
            created_by: None,
            deleted: false,
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn an_unknown_repository_is_registered_and_a_known_one_is_not() {
        let plan = plan(
            "acme",
            &[listed("api"), listed("web")],
            &[known(
                "r1",
                "https://github.com/acme/api.git",
                Scope::Global,
            )],
        );

        let registered: Vec<_> = plan.register.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(registered, ["web"]);
        assert!(plan.refresh.is_empty());
        assert!(plan.remove.is_empty());
    }

    #[test]
    fn an_archived_repository_is_removed_and_an_unlisted_one_is_confirmed() {
        let mut archived = listed("old");
        archived.archived = true;
        let plan = plan(
            "ACME",
            &[listed("api"), archived],
            &[
                known("api", "https://github.com/acme/api", Scope::Global),
                known("old", "https://github.com/acme/old", Scope::Global),
                known("gone", "https://github.com/acme/gone", Scope::Global),
            ],
        );

        assert!(plan.register.is_empty());
        assert_eq!(plan.remove, ["old"]);
        assert_eq!(
            plan.unlisted,
            [("gone".to_string(), "acme".to_string(), "gone".to_string())]
        );
    }

    /// A listing can omit a live repository, so only GitHub's answer for the
    /// repository itself removes it.
    #[test]
    fn an_unlisted_repository_is_gone_only_when_github_says_so() {
        let live = listed("api");
        let mut archived = listed("api");
        archived.archived = true;
        let mut moved = listed("api");
        moved.owner_login = Some("other".to_string());
        let renamed = listed("api-v2");
        let verdict = |answer| matches!(judge_unlisted("acme", "api", answer), Unlisted::Gone(_));
        let forbidden = SourceControlError::Status {
            label: "GitHub",
            status: 403,
            body: String::new(),
        };

        assert!(!verdict(Ok(None)));
        assert!(!verdict(Err(forbidden)));
        assert!(!verdict(Ok(Some(live))));
        assert!(verdict(Ok(Some(archived))));
        assert!(verdict(Ok(Some(moved))));
        assert!(verdict(Ok(Some(renamed))));
    }

    /// The org sync owns the global registrations of its organization only, and
    /// adds none beside a user's registration.
    #[test]
    fn another_owner_or_a_user_registration_is_left_alone() {
        let plan = plan(
            "acme",
            &[listed("api")],
            &[
                known("other", "https://github.com/other/api", Scope::Global),
                known("mine", "https://github.com/acme/api", Scope::User),
            ],
        );

        assert!(plan.register.is_empty());
        assert!(plan.remove.is_empty());
        assert!(plan.unlisted.is_empty());
    }

    #[test]
    fn a_changed_default_branch_or_description_is_refreshed() {
        let mut moved = listed("api");
        moved.default_branch = Some("trunk".to_string());
        moved.description = Some("The API".to_string());
        let mut blank = listed("web");
        blank.description = Some(String::new());

        let plan = plan(
            "acme",
            &[moved, blank],
            &[
                known("api", "https://github.com/acme/api", Scope::Global),
                known("web", "https://github.com/acme/web", Scope::Global),
            ],
        );

        assert_eq!(plan.refresh.len(), 1);
        let (id, patch) = &plan.refresh[0];
        assert_eq!(id, "api");
        assert_eq!(patch.default_branch, Some(Some("trunk".to_string())));
        assert_eq!(patch.description, Some(Some("The API".to_string())));
    }
}

#[cfg(all(test, feature = "db-tests"))]
#[path = "org_sync_db_tests.rs"]
mod db_tests;

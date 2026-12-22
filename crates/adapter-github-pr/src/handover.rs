//! Who a pull request this Adapter opened is left with on GitHub.

use std::time::Duration;

use tracing::warn;

use moatless_adapter_model::registry::Adapters;
use moatless_ports::identity::ProviderIdentityLink;
use moatless_types::adapter::TaskBinding;

use super::adapter::GithubPrAdapter;
use super::api::GithubPrApi;
use super::auth::GithubPrAuth;

/// How long finding the ticket's assignee may hold up the caller, who gives up
/// after 30 seconds.
const TICKET_READ_LIMIT: Duration = Duration::from_secs(10);

/// The pull request to hand over, and the client that opened it.
///
/// Best effort throughout: the pull request already exists, so a refusal is
/// logged rather than returned.
pub(super) struct Handover<'a> {
    pub(super) api: &'a GithubPrApi,
    pub(super) owner: &'a str,
    pub(super) repo: &'a str,
    pub(super) number: u64,
}

impl Handover<'_> {
    /// Request `driver`'s review of the pull request opened for them, and
    /// assign it to `requested`, else to them. Answers as [`Self::assign`].
    pub(super) async fn to_driver(&self, driver: &str, requested: &[String]) -> Vec<String> {
        let driver_alone = [driver.to_string()];
        let assignees = if requested.is_empty() {
            &driver_alone
        } else {
            requested
        };
        let (assigned, review) = tokio::join!(
            self.assign(assignees),
            self.api
                .request_review(self.owner, self.repo, self.number, driver),
        );
        if let Err(e) = review {
            warn!(owner = self.owner, repo = self.repo, number = self.number, driver, error = %e, "Failed to request the driver's review");
        }
        assigned
    }

    /// Assign `logins`, and answer everyone GitHub then lists as assigned;
    /// empty when `logins` is, or when GitHub refused.
    pub(super) async fn assign(&self, logins: &[String]) -> Vec<String> {
        if logins.is_empty() {
            return Vec::new();
        }
        let assigned = self
            .api
            .add_assignees(self.owner, self.repo, self.number, logins)
            .await;
        match assigned {
            Ok(assigned) => {
                if !logins
                    .iter()
                    .all(|login| assigned.iter().any(|a| a.eq_ignore_ascii_case(login)))
                {
                    warn!(
                        owner = self.owner,
                        repo = self.repo,
                        number = self.number,
                        ?logins,
                        ?assigned,
                        "GitHub dropped an assignee it cannot assign"
                    );
                }
                assigned
            }
            Err(e) => {
                warn!(owner = self.owner, repo = self.repo, number = self.number, ?logins, error = %e, "Failed to assign the pull request");
                Vec::new()
            }
        }
    }
}

/// The GitHub login of the person assigned to the issue `task_id` is bound to:
/// whom a bot's pull request goes to when its Task credits nobody.
pub(super) async fn ticket_assignee(
    adapter: &GithubPrAdapter,
    adapters: Option<&Adapters>,
    task_id: Option<&str>,
) -> Option<String> {
    let (adapters, task_id) = (adapters?, task_id?);
    let (Ok(bindings), Ok(users)) = (adapter.require_task_bindings(), adapter.require_users())
    else {
        return None;
    };
    let read = async {
        match bindings.for_task(task_id).await {
            Ok(bindings) => bound_assignee(adapter.auth(), adapters, users, &bindings).await,
            Err(error) => {
                warn!(task_id, %error, "Failed to read the Bindings to assign a pull request from");
                None
            }
        }
    };
    tokio::time::timeout(TICKET_READ_LIMIT, read)
        .await
        .unwrap_or_else(|_| {
            warn!(
                task_id,
                "Gave up finding whom the bound issue is assigned to"
            );
            None
        })
}

/// The first person with a GitHub login that an active Binding's subject is
/// assigned to.
async fn bound_assignee(
    auth: &GithubPrAuth,
    adapters: &Adapters,
    users: &dyn ProviderIdentityLink,
    bindings: &[TaskBinding],
) -> Option<String> {
    for binding in bindings.iter().filter(|binding| binding.is_active()) {
        let kind = binding.adapter_kind.as_str();
        let Some(status) = adapters.binding_status_by_name(kind) else {
            continue;
        };
        let Some(assignee) = status.fetch_binding_assignee(binding).await else {
            continue;
        };
        match users.user_at(kind, &assignee).await {
            Ok(Some(user)) => {
                if let Some(login) = auth.github_login(&user.id.to_string()).await {
                    return Some(login);
                }
            }
            Ok(None) => {}
            Err(error) => {
                warn!(kind, %error, "Failed to read whom a bound issue is assigned to");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests;

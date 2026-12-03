//! Who an inbound pull request event is attributed to.

use tracing::debug;

use moatless_ports::identity::ProviderIdentityLink;
use moatless_types::loops::SubscriptionMatch;

/// The moatless user an inbound event is attributed to, from the first login
/// that has connected its account under `identity_key`.
///
/// The pull request's author stands in for a sender that has not: nobody can
/// link `github-actions[bot]`, and `sent_by` would otherwise credit the rule's
/// run-as user, who had nothing to do with the event.
pub async fn resolve_sender_user(
    identity_key: &str,
    github_login: &str,
    pr_author_login: Option<&str>,
    rule: &SubscriptionMatch,
    users: &dyn ProviderIdentityLink,
) -> String {
    for login in [Some(github_login), pr_author_login]
        .into_iter()
        .flatten()
        .filter(|login| !login.is_empty())
    {
        if let Ok(Some(user_id)) = users.user_with_login(identity_key, login).await {
            return user_id;
        }
    }

    debug!(
        github_login,
        pr_author_login,
        fallback = %rule.effective_user_id(),
        "Neither the sender nor the PR author is mapped, using rule owner"
    );
    rule.effective_user_id().to_string()
}

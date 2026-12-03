//! Where a binding on a GitHub pull request delivers, and the repository a
//! binding names.

use moatless_adapter_model::binding::{BindingContext, BindingDestination};
use moatless_adapter_model::capabilities::AdapterDestinationBuilder;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_adapter_pull_request::subject::PullRequestSubject;

use super::adapter::GithubPrAdapter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GithubRepository {
    owner: String,
    repo: String,
}

impl GithubRepository {
    pub(super) fn from_binding_context(binding: &BindingContext) -> Result<Self, AdapterError> {
        let owner = binding
            .destination_config
            .get("owner")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SharedAdapterError::BadRequest("Missing owner in binding destination_config".into())
            })?;
        let repo = binding
            .destination_config
            .get("repo")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SharedAdapterError::BadRequest("Missing repo in binding destination_config".into())
            })?;
        Ok(Self {
            owner: owner.to_string(),
            repo: repo.to_string(),
        })
    }

    pub(super) fn owner(&self) -> &str {
        &self.owner
    }

    pub(super) fn repo(&self) -> &str {
        &self.repo
    }
}

impl AdapterDestinationBuilder for GithubPrAdapter {
    fn connection_scope_value_from_existing_thread(
        &self,
        source_id: &str,
        _thread_properties: &serde_json::Value,
    ) -> Result<String, AdapterError> {
        source_id
            .split('/')
            .next()
            .filter(|owner| !owner.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                SharedAdapterError::BadRequest(format!(
                    "Invalid GitHub source_id (expected owner/repo): {source_id}"
                ))
                .into()
            })
    }

    fn allow_default_connection_fallback(&self) -> bool {
        false
    }

    fn allow_wildcard_trigger_fallback(&self) -> bool {
        false
    }

    fn binding_destination_from_existing_thread(
        &self,
        _source_id: &str,
        _external_thread_id: &str,
        thread_properties: &serde_json::Value,
        filter_user_id: Option<&str>,
    ) -> Result<BindingDestination, AdapterError> {
        let subject = PullRequestSubject::parse(thread_properties).map_err(|field| {
            SharedAdapterError::BadRequest(format!(
                "thread_properties missing required {}",
                field.name()
            ))
        })?;
        Ok(subject.binding_destination(filter_user_id))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use moatless_identity::auth::test_support::StubProviderTokens;

    use super::*;

    #[tokio::test]
    async fn binding_destination_from_existing_thread_builds_pr_subject() {
        let provider = provider();
        let destination = provider
            .binding_destination_from_existing_thread(
                "foo/bar",
                "",
                &serde_json::json!({
                    "owner": "foo",
                    "repo": "bar",
                    "pr_number": 42,
                }),
                Some("user-1"),
            )
            .unwrap();

        assert_eq!(destination.subject_kind, "pull_request");
        assert_eq!(destination.subject_key, "github:github.com/foo/bar#42");
        assert_eq!(destination.destination_config["owner"], "foo");
        assert_eq!(destination.destination_config["repo"], "bar");
        assert_eq!(destination.destination_config["pr_number"], 42);
        assert_eq!(destination.destination_config["filter_user_id"], "user-1");
        assert_eq!(destination.last_external_event_id, None);
    }

    fn provider() -> GithubPrAdapter {
        GithubPrAdapter::new(
            None,
            "https://app.example.com".to_string(),
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            moatless_identity::git_host_tokens::seam_over(Arc::new(StubProviderTokens::default())),
            moatless_core::config::HttpConfig::default().github,
        )
    }
}

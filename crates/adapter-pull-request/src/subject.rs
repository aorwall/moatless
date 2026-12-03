//! Canonical pull request subject coordinates, on any provider.

use moatless_adapter_model::binding::BindingDestination;
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_types::adapter::TaskBinding;
use moatless_types::pull_request_key;
use moatless_types::source_control::{GITHUB_HOST, PullRequestRef, SourceControlProviderKind};

/// Normalized state kinds a PR can no longer move away from on its own. A
/// reopened PR leaves this set, but only a webhook can tell us so.
pub const TERMINAL_STATE_KINDS: [&str; 2] = ["merged", "closed"];

/// The `task_bindings.subject_kind` this adapter writes.
pub const SUBJECT_KIND: &str = pull_request_key::PULL_REQUEST_SUBJECT_KIND;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestSubject {
    pull_request: PullRequestRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingSubjectField {
    Owner,
    Repo,
    PrNumber,
}

impl MissingSubjectField {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Repo => "repo",
            Self::PrNumber => "pr_number",
        }
    }
}

impl PullRequestSubject {
    /// A pull request on `github.com`, whose coordinates carry no host.
    pub fn github(owner: &str, repo: &str, pr_number: u64) -> Self {
        Self::from_ref(PullRequestRef {
            provider: SourceControlProviderKind::Github,
            host: GITHUB_HOST.to_string(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            number: pr_number,
        })
    }

    pub fn from_ref(pull_request: PullRequestRef) -> Self {
        Self { pull_request }
    }

    pub fn from_thread_properties(value: &serde_json::Value) -> Result<Self, AdapterError> {
        Self::parse(value).map_err(|field| {
            SharedAdapterError::BadRequest(format!(
                "Missing {} in pull request destination",
                field.name()
            ))
            .into()
        })
    }

    pub fn from_binding(binding: &TaskBinding) -> Result<Self, AdapterError> {
        Self::parse(&binding.destination_config).map_err(|field| {
            SharedAdapterError::Internal(format!(
                "Missing {} in binding destination_config",
                field.name()
            ))
            .into()
        })
    }

    pub fn from_destination_config(value: &serde_json::Value) -> Option<Self> {
        Self::parse(value).ok()
    }

    /// A GitHub `owner/repo` matcher and a number.
    pub fn from_source_and_number(source_id: &str, pr_number: u64) -> Result<Self, AdapterError> {
        let (owner, repo) = source_id.split_once('/').ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("Invalid GitHub source_matcher: {source_id}"))
        })?;
        Ok(Self::github(owner, repo, pr_number))
    }

    /// Coordinates without `provider` and `host` are GitHub's, as every
    /// GitHub destination written before other providers was.
    pub fn parse(value: &serde_json::Value) -> Result<Self, MissingSubjectField> {
        let str_field = |name| value.get(name).and_then(serde_json::Value::as_str);
        let owner = str_field("owner").ok_or(MissingSubjectField::Owner)?;
        let repo = str_field("repo").ok_or(MissingSubjectField::Repo)?;
        let pr_number = value
            .get("pr_number")
            .and_then(serde_json::Value::as_u64)
            .ok_or(MissingSubjectField::PrNumber)?;
        let provider = str_field("provider")
            .and_then(|p| p.parse::<SourceControlProviderKind>().ok())
            .unwrap_or(SourceControlProviderKind::Github);
        let host = str_field("host").unwrap_or(GITHUB_HOST);
        Ok(Self::from_ref(PullRequestRef {
            provider,
            host: host.to_ascii_lowercase(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            number: pr_number,
        }))
    }

    pub fn owner(&self) -> &str {
        &self.pull_request.owner
    }

    pub fn repo(&self) -> &str {
        &self.pull_request.repo
    }

    pub const fn pr_number(&self) -> u64 {
        self.pull_request.number
    }

    pub fn provider(&self) -> SourceControlProviderKind {
        self.pull_request.provider
    }

    pub fn host(&self) -> &str {
        &self.pull_request.host
    }

    pub fn pull_request(&self) -> &PullRequestRef {
        &self.pull_request
    }

    /// The `task_bindings.adapter_kind` a binding on it is written under: the
    /// provider's own name, as `AdapterKind` spells it.
    pub fn binding_provider(&self) -> &'static str {
        self.pull_request.provider.as_str()
    }

    /// The `provider_tokens.provider` a login on this pull request's host is
    /// linked under.
    pub fn identity_key(&self) -> String {
        self.pull_request
            .source_control_repo()
            .credential_account()
            .identity_key()
    }

    /// The `subject_key` a binding or message about this pull request is
    /// written under. Every read matches the legacy form too.
    pub fn key(&self) -> String {
        pull_request_key::pull_request_key(&self.pull_request)
    }

    /// `owner/repo#N`, which external event ids and the status key embed
    /// whatever [`Self::key`] writes: a changed id re-delivers an event the
    /// dedupe already saw.
    pub fn legacy_key(&self) -> String {
        pull_request_key::legacy_pull_request_key(
            &self.pull_request.repository(),
            self.pull_request.number,
        )
    }

    pub fn status_key(&self) -> String {
        format!("gh:{}", self.legacy_key())
    }

    pub fn pull_request_url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner(),
            self.repo(),
            self.pr_number()
        )
    }

    pub fn destination_config(&self, filter_user_id: Option<&str>) -> serde_json::Value {
        let mut config = serde_json::json!({
            "provider": self.pull_request.provider,
            "host": self.pull_request.host,
            "owner": self.owner(),
            "repo": self.repo(),
            "pr_number": self.pr_number(),
        });
        if let Some(filter_user_id) = filter_user_id {
            config["filter_user_id"] = serde_json::json!(filter_user_id);
        }
        config
    }

    pub fn binding_destination(&self, filter_user_id: Option<&str>) -> BindingDestination {
        BindingDestination::new(
            SUBJECT_KIND,
            self.key(),
            self.destination_config(filter_user_id),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_thread_properties_and_builds_canonical_values() {
        let subject = PullRequestSubject::from_thread_properties(&serde_json::json!({
            "owner": "acme",
            "repo": "widgets",
            "pr_number": 42,
        }))
        .unwrap();

        assert_eq!(subject.owner(), "acme");
        assert_eq!(subject.repo(), "widgets");
        assert_eq!(subject.pr_number(), 42);
        assert_eq!(subject.binding_provider(), "github");
        assert_eq!(subject.key(), "github:github.com/acme/widgets#42");
        assert_eq!(subject.legacy_key(), "acme/widgets#42");
        assert_eq!(subject.status_key(), "gh:acme/widgets#42");
        assert_eq!(
            subject.pull_request_url(),
            "https://github.com/acme/widgets/pull/42"
        );
        assert_eq!(
            subject.destination_config(Some("user-1")),
            serde_json::json!({
                "provider": "github",
                "host": "github.com",
                "owner": "acme",
                "repo": "widgets",
                "pr_number": 42,
                "filter_user_id": "user-1",
            })
        );
    }

    #[test]
    fn a_forgejo_destination_names_its_host() {
        let subject = PullRequestSubject::from_thread_properties(&serde_json::json!({
            "provider": "forgejo",
            "host": "Git.Example.com:3443",
            "owner": "acme",
            "repo": "widgets",
            "pr_number": 7,
        }))
        .unwrap();
        assert_eq!(subject.binding_provider(), "forgejo");
        assert_eq!(subject.key(), "forgejo:git.example.com:3443/acme/widgets#7");
        assert_eq!(subject.legacy_key(), "acme/widgets#7");
    }

    #[test]
    fn reports_each_malformed_coordinate_fallibly() {
        for (value, expected) in [
            (
                serde_json::json!({"repo": "widgets", "pr_number": 42}),
                "Invalid request: Missing owner in pull request destination",
            ),
            (
                serde_json::json!({"owner": "acme", "pr_number": 42}),
                "Invalid request: Missing repo in pull request destination",
            ),
            (
                serde_json::json!({"owner": "acme", "repo": "widgets"}),
                "Invalid request: Missing pr_number in pull request destination",
            ),
        ] {
            let error = PullRequestSubject::from_thread_properties(&value).unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
    }
}

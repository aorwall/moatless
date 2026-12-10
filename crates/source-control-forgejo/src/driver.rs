//! The Forgejo definition and its factory.

use crate::client::{ForgejoClient, ForgejoVersion};
use crate::credentials::{ForgejoCredentials, InstanceBots};
use crate::events::ForgejoEvents;
use crate::job_logs::{ForgejoJobLogs, WebSignIn};
use crate::policy::ForgejoPolicy;
use crate::pull_requests::ForgejoPullRequests;
use crate::reviews::ForgejoPullRequestReviews;
use crate::source_control::ForgejoSourceControl;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use moatless_core::git_provider::GitProviderError;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::source_control::{DriverFactory, SourceControlDriver, SourceControlError};
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::{
    Capabilities, Definition, RemoteShape, SourceControlProviderKind, Terminology,
};
use tracing::warn;

/// The oldest Forgejo a host may run: 7.0, the first long-term-support
/// release, whose REST surface every call here is written against.
pub const MINIMUM_VERSION: ForgejoVersion = ForgejoVersion { major: 7, minor: 0 };

/// The first Forgejo serving `/actions/runs` over REST; 10 and 11 have only
/// `/actions/tasks` (`docs/guides/forgejo-webhooks.md`).
const ACTIONS_API_VERSION: ForgejoVersion = ForgejoVersion {
    major: 12,
    minor: 0,
};

/// Forgejo's baseline, from T3 Code's Forgejo definition: no thread replies,
/// resolution, drafts, stacks or cross-repository search, and a request for
/// changes needs a summary.
pub fn definition() -> Definition {
    Definition {
        kind: SourceControlProviderKind::Forgejo,
        label: "Forgejo",
        pull_request_segment: "pulls",
        terminology: Terminology {
            short_label: "PR",
            singular: "pull request",
            plural: "pull requests",
        },
        capabilities: Capabilities {
            reply_in_thread: false,
            resolve_thread: false,
            draft: false,
            stacks: false,
            search: false,
            check_runs: false,
            auto_merge: true,
            review_summary_required_on_request_changes: true,
            actions_api: true,
            delete_branch: false,
            range_comments: false,
            reviewer_search: false,
        },
        remote: RemoteShape::AnyHost,
    }
}

/// The baseline narrowed to what `version` serves. An unknown version keeps
/// only what every supported version has.
fn narrowed(mut definition: Definition, version: Option<ForgejoVersion>) -> Definition {
    definition.capabilities.actions_api &= version.is_some_and(|v| v >= ACTIONS_API_VERSION);
    definition
}

/// What a host's config row says about reaching it.
#[derive(Debug, Default)]
pub struct ForgejoHostConfig {
    /// PEM certificates to trust for this host on top of the platform's, for
    /// an instance behind a private CA.
    pub ca_bundle_pem: Option<String>,
    /// Signs the instance bot in to read job logs; `None` serves none.
    pub web_sign_in: Option<WebSignIn>,
}

/// Reads a host's config row; `Ok(None)` for a host with no row, which is
/// still reachable with the platform's roots.
pub type HostConfigs = Arc<
    dyn Fn(
            String,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<
                            Option<ForgejoHostConfig>,
                            Box<dyn std::error::Error + Send + Sync>,
                        >,
                    > + Send,
            >,
        > + Send
        + Sync,
>;

/// Builds one Forgejo instance per host.
pub struct ForgejoDriverFactory {
    definition: Definition,
    timeouts: HttpTimeouts,
    archive_timeout: Duration,
    tokens: Arc<dyn GitHostTokenIssuer>,
    configs: HostConfigs,
    bots: InstanceBots,
}

impl ForgejoDriverFactory {
    /// An archive read is bounded by `archive_timeout`; `bots` names each
    /// host's instance bot.
    pub fn new(
        timeouts: HttpTimeouts,
        archive_timeout: Duration,
        tokens: Arc<dyn GitHostTokenIssuer>,
        configs: HostConfigs,
        bots: InstanceBots,
    ) -> Self {
        Self {
            definition: definition(),
            timeouts,
            archive_timeout,
            tokens,
            configs,
            bots,
        }
    }
}

#[async_trait]
impl DriverFactory for ForgejoDriverFactory {
    fn definition(&self) -> &Definition {
        &self.definition
    }

    /// Fails on an unreadable row or CA bundle, an unreachable host, and a
    /// version below [`MINIMUM_VERSION`]. A host that will not tell its
    /// version is served with the baseline [`narrowed`] to none.
    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
        let transport =
            |source: Box<dyn std::error::Error + Send + Sync>| SourceControlError::Transport {
                label: "Forgejo",
                source,
            };
        let config = (self.configs)(host.to_string())
            .await
            .map_err(transport)?
            .unwrap_or_default();
        let client = ForgejoClient::new(host, self.timeouts, config.ca_bundle_pem.as_deref())
            .map_err(|e| transport(Box::new(e)))?;
        let reported = client.version().await?;
        let version = reported.as_deref().and_then(ForgejoVersion::parse);
        // Gitea reports 1.x and speaks the same API, so a 1.x host is refused
        // only when it is a Forgejo older than 7.0; Gitea gains nothing a
        // version gates.
        let gitea = match version {
            Some(v) if v.major <= 1 => !client.is_forgejo().await?,
            _ => false,
        };
        if let (Some(raw), Some(version)) = (&reported, version)
            && !gitea
            && version < MINIMUM_VERSION
        {
            return Err(SourceControlError::UnsupportedVersion {
                provider: SourceControlProviderKind::Forgejo,
                host: host.to_string(),
                found: raw.clone(),
                minimum: "7.0",
            });
        }
        if version.is_none() {
            warn!(host, reported = ?reported, "Forgejo host reports no readable version");
        }
        let mut reviews = ForgejoPullRequestReviews::new(client.clone());
        if let Some(sign_in) = config.web_sign_in {
            let job_logs = ForgejoJobLogs::new(
                client.clone(),
                self.timeouts,
                config.ca_bundle_pem.as_deref(),
                sign_in,
            )
            .map_err(|e| transport(Box::new(e)))?;
            reviews = reviews.with_job_logs(Arc::new(job_logs));
        }
        let version = version.filter(|v| v.major > 1);
        let definition = narrowed(self.definition.clone(), version);
        let actions = definition.capabilities.actions_api;
        Ok(SourceControlDriver {
            definition,
            host: host.to_string(),
            source_control: Arc::new(ForgejoSourceControl::new(
                client.clone(),
                self.archive_timeout,
            )),
            pull_requests: Some(Arc::new(ForgejoPullRequests::new(client.clone()))),
            pull_request_reviews: Some(Arc::new(reviews)),
            events: Some(Arc::new(ForgejoEvents::new(client.clone(), actions))),
            credentials: Arc::new(ForgejoCredentials {
                tokens: self.tokens.clone(),
                client,
                bots: self.bots.clone(),
            }),
            policy: Arc::new(ForgejoPolicy::new(host)),
        })
    }
}

/// [`GitProviderError`] in the facet's vocabulary, keeping its message.
pub(crate) fn access_error(e: GitProviderError) -> SourceControlError {
    match e {
        GitProviderError::RateLimited { retry_at, .. } => SourceControlError::RateLimited {
            label: "Forgejo",
            retry_at,
        },
        GitProviderError::RepositoryForbidden { host, owner, repo } => {
            SourceControlError::RepositoryForbidden { host, owner, repo }
        }
        GitProviderError::Rejected { status, body, .. } => SourceControlError::Status {
            label: "Forgejo",
            status: status.as_u16(),
            body,
        },
        other => SourceControlError::Transport {
            label: "Forgejo",
            source: Box::new(other),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_gates_the_actions_api() {
        let v = |major, minor| Some(ForgejoVersion { major, minor });
        assert!(!narrowed(definition(), v(11, 0)).capabilities.actions_api);
        assert!(narrowed(definition(), v(12, 0)).capabilities.actions_api);
        assert!(!narrowed(definition(), None).capabilities.actions_api);
        assert!(narrowed(definition(), None).capabilities.auto_merge);
    }
}

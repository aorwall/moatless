//! Forgejo's REST API v1: the one client every Forgejo call in the backend goes
//! through.

use moatless_core::git_provider::GitProviderError;
use moatless_ports::source_control::SourceControlError;
use moatless_source_control::rest::{
    MAX_ERROR_BODY_BYTES, Redirects, Rest, http_client, read_body_prefix,
};
use moatless_types::http::HttpTimeouts;
use moatless_types::source_control::SourceControlRepo;
use reqwest::StatusCode;
use serde::Deserialize;

/// The `operation` a Forgejo API call reports in a [`GitProviderError`].
pub const OPERATION: &str = "Forgejo API";

const JSON: &str = "application/json";

/// The base URL every REST and OAuth call against `host` is built on.
///
/// HTTPS always: `host` is parsed from a Workspace-controlled remote URL, and
/// honouring a scheme from there would let one downgrade the connection its own
/// credential travels over.
pub fn base_url(host: &str) -> String {
    format!("https://{host}")
}

/// `https://{host}/api/v1/repos/{owner}/{name}`, the root of every
/// repository endpoint.
pub fn repo_api(repo: &SourceControlRepo) -> String {
    format!(
        "{}/api/v1/repos/{}/{}",
        base_url(repo.host()),
        repo.owner(),
        repo.name()
    )
}

/// A Forgejo version as `/api/v1/version` reports it, e.g. `11.0.3+gitea-1.22.0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ForgejoVersion {
    pub major: u32,
    pub minor: u32,
}

impl ForgejoVersion {
    /// The leading `major.minor` of `raw`, or `None` when it has none.
    pub fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw
            .trim()
            .trim_start_matches('v')
            .split(['.', '+', '-'])
            .map(str::parse::<u32>);
        let major = parts.next()?.ok()?;
        let minor = parts.next().and_then(Result::ok).unwrap_or(0);
        Some(Self { major, minor })
    }
}

/// The signed-in account a token belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ForgejoUser {
    pub id: i64,
    pub login: String,
}

/// One Forgejo host's REST client, with its own CA bundle when the host row
/// names one.
#[derive(Clone)]
pub struct ForgejoClient {
    host: String,
    rest: Rest,
}

impl ForgejoClient {
    /// A client for `host`, trusting `ca_bundle_pem` on top of the platform's
    /// roots. Fails on an unreadable bundle.
    pub fn new(
        host: &str,
        timeouts: HttpTimeouts,
        ca_bundle_pem: Option<&str>,
    ) -> Result<Self, reqwest::Error> {
        let client = http_client(
            timeouts,
            moatless_core::USER_AGENT,
            ca_bundle_pem,
            Redirects::WithinOrigin,
        )?;
        Ok(Self {
            host: host.to_string(),
            // Forgejo sends no rate-limit headers, so a 429 is retried blind.
            rest: Rest::new(client, "Forgejo", "token").retrying_throttled(),
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub(crate) fn rest(&self) -> &Rest {
        &self.rest
    }

    fn api(&self, path: &str) -> String {
        format!("{}/api/v1/{path}", base_url(&self.host))
    }

    /// The host's version, read anonymously. `Ok(None)` when the host will not
    /// say: an instance requiring sign-in answers 401 or 403.
    pub async fn version(&self) -> Result<Option<String>, SourceControlError> {
        #[derive(Deserialize)]
        struct Version {
            version: String,
        }
        match self
            .rest
            .get_json::<Version>(&self.api("version"), JSON, None)
            .await
        {
            Ok(version) => Ok(version.map(|v| v.version)),
            Err(SourceControlError::Unauthorized { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether the host answers Forgejo's own `/api/forgejo/v1/version`, which
    /// Gitea does not serve: the two report the same `1.x` numbers before
    /// Forgejo 7.0. `false` too when an instance requiring sign-in refuses it.
    pub async fn is_forgejo(&self) -> Result<bool, SourceControlError> {
        let url = format!("{}/api/forgejo/v1/version", base_url(&self.host));
        match self
            .rest
            .get_json::<serde_json::Value>(&url, JSON, None)
            .await
        {
            Ok(answer) => Ok(answer.is_some()),
            Err(SourceControlError::Unauthorized { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The account `token` belongs to, or `None` when the token may not read
    /// it: a personal access token without `read:user` is refused `/user`.
    pub async fn user(&self, token: &str) -> Result<Option<ForgejoUser>, SourceControlError> {
        match self
            .rest
            .get_json(&self.api("user"), JSON, Some(token))
            .await
        {
            Err(SourceControlError::Unauthorized { .. }) => Ok(None),
            other => other,
        }
    }

    /// Whether `token` may push to `owner/repo`, per the repository's
    /// `permissions.push`; `false` when the token cannot see it.
    pub async fn can_push(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<bool, SourceControlError> {
        #[derive(Deserialize)]
        struct Repository {
            #[serde(default)]
            permissions: Option<Permissions>,
        }
        #[derive(Deserialize)]
        struct Permissions {
            #[serde(default)]
            push: bool,
        }
        let repository = self
            .rest
            .get_json::<Repository>(
                &self.api(&format!("repos/{owner}/{repo}")),
                JSON,
                Some(token),
            )
            .await?;
        Ok(repository
            .and_then(|r| r.permissions)
            .is_some_and(|p| p.push))
    }

    /// Check that `token` still authenticates against the host.
    ///
    /// Probes `GET /api/v1/repos/search`, not `/api/v1/user`: a
    /// `read:repository` token can't reach `user`, so that check would reject
    /// every correctly-scoped token. The endpoint answers 200 unauthenticated,
    /// so only an outright rejection counts.
    pub async fn validate_token(&self, token: &str) -> Result<(), GitProviderError> {
        self.check(&self.api("repos/search?limit=1"), token, None)
            .await
    }

    /// Check whether `token` can read `owner/repo`, through
    /// `GET /api/v1/repos/{owner}/{repo}`.
    ///
    /// A repository the token cannot see answers 404 rather than 403, so both
    /// are [`GitProviderError::RepositoryForbidden`].
    pub async fn check_repo_access(
        &self,
        token: &str,
        owner: &str,
        repo: &str,
    ) -> Result<(), GitProviderError> {
        self.check(
            &self.api(&format!("repos/{owner}/{repo}")),
            token,
            Some((owner, repo)),
        )
        .await
    }

    /// GET `url` as `token`, keeping the host's own status and a bounded body
    /// on failure. With `repository`, a 403 or 404 means no access to it.
    async fn check(
        &self,
        url: &str,
        token: &str,
        repository: Option<(&str, &str)>,
    ) -> Result<(), GitProviderError> {
        let unreachable = |source| GitProviderError::Unreachable {
            operation: OPERATION,
            source,
        };
        let client = self.rest.client();
        let response = client
            .get(url)
            .header("Authorization", self.rest.authorization(token))
            .header("Accept", JSON)
            .send()
            .await
            .map_err(unreachable)?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        if let Some((owner, repo)) = repository
            && (status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN)
        {
            return Err(GitProviderError::RepositoryForbidden {
                host: self.host.clone(),
                owner: owner.to_string(),
                repo: repo.to_string(),
            });
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(GitProviderError::RateLimited {
                operation: OPERATION,
                retry_at: None,
            });
        }
        // 401 and every 5xx keep the host's own answer: a rejected token and an
        // instance in trouble are different remedies from "no access to this repo".
        Err(GitProviderError::Rejected {
            operation: OPERATION,
            status,
            body: read_body_prefix(response, MAX_ERROR_BODY_BYTES).await,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_reads_its_leading_major_and_minor() {
        let v = |major, minor| Some(ForgejoVersion { major, minor });
        assert_eq!(ForgejoVersion::parse("11.0.3+gitea-1.22.0"), v(11, 0));
        assert_eq!(ForgejoVersion::parse("v7.0.12"), v(7, 0));
        assert_eq!(ForgejoVersion::parse("1.22.6"), v(1, 22));
        assert_eq!(ForgejoVersion::parse("12"), v(12, 0));
        assert_eq!(ForgejoVersion::parse("dev"), None);
        assert!(ForgejoVersion::parse("10.1.0") > ForgejoVersion::parse("9.9.9"));
    }
}

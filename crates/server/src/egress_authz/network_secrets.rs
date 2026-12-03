//! Network secrets in a zone request: each placeholder in a
//! [`CREDENTIAL_HEADERS`] header, or in the decoded credentials of
//! `Authorization: Basic`, becomes its secret's value, for a host the secret is
//! bound to.

use moatless_core::token_keys::TokenKeys;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

use moatless_ports::identity::{SecretResolver, SecretValue};
use moatless_sandbox_control::secrets::resolve_task_actor;
use moatless_workspace_ports::WorkspaceResolver;
use sandbox_proto::auth::{
    NETWORK_SECRET_PREFIX, parse_network_secret_placeholder, verify_network_secret_placeholder,
};
use tokio::time::Instant;

use super::service::{ZoneRequest, host_only};
use crate::proxy::caller::SandboxScope;

/// How long a resolved secret is reused, so a changed value or binding takes
/// effect within this long.
const SECRET_CACHE_TTL: Duration = Duration::from_secs(30);
/// Entries held before the cache is emptied.
const SECRET_CACHE_CAPACITY: usize = 4096;

/// The only headers a placeholder is swapped in. Deliberately not any header:
/// the gateway access log prints `user-agent` and `x-forwarded-for`, and an
/// upstream may echo a header back, either of which hands the agent the value.
pub(crate) const CREDENTIAL_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "api-key",
    "private-token",
    "x-goog-api-key",
];

/// Why a request's placeholders cannot be swapped.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SwapError {
    #[error(
        "A network secret placeholder is in the URL or the body; the gateway replaces it only \
         in a request header"
    )]
    OutsideHeaders,
    #[error(
        "A network secret placeholder is in the {0} header; the gateway replaces it only in \
         Authorization, X-Api-Key, Api-Key, Private-Token or X-Goog-Api-Key"
    )]
    NotCredentialHeader(String),
    #[error("{0} is not a network secret placeholder this sandbox was given")]
    Unknown(String),
    #[error("The network secret {key} is not bound to {host}")]
    HostNotAllowed { key: String, host: String },
    #[error("Failed to read the network secret {0}")]
    Lookup(String),
}

impl SwapError {
    /// The `outcome` label of `moatless_network_secret_total`.
    pub(crate) fn outcome(&self) -> &'static str {
        match self {
            Self::OutsideHeaders => "secret_outside_headers",
            Self::NotCredentialHeader(_) => "secret_not_credential_header",
            Self::Unknown(_) => "secret_unknown",
            Self::HostNotAllowed { .. } => "secret_host_not_allowed",
            Self::Lookup(_) => "lookup_failed",
        }
    }
}

/// The headers to overwrite, and the keys whose values they carry.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Swap {
    pub headers: Vec<(String, String)>,
    pub keys: Vec<String>,
}

type CacheEntry = (Instant, Option<SecretValue>);

/// Resolves network secrets for zone requests.
pub(crate) struct NetworkSecrets {
    secrets: Arc<dyn SecretResolver>,
    workspaces: Arc<dyn WorkspaceResolver>,
    /// `TASK_TOKEN_SECRET`; `None` makes every placeholder unknown.
    task_token_keys: Option<TokenKeys>,
    /// By `(user, key)`. A miss is held too; an error is not.
    cache: Mutex<HashMap<(String, String), CacheEntry>>,
}

impl NetworkSecrets {
    pub(crate) fn new(
        secrets: Arc<dyn SecretResolver>,
        workspaces: Arc<dyn WorkspaceResolver>,
        task_token_keys: Option<TokenKeys>,
    ) -> Self {
        Self {
            secrets,
            workspaces,
            task_token_keys,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// [`Self::swap`]'s answer where no network secret can resolve: any
    /// placeholder is refused, and a request with none passes unchanged.
    pub(crate) fn refuse_any(request: &ZoneRequest) -> Result<Option<Swap>, SwapError> {
        outside_headers(request)?;
        match request.headers.iter().find_map(|(name, value)| {
            let carrier = Carrier::of(name, value)?;
            placeholders(carrier.text().as_bytes())
                .next()
                .map(str::to_string)
        }) {
            Some(placeholder) => Err(SwapError::Unknown(placeholder)),
            None => Ok(None),
        }
    }

    /// The header values of `request` with each placeholder replaced, or
    /// `None` when no header holds one.
    pub(crate) async fn swap(
        &self,
        scope: &SandboxScope,
        request: &ZoneRequest,
    ) -> Result<Option<Swap>, SwapError> {
        outside_headers(request)?;
        let carrying: Vec<(&String, Carrier)> = request
            .headers
            .iter()
            .filter_map(|(name, value)| Some((name, Carrier::of(name, value)?)))
            .collect();
        if carrying.is_empty() {
            return Ok(None);
        }

        let actor = resolve_task_actor(
            Some(&self.workspaces),
            Some(&scope.workspace),
            scope.run_as.as_deref(),
            &scope.user,
        )
        .await;
        let mut values: HashMap<String, String> = HashMap::new();
        let mut keys = Vec::new();
        for (_, carrier) in &carrying {
            for placeholder in placeholders(carrier.text().as_bytes()) {
                if values.contains_key(placeholder) {
                    continue;
                }
                let key = self
                    .task_token_keys
                    .iter()
                    .flat_map(TokenKeys::all)
                    .find_map(|secret| {
                        verify_network_secret_placeholder(secret, &scope.sandbox, placeholder)
                    })
                    .ok_or_else(|| SwapError::Unknown(placeholder.to_string()))?;
                let secret = self
                    .lookup(actor.user_id(), key)
                    .await?
                    .ok_or_else(|| SwapError::Unknown(placeholder.to_string()))?;
                if !bound_to(&secret.allowed_hosts, &request.host) {
                    return Err(SwapError::HostNotAllowed {
                        key: key.to_string(),
                        host: request.host.clone(),
                    });
                }
                values.insert(placeholder.to_string(), secret.value);
                keys.push(key.to_string());
            }
        }

        let headers = carrying
            .into_iter()
            .map(|(name, carrier)| {
                let swapped = values
                    .iter()
                    .fold(carrier.text().to_string(), |acc, (placeholder, secret)| {
                        acc.replace(placeholder.as_str(), secret)
                    });
                (name.clone(), carrier.render(&swapped))
            })
            .collect();
        Ok(Some(Swap { headers, keys }))
    }

    /// The secret that answers `key` for `user`, through the cache.
    async fn lookup(&self, user: &str, key: &str) -> Result<Option<SecretValue>, SwapError> {
        let cache_key = (user.to_string(), key.to_string());
        let now = Instant::now();
        if let Some((at, secret)) = self.lock().get(&cache_key)
            && now.duration_since(*at) < SECRET_CACHE_TTL
        {
            return Ok(secret.clone());
        }
        let secret = self
            .secrets
            .plaintext_one(user, key)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, user, key, "Failed to read a network secret");
                SwapError::Lookup(key.to_string())
            })?
            // A plain secret of the key answers with no hosts: never swapped.
            .filter(|secret| !secret.allowed_hosts.is_empty());
        let mut cache = self.lock();
        if cache.len() >= SECRET_CACHE_CAPACITY {
            cache.clear();
        }
        cache.insert(cache_key, (now, secret.clone()));
        Ok(secret)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), CacheEntry>> {
        // reason: the map holds no invariant a panicking writer could break.
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A header value holding a placeholder, as the text the placeholder sits in.
enum Carrier {
    Plain(String),
    /// The decoded `user:password` of an `Authorization: Basic` value: a
    /// client given a placeholder as its password sends it base64-encoded.
    Basic(String),
}

impl Carrier {
    /// `None` for a pseudo-header or a value with no placeholder.
    fn of(name: &str, value: &str) -> Option<Self> {
        if name.starts_with(':') {
            return None;
        }
        if placeholders(value.as_bytes()).next().is_some() {
            return Some(Self::Plain(value.to_string()));
        }
        let decoded = basic_credentials(name, value)?;
        let carries = placeholders(decoded.as_bytes()).next().is_some();
        carries.then_some(Self::Basic(decoded))
    }

    fn text(&self) -> &str {
        match self {
            Self::Plain(text) | Self::Basic(text) => text,
        }
    }

    /// The header value carrying `swapped` in place of [`Self::text`].
    fn render(&self, swapped: &str) -> String {
        match self {
            Self::Plain(_) => swapped.to_string(),
            Self::Basic(_) => format!("Basic {}", STANDARD.encode(swapped)),
        }
    }
}

/// Decodes Basic credentials with or without `=` padding, as clients send both.
const BASIC_DECODER: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The decoded credentials of an `Authorization: Basic` header, or `None`.
fn basic_credentials(name: &str, value: &str) -> Option<String> {
    if !name.eq_ignore_ascii_case("authorization") {
        return None;
    }
    let (scheme, encoded) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    // reason: an undecodable value is sent on as is; the upstream refuses it,
    // and a placeholder it may hold is not a secret.
    String::from_utf8(BASIC_DECODER.decode(encoded.trim()).ok()?).ok()
}

/// Refuses a placeholder in the path, query string included, or the body,
/// which the gateway would send on unchanged, and one in a header outside
/// [`CREDENTIAL_HEADERS`].
fn outside_headers(request: &ZoneRequest) -> Result<(), SwapError> {
    if placeholders(request.path.as_bytes()).next().is_some()
        || placeholders(&request.body).next().is_some()
    {
        return Err(SwapError::OutsideHeaders);
    }
    match request.headers.iter().find(|(name, value)| {
        !name.starts_with(':')
            && !CREDENTIAL_HEADERS.contains(&name.as_str())
            && placeholders(value.as_bytes()).next().is_some()
    }) {
        Some((name, _)) => Err(SwapError::NotCredentialHeader(name.clone())),
        None => Ok(()),
    }
}

/// Each run of `[A-Za-z0-9_]` in `bytes` that starts with `msk_` and has a
/// placeholder's shape.
fn placeholders(bytes: &[u8]) -> impl Iterator<Item = &str> {
    let token = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    bytes
        .split(move |b| !token(b))
        .filter(|run| run.starts_with(NETWORK_SECRET_PREFIX.as_bytes()))
        .filter_map(|run| std::str::from_utf8(run).ok())
        .filter(|run| parse_network_secret_placeholder(run).is_some())
}

/// True iff `authority` is one of `allowed`. An entry with a port matches
/// that port only; one without matches the host on any port.
fn bound_to(allowed: &[String], authority: &str) -> bool {
    let authority = authority.to_ascii_lowercase();
    let host = host_only(&authority);
    allowed.iter().any(|entry| {
        if entry.contains(':') {
            *entry == authority
        } else {
            entry == host
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_placeholder_is_found_inside_a_header_url_or_json() {
        let found: Vec<&str> = placeholders(
            b"Bearer msk_LINEAR_API_KEY_0123456789abcdef, {\"k\":\"msk_B_0123456789abcdef\"}",
        )
        .collect();
        assert_eq!(
            found,
            [
                "msk_LINEAR_API_KEY_0123456789abcdef",
                "msk_B_0123456789abcdef"
            ]
        );
        assert_eq!(placeholders(b"/v1?k=msk_A_0123456789abcdef&x=1").count(), 1);
        assert_eq!(placeholders(b"msk_A_0123456789abcdefff").count(), 0);
        assert_eq!(placeholders(b"Bearer lin_api_x").count(), 0);
    }

    #[test]
    fn a_binding_with_a_port_matches_that_port_only() {
        let allowed = vec!["api.linear.app".to_string(), "x.example:8443".to_string()];
        assert!(bound_to(&allowed, "api.linear.app"));
        assert!(bound_to(&allowed, "API.linear.app:443"));
        assert!(bound_to(&allowed, "x.example:8443"));
        assert!(!bound_to(&allowed, "x.example"));
        assert!(!bound_to(&allowed, "x.example:443"));
        assert!(!bound_to(&allowed, "evil.example"));
    }
}

//! Route secrets in a zone request: each placeholder in a
//! [`CREDENTIAL_HEADERS`] header, or in the decoded credentials of
//! `Authorization: Basic`, becomes its route secret's value, for a request
//! its route admits. A valid placeholder anywhere else refuses the request
//! rather than going out unchanged.

use moatless_core::egress_zones::EgressZone;
use moatless_core::proxy_rules::{Caller, NormalPath, RuleSet, Verdict};
use moatless_core::token_keys::TokenKeys;
use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

use sandbox_proto::auth::{
    NETWORK_SECRET_PREFIX, parse_network_secret_placeholder, verify_network_secret_placeholder,
};

use super::service::{ZoneRequest, host_only};
use crate::proxy::caller::SandboxScope;
use crate::secret_refs::SecretRefs;

/// The only headers a placeholder is swapped in, deliberately rather than any
/// header: a header a log prints or an upstream echoes back hands the agent
/// the value, and real APIs do not echo their own credential header.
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
    #[error("{0} is not the placeholder of a route secret of this sandbox's zone")]
    Unknown(String),
    /// A valid placeholder on a request outside its secret's binding.
    #[error("The network secret {key} is not bound to {target}")]
    Misuse { key: String, target: String },
    #[error(
        "The network secret {key} is bound to request rules, and this path has a dot segment, \
         an empty segment, a backslash or an encoded separator"
    )]
    AmbiguousPath { key: String },
    /// A credential header with no placeholder, where a route secret's rules
    /// bind the host: sent on, it would reach the upstream past those rules.
    #[error(
        "The {header} header carries a credential of its own; {host} admits only a network \
         secret placeholder there"
    )]
    CallerCredential { header: String, host: String },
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
            Self::Misuse { .. } => "network_secret_misuse",
            Self::AmbiguousPath { .. } => "secret_ambiguous_path",
            Self::CallerCredential { .. } => "caller_credential",
            Self::Lookup(_) => "lookup_failed",
        }
    }

    /// The key whose placeholder the request misused, for the refusal log.
    pub(crate) fn key(&self) -> Option<&str> {
        match self {
            Self::Misuse { key, .. } | Self::AmbiguousPath { key } => Some(key),
            _ => None,
        }
    }
}

/// The headers to overwrite, and the keys whose values they carry.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Swap {
    pub headers: Vec<(String, String)>,
    pub keys: Vec<String>,
}

/// A route secret's value and the requests its route admits.
struct RouteValue {
    value: String,
    host: String,
    /// `None` admits any request to `host`.
    rules: Option<RuleSet>,
}

/// Resolves route secrets for zone requests.
pub(crate) struct NetworkSecrets {
    /// `TASK_TOKEN_SECRET`; `None` makes every placeholder unknown.
    task_token_keys: Option<TokenKeys>,
    /// Route secret values, read per request rather than cached, so a
    /// rotated Secret takes effect as soon as Kubernetes updates the mount.
    secret_refs: SecretRefs,
}

impl NetworkSecrets {
    pub(crate) fn new(task_token_keys: Option<TokenKeys>, secret_refs: SecretRefs) -> Self {
        Self {
            task_token_keys,
            secret_refs,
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
        zone: &EgressZone,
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

        let mut values: HashMap<String, String> = HashMap::new();
        let mut keys = Vec::new();
        for (_, carrier) in &carrying {
            for placeholder in placeholders(carrier.text().as_bytes()) {
                if values.contains_key(placeholder) {
                    continue;
                }
                let key = self.key_of(scope, placeholder)?;
                if NEVER_SWAPPED_METHODS
                    .iter()
                    .any(|method| request.method.eq_ignore_ascii_case(method))
                {
                    return Err(SwapError::Misuse {
                        key: key.to_string(),
                        target: request.method.clone(),
                    });
                }
                let secret = self
                    .resolve(zone, key, request)
                    .await?
                    .ok_or_else(|| SwapError::Unknown(placeholder.to_string()))?;
                bound_to(key, &secret, request)?;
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

    /// Refuses every placeholder in `request`'s headers as misused on a
    /// `/proxy/{service}` route, which carries the service's own credential.
    pub(crate) fn refuse_on_service_route(
        &self,
        scope: &SandboxScope,
        request: &ZoneRequest,
    ) -> Result<(), SwapError> {
        outside_headers(request)?;
        for (name, value) in &request.headers {
            let Some(carrier) = Carrier::of(name, value) else {
                continue;
            };
            if let Some(placeholder) = placeholders(carrier.text().as_bytes()).next() {
                return Err(SwapError::Misuse {
                    key: self.key_of(scope, placeholder)?.to_string(),
                    target: format!("the service route {}", request.path),
                });
            }
        }
        Ok(())
    }

    /// The key `placeholder` names, if it was made for `scope`'s Sandbox.
    fn key_of<'p>(&self, scope: &SandboxScope, placeholder: &'p str) -> Result<&'p str, SwapError> {
        self.task_token_keys
            .iter()
            .flat_map(TokenKeys::all)
            .find_map(|secret| {
                verify_network_secret_placeholder(secret, &scope.sandbox, placeholder)
            })
            .ok_or_else(|| SwapError::Unknown(placeholder.to_string()))
    }

    /// The route secret of `zone` that answers `key` on `request`, or `None`
    /// when the zone declares no route secret of `key`.
    ///
    /// A key the zone declares only on other hosts is misused here, so one
    /// placeholder never means two secrets.
    async fn resolve(
        &self,
        zone: &EgressZone,
        key: &str,
        request: &ZoneRequest,
    ) -> Result<Option<RouteValue>, SwapError> {
        let mut declared = zone.route_secrets_for(key).peekable();
        if declared.peek().is_none() {
            return Ok(None);
        }
        let host = host_only(&request.host);
        let route = declared
            .find(|secret| secret.host.eq_ignore_ascii_case(host))
            .ok_or_else(|| SwapError::Misuse {
                key: key.to_string(),
                target: request.host.clone(),
            })?;
        let value = self
            .secret_refs
            .read(&route.secret_ref)
            .await
            .map_err(|e| {
                tracing::warn!(
                    error = %e,
                    key,
                    secret = %route.secret_ref.name,
                    "Failed to read a route secret"
                );
                SwapError::Lookup(key.to_string())
            })?;
        let rules = if route.rules.is_empty() {
            None
        } else {
            Some(route.rule_set().map_err(|e| {
                tracing::error!(error = %e, key, "A route secret's rules do not parse");
                SwapError::Lookup(key.to_string())
            })?)
        };
        Ok(Some(RouteValue {
            value,
            host: route.host.clone(),
            rules,
        }))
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

/// Refuses a [`CREDENTIAL_HEADERS`] header holding no placeholder on a host
/// where a route secret of `zone` has rules, deliberately not where none has:
/// such a route admits every request to its host, so a caller's own token
/// there gets past no rule, and tasks send minted tokens to those hosts.
pub(crate) fn caller_credential(zone: &EgressZone, request: &ZoneRequest) -> Result<(), SwapError> {
    let host = host_only(&request.host);
    let ruled = zone
        .route_secrets
        .iter()
        .any(|secret| !secret.rules.is_empty() && secret.host.eq_ignore_ascii_case(host));
    if !ruled {
        return Ok(());
    }
    match request.headers.iter().find(|(name, value)| {
        CREDENTIAL_HEADERS
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h))
            && Carrier::of(name, value).is_none()
    }) {
        Some((name, _)) => Err(SwapError::CallerCredential {
            header: name.to_ascii_lowercase(),
            host: host.to_string(),
        }),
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

/// Methods a placeholder is never swapped on: `TRACE` echoes the request's
/// headers back, value included, and `OPTIONS` needs no credential.
const NEVER_SWAPPED_METHODS: [&str; 2] = ["TRACE", "OPTIONS"];

/// Refuses `request` unless `secret`'s host and rules admit it, the rules
/// matched with no caller; a body rule refuses a body the gateway cut short.
fn bound_to(key: &str, secret: &RouteValue, request: &ZoneRequest) -> Result<(), SwapError> {
    let misuse = |target: String| SwapError::Misuse {
        key: key.to_string(),
        target,
    };
    if !host_bound(std::slice::from_ref(&secret.host), &request.host) {
        return Err(misuse(request.host.clone()));
    }
    let Some(rules) = &secret.rules else {
        return Ok(());
    };
    let ambiguous = || SwapError::AmbiguousPath {
        key: key.to_string(),
    };
    let raw = request.path.split('?').next().unwrap_or_default();
    if ambiguous_path(raw) {
        return Err(ambiguous());
    }
    let path = NormalPath::parse(&request.path).map_err(|_| ambiguous())?;
    let target = format!("{} {}", request.method, path.as_str());
    match rules.check(
        &request.method,
        &path,
        Caller::default(),
        request.body_complete.then_some(request.body.as_slice()),
    ) {
        Verdict::Allow(_) => Ok(()),
        Verdict::NoRule => Err(misuse(target)),
        Verdict::BodyRefused(_) => Err(misuse(format!("{target} with this body"))),
        Verdict::QueryRefused(_) => Err(misuse(format!("{target} with this query"))),
    }
}

/// True iff `path` could name another path to the upstream than it does to
/// the prefix match. Deliberately refused rather than normalised: upstreams
/// disagree on how they decode these.
fn ambiguous_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    path.contains('\\')
        || ["%2e", "%2f", "%5c"]
            .iter()
            .any(|escape| lower.contains(escape))
        // `..;/`: Tomcat, Jetty and Spring drop a `;` parameter before
        // they resolve dot segments.
        || path
            .split('/')
            .map(|segment| segment.split(';').next().unwrap_or_default())
            .any(|segment| segment == "." || segment == "..")
}

/// True iff `authority` is one of `allowed`. An entry with a port matches
/// that port only; one without matches the host on any port.
fn host_bound(allowed: &[String], authority: &str) -> bool {
    let authority = authority.to_ascii_lowercase();
    let host = host_only(&authority);
    // `host_only` drops a root dot, so take the port off the same way and match
    // the dot-stripped host, rather than `*entry == authority`: that would let
    // `host.:443` miss a `host:443` entry.
    let port = authority.rsplit_once(':').and_then(|(name, port)| {
        (!name.ends_with(':') && port.bytes().all(|b| b.is_ascii_digit())).then_some(port)
    });
    allowed.iter().any(|entry| match entry.rsplit_once(':') {
        Some((entry_host, entry_port))
            if !entry_host.ends_with(':') && entry_port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            entry_host == host && port == Some(entry_port)
        }
        _ => entry == host,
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
        assert!(host_bound(&allowed, "api.linear.app"));
        assert!(host_bound(&allowed, "API.linear.app:443"));
        assert!(host_bound(&allowed, "x.example:8443"));
        assert!(!host_bound(&allowed, "x.example"));
        assert!(!host_bound(&allowed, "x.example:443"));
        assert!(!host_bound(&allowed, "evil.example"));
        // A root dot on the authority matches the same entry with or without a port.
        assert!(host_bound(&allowed, "api.linear.app."));
        assert!(host_bound(&allowed, "x.example.:8443"));
        assert!(!host_bound(&allowed, "x.example.:443"));
    }

    #[test]
    fn dot_segments_backslashes_and_encoded_separators_are_ambiguous() {
        for path in [
            "/v1/../admin",
            "/v1/./x",
            "/v1/..",
            "/v1\\admin",
            "/v1%2fadmin",
            "/v1/%2E%2E/admin",
            "/v1%5cadmin",
            "/v1/issues/..;/admin",
            "/v1/.;/x",
        ] {
            assert!(ambiguous_path(path), "{path}");
        }
        for path in ["/v1/issues", "/v1/a..b", "/v1/.well-known", "/v1/%20x"] {
            assert!(!ambiguous_path(path), "{path}");
        }
    }
}

//! What a network secret may be bound to: its hosts, methods and paths, each
//! normalised and checked before it is stored.

use super::error::SecretError;
use moatless_types::secret::SecretKind;

const MAX_ALLOWED_HOSTS: usize = 16;

/// Lowercases, sorts and de-duplicates `hosts`, refusing any that is not a
/// DNS name with an optional `:port`.
pub fn normalize_allowed_hosts(hosts: &[String]) -> Result<Vec<String>, SecretError> {
    if hosts.len() > MAX_ALLOWED_HOSTS {
        return Err(SecretError::BadRequest(format!(
            "a secret may name at most {MAX_ALLOWED_HOSTS} hosts"
        )));
    }
    let mut normalized = hosts
        .iter()
        .map(|host| {
            let host = host.trim().to_ascii_lowercase();
            if is_valid_allowed_host(&host) {
                Ok(host)
            } else {
                Err(SecretError::BadRequest(format!(
                    "allowed host must be a DNS name with an optional :port, \
                     with no scheme, path or wildcard: {host}"
                )))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

fn is_valid_allowed_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if let Some(port) = port
        && !(port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0))
    {
        return false;
    }
    if name.is_empty() || name.len() > 253 || !name.contains('.') {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

/// The methods a network secret may be limited to. Deliberately not `TRACE`,
/// `OPTIONS` or `CONNECT`: the zone check never swaps on those, since `TRACE`
/// reflects the headers it was sent.
const BINDABLE_METHODS: [&str; 6] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"];
const MAX_ALLOWED_PATHS: usize = 16;
const MAX_ALLOWED_PATH_CHARS: usize = 256;

/// Uppercases, sorts and de-duplicates `methods`, refusing any not in
/// [`BINDABLE_METHODS`].
pub(super) fn normalize_allowed_methods(methods: &[String]) -> Result<Vec<String>, SecretError> {
    let mut normalized = methods
        .iter()
        .map(|method| {
            let method = method.trim().to_ascii_uppercase();
            if BINDABLE_METHODS.contains(&method.as_str()) {
                Ok(method)
            } else {
                Err(SecretError::BadRequest(format!(
                    "allowed method must be one of {}: {method}",
                    BINDABLE_METHODS.join(", ")
                )))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

/// Sorts and de-duplicates `paths`, refusing any that is not a plain absolute path.
///
/// No query, wildcard, `%`-escape, backslash, `;` or dot segment, so a path
/// means what the zone check's literal prefix match takes it to mean. A
/// trailing `/` is dropped: the match is at a `/` boundary anyway.
pub(super) fn normalize_allowed_paths(paths: &[String]) -> Result<Vec<String>, SecretError> {
    if paths.len() > MAX_ALLOWED_PATHS {
        return Err(SecretError::BadRequest(format!(
            "a secret may name at most {MAX_ALLOWED_PATHS} paths"
        )));
    }
    let mut normalized = paths
        .iter()
        .map(|path| {
            let path = path.trim();
            let plain = path.starts_with('/')
                && path.len() <= MAX_ALLOWED_PATH_CHARS
                && path.bytes().all(|b| {
                    b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'*' | b'%' | b'\\' | b';')
                })
                && !path
                    .split('/')
                    .any(|segment| segment == "." || segment == "..");
            if plain {
                Ok(match path.trim_end_matches('/') {
                    "" => "/".to_string(),
                    trimmed => trimmed.to_string(),
                })
            } else {
                Err(SecretError::BadRequest(format!(
                    "allowed path must be an absolute path prefix such as /v1/issues, \
                     with no query, wildcard, %-escape, backslash, ; or dot segment: {path}"
                )))
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    normalized.sort();
    normalized.dedup();
    Ok(normalized)
}

/// Refuses methods or paths on a secret with no hosts, which they could not
/// narrow.
pub(super) fn validate_binding(
    hosts: &[String],
    methods: &[String],
    paths: &[String],
) -> Result<(), SecretError> {
    if hosts.is_empty() && !(methods.is_empty() && paths.is_empty()) {
        return Err(SecretError::BadRequest(
            "only a secret bound to hosts can be limited to methods or paths".to_string(),
        ));
    }
    Ok(())
}

pub(super) fn validate_hosts_for_kind(
    kind: SecretKind,
    hosts: &[String],
) -> Result<(), SecretError> {
    if hosts.is_empty() || matches!(kind, SecretKind::Env | SecretKind::RuntimeFile) {
        return Ok(());
    }
    Err(SecretError::BadRequest(format!(
        "only env and runtime_file secrets can be bound to hosts, not {}",
        kind.as_str()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bindable_path_is_a_plain_absolute_prefix() {
        let ok = normalize_allowed_paths(&["/v1/issues/".to_string(), "/".to_string()]).unwrap();
        assert_eq!(ok, vec!["/".to_string(), "/v1/issues".to_string()]);
        for bad in [
            "v1",
            "/v1/*",
            "/v1?x=1",
            "/v1/../admin",
            "/./v1",
            "/v1%2fadmin",
            "/v1\\admin",
            "/v 1",
            "/v1/..;/admin",
        ] {
            assert!(
                normalize_allowed_paths(&[bad.to_string()]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn trace_options_and_connect_cannot_be_bound() {
        assert_eq!(
            normalize_allowed_methods(&["get".to_string()]).unwrap(),
            vec!["GET".to_string()]
        );
        for bad in ["TRACE", "OPTIONS", "CONNECT", "FOO"] {
            assert!(
                normalize_allowed_methods(&[bad.to_string()]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn allowed_hosts_are_dns_names_with_an_optional_port() {
        for good in ["api.linear.app", "a-b.example.com:443", "x.example:65535"] {
            assert!(is_valid_allowed_host(good), "{good}");
        }
        for bad in [
            "",
            "localhost",
            "https://api.linear.app",
            "api.linear.app/graphql",
            "*.linear.app",
            "API.linear.app",
            "-a.example",
            "a..example",
            "x.example:0",
            "x.example:+80",
            "x.example:99999",
            "x.example:",
            "user@x.example",
        ] {
            assert!(!is_valid_allowed_host(bad), "{bad}");
        }
    }
}

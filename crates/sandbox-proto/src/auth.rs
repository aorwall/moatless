//! The per-Sandbox MACs the backend derives from `TASK_TOKEN_SECRET`; the
//! secret itself never reaches a pod, where it would mint any user's token.
//!
//! The gRPC key goes to the pod as `SANDBOX_GRPC_KEY`, and each backend call
//! carries `x-sandbox-auth: <unix secs>.<hex HMAC(key, unix secs)>`. A network
//! secret's placeholder is a MAC over its key, which the zone check verifies.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tonic::service::Interceptor;
use tonic::{Request, Status};

type HmacSha256 = Hmac<Sha256>;

/// The metadata key a backend call carries its MAC in.
pub const SANDBOX_AUTH_HEADER: &str = "x-sandbox-auth";

/// The env var a pod reads its key from.
pub const SANDBOX_GRPC_KEY_ENV: &str = "SANDBOX_GRPC_KEY";

/// How far a call's timestamp may sit from the pod's clock, in seconds.
const MAX_SKEW_SECS: u64 = 60;

/// The key for `sandbox_id`, as hex. Deterministic, so every backend replica
/// derives the one the pod was given.
pub fn derive_key(secret: &str, sandbox_id: &str) -> String {
    let label = format!("sandbox-grpc/v1/{sandbox_id}");
    hex::encode(
        hmac(secret.as_bytes())
            .chain_update(label)
            .finalize()
            .into_bytes(),
    )
}

/// The prefix of every network-secret placeholder.
pub const NETWORK_SECRET_PREFIX: &str = "msk_";

/// Hex digits of the MAC a placeholder carries: 64 bits.
const PLACEHOLDER_MAC_HEX: usize = 16;

fn placeholder_mac(secret: &str, sandbox_id: &str, key: &str) -> HmacSha256 {
    hmac(secret.as_bytes()).chain_update(format!("msk/v1/{sandbox_id}/{key}"))
}

/// The value a pod holds in place of network secret `key`:
/// `msk_<KEY>_<16 hex>`. Only the Sandbox it was made for can use it.
pub fn network_secret_placeholder(secret: &str, sandbox_id: &str, key: &str) -> String {
    let mac = placeholder_mac(secret, sandbox_id, key)
        .finalize()
        .into_bytes();
    format!(
        "{NETWORK_SECRET_PREFIX}{key}_{}",
        hex::encode(&mac[..PLACEHOLDER_MAC_HEX / 2])
    )
}

/// `(key, mac hex)` when `placeholder` has a placeholder's shape, whichever
/// Sandbox it claims to be for.
pub fn parse_network_secret_placeholder(placeholder: &str) -> Option<(&str, &str)> {
    let (key, mac_hex) = placeholder
        .strip_prefix(NETWORK_SECRET_PREFIX)?
        .rsplit_once('_')?;
    let key_ok = !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    let mac_ok = mac_hex.len() == PLACEHOLDER_MAC_HEX
        && mac_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (key_ok && mac_ok).then_some((key, mac_hex))
}

/// The key `placeholder` stands for, when it was made for `sandbox_id`.
pub fn verify_network_secret_placeholder<'a>(
    secret: &str,
    sandbox_id: &str,
    placeholder: &'a str,
) -> Option<&'a str> {
    let (key, mac_hex) = parse_network_secret_placeholder(placeholder)?;
    let given = hex::decode(mac_hex).ok()?;
    placeholder_mac(secret, sandbox_id, key)
        .verify_truncated_left(&given)
        .ok()?;
    Some(key)
}

/// Why a call failed authentication.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("no x-sandbox-auth header")]
    Missing,
    #[error("malformed x-sandbox-auth header")]
    Malformed,
    #[error("x-sandbox-auth timestamp outside the allowed skew")]
    Stale,
    #[error("x-sandbox-auth MAC does not match")]
    Mismatch,
}

fn hmac(key: &[u8]) -> HmacSha256 {
    #[expect(clippy::expect_used, reason = "HMAC accepts a key of any length")]
    HmacSha256::new_from_slice(key).expect("HMAC takes any key length")
}

fn now_secs() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

/// The header value for a call made at `now` (unix seconds).
pub fn sign(key: &str, now: u64) -> String {
    let ts = now.to_string();
    let mac = hmac(key.as_bytes())
        .chain_update(&ts)
        .finalize()
        .into_bytes();
    format!("{ts}.{}", hex::encode(mac))
}

/// Checks `header` against `key` at `now` (unix seconds).
pub fn verify(key: &str, header: Option<&str>, now: u64) -> Result<(), AuthError> {
    let header = header.ok_or(AuthError::Missing)?;
    let (ts, mac_hex) = header.split_once('.').ok_or(AuthError::Malformed)?;
    let issued: u64 = ts.parse().map_err(|_| AuthError::Malformed)?;
    let given = hex::decode(mac_hex).map_err(|_| AuthError::Malformed)?;
    if issued.abs_diff(now) > MAX_SKEW_SECS {
        return Err(AuthError::Stale);
    }
    hmac(key.as_bytes())
        .chain_update(ts)
        .verify_slice(&given)
        .map_err(|_| AuthError::Mismatch)
}

/// Signs every outgoing call with one `x-sandbox-auth` value per key, in the
/// order given; with no keys, a no-op, for a deployment that mints no tokens.
///
/// A pod checks the call against the one key it was given, so during a key
/// rotation the backend signs with every key. A pod whose sandbox predates
/// [`VerifyCalls`] reading every value reads only the first.
#[derive(Clone, Default)]
pub struct SignCalls {
    keys: Vec<String>,
}

impl SignCalls {
    pub fn new(keys: Vec<String>) -> Self {
        Self { keys }
    }
}

impl Interceptor for SignCalls {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        let now = now_secs();
        for key in &self.keys {
            let value = sign(key, now)
                .parse()
                .map_err(|_| Status::internal("unencodable x-sandbox-auth"))?;
            request.metadata_mut().append(SANDBOX_AUTH_HEADER, value);
        }
        Ok(request)
    }
}

/// The most `x-sandbox-auth` values a call is checked against.
const MAX_AUTH_VALUES: usize = moatless_types::sandbox::MAX_TOKEN_KEYS;

/// Checks every incoming call against the pod's key.
///
/// A loopback peer passes unchecked: `moat cmd` runs inside the pod. With no
/// key every call passes, since a pod from an older backend was given none.
#[derive(Clone)]
pub struct VerifyCalls {
    key: Option<String>,
}

impl VerifyCalls {
    pub fn new(key: Option<String>) -> Self {
        Self { key }
    }
}

impl Interceptor for VerifyCalls {
    fn call(&mut self, request: Request<()>) -> Result<Request<()>, Status> {
        let Some(key) = &self.key else {
            return Ok(request);
        };
        if request
            .remote_addr()
            .is_some_and(|addr| addr.ip().is_loopback())
        {
            return Ok(request);
        }
        let now = now_secs();
        let mut result = Err(AuthError::Missing);
        for value in request
            .metadata()
            .get_all(SANDBOX_AUTH_HEADER)
            .iter()
            .take(MAX_AUTH_VALUES)
        {
            result = verify(key, value.to_str().ok(), now);
            if result.is_ok() {
                break;
            }
        }
        match result {
            Ok(()) => Ok(request),
            Err(error) => {
                tracing::warn!(
                    %error,
                    peer = ?request.remote_addr(),
                    "Refused an unauthenticated sandbox gRPC call"
                );
                Err(Status::unauthenticated(error.to_string()))
            }
        }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "test fixtures must succeed")]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn a_signed_call_verifies_within_the_skew_and_not_past_it() {
        let key = derive_key("secret", "sandbox-1");
        assert_eq!(verify(&key, Some(&sign(&key, NOW)), NOW + 59), Ok(()));
        assert_eq!(
            verify(&key, Some(&sign(&key, NOW)), NOW + 61),
            Err(AuthError::Stale)
        );
        assert_eq!(
            verify(&key, Some(&sign(&key, NOW + 61)), NOW),
            Err(AuthError::Stale)
        );
    }

    #[test]
    fn another_sandboxs_key_does_not_verify() {
        let key = derive_key("secret", "sandbox-1");
        let other = derive_key("secret", "sandbox-2");
        assert_ne!(key, other);
        assert_eq!(
            verify(&key, Some(&sign(&other, NOW)), NOW),
            Err(AuthError::Mismatch)
        );
    }

    #[test]
    fn a_missing_or_malformed_header_is_refused() {
        let key = derive_key("secret", "sandbox-1");
        assert_eq!(verify(&key, None, NOW), Err(AuthError::Missing));
        assert_eq!(verify(&key, Some("nodot"), NOW), Err(AuthError::Malformed));
        assert_eq!(verify(&key, Some("x.abcd"), NOW), Err(AuthError::Malformed));
        assert_eq!(
            verify(&key, Some(&format!("{NOW}.zz")), NOW),
            Err(AuthError::Malformed)
        );
    }

    #[test]
    fn the_server_interceptor_refuses_an_unsigned_call_when_it_has_a_key() {
        let key = derive_key("secret", "sandbox-1");
        let unsigned = || Request::new(());

        assert_eq!(
            VerifyCalls::new(Some(key.clone()))
                .call(unsigned())
                .unwrap_err()
                .code(),
            tonic::Code::Unauthenticated
        );
        assert!(VerifyCalls::new(None).call(unsigned()).is_ok());

        let signed = SignCalls::new(vec![key.clone()]).call(unsigned()).unwrap();
        assert!(VerifyCalls::new(Some(key)).call(signed).is_ok());
    }

    #[test]
    fn a_call_signed_with_every_key_passes_a_pod_that_holds_any_one() {
        let old = derive_key("old-secret", "sandbox-1");
        let new = derive_key("new-secret", "sandbox-1");
        let signed = || {
            SignCalls::new(vec![old.clone(), new.clone()])
                .call(Request::new(()))
                .unwrap()
        };

        assert!(VerifyCalls::new(Some(old.clone())).call(signed()).is_ok());
        assert!(VerifyCalls::new(Some(new.clone())).call(signed()).is_ok());
        let other = derive_key("other-secret", "sandbox-1");
        assert!(VerifyCalls::new(Some(other)).call(signed()).is_err());
        // A pod that reads one value reads the first, the old key's.
        let first = signed()
            .metadata()
            .get(SANDBOX_AUTH_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        assert_eq!(verify(&old, first.as_deref(), now_secs()), Ok(()));
    }

    #[test]
    fn a_placeholder_verifies_only_for_its_sandbox() {
        let placeholder = network_secret_placeholder("secret", "sandbox-1", "LINEAR_API_KEY");

        assert!(placeholder.starts_with("msk_LINEAR_API_KEY_"));
        assert_eq!(placeholder.len(), "msk_LINEAR_API_KEY_".len() + 16);
        assert_eq!(
            verify_network_secret_placeholder("secret", "sandbox-1", &placeholder),
            Some("LINEAR_API_KEY")
        );
        assert_eq!(
            verify_network_secret_placeholder("secret", "sandbox-2", &placeholder),
            None
        );
        assert_eq!(
            verify_network_secret_placeholder("other", "sandbox-1", &placeholder),
            None
        );
        assert_ne!(
            placeholder,
            network_secret_placeholder("secret", "sandbox-2", "LINEAR_API_KEY")
        );
    }

    #[test]
    fn a_placeholder_for_another_key_or_a_malformed_one_is_refused() {
        let placeholder = network_secret_placeholder("secret", "sandbox-1", "LINEAR_API_KEY");
        let mac = placeholder.rsplit_once('_').unwrap().1;

        for forged in [
            format!("msk_OTHER_KEY_{mac}"),
            format!("msk_LINEAR_API_KEY_{}", mac.to_uppercase()),
            format!("msk_LINEAR_API_KEY_{}", &mac[..15]),
            format!("msk__{mac}"),
            format!("msk_linear_{mac}"),
            "msk_LINEAR_API_KEY".to_string(),
            placeholder.replace("msk_", "msx_"),
        ] {
            assert_eq!(
                verify_network_secret_placeholder("secret", "sandbox-1", &forged),
                None,
                "{forged}"
            );
        }
    }
}

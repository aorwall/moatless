//! Generates HS256 JWTs that sandbox pods use to authenticate back to the
//! backend. Two flavours share the same claim shape and signing secret.
//!
//! The long-lived user token (`aud` unset) is the credential for a sandbox's
//! gRPC calls; see [`generate_user_auth_token`] for its TTL behavior.
//!
//! The bootstrap token ([`AUDIENCE_BOOTSTRAP`]) is short-lived and scoped to
//! bootstrapping; see [`generate_bootstrap_token`] for its lifecycle.
//!
//! Both carry their Sandbox's token generation; [`check_generation`] is how
//! every backend route refuses a token from an older one.

use std::sync::Arc;

use async_trait::async_trait;
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use moatless_types::store::StoreError;
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::token_keys::{TokenKeys, kid};

/// Audience marker for bootstrap tokens. A token carrying this `aud` may only
/// authenticate the initial `GetCredentials` call — never the long-lived RPCs.
/// Issuer stamped on sandbox tokens.
pub const ISSUER: &str = "moatless-backend";

/// Issuer of tokens minted before the rename to [`ISSUER`]. Still accepted:
/// a running sandbox holds its long-lived token for days.
const LEGACY_ISSUER: &str = "moatless-vibe-backend";

pub const AUDIENCE_BOOTSTRAP: &str = "sandbox-bootstrap";

/// JWT claims for a sandbox auth token (long-lived user token or bootstrap).
#[derive(Debug, Serialize, Deserialize)]
pub struct UserTokenClaims {
    /// User ID
    #[serde(rename = "userId")]
    pub user_id: String,
    /// User login name
    pub login: String,
    /// The task this token is minted for; a sandbox is provisioned per task, so
    /// its token is bound to exactly one task id.
    ///
    /// The verification layer rejects any RPC whose in-band `task_id`
    /// disagrees; `None` is accepted only when the grace flag is on (see
    /// `SandboxAuthorizer`).
    #[serde(rename = "taskId", default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// The sandbox this token is minted for. When present, backend gRPC
    /// authorization admits any requested task that is a member of this
    /// sandbox.
    #[serde(rename = "sandboxId", default, skip_serializing_if = "Option::is_none")]
    pub sandbox_id: Option<String>,
    /// Issued at (unix timestamp)
    pub iat: u64,
    /// Expiration (unix timestamp)
    pub exp: u64,
    /// Issuer
    pub iss: String,
    /// Audience. Unset for the long-lived user token; set to
    /// [`AUDIENCE_BOOTSTRAP`] for the short-lived bootstrap token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    /// The Sandbox's token generation this token was minted at. A token minted
    /// before the claim existed decodes as 0, the column's default, so pods
    /// running across the upgrade keep working until the first bump.
    #[serde(rename = "gen", default)]
    pub generation: i64,
}

fn now_secs() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0)
}

/// Signs with [`TokenKeys::signing`], naming it in the header's `kid`.
fn encode_claims(
    claims: &UserTokenClaims,
    keys: &TokenKeys,
) -> Result<String, jsonwebtoken::errors::Error> {
    let header = Header {
        kid: Some(kid(keys.signing())),
        ..Header::default()
    };
    encode(
        &header,
        claims,
        &EncodingKey::from_secret(keys.signing().as_bytes()),
    )
}

/// Generate the long-lived user auth token a sandbox uses for its gRPC calls.
///
/// `ttl_secs` controls expiry — the token is re-minted on every
/// `GetCredentials` response, so a short TTL is fine (the 15-min credential
/// refresher keeps a running sandbox's copy fresh); `aud` is left unset so the
/// backend's [`verify_user_auth_token`] accepts it everywhere.
pub fn generate_user_auth_token(
    user_id: &str,
    login: &str,
    task_id: &str,
    generation: i64,
    keys: &TokenKeys,
    ttl_secs: u64,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = now_secs();
    let claims = UserTokenClaims {
        user_id: user_id.to_string(),
        login: login.to_string(),
        task_id: None,
        sandbox_id: Some(task_id.to_string()),
        iat: now,
        exp: now + ttl_secs,
        iss: ISSUER.to_string(),
        aud: None,
        generation,
    };

    let token = encode_claims(&claims, keys)?;
    debug!(user_id, task_id, ttl_secs, "Generated user auth token");
    Ok(token)
}

/// Generate a short-lived bootstrap token (audience [`AUDIENCE_BOOTSTRAP`]).
///
/// Placed on the pod spec in lieu of the long-lived user token. It
/// authenticates only the initial `GetCredentials` call; the sandbox then swaps
/// to the long-lived token delivered in that response.
pub fn generate_bootstrap_token(
    user_id: &str,
    login: &str,
    task_id: &str,
    generation: i64,
    keys: &TokenKeys,
    ttl_secs: u64,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = now_secs();
    let claims = UserTokenClaims {
        user_id: user_id.to_string(),
        login: login.to_string(),
        task_id: None,
        sandbox_id: Some(task_id.to_string()),
        iat: now,
        exp: now + ttl_secs,
        iss: ISSUER.to_string(),
        aud: Some(AUDIENCE_BOOTSTRAP.to_string()),
        generation,
    };

    let token = encode_claims(&claims, keys)?;
    debug!(
        user_id,
        task_id, ttl_secs, "Generated sandbox bootstrap token"
    );
    Ok(token)
}

/// The auth tokens minted for a Kubernetes sandbox pod. The long-lived user
/// token travels over `GetCredentials`, never the pod spec.
pub struct MintedSandboxTokens {
    /// Short-lived bootstrap token placed on the pod spec.
    pub bootstrap: String,
}

/// Mint the auth tokens a Kubernetes sandbox pod needs.
pub fn mint_sandbox_tokens(
    user_id: &str,
    login: &str,
    task_id: &str,
    generation: i64,
    keys: &TokenKeys,
    bootstrap_ttl_secs: u64,
) -> Result<MintedSandboxTokens, jsonwebtoken::errors::Error> {
    let bootstrap = generate_bootstrap_token(
        user_id,
        login,
        task_id,
        generation,
        keys,
        bootstrap_ttl_secs,
    )?;
    Ok(MintedSandboxTokens { bootstrap })
}

/// Decode + verify a token's signature and issuer without checking audience.
///
/// `aud` is validated by the callers below so a bootstrap token can be accepted
/// on exactly one RPC and rejected everywhere else.
fn decode_claims(
    token: &str,
    keys: &TokenKeys,
) -> Result<UserTokenClaims, jsonwebtoken::errors::Error> {
    let mut validation = Validation::default();
    validation.set_issuer(&[ISSUER, LEGACY_ISSUER]);
    // Audience is checked manually by the callers; disable library-side aud
    // validation so tokens without an `aud` claim (the long-lived token) don't
    // trip the default `validate_aud = true` behaviour.
    validation.validate_aud = false;

    // A token with a `kid` is checked against that key alone; one minted
    // before `kid` existed is tried against each key.
    let kid = jsonwebtoken::decode_header(token)?.kid;
    let candidates: Vec<&str> = match kid.as_deref() {
        Some(kid) => keys.by_kid(kid).into_iter().collect(),
        None => keys.all().collect(),
    };
    let mut last =
        jsonwebtoken::errors::Error::from(jsonwebtoken::errors::ErrorKind::InvalidSignature);
    for key in candidates {
        match decode::<UserTokenClaims>(
            token,
            &DecodingKey::from_secret(key.as_bytes()),
            &validation,
        ) {
            Ok(data) => return Ok(data.claims),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Verify a long-lived user auth token and return its claims.
///
/// Rejects bootstrap tokens: those are scoped to the initial `GetCredentials`
/// call only (see [`verify_bootstrap_or_user_token`]).
pub fn verify_user_auth_token(
    token: &str,
    keys: &TokenKeys,
) -> Result<UserTokenClaims, jsonwebtoken::errors::Error> {
    let claims = decode_claims(token, keys)?;
    if claims.aud.as_deref() == Some(AUDIENCE_BOOTSTRAP) {
        return Err(jsonwebtoken::errors::Error::from(
            jsonwebtoken::errors::ErrorKind::InvalidAudience,
        ));
    }
    Ok(claims)
}

/// Verify a token accepted for the initial `GetCredentials` call: either a
/// short-lived bootstrap token or a long-lived user token.
///
/// Used only by the `GetCredentials` handler. Both bootstrap and long-lived
/// user tokens are accepted here.
pub fn verify_bootstrap_or_user_token(
    token: &str,
    keys: &TokenKeys,
) -> Result<UserTokenClaims, jsonwebtoken::errors::Error> {
    decode_claims(token, keys)
}

/// Check if a user auth token is near expiry.
///
/// Returns `true` if the token expires within `threshold_secs` seconds, or if
/// the token is invalid / cannot be decoded.
pub fn is_token_near_expiry(token: &str, keys: &TokenKeys, threshold_secs: u64) -> bool {
    match verify_user_auth_token(token, keys) {
        Ok(claims) => claims.exp <= now_secs() + threshold_secs,
        Err(_) => true, // Invalid/expired token should be regenerated
    }
}

/// The current generation of each Sandbox's task tokens, which a bump
/// advances to revoke every token minted before it.
#[async_trait]
pub trait TokenGenerations: Send + Sync {
    /// `sandbox_id`'s current generation, absent when the Sandbox has no row.
    async fn current(&self, sandbox_id: &str) -> Result<Option<i64>, StoreError>;

    /// The user `sandbox_id`'s current-generation tokens are minted for: its
    /// driver, else its owner. Absent when the Sandbox has no row or neither.
    async fn token_user(&self, sandbox_id: &str) -> Result<Option<String>, StoreError>;

    /// [`Self::current`] read past any cache, which it then refreshes.
    async fn reread(&self, sandbox_id: &str) -> Result<Option<i64>, StoreError> {
        self.current(sandbox_id).await
    }
}

/// Why [`check_generation`] refused a token.
#[derive(Debug, thiserror::Error)]
pub enum GenerationError {
    #[error("task token generation {presented} is not current ({current})")]
    Stale { presented: i64, current: i64 },
    /// The row goes only with its Task, so its tokens go with it too.
    #[error("the task token names a sandbox that no longer exists")]
    NoSandbox,
    #[error("failed to read the sandbox's token generation")]
    Lookup(#[from] StoreError),
}

/// Refuse a token minted at `presented` unless that is `sandbox_id`'s current
/// generation. Fails closed when the generation cannot be read.
pub async fn check_generation(
    generations: &dyn TokenGenerations,
    sandbox_id: &str,
    presented: i64,
) -> Result<(), GenerationError> {
    let current = generations
        .current(sandbox_id)
        .await?
        .ok_or(GenerationError::NoSandbox)?;
    if presented == current {
        return Ok(());
    }
    // A token newer than the cache was minted on another replica since it
    // was filled: refusing it would run the turn on the previous driver's.
    let current = if presented > current {
        generations
            .reread(sandbox_id)
            .await?
            .ok_or(GenerationError::NoSandbox)?
    } else {
        current
    };
    if presented == current {
        Ok(())
    } else {
        Err(GenerationError::Stale { presented, current })
    }
}

/// Fixed generations per Sandbox, with no row for any other, for tests that
/// mint tokens without a database.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct StaticTokenGenerations {
    pub generations: std::collections::HashMap<String, i64>,
    /// Each Sandbox's [`TokenGenerations::token_user`].
    pub users: std::collections::HashMap<String, String>,
}

#[cfg(any(test, feature = "test-support"))]
impl StaticTokenGenerations {
    /// One Sandbox at `generation`, its tokens minted for `user_id`.
    pub fn one(sandbox_id: &str, generation: i64, user_id: &str) -> Self {
        Self {
            generations: [(sandbox_id.to_string(), generation)].into(),
            users: [(sandbox_id.to_string(), user_id.to_string())].into(),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait]
impl TokenGenerations for StaticTokenGenerations {
    async fn current(&self, sandbox_id: &str) -> Result<Option<i64>, StoreError> {
        Ok(self.generations.get(sandbox_id).copied())
    }

    async fn token_user(&self, sandbox_id: &str) -> Result<Option<String>, StoreError> {
        Ok(self.users.get(sandbox_id).cloned())
    }
}

/// Verifies `X-User-Token` JWTs against the process token keys and their
/// Sandbox's current generation.
///
/// Satisfies the consumer-declared [`crate::http_auth::UserTokenVerifier`]
/// port, keeping the `sandbox::jwt` dependency behind it so the auth extractors
/// do not name this module.
pub struct JwtUserTokenVerifier {
    keys: Option<TokenKeys>,
    generations: Arc<dyn TokenGenerations>,
}

impl JwtUserTokenVerifier {
    pub fn new(keys: Option<TokenKeys>, generations: Arc<dyn TokenGenerations>) -> Self {
        Self { keys, generations }
    }
}

#[async_trait]
impl crate::http_auth::UserTokenVerifier for JwtUserTokenVerifier {
    async fn verify_user_token(
        &self,
        token: &str,
    ) -> Result<crate::http_auth::VerifiedUserToken, crate::http_auth::TokenVerifyError> {
        use crate::http_auth::TokenVerifyError;

        let keys = self.keys.as_ref().ok_or(TokenVerifyError::NotConfigured)?;
        let claims = verify_user_auth_token(token, keys)
            .map_err(|e| TokenVerifyError::Invalid(e.to_string()))?;
        // A token naming no Sandbox has no generation to check, so it could
        // never be revoked; every minted token names one.
        let sandbox_id = claims
            .sandbox_id
            .ok_or_else(|| TokenVerifyError::Invalid("token names no sandbox".to_string()))?;
        check_generation(self.generations.as_ref(), &sandbox_id, claims.generation)
            .await
            .map_err(|e| TokenVerifyError::Invalid(e.to_string()))?;
        Ok(crate::http_auth::VerifiedUserToken {
            user_id: claims.user_id,
            login: claims.login,
            sandbox_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: u64 = 7 * 24 * 3600;

    #[test]
    fn test_generate_user_auth_token() {
        let token =
            generate_user_auth_token("user-456", "john", "task-1", 0, &"test-secret".into(), TTL)
                .unwrap();
        assert!(!token.is_empty());
        assert_eq!(token.split('.').count(), 3);
    }

    #[test]
    fn test_verify_user_auth_token() {
        let token =
            generate_user_auth_token("user-456", "john", "task-1", 0, &"test-secret".into(), TTL)
                .unwrap();
        let claims = verify_user_auth_token(&token, &"test-secret".into()).unwrap();
        assert_eq!(claims.user_id, "user-456");
        assert_eq!(claims.login, "john");
        assert_eq!(claims.task_id, None);
        assert_eq!(claims.sandbox_id.as_deref(), Some("task-1"));
        assert_eq!(claims.iss, ISSUER);
        assert_eq!(claims.aud, None);
    }

    #[test]
    fn test_verify_user_auth_token_wrong_secret() {
        let token =
            generate_user_auth_token("user-456", "john", "task-1", 0, &"test-secret".into(), TTL)
                .unwrap();
        let result = verify_user_auth_token(&token, &"wrong-secret".into());
        assert!(result.is_err());
    }

    #[test]
    fn a_token_from_a_previous_key_verifies_until_that_key_is_removed() {
        let before = TokenKeys::from("old");
        let during = TokenKeys::new("new", vec!["old".into()]);
        let after = TokenKeys::from("new");
        let old_token = generate_user_auth_token("u", "u", "s", 0, &before, TTL).unwrap();
        let new_token = generate_user_auth_token("u", "u", "s", 0, &during, TTL).unwrap();

        assert_eq!(
            jsonwebtoken::decode_header(&new_token).unwrap().kid,
            Some(kid("new"))
        );
        assert!(verify_user_auth_token(&old_token, &during).is_ok());
        assert!(verify_user_auth_token(&new_token, &during).is_ok());
        assert!(verify_user_auth_token(&new_token, &after).is_ok());
        assert!(verify_user_auth_token(&old_token, &after).is_err());
    }

    #[test]
    fn a_token_without_a_kid_is_tried_against_every_key() {
        let claims = UserTokenClaims {
            user_id: "u".into(),
            login: "u".into(),
            task_id: None,
            sandbox_id: Some("s".into()),
            iat: now_secs(),
            exp: now_secs() + TTL,
            iss: ISSUER.into(),
            aud: None,
            generation: 0,
        };
        let token = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"old"),
        )
        .unwrap();

        assert!(verify_user_auth_token(&token, &TokenKeys::new("new", vec!["old".into()])).is_ok());
        assert!(verify_user_auth_token(&token, &TokenKeys::from("new")).is_err());
    }

    #[test]
    fn test_is_token_near_expiry_fresh_token() {
        let token =
            generate_user_auth_token("user-456", "john", "task-1", 0, &"test-secret".into(), TTL)
                .unwrap();
        // Fresh 7-day token should NOT be near expiry with a 1-day threshold.
        assert!(!is_token_near_expiry(
            &token,
            &"test-secret".into(),
            24 * 3600
        ));
    }

    #[test]
    fn test_is_token_near_expiry_invalid_token() {
        assert!(is_token_near_expiry("invalid", &"test-secret".into(), 0));
    }

    #[test]
    fn bootstrap_token_carries_audience() {
        let token =
            generate_bootstrap_token("user-456", "john", "task-1", 0, &"test-secret".into(), 600)
                .unwrap();
        let claims = verify_bootstrap_or_user_token(&token, &"test-secret".into()).unwrap();
        assert_eq!(claims.aud.as_deref(), Some(AUDIENCE_BOOTSTRAP));
        assert_eq!(claims.user_id, "user-456");
        assert_eq!(claims.task_id, None);
        assert_eq!(claims.sandbox_id.as_deref(), Some("task-1"));
    }

    #[test]
    fn bootstrap_token_rejected_by_user_verifier() {
        // A bootstrap token must not authenticate the long-lived RPCs.
        let token =
            generate_bootstrap_token("user-456", "john", "task-1", 0, &"test-secret".into(), 600)
                .unwrap();
        assert!(verify_user_auth_token(&token, &"test-secret".into()).is_err());
    }

    #[test]
    fn user_token_accepted_by_bootstrap_verifier() {
        // GetCredentials accepts the long-lived user token.
        let token =
            generate_user_auth_token("user-456", "john", "task-1", 0, &"test-secret".into(), TTL)
                .unwrap();
        let claims = verify_bootstrap_or_user_token(&token, &"test-secret".into()).unwrap();
        assert_eq!(claims.user_id, "user-456");
        assert_eq!(claims.aud, None);
    }

    fn generations(sandbox_id: &str, generation: i64) -> Arc<dyn TokenGenerations> {
        Arc::new(StaticTokenGenerations::one(
            sandbox_id, generation, "user-456",
        ))
    }

    #[tokio::test]
    async fn port_maps_outcomes_to_the_extractor_error() {
        use crate::http_auth::{TokenVerifyError, UserTokenVerifier};

        let unconfigured = JwtUserTokenVerifier::new(None, generations("task-1", 0));
        assert!(matches!(
            unconfigured.verify_user_token("anything").await,
            Err(TokenVerifyError::NotConfigured)
        ));

        let verifier =
            JwtUserTokenVerifier::new(Some("test-secret".into()), generations("task-1", 0));

        let token =
            generate_user_auth_token("user-456", "john", "task-1", 0, &"test-secret".into(), TTL)
                .unwrap();
        let verified = verifier
            .verify_user_token(&token)
            .await
            .expect("valid token");
        assert_eq!(verified.user_id, "user-456");
        assert_eq!(verified.login, "john");

        // Garbage -> Invalid, not a panic.
        assert!(matches!(
            verifier.verify_user_token("not-a-jwt").await,
            Err(TokenVerifyError::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn verifier_refuses_a_token_from_an_older_generation() {
        use crate::http_auth::{TokenVerifyError, UserTokenVerifier};

        let verifier =
            JwtUserTokenVerifier::new(Some("test-secret".into()), generations("task-1", 2));
        let old =
            generate_user_auth_token("user-456", "john", "task-1", 1, &"test-secret".into(), TTL)
                .unwrap();
        assert!(matches!(
            verifier.verify_user_token(&old).await,
            Err(TokenVerifyError::Invalid(_))
        ));

        let current =
            generate_user_auth_token("user-456", "john", "task-1", 2, &"test-secret".into(), TTL)
                .unwrap();
        assert!(verifier.verify_user_token(&current).await.is_ok());
    }

    #[test]
    fn token_without_a_generation_claim_decodes_as_generation_zero() {
        let claims = UserTokenClaims {
            user_id: "user-456".to_string(),
            login: "john".to_string(),
            task_id: None,
            sandbox_id: Some("task-1".to_string()),
            iat: now_secs(),
            exp: now_secs() + TTL,
            iss: ISSUER.to_string(),
            aud: None,
            generation: 7,
        };
        let mut json = serde_json::to_value(&claims).unwrap();
        json.as_object_mut().unwrap().remove("gen");
        let token = encode(
            &Header::default(),
            &json,
            &EncodingKey::from_secret(b"test-secret"),
        )
        .unwrap();
        let decoded = verify_user_auth_token(&token, &"test-secret".into()).unwrap();
        assert_eq!(decoded.generation, 0);
    }

    #[tokio::test]
    async fn check_generation_rereads_only_for_a_newer_token() {
        /// Cached at 1 while the row is at 2.
        struct Stale;
        #[async_trait]
        impl TokenGenerations for Stale {
            async fn current(&self, _sandbox_id: &str) -> Result<Option<i64>, StoreError> {
                Ok(Some(1))
            }
            async fn token_user(&self, _sandbox_id: &str) -> Result<Option<String>, StoreError> {
                Ok(None)
            }
            async fn reread(&self, _sandbox_id: &str) -> Result<Option<i64>, StoreError> {
                Ok(Some(2))
            }
        }
        assert!(check_generation(&Stale, "task-1", 2).await.is_ok());
        assert!(check_generation(&Stale, "task-1", 1).await.is_ok());
        assert!(matches!(
            check_generation(&Stale, "task-1", 0).await,
            Err(GenerationError::Stale {
                presented: 0,
                current: 1
            })
        ));
        assert!(matches!(
            check_generation(&Stale, "task-1", 3).await,
            Err(GenerationError::Stale {
                presented: 3,
                current: 2
            })
        ));
    }

    #[tokio::test]
    async fn check_generation_fails_closed_on_a_lookup_error() {
        struct Broken;
        #[async_trait]
        impl TokenGenerations for Broken {
            async fn current(&self, _sandbox_id: &str) -> Result<Option<i64>, StoreError> {
                Err(StoreError::new("db down"))
            }
            async fn token_user(&self, _sandbox_id: &str) -> Result<Option<String>, StoreError> {
                Err(StoreError::new("db down"))
            }
        }
        assert!(matches!(
            check_generation(&Broken, "task-1", 0).await,
            Err(GenerationError::Lookup(_))
        ));
        // A Sandbox with no row refuses even a generation-0 token.
        assert!(matches!(
            check_generation(&StaticTokenGenerations::default(), "task-1", 0).await,
            Err(GenerationError::NoSandbox)
        ));
    }
}

//! The keys behind `TASK_TOKEN_SECRET`: one signs, and each one verifies, so a
//! key can rotate without signing every sandbox out.

use std::fmt::{self, Write as _};
use std::sync::Arc;

use sha2::{Digest, Sha256};

/// `TASK_TOKEN_SECRET` and the keys in `TASK_TOKEN_PREVIOUS_SECRETS`.
#[derive(Clone)]
pub struct TokenKeys(Arc<[String]>);

impl TokenKeys {
    /// `signing` signs everything new; `previous` only verifies. Empty
    /// `previous` entries are dropped.
    pub fn new(signing: impl Into<String>, previous: Vec<String>) -> Self {
        let mut keys = vec![signing.into()];
        keys.extend(previous.into_iter().filter(|key| !key.is_empty()));
        Self(keys.into())
    }

    /// The key every new token, gRPC key and placeholder comes from.
    pub fn signing(&self) -> &str {
        &self.0[0]
    }

    /// Every key, the signing key first.
    pub fn all(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }

    /// The key whose [`kid`] is `kid`.
    pub fn by_kid(&self, kid: &str) -> Option<&str> {
        self.all().find(|key| self::kid(key) == kid)
    }
}

/// A key's id: 8 hex digits of its SHA-256, the same on every replica.
pub fn kid(key: &str) -> String {
    Sha256::digest(key.as_bytes())[..4]
        .iter()
        .fold(String::new(), |mut kid, b| {
            let _ = write!(kid, "{b:02x}");
            kid
        })
}

impl From<&str> for TokenKeys {
    fn from(signing: &str) -> Self {
        Self::new(signing, Vec::new())
    }
}

impl fmt::Debug for TokenKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.all().map(kid)).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_key_signs_and_every_key_is_found_by_its_kid() {
        let keys = TokenKeys::new("new", vec!["old".into(), String::new()]);
        assert_eq!(keys.signing(), "new");
        assert_eq!(keys.all().collect::<Vec<_>>(), ["new", "old"]);
        assert_eq!(keys.by_kid(&kid("old")), Some("old"));
        assert_eq!(keys.by_kid("00000000"), None);
        assert_eq!(kid("new").len(), 8);
    }

    #[test]
    fn debug_shows_kids_only() {
        let keys = TokenKeys::new("top-secret", Vec::new());
        assert!(!format!("{keys:?}").contains("top-secret"));
    }
}

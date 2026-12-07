//! A reference to one key of a Kubernetes Secret that the chart mounts into
//! the backend under [`SECRET_REF_DIR`], so a credential lives in the
//! deployment's own secret store rather than in the database.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Where the chart mounts each referenced Secret, one directory per name.
///
/// Kubernetes swaps a mounted Secret's files in place on rotation, so a
/// reader that opens the file per lookup sees a new value without a restart.
pub const SECRET_REF_DIR: &str = "/etc/moatless/secret-refs";

/// One key of a Kubernetes Secret in the backend's namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SecretRef {
    /// The Secret's `metadata.name`.
    pub name: String,
    /// The key in the Secret's `data`.
    pub key: String,
}

impl SecretRef {
    /// Refuses a name or key that is not a Kubernetes Secret name or data
    /// key, which also keeps [`Self::path_in`] inside its directory.
    pub fn check(&self) -> Result<(), String> {
        if !is_secret_name(&self.name) {
            return Err(format!(
                "secretRef name `{}` is not a Kubernetes Secret name",
                self.name
            ));
        }
        if !is_data_key(&self.key) {
            return Err(format!(
                "secretRef key `{}` is not a Kubernetes Secret data key",
                self.key
            ));
        }
        Ok(())
    }

    /// The file that holds the value when the Secrets are mounted under `dir`.
    pub fn path_in(&self, dir: &Path) -> PathBuf {
        dir.join(&self.name).join(&self.key)
    }
}

/// A DNS-1123 subdomain, as a Secret's `metadata.name` must be.
fn is_secret_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !name.is_empty()
        && name.len() <= 253
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'.')
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
}

/// A Secret `data` key: letters, digits, `-`, `_` and `.`, and not `.` or `..`.
fn is_data_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 253
        && key != "."
        && key != ".."
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(name: &str, key: &str) -> SecretRef {
        SecretRef {
            name: name.to_string(),
            key: key.to_string(),
        }
    }

    #[test]
    fn a_secret_name_and_data_key_pass_and_resolve_under_the_dir() {
        let r = reference("moatless-network-secrets", "EDSO_LIVE_API_KEY");
        assert!(r.check().is_ok());
        assert_eq!(
            r.path_in(Path::new(SECRET_REF_DIR)),
            PathBuf::from("/etc/moatless/secret-refs/moatless-network-secrets/EDSO_LIVE_API_KEY")
        );
    }

    #[test]
    fn a_reference_that_could_leave_its_directory_is_refused() {
        for (name, key) in [
            ("..", "KEY"),
            ("a/b", "KEY"),
            ("Upper", "KEY"),
            ("ok", ".."),
            ("ok", "a/b"),
            ("ok", ""),
            ("", "KEY"),
        ] {
            assert!(reference(name, key).check().is_err(), "{name}/{key}");
        }
    }
}

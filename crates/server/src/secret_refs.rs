//! Reads a [`SecretRef`]'s value from the Secrets the chart mounts under
//! [`SECRET_REF_DIR`].

use std::io;
use std::path::PathBuf;

use moatless_core::secret_ref::{SECRET_REF_DIR, SecretRef};

/// The largest value read, deliberately far below a Secret's 1 MiB: a
/// credential larger than this is a misnamed key.
const MAX_VALUE_BYTES: u64 = 64 * 1024;

/// Reads mounted Secret values, opening the file on every read so a rotated
/// Secret takes effect without a restart.
#[derive(Debug, Clone)]
pub(crate) struct SecretRefs {
    dir: PathBuf,
}

impl SecretRefs {
    /// The directory the chart mounts every referenced Secret under.
    pub(crate) fn mounted() -> Self {
        Self::under(SECRET_REF_DIR)
    }

    pub(crate) fn under(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The value `reference` names, without the trailing line break a value
    /// copied from a terminal carries, since no credential ends in one.
    pub(crate) async fn read(&self, reference: &SecretRef) -> io::Result<String> {
        let path = reference.path_in(&self.dir);
        let size = tokio::fs::metadata(&path).await?.len();
        if size > MAX_VALUE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} holds {size} bytes, over {MAX_VALUE_BYTES}",
                    path.display()
                ),
            ));
        }
        let value = tokio::fs::read_to_string(&path).await?;
        Ok(value.trim_end_matches(['\n', '\r']).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(key: &str) -> SecretRef {
        SecretRef {
            name: "net".to_string(),
            key: key.to_string(),
        }
    }

    #[tokio::test]
    async fn a_value_is_read_without_its_trailing_line_break_and_a_rotation_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("net")).unwrap();
        let file = dir.path().join("net").join("K");
        std::fs::write(&file, "lk_live_1\n").unwrap();
        let refs = SecretRefs::under(dir.path());
        assert_eq!(refs.read(&reference("K")).await.unwrap(), "lk_live_1");

        std::fs::write(&file, "lk_live_2").unwrap();
        assert_eq!(refs.read(&reference("K")).await.unwrap(), "lk_live_2");
    }

    #[tokio::test]
    async fn a_missing_or_oversized_value_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("net")).unwrap();
        let refs = SecretRefs::under(dir.path());
        assert!(refs.read(&reference("ABSENT")).await.is_err());

        std::fs::write(dir.path().join("net").join("BIG"), vec![b'a'; 70 * 1024]).unwrap();
        let err = refs.read(&reference("BIG")).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}

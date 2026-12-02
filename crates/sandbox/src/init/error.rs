/// Init error with permanence classification, which `main` maps to the exit
/// code the pod watcher acts on: 78 stops the sandbox, 77 restarts it with
/// fresh tokens, 1 lets K8s restart the container.
#[derive(Debug)]
pub enum InitError {
    /// Will never succeed on retry (repo not found, access denied).
    Permanent(String),
    /// Might succeed on retry (backend unreachable, network timeout).
    Transient(String),
    /// Every token the pod holds has expired; only re-provisioning mints new
    /// ones (see `CredentialFetchError::TokensExpired`).
    TokensExpired(String),
}

impl std::error::Error for InitError {}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Permanent(msg) | Self::Transient(msg) | Self::TokensExpired(msg) => {
                f.write_str(msg)
            }
        }
    }
}

//! Adds the egress zone's CA to the NSS database Chromium reads, so a browser
//! in the sandbox accepts a host the zone gateway terminates. Chromium on
//! Linux reads neither `SSL_CERT_FILE` nor the system bundle, only
//! `$HOME/.pki/nssdb`.

use std::path::{Path, PathBuf};

use tokio::process::Command;
use tracing::{info, warn};

const NICKNAME: &str = "moatless-zone-ca";

/// What [`trust_zone_ca`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    NoZoneCa,
    NoCertutil,
    Trusted(PathBuf),
}

/// Trusts the zone CA in `home`'s NSS database for TLS servers. Non-fatal:
/// without it only a browser fails, on hosts the zone gateway terminates.
pub(crate) async fn trust_zone_ca(ca: Option<&Path>, home: &Path) -> Outcome {
    match add_to_nssdb(ca, home, "certutil").await {
        Ok(outcome) => {
            if let Outcome::Trusted(db) = &outcome {
                info!(db = %db.display(), "Zone CA trusted for the browser");
            }
            outcome
        }
        Err(e) => {
            warn!(error = %e, "Could not trust the zone CA for the browser (non-fatal)");
            Outcome::NoZoneCa
        }
    }
}

async fn add_to_nssdb(ca: Option<&Path>, home: &Path, certutil: &str) -> Result<Outcome, String> {
    let Some(ca) = ca.filter(|ca| ca.is_file()) else {
        return Ok(Outcome::NoZoneCa);
    };
    let db_dir = home.join(".pki/nssdb");
    let db = format!("sql:{}", db_dir.display());
    tokio::fs::create_dir_all(&db_dir)
        .await
        .map_err(|e| format!("create {}: {e}", db_dir.display()))?;
    if !db_dir.join("cert9.db").exists() {
        match run(certutil, &["-N", "--empty-password", "-d", &db]).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Outcome::NoCertutil),
            other => other.map_err(|e| format!("certutil -N: {e}"))?,
        }
    }
    let ca = ca.display().to_string();
    // `-A` with an existing nickname replaces the entry, so a restart is a no-op.
    match run(certutil, &["-A", "-d", &db, "-n", NICKNAME, "-t", "C,,", "-i", &ca]).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Outcome::NoCertutil),
        other => other
            .map(|()| Outcome::Trusted(db_dir))
            .map_err(|e| format!("certutil -A: {e}")),
    }
}

async fn run(program: &str, args: &[&str]) -> std::io::Result<()> {
    let output = Command::new(program).args(args).output().await?;
    if output.status.success() {
        return Ok(());
    }
    Err(std::io::Error::other(
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A `certutil` stand-in that appends its arguments to `log` and, for
    /// `-N`, creates the database file the real one would.
    fn fake_certutil(dir: &Path, log: &Path) -> String {
        let script = dir.join("certutil");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> {log}\n\
                 [ \"$1\" = -N ] && touch \"${{4#sql:}}/cert9.db\"\nexit 0\n",
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.display().to_string()
    }

    #[tokio::test]
    async fn add_to_nssdb_without_a_zone_ca_does_nothing() {
        // Given
        let home = tempfile::tempdir().unwrap();

        // When
        let outcome = add_to_nssdb(None, home.path(), "certutil").await;

        // Then
        assert_eq!(outcome, Ok(Outcome::NoZoneCa));
        assert!(!home.path().join(".pki").exists());
    }

    #[tokio::test]
    async fn add_to_nssdb_creates_the_database_once_and_trusts_the_ca_for_tls() {
        // Given
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let ca = bin.path().join("ca.crt");
        std::fs::write(&ca, "pem").unwrap();
        let log = bin.path().join("log");
        let certutil = fake_certutil(bin.path(), &log);

        // When
        let first = add_to_nssdb(Some(&ca), home.path(), &certutil).await;
        let second = add_to_nssdb(Some(&ca), home.path(), &certutil).await;

        // Then
        let db_dir = home.path().join(".pki/nssdb");
        assert_eq!(first, Ok(Outcome::Trusted(db_dir.clone())));
        assert_eq!(second, Ok(Outcome::Trusted(db_dir.clone())));
        let db = format!("sql:{}", db_dir.display());
        let add = format!("-A -d {db} -n {NICKNAME} -t C,, -i {}", ca.display());
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!("-N --empty-password -d {db}\n{add}\n{add}\n")
        );
    }

    #[tokio::test]
    async fn add_to_nssdb_without_certutil_reports_it() {
        // Given
        let home = tempfile::tempdir().unwrap();
        let ca = home.path().join("ca.crt");
        std::fs::write(&ca, "pem").unwrap();

        // When
        let outcome = add_to_nssdb(Some(&ca), home.path(), "/nonexistent/certutil").await;

        // Then
        assert_eq!(outcome, Ok(Outcome::NoCertutil));
    }
}

//! `moat secret run`: fetch a Task's secrets for one child process, hand them
//! to it in its environment only, and mask their values in what it prints.

use std::collections::BTreeMap;
use std::process::Stdio;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::client::{ClientError, MoatClient};
use crate::commands::CommandExit;

const MASK: &[u8] = b"***";

/// Run `command` with the task secrets `keys` in its environment, and exit
/// with its status.
pub async fn run(
    client: &MoatClient,
    task_id: Option<&str>,
    keys: &[String],
    command: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let task_id = task_id.ok_or_else(|| {
        ClientError::Other("`moat secret run` works only in a task's sandbox".into())
    })?;
    let (program, args) = command
        .split_first()
        .ok_or_else(|| ClientError::Other("Name the command after `--`".into()))?;
    let resp = client
        .raw_post(
            &format!("/api/v1/tasks/{task_id}/secrets/use"),
            &serde_json::json!({ "keys": keys }),
        )
        .await?;
    let values: BTreeMap<String, String> = resp
        .get("values")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .ok_or_else(|| ClientError::Other("The backend sent no values".into()))?;

    let mut child = tokio::process::Command::new(program)
        .args(args)
        .envs(&values)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ClientError::Other(format!("Failed to start {program}: {e}")))?;
    let secrets: Vec<Vec<u8>> = values.into_values().map(String::into_bytes).collect();
    let stdout = child
        .stdout
        .take()
        .map(|out| tokio::spawn(pump(out, tokio::io::stdout(), Masker::new(secrets.clone()))));
    let stderr = child
        .stderr
        .take()
        .map(|err| tokio::spawn(pump(err, tokio::io::stderr(), Masker::new(secrets))));
    let status = child.wait().await?;
    for stream in [stdout, stderr].into_iter().flatten() {
        stream.await??;
    }
    match status.code() {
        Some(0) => Ok(()),
        code => Err(Box::new(CommandExit(code.unwrap_or(1)))),
    }
}

async fn pump(
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    mut masker: Masker,
) -> std::io::Result<()> {
    let mut chunk = vec![0u8; 8192];
    loop {
        let read = from.read(&mut chunk).await?;
        let out = if read == 0 {
            masker.finish()
        } else {
            masker.push(&chunk[..read])
        };
        to.write_all(&out).await?;
        to.flush().await?;
        if read == 0 {
            return Ok(());
        }
    }
}

/// Replaces each secret value in a byte stream with `***`, holding back a
/// tail that could still start one so a value split across chunks is caught.
struct Masker {
    secrets: Vec<Vec<u8>>,
    pending: Vec<u8>,
}

impl Masker {
    fn new(mut secrets: Vec<Vec<u8>>) -> Self {
        secrets.retain(|s| !s.is_empty());
        // Longest first, so a value containing another is masked whole.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Self {
            secrets,
            pending: Vec::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        self.drain(false)
    }

    fn finish(&mut self) -> Vec<u8> {
        self.drain(true)
    }

    fn drain(&mut self, last: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pending.len());
        let mut i = 0;
        while i < self.pending.len() {
            let tail = &self.pending[i..];
            if !last
                && self
                    .secrets
                    .iter()
                    .any(|s| s.len() > tail.len() && s.starts_with(tail))
            {
                break;
            }
            if let Some(found) = self.secrets.iter().find(|s| tail.starts_with(s)) {
                out.extend_from_slice(MASK);
                i += found.len();
            } else {
                out.push(tail[0]);
                i += 1;
            }
        }
        self.pending.drain(..i);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(secrets: &[&str], chunks: &[&str]) -> String {
        let mut masker = Masker::new(secrets.iter().map(|s| s.as_bytes().to_vec()).collect());
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(masker.push(chunk.as_bytes()));
        }
        out.extend(masker.finish());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_value_in_one_chunk_is_masked() {
        assert_eq!(
            masked(&["s3cret"], &["token=s3cret done"]),
            "token=*** done"
        );
    }

    #[test]
    fn a_value_split_across_chunks_is_masked() {
        assert_eq!(masked(&["s3cret"], &["a s3", "c", "ret b"]), "a *** b");
    }

    #[test]
    fn a_value_containing_another_is_masked_whole() {
        assert_eq!(masked(&["abc", "abcdef"], &["x abc", "def y"]), "x *** y");
        assert_eq!(masked(&["abc", "abcdef"], &["x abc", " y"]), "x *** y");
    }

    #[test]
    fn a_prefix_of_a_value_at_the_end_is_printed() {
        assert_eq!(masked(&["s3cret"], &["ends s3c"]), "ends s3c");
    }

    #[test]
    fn output_without_a_value_passes_unchanged() {
        assert_eq!(masked(&["s3cret"], &["plain ", "text"]), "plain text");
    }
}

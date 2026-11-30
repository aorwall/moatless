//! The S3 bucket, region and key prefixes the backend stores files under.

/// S3 / file storage settings.
#[derive(Debug, Clone)]
pub struct S3Config {
    /// S3 bucket name for file uploads.
    pub bucket_name: Option<String>,
    /// S3 key prefix for uploaded files (default: "uploads")
    pub key_prefix: String,
    /// S3 key prefix for sandbox Claude transcripts, stored under
    /// `<prefix>/<task_id>/transcripts.tar` (default "transcripts").
    ///
    /// Reuses the uploads bucket — the backend IRSA already has read/write on
    /// it. Env `TRANSCRIPT_S3_PREFIX`.
    pub transcript_prefix: String,
    /// S3 key prefix for the `s3` storage backend's workspace archives, under
    /// `<prefix>/<task_id>/workspace.tar`. Reuses the uploads bucket.
    ///
    /// The sandbox writes the tar through PUT/GET URLs the backend presigns
    /// for this prefix. Env `WORKSPACE_S3_PREFIX` (default "workspaces").
    pub workspace_prefix: String,
    /// S3 key prefix for published Artifacts, under
    /// `<prefix>/<task_id>/<artifact_id>/v<n>.html`. Reuses the uploads
    /// bucket. Env `ARTIFACT_S3_PREFIX` (default "artifacts").
    pub artifact_prefix: String,
    /// S3 region (default: "us-east-1")
    pub region: String,
}

impl S3Config {
    /// The bucket's virtual-hosted name, which a sandbox's workspace sync
    /// calls: both the restic client and the presigned URLs address it.
    /// `None` for a dotted name, which S3 addresses path-style over HTTPS.
    pub fn bucket_host(&self) -> Option<String> {
        let bucket = self.bucket_name.as_deref()?.trim();
        (!bucket.is_empty() && !bucket.contains('.'))
            .then(|| format!("{bucket}.s3.{}.amazonaws.com", self.region))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(bucket: Option<&str>) -> S3Config {
        S3Config {
            bucket_name: bucket.map(str::to_string),
            key_prefix: String::new(),
            transcript_prefix: String::new(),
            workspace_prefix: String::new(),
            artifact_prefix: String::new(),
            region: "eu-north-1".into(),
        }
    }

    #[test]
    fn the_bucket_host_is_virtual_hosted_and_absent_without_a_bucket() {
        assert_eq!(
            config(Some("uploads")).bucket_host().as_deref(),
            Some("uploads.s3.eu-north-1.amazonaws.com")
        );
        assert_eq!(config(Some(" ")).bucket_host(), None);
        assert_eq!(config(Some("acme.uploads")).bucket_host(), None);
        assert_eq!(config(None).bucket_host(), None);
    }
}

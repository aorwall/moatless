//! One host's driver and the factory that builds it.

use std::sync::Arc;

use async_trait::async_trait;
use moatless_types::source_control::Definition;

use super::{
    ProviderCredentials, PullRequestEvents, PullRequestReviews, PullRequests, SourceControl,
    SourceControlError, SourceControlPolicy,
};

/// One host's driver. A facet the provider cannot serve is absent here; an
/// operation one cannot serve answers [`SourceControlError::Unsupported`].
#[derive(Clone)]
pub struct SourceControlDriver {
    /// The kind's baseline narrowed to what this host's version supports.
    pub definition: Definition,
    /// Lower case, with a non-default port.
    pub host: String,
    pub source_control: Arc<dyn SourceControl>,
    /// `None` where the provider's pull requests are not served yet.
    pub pull_requests: Option<Arc<dyn PullRequests>>,
    /// `None` where T3's pull request page is not served for the provider.
    pub pull_request_reviews: Option<Arc<dyn PullRequestReviews>>,
    /// `None` where the provider's webhooks are not read.
    pub events: Option<Arc<dyn PullRequestEvents>>,
    pub credentials: Arc<dyn ProviderCredentials>,
    /// What a sandbox may write through this host's API proxy.
    pub policy: Arc<dyn SourceControlPolicy>,
}

/// Builds the driver instances of one provider kind, one per host.
#[async_trait]
pub trait DriverFactory: Send + Sync {
    /// The kind's baseline, before any host narrows it.
    fn definition(&self) -> &Definition;

    /// The instance for `host`, read from its config row and narrowed to its
    /// probed version. [`SourceControlError::Unsupported`] when the host is
    /// not one this kind serves, [`SourceControlError::UnsupportedVersion`]
    /// when it runs a version below the kind's minimum.
    async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError>;
}

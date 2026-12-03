//! The source control driver registry: one factory per provider kind. GitHub's
//! pull request page facet lives in `adapter-github-pr`, beside its GraphQL
//! client, so it is handed to the GitHub factory here.

use std::sync::Arc;

use moatless_adapter_github_pr::pull_request_reviews::GithubPullRequestReviews;
use moatless_core::config::Config;
use moatless_identity::forgejo::ForgejoInstances;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::source_control::DriverFactory;
use moatless_source_control::SourceControlDrivers;
use moatless_source_control_forgejo::{ForgejoDriverFactory, ForgejoHostConfig, HostConfigs};
use moatless_source_control_github::GithubDriverFactory;
use moatless_source_control_gitlab::GitlabDriverFactory;

/// Every kind's factory. A Forgejo instance reads its CA bundle from its
/// `forgejo_instances` row when it is built.
pub(crate) fn drivers(
    config: &Config,
    tokens: Arc<dyn GitHostTokenIssuer>,
    forgejo_instances: Arc<ForgejoInstances>,
) -> Arc<SourceControlDrivers> {
    let http = &config.http;
    let archive_timeout = http.plugin_archive.total;
    let configs: HostConfigs = Arc::new(move |host| {
        let instances = forgejo_instances.clone();
        Box::pin(async move {
            let ca_bundle_pem = instances.ca_bundle(&host).await?;
            Ok(Some(ForgejoHostConfig { ca_bundle_pem }))
        })
    });
    Arc::new(SourceControlDrivers::new([
        Arc::new(
            GithubDriverFactory::new(
                config.github_api_base.clone(),
                http.git_content,
                archive_timeout,
                tokens.clone(),
            )
            .with_reviews(Arc::new(GithubPullRequestReviews::new(
                config.github_api_base.clone(),
                http.github,
            ))),
        ) as Arc<dyn DriverFactory>,
        Arc::new(ForgejoDriverFactory::new(
            http.self_hosted_git,
            archive_timeout,
            tokens.clone(),
            configs,
        )),
        Arc::new(GitlabDriverFactory::new(http.git_content, tokens)),
    ]))
}

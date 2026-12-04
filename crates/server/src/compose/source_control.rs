//! The source control driver registry: one factory per provider kind. GitHub's
//! pull request page facet lives in `adapter-github-pr`, beside its GraphQL
//! client, so it is handed to the GitHub factory here.

use std::sync::Arc;

use moatless_adapter_github_pr::pull_request_reviews::GithubPullRequestReviews;
use moatless_adapter_model::connections::ConnectionRouting;
use moatless_adapter_pull_request::webhook::BOT_USER_ID_KEY;
use moatless_core::config::Config;
use moatless_identity::forgejo::ForgejoInstances;
use moatless_ports::identity::GitHostTokenIssuer;
use moatless_ports::source_control::DriverFactory;
use moatless_source_control::SourceControlDrivers;
use moatless_source_control_forgejo::{
    ForgejoDriverFactory, ForgejoHostConfig, HostConfigs, InstanceBots,
};
use moatless_source_control_github::GithubDriverFactory;
use moatless_source_control_gitlab::GitlabDriverFactory;
use moatless_types::source_control::SourceControlProviderKind;

/// Every kind's factory. A Forgejo instance reads its CA bundle from its
/// `forgejo_instances` row when it is built, and its bot from its instance
/// connection on every write, so naming one takes effect without a rebuild.
pub(crate) fn drivers(
    config: &Config,
    tokens: Arc<dyn GitHostTokenIssuer>,
    forgejo_instances: Arc<ForgejoInstances>,
    connections: Arc<ConnectionRouting>,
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
    let bots: InstanceBots = Arc::new(move |host| {
        let connections = connections.clone();
        Box::pin(async move {
            let connection = connections
                .by_scope_value(SourceControlProviderKind::Forgejo.as_str(), &host)
                .await?;
            Ok(connection.and_then(|c| {
                c.transport_config
                    .get(BOT_USER_ID_KEY)
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            }))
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
            bots,
        )),
        Arc::new(GitlabDriverFactory::new(http.git_content, tokens)),
    ]))
}

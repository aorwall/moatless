//! The egress zones' `ext_authz` service.

use std::sync::Arc;

use moatless_core::config::Config;
use moatless_sandbox_k8s::client::K8sClient;

use super::Ports;
use crate::egress_authz::{CachedPods, EgressAuthz, K8sSandboxPods, NetworkSecrets};
use crate::service_proxy::ServiceProxyGateway;

/// The service and the port and token it is served with, or `None` when the
/// deployment defines no zone or runs sandboxes outside Kubernetes.
pub(crate) fn egress_authz(
    config: &Config,
    ports: &Ports,
    k8s: Option<&K8sClient>,
    services: Arc<ServiceProxyGateway>,
    network_secrets: Arc<NetworkSecrets>,
) -> Option<(u16, String, Arc<EgressAuthz>)> {
    let authz = config.sandbox.egress_zones.authz()?;
    let Some(k8s) = k8s else {
        tracing::warn!(
            "SANDBOX_EGRESS_ZONES is set but sandboxes do not run on Kubernetes; \
             no zone gateway is answered"
        );
        return None;
    };
    let callers = Arc::new(crate::proxy::caller::SandboxCallers::new(
        ports.sandbox_graph.sandbox_ingress(),
        ports.sandbox_graph.token_generations(),
        config.sandbox.task_token_secret.clone(),
    ));
    let service = EgressAuthz::new(
        config.sandbox.egress_zones.clone(),
        CachedPods::new(Arc::new(K8sSandboxPods(k8s.clone()))),
        callers,
        moatless_workspaces::compose::workspace_grants(
            ports.pool.clone(),
            config.workspace_sync.identity_grants.clone(),
        ),
        Some(services),
        Some(network_secrets),
    )
    .with_storage_host(config.s3.bucket_host());
    Some((authz.port, authz.token.clone(), Arc::new(service)))
}

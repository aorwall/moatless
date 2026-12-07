//! The egress zones' `ext_authz` service.

use std::sync::Arc;

use moatless_core::config::Config;
use moatless_sandbox_k8s::client::K8sClient;

use super::Ports;
use crate::egress_authz::{
    CachedPods, EgressAuthz, IngressAddresses, K8sSandboxPods, NetworkSecrets, SystemResolver,
};
use crate::service_proxy::ServiceProxyGateway;

/// The zones' `ext_authz` service, with what serves it.
pub(crate) struct ZoneAuthz {
    pub port: u16,
    pub token: String,
    pub authz: Arc<EgressAuthz>,
    /// The service's pod cache, for `spawn_pod_departures` to evict from.
    pub pods: Arc<CachedPods>,
    pub k8s: K8sClient,
    /// For `spawn_ingress_refresh` to keep current.
    pub ingress: Arc<IngressAddresses>,
}

/// The service, or `None` when the deployment defines no zone or runs
/// sandboxes outside Kubernetes.
pub(crate) fn egress_authz(
    config: &Config,
    ports: &Ports,
    k8s: Option<&K8sClient>,
    services: Arc<ServiceProxyGateway>,
    network_secrets: Arc<NetworkSecrets>,
) -> Option<ZoneAuthz> {
    let authz = config.sandbox.profiles.authz()?;
    let Some(k8s) = k8s else {
        tracing::warn!(
            "SANDBOX_PROFILES defines a zone but sandboxes do not run on Kubernetes; \
             no zone gateway is answered"
        );
        return None;
    };
    let callers = Arc::new(crate::proxy::caller::SandboxCallers::new(
        ports.sandbox_graph.sandbox_ingress(),
        ports.sandbox_graph.token_generations(),
        config.sandbox.task_token_keys.clone(),
    ));
    let pods = Arc::new(CachedPods::new(Arc::new(K8sSandboxPods(k8s.clone()))));
    let ingress = Arc::new(IngressAddresses::new(
        authz.ingress_hosts.clone(),
        Arc::new(SystemResolver),
    ));
    let service = EgressAuthz::new(
        config.sandbox.profiles.clone(),
        pods.clone(),
        callers,
        ports.workspace_catalog.clone(),
        Some(services),
        Some(network_secrets),
    )
    .with_storage_host(config.s3.bucket_host())
    .with_ingress(ingress.clone());
    Some(ZoneAuthz {
        port: authz.port,
        token: authz.token.clone(),
        authz: Arc::new(service),
        pods,
        k8s: k8s.clone(),
        ingress,
    })
}

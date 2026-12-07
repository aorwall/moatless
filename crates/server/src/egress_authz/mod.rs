//! The `ext_authz` service the egress zones' gateways ask about every request.
//!
//! A zone request carries no token: the caller is the Running sandbox pod at
//! the request's source IP. That holds only while a zone pod has no route
//! around its gateway, which the zone's `NetworkPolicy` and the `dockerAccess`
//! refusal in a privileged zone keep true.

mod grpc;
mod network_secrets;
mod own_address;
mod pods;
mod service;

pub(crate) use grpc::spawn_egress_authz_server;
pub(crate) use network_secrets::NetworkSecrets;
pub(crate) use own_address::{IngressAddresses, SystemResolver, spawn_ingress_refresh};
pub(crate) use pods::{CachedPods, K8sSandboxPods, spawn_pod_departures};
pub(crate) use service::EgressAuthz;

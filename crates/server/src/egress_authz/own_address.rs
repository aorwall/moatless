//! The ingress load balancer's addresses, which no forwarded connection
//! reaches whatever name it used: a forged `Host` sent through any name that
//! resolves there reaches the deployment's own API.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

/// How often [`spawn_ingress_refresh`] resolves the load balancer's names.
const REFRESH_EVERY: Duration = Duration::from_secs(30);
/// How long an address the names stopped returning is still refused: a
/// gateway's DNS cache may hold it that long, and a load balancer node keeps
/// serving for a while after DNS drops it.
const RETAIN: Duration = Duration::from_secs(3600);

/// Resolves a name to its addresses.
#[async_trait]
pub(crate) trait Resolve: Send + Sync {
    async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String>;
}

/// The system resolver, which in a pod is the cluster DNS the gateways use.
pub(crate) struct SystemResolver;

#[async_trait]
impl Resolve for SystemResolver {
    async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        tokio::net::lookup_host((host, 0))
            .await
            .map(|addrs| addrs.map(|a| a.ip()).collect())
            .map_err(|e| format!("{host}: {e}"))
    }
}

/// Every address the ingress load balancer's names returned within [`RETAIN`].
pub(crate) struct IngressAddresses {
    names: Vec<String>,
    resolver: Arc<dyn Resolve>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// False until the first [`IngressAddresses::refresh`]: until then no
    /// forwarded connection is allowed.
    loaded: bool,
    seen: HashMap<IpAddr, Instant>,
}

/// Why a forwarded host may not be reached.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OwnAddress {
    /// The names were never resolved, so no address is known to be safe.
    NotLoaded,
    /// The host itself did not resolve.
    Unresolved(String),
    /// The host resolves to `0`, a load balancer address.
    Ingress(IpAddr),
}

impl IngressAddresses {
    /// `names` are DNS names of the ingress load balancer.
    pub(crate) fn new(names: Vec<String>, resolver: Arc<dyn Resolve>) -> Self {
        Self {
            names,
            resolver,
            state: Mutex::new(State::default()),
        }
    }

    /// Resolves every name and adds what it returns. A name that fails keeps
    /// its earlier addresses until [`RETAIN`] drops them. The set counts as
    /// loaded only once some name has resolved, so a failed first refresh
    /// leaves every tunnel refused rather than allowed.
    pub(crate) async fn refresh(&self) {
        let now = Instant::now();
        let mut found = Vec::new();
        let mut resolved_any = false;
        for name in &self.names {
            match self.resolver.resolve(name).await {
                Ok(addrs) => {
                    resolved_any = true;
                    found.extend(addrs);
                }
                Err(error) => {
                    warn!(%error, "Could not resolve an ingress load balancer name");
                    metrics::counter!("moatless_egress_ingress_refresh_errors_total").increment(1);
                }
            }
        }
        let mut state = self.lock();
        state.loaded |= resolved_any;
        if !state.loaded {
            error!(
                names = ?self.names,
                "No ingress load balancer name resolved; every zone tunnel is refused"
            );
        }
        for ip in found {
            state.seen.insert(ip.to_canonical(), now);
        }
        state
            .seen
            .retain(|_, at| now.saturating_duration_since(*at) < RETAIN);
    }

    /// Resolves `host`, an address literal or a name, and refuses it when any
    /// of its addresses is the load balancer's.
    pub(crate) async fn check(&self, host: &str) -> Result<(), OwnAddress> {
        if self.names.is_empty() {
            return Ok(());
        }
        if !self.lock().loaded {
            return Err(OwnAddress::NotLoaded);
        }
        let literal = host.trim_start_matches('[').trim_end_matches(']');
        let addrs = match literal.parse::<IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => self
                .resolver
                .resolve(host)
                .await
                .map_err(OwnAddress::Unresolved)?,
        };
        let state = self.lock();
        match addrs
            .into_iter()
            .map(|ip| ip.to_canonical())
            .find(|ip| state.seen.contains_key(ip))
        {
            Some(ip) => Err(OwnAddress::Ingress(ip)),
            None => Ok(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // reason: the state holds no invariant a panicking writer could break.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Refreshes `addresses` every [`REFRESH_EVERY`] until `cancel`.
pub(crate) fn spawn_ingress_refresh(
    addresses: Arc<IngressAddresses>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            addresses.refresh().await;
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(REFRESH_EVERY) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `alb` and `x.preview.example.com` resolve to the load balancer.
    struct Fake;

    #[async_trait]
    impl Resolve for Fake {
        async fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
            match host {
                "alb" | "x.preview.example.com" => Ok(vec!["203.0.113.10".parse().unwrap()]),
                "nowhere.example.com" => Err("no such host".into()),
                _ => Ok(vec!["198.51.100.7".parse().unwrap()]),
            }
        }
    }

    #[tokio::test]
    async fn nothing_is_forwarded_before_the_names_resolve() {
        let addresses = IngressAddresses::new(vec!["alb".into()], Arc::new(Fake));
        assert_eq!(
            addresses.check("pypi.org").await,
            Err(OwnAddress::NotLoaded)
        );
        addresses.refresh().await;
        assert_eq!(addresses.check("pypi.org").await, Ok(()));
    }

    #[tokio::test]
    async fn a_refresh_that_resolves_no_name_leaves_tunnels_refused() {
        let addresses = IngressAddresses::new(vec!["nowhere.example.com".into()], Arc::new(Fake));
        addresses.refresh().await;
        assert_eq!(
            addresses.check("pypi.org").await,
            Err(OwnAddress::NotLoaded)
        );
    }

    #[tokio::test]
    async fn a_load_balancer_address_is_refused_by_name_or_literal() {
        let addresses = IngressAddresses::new(vec!["alb".into()], Arc::new(Fake));
        addresses.refresh().await;
        let ingress = Err(OwnAddress::Ingress("203.0.113.10".parse().unwrap()));
        assert_eq!(addresses.check("x.preview.example.com").await, ingress);
        assert_eq!(addresses.check("203.0.113.10").await, ingress);
        assert_eq!(addresses.check("[::ffff:203.0.113.10]").await, ingress);
        assert!(matches!(
            addresses.check("nowhere.example.com").await,
            Err(OwnAddress::Unresolved(_))
        ));
    }

    #[tokio::test]
    async fn without_names_nothing_is_resolved_or_refused() {
        let addresses = IngressAddresses::new(Vec::new(), Arc::new(Fake));
        assert_eq!(addresses.check("x.preview.example.com").await, Ok(()));
    }
}

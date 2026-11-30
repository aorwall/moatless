//! The Running sandbox pod at a source IP, cached briefly.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use moatless_sandbox_k8s::client::K8sClient;
use moatless_sandbox_k8s::sandbox_resources::{SandboxPod, running_sandbox_pod_at};
use tokio::time::Instant;

/// How long an IP's pod is reused. Bounds how long a recycled IP can still
/// speak for the sandbox that held it.
const POD_CACHE_TTL: Duration = Duration::from_secs(5);
/// Entries held before the cache is emptied; the IPs a zone policy admits
/// are its own sandboxes, so this bounds a misbehaving caller's cost only.
const POD_CACHE_CAPACITY: usize = 4096;

/// Finds the Running sandbox pod at an IP.
#[async_trait]
pub(crate) trait SandboxPods: Send + Sync {
    async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String>;
}

pub(crate) struct K8sSandboxPods(pub K8sClient);

#[async_trait]
impl SandboxPods for K8sSandboxPods {
    async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
        running_sandbox_pod_at(&self.0, ip)
            .await
            .map_err(|e| e.to_string())
    }
}

/// [`SandboxPods`] behind a [`POD_CACHE_TTL`] cache, which holds a miss too.
pub(crate) struct CachedPods {
    inner: Arc<dyn SandboxPods>,
    cache: Mutex<HashMap<IpAddr, (Instant, Option<SandboxPod>)>>,
}

impl CachedPods {
    pub(crate) fn new(inner: Arc<dyn SandboxPods>) -> Self {
        Self {
            inner,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// A lookup error is not cached.
    pub(crate) async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
        let now = Instant::now();
        if let Some((at, pod)) = self.lock().get(&ip)
            && now.duration_since(*at) < POD_CACHE_TTL
        {
            return Ok(pod.clone());
        }
        let pod = self.inner.running_at(ip).await?;
        let mut cache = self.lock();
        if cache.len() >= POD_CACHE_CAPACITY {
            cache.clear();
        }
        cache.insert(ip, (now, pod.clone()));
        Ok(pod)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<IpAddr, (Instant, Option<SandboxPod>)>> {
        // reason: the map holds no invariant a panicking writer could break.
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct Counting(AtomicUsize);

    #[async_trait]
    impl SandboxPods for Counting {
        async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok((ip.to_string() == "10.0.1.5").then(|| SandboxPod {
                sandbox_id: "task-1".to_string(),
                network_profile: Some("smoke".to_string()),
            }))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_is_reused_until_the_ttl_and_a_miss_is_cached_too() {
        let inner = Arc::new(Counting(AtomicUsize::new(0)));
        let pods = CachedPods::new(inner.clone());
        let known: IpAddr = "10.0.1.5".parse().unwrap();
        let unknown: IpAddr = "10.0.1.6".parse().unwrap();

        assert!(pods.running_at(known).await.unwrap().is_some());
        assert!(pods.running_at(known).await.unwrap().is_some());
        assert!(pods.running_at(unknown).await.unwrap().is_none());
        assert!(pods.running_at(unknown).await.unwrap().is_none());
        assert_eq!(inner.0.load(Ordering::SeqCst), 2);

        tokio::time::advance(POD_CACHE_TTL).await;
        assert!(pods.running_at(known).await.unwrap().is_some());
        assert_eq!(inner.0.load(Ordering::SeqCst), 3);
    }
}

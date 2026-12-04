//! The Running sandbox pod at a source IP, cached while a watch reports every
//! pod that leaves its IP.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use moatless_sandbox_k8s::client::K8sClient;
use moatless_sandbox_k8s::sandbox_resources::{
    SandboxPod, SandboxPodChange, running_sandbox_pod_at, sandbox_pod_changes,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// How long an IP's pod is reused, as a backstop to the watch's evictions.
const POD_CACHE_TTL: Duration = Duration::from_secs(5);
/// Entries held before the cache is emptied; only found pods are held, so
/// this bounds the entries that departed pods leave behind.
const POD_CACHE_CAPACITY: usize = 4096;
/// The longest wait before a failed watch of departures is started again.
const MAX_WATCH_BACKOFF: Duration = Duration::from_secs(30);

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

/// [`SandboxPods`] behind a cache of found pods that a departure evicts.
///
/// Nothing is cached until [`Self::apply`] has seen [`SandboxPodChange::Listed`]:
/// an entry is sound only while a departure that frees its IP is sure to
/// evict it before another pod can be given the IP.
pub(crate) struct CachedPods {
    inner: Arc<dyn SandboxPods>,
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    watched: bool,
    /// Bumped by every departure and relist, so a lookup that one overtook,
    /// whose answer may name the departed pod, is not cached.
    epoch: u64,
    pods: HashMap<IpAddr, (Instant, SandboxPod)>,
}

impl CachedPods {
    pub(crate) fn new(inner: Arc<dyn SandboxPods>) -> Self {
        Self {
            inner,
            state: Mutex::new(CacheState::default()),
        }
    }

    /// A miss and a lookup error are not cached: a new pod calls out before the
    /// API lists it Running at its IP, and a cached miss would refuse it longer.
    /// Nor is a terminating pod: the watch already reported its departure, so
    /// nothing would evict it when its IP passes to another pod.
    pub(crate) async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
        let now = Instant::now();
        let epoch = {
            let state = self.lock();
            if state.watched
                && let Some((at, pod)) = state.pods.get(&ip)
                && now.duration_since(*at) < POD_CACHE_TTL
            {
                return Ok(Some(pod.clone()));
            }
            state.epoch
        };
        let Some(pod) = self.inner.running_at(ip).await? else {
            return Ok(None);
        };
        if pod.terminating {
            return Ok(Some(pod));
        }
        let mut state = self.lock();
        if state.watched && state.epoch == epoch {
            if state.pods.len() >= POD_CACHE_CAPACITY {
                state.pods.clear();
            }
            state.pods.insert(ip, (now, pod.clone()));
        }
        Ok(Some(pod))
    }

    /// Applies one event of the watch [`spawn_pod_departures`] runs.
    pub(crate) fn apply(&self, change: SandboxPodChange) {
        let mut state = self.lock();
        state.epoch += 1;
        match change {
            SandboxPodChange::Relisting => {
                state.watched = false;
                state.pods.clear();
            }
            SandboxPodChange::Listed => state.watched = true,
            SandboxPodChange::Departed(uid) => state.pods.retain(|_, (_, pod)| pod.uid != uid),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        // reason: the state holds no invariant a panicking writer could break.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Feeds `pods` every sandbox pod departure until `cancel`.
///
/// Each replica runs its own, deliberately rather than reusing the pod
/// lifecycle watcher: that one runs on the leader only, and every replica
/// answers zone checks from its own cache.
pub(crate) fn spawn_pod_departures(
    k8s: K8sClient,
    pods: Arc<CachedPods>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(1);
        loop {
            let changes = sandbox_pod_changes(&k8s);
            tokio::pin!(changes);
            let error = loop {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    change = changes.next() => match change {
                        Some(Ok(change)) => {
                            if change == SandboxPodChange::Listed {
                                backoff = Duration::from_secs(1);
                            }
                            pods.apply(change);
                        }
                        Some(Err(error)) => break error.to_string(),
                        None => break "the watch ended".to_string(),
                    },
                }
            };
            // A watch that failed may have missed a departure.
            pods.apply(SandboxPodChange::Relisting);
            warn!(%error, retry_in = ?backoff, "Sandbox pod watch failed; pod lookups are uncached");
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(MAX_WATCH_BACKOFF);
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::sync::Notify;

    use super::*;

    const KNOWN: &str = "10.0.1.5";

    /// Answers `KNOWN` with the pod `uid` names, `uid-1` until set, and
    /// `terminating` as set. With
    /// `hold` set, the first lookup signals `entered` and waits on `release`.
    #[derive(Default)]
    struct Counting {
        calls: AtomicUsize,
        uid: Mutex<&'static str>,
        terminating: AtomicBool,
        hold: AtomicBool,
        entered: Notify,
        release: Notify,
    }

    impl Counting {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl SandboxPods for Counting {
        async fn running_at(&self, ip: IpAddr) -> Result<Option<SandboxPod>, String> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 && self.hold.load(Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let uid = match *self.uid.lock().unwrap() {
                "" => "uid-1",
                uid => uid,
            };
            Ok((ip.to_string() == KNOWN).then(|| SandboxPod {
                uid: uid.to_string(),
                sandbox_id: "task-1".to_string(),
                network_profile: Some("smoke".to_string()),
                terminating: self.terminating.load(Ordering::SeqCst),
            }))
        }
    }

    fn watched(inner: Arc<Counting>) -> CachedPods {
        let pods = CachedPods::new(inner);
        pods.apply(SandboxPodChange::Relisting);
        pods.apply(SandboxPodChange::Listed);
        pods
    }

    #[tokio::test(start_paused = true)]
    async fn a_found_pod_is_reused_until_the_ttl_and_a_miss_is_looked_up_again() {
        let inner = Arc::new(Counting::default());
        let pods = watched(inner.clone());
        let known: IpAddr = KNOWN.parse().unwrap();
        let unknown: IpAddr = "10.0.1.6".parse().unwrap();

        assert!(pods.running_at(known).await.unwrap().is_some());
        assert!(pods.running_at(known).await.unwrap().is_some());
        assert_eq!(inner.calls(), 1);
        assert!(pods.running_at(unknown).await.unwrap().is_none());
        assert!(pods.running_at(unknown).await.unwrap().is_none());
        assert_eq!(inner.calls(), 3);

        tokio::time::advance(POD_CACHE_TTL).await;
        assert!(pods.running_at(known).await.unwrap().is_some());
        assert_eq!(inner.calls(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_departed_pod_is_evicted_and_its_recycled_ip_names_the_new_pod() {
        let inner = Arc::new(Counting::default());
        let pods = watched(inner.clone());
        let ip: IpAddr = KNOWN.parse().unwrap();
        assert_eq!(pods.running_at(ip).await.unwrap().unwrap().uid, "uid-1");

        *inner.uid.lock().unwrap() = "uid-2";
        pods.apply(SandboxPodChange::Departed("uid-1".to_string()));
        assert_eq!(pods.running_at(ip).await.unwrap().unwrap().uid, "uid-2");
        assert_eq!(inner.calls(), 2);
        // A late event about another pod does not evict the new one.
        pods.apply(SandboxPodChange::Departed("uid-9".to_string()));
        assert_eq!(pods.running_at(ip).await.unwrap().unwrap().uid, "uid-2");
        assert_eq!(inner.calls(), 2);
    }

    /// The watch reported its departure already, so no event would evict it.
    #[tokio::test(start_paused = true)]
    async fn a_terminating_pod_is_looked_up_on_every_request() {
        let inner = Arc::new(Counting::default());
        inner.terminating.store(true, Ordering::SeqCst);
        let pods = watched(inner.clone());
        let ip: IpAddr = KNOWN.parse().unwrap();
        assert!(pods.running_at(ip).await.unwrap().unwrap().terminating);
        assert!(pods.running_at(ip).await.unwrap().unwrap().terminating);
        assert_eq!(inner.calls(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_cached_while_no_watch_reports_departures() {
        let inner = Arc::new(Counting::default());
        let pods = CachedPods::new(inner.clone());
        let ip: IpAddr = KNOWN.parse().unwrap();
        assert!(pods.running_at(ip).await.unwrap().is_some());
        assert!(pods.running_at(ip).await.unwrap().is_some());
        assert_eq!(inner.calls(), 2);

        pods.apply(SandboxPodChange::Listed);
        assert!(pods.running_at(ip).await.unwrap().is_some());
        pods.apply(SandboxPodChange::Relisting);
        assert!(pods.running_at(ip).await.unwrap().is_some());
        assert_eq!(inner.calls(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_a_departure_overtook_is_not_cached() {
        let inner = Arc::new(Counting::default());
        let pods = Arc::new(watched(inner.clone()));
        let ip: IpAddr = KNOWN.parse().unwrap();
        inner.hold.store(true, Ordering::SeqCst);
        let lookup = tokio::spawn({
            let pods = pods.clone();
            async move { pods.running_at(ip).await }
        });
        inner.entered.notified().await;
        pods.apply(SandboxPodChange::Departed("uid-1".to_string()));
        inner.release.notify_one();
        assert!(lookup.await.unwrap().unwrap().is_some());

        assert!(pods.running_at(ip).await.unwrap().is_some());
        assert_eq!(inner.calls(), 2);
    }
}

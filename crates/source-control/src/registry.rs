use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use moatless_ports::source_control::{DriverFactory, SourceControlDriver, SourceControlError};
use moatless_types::source_control::{Definition, SourceControlProviderKind, SourceControlRepo};

/// How long a built instance is served before it is rebuilt. Bounds how stale
/// another replica's instance gets after a host row changes, since
/// [`SourceControlDrivers::invalidate`] reaches only this process.
const INSTANCE_TTL: Duration = Duration::from_mins(10);

/// The most instances held at once. Hosts come from repository remotes, which
/// any workspace member can write, so the cache must not grow with them.
const MAX_INSTANCES: usize = 256;

/// One driver instance per provider kind and host, built on first use by the
/// kind's factory and cached.
pub struct SourceControlDrivers {
    factories: HashMap<SourceControlProviderKind, Arc<dyn DriverFactory>>,
    instances: Mutex<HashMap<(SourceControlProviderKind, String), Cached>>,
    /// Bumped by every [`Self::invalidate`], so a build that read a row from
    /// before one is served once rather than cached for [`INSTANCE_TTL`].
    invalidations: AtomicU64,
}

struct Cached {
    driver: Arc<SourceControlDriver>,
    built: Instant,
}

impl SourceControlDrivers {
    /// A registry serving the kinds `factories` build. A later factory for the
    /// same kind replaces an earlier one.
    pub fn new(factories: impl IntoIterator<Item = Arc<dyn DriverFactory>>) -> Self {
        Self {
            factories: factories
                .into_iter()
                .map(|factory| (factory.definition().kind, factory))
                .collect(),
            instances: Mutex::new(HashMap::new()),
            invalidations: AtomicU64::new(0),
        }
    }

    /// `kind`'s baseline definition, before any host narrows it; `None` for a
    /// kind no factory serves.
    pub fn definition(&self, kind: SourceControlProviderKind) -> Option<&Definition> {
        self.factories
            .get(&kind)
            .map(|factory| factory.definition())
    }

    /// The instance serving `repo`'s provider kind and host.
    pub async fn for_repo(
        &self,
        repo: &SourceControlRepo,
    ) -> Result<Arc<SourceControlDriver>, SourceControlError> {
        self.for_host(repo.provider(), repo.host()).await
    }

    /// The instance serving `kind` at `host`, which keeps a non-default port.
    ///
    /// A failed build is not cached, so the next call tries again.
    pub async fn for_host(
        &self,
        kind: SourceControlProviderKind,
        host: &str,
    ) -> Result<Arc<SourceControlDriver>, SourceControlError> {
        let key = (kind, host.to_ascii_lowercase());
        if let Some(cached) = self.lock().get(&key)
            && cached.built.elapsed() < INSTANCE_TTL
        {
            return Ok(cached.driver.clone());
        }
        let factory = self
            .factories
            .get(&kind)
            .ok_or(SourceControlError::Unsupported {
                provider: kind,
                operation: "a source control driver",
            })?;
        // Two callers racing here both build; the probe is idempotent, and
        // holding a lock across it would stall every other host behind a slow one.
        let invalidations = self.invalidations.load(Ordering::Acquire);
        let driver = Arc::new(factory.build(&key.1).await?);
        let mut instances = self.lock();
        if self.invalidations.load(Ordering::Acquire) != invalidations {
            return Ok(driver);
        }
        if instances.len() >= MAX_INSTANCES && !instances.contains_key(&key) {
            let oldest = instances
                .iter()
                .min_by_key(|(_, cached)| cached.built)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                instances.remove(&oldest);
            }
        }
        instances.insert(
            key,
            Cached {
                driver: driver.clone(),
                built: Instant::now(),
            },
        );
        Ok(driver)
    }

    /// Drop the cached instance for `kind` at `host`, after its config row
    /// changed or was removed. The next call builds it again. Only this
    /// process's cache: another replica serves its instance until
    /// [`INSTANCE_TTL`] runs out.
    pub fn invalidate(&self, kind: SourceControlProviderKind, host: &str) {
        let mut instances = self.lock();
        self.invalidations.fetch_add(1, Ordering::AcqRel);
        instances.remove(&(kind, host.to_ascii_lowercase()));
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(SourceControlProviderKind, String), Cached>> {
        // reason: the map holds no invariant a panicking writer could break.
        self.instances
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicUsize;

    use async_trait::async_trait;
    use moatless_ports::source_control::{
        BranchList, DirectoryEntry, MockProviderCredentials, OrganizationListing,
        OrganizationRepository, PolicyScope, PullRequestApiWrite, Refusal, SourceControl,
        SourceControlPolicy,
    };
    use moatless_types::source_control::{Capabilities, RemoteShape, Terminology};

    use super::*;

    /// A facet that serves nothing: these tests only count builds.
    struct NoReads;

    fn none() -> SourceControlError {
        SourceControlError::Unsupported {
            provider: SourceControlProviderKind::Forgejo,
            operation: "anything",
        }
    }

    #[async_trait]
    impl SourceControl for NoReads {
        async fn repository_readable(
            &self,
            _: &SourceControlRepo,
            _: Option<&str>,
        ) -> Result<bool, SourceControlError> {
            Err(none())
        }
        async fn list_directory(
            &self,
            _: &SourceControlRepo,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<Option<Vec<DirectoryEntry>>, SourceControlError> {
            Err(none())
        }
        async fn symlink_target(
            &self,
            _: &SourceControlRepo,
            _: &str,
            _: Option<&str>,
        ) -> Result<Option<String>, SourceControlError> {
            Err(none())
        }
        async fn read_file(
            &self,
            _: &SourceControlRepo,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<Option<String>, SourceControlError> {
            Err(none())
        }
        async fn branch_head(
            &self,
            _: &SourceControlRepo,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<String, SourceControlError> {
            Err(none())
        }
        async fn archive(
            &self,
            _: &SourceControlRepo,
            _: &str,
            _: Option<&str>,
            _: usize,
        ) -> Result<Option<Vec<u8>>, SourceControlError> {
            Err(none())
        }
        async fn default_branch(
            &self,
            _: &SourceControlRepo,
            _: Option<&str>,
        ) -> Result<Option<String>, SourceControlError> {
            Err(none())
        }
        async fn list_branches(
            &self,
            _: &SourceControlRepo,
            _: &str,
        ) -> Result<BranchList, SourceControlError> {
            Err(none())
        }
        async fn check_access(
            &self,
            _: &SourceControlRepo,
            _: &str,
        ) -> Result<(), SourceControlError> {
            Err(none())
        }
        async fn list_owner_repositories(
            &self,
            _: &str,
            _: &str,
        ) -> Result<OrganizationListing, SourceControlError> {
            Err(none())
        }
        async fn owner_repository(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Option<OrganizationRepository>, SourceControlError> {
            Err(none())
        }
    }

    struct CountingFactory {
        definition: Definition,
        builds: AtomicUsize,
        /// Run inside each build, as a row saved while the build is in flight.
        during_build: OnceLock<Box<dyn Fn() + Send + Sync>>,
    }

    impl CountingFactory {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                definition: Definition {
                    kind: SourceControlProviderKind::Forgejo,
                    label: "Forgejo",
                    pull_request_segment: "pulls",
                    terminology: Terminology {
                        short_label: "PR",
                        singular: "pull request",
                        plural: "pull requests",
                    },
                    capabilities: Capabilities {
                        reply_in_thread: false,
                        resolve_thread: false,
                        draft: false,
                        stacks: false,
                        search: false,
                        check_runs: false,
                        auto_merge: true,
                        review_summary_required_on_request_changes: true,
                        actions_api: false,
                        delete_branch: false,
                        range_comments: false,
                        reviewer_search: false,
                        artifacts: false,
                    },
                    remote: RemoteShape::AnyHost,
                },
                builds: AtomicUsize::new(0),
                during_build: OnceLock::new(),
            })
        }
    }

    struct RefuseAll;

    impl SourceControlPolicy for RefuseAll {
        fn rest_needs_body(&self, _: &str, _: &str) -> bool {
            false
        }

        fn check_rest(
            &self,
            _: &PolicyScope,
            _: &str,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<(), Refusal> {
            Err(Refusal::new("denied_write", "refused"))
        }

        fn pull_request_write(
            &self,
            _: &SourceControlRepo,
            _: PullRequestApiWrite,
        ) -> (&'static str, String) {
            ("POST", String::new())
        }
    }

    #[async_trait]
    impl DriverFactory for CountingFactory {
        fn definition(&self) -> &Definition {
            &self.definition
        }

        async fn build(&self, host: &str) -> Result<SourceControlDriver, SourceControlError> {
            self.builds.fetch_add(1, Ordering::SeqCst);
            if let Some(during_build) = self.during_build.get() {
                during_build();
            }
            Ok(SourceControlDriver {
                definition: self.definition.clone(),
                host: host.to_string(),
                source_control: Arc::new(NoReads),
                pull_requests: None,
                pull_request_reviews: None,
                events: None,
                credentials: Arc::new(MockProviderCredentials::new()),
                policy: Arc::new(RefuseAll),
            })
        }
    }

    #[tokio::test]
    async fn an_instance_is_built_once_per_host_until_invalidated() {
        let factory = CountingFactory::new();
        let drivers = SourceControlDrivers::new([factory.clone() as Arc<dyn DriverFactory>]);
        let kind = SourceControlProviderKind::Forgejo;

        let a = drivers
            .for_host(kind, "Git.Example.com:3000")
            .await
            .unwrap();
        drivers
            .for_host(kind, "git.example.com:3000")
            .await
            .unwrap();
        assert_eq!(a.host, "git.example.com:3000");
        assert_eq!(factory.builds.load(Ordering::SeqCst), 1);

        drivers.for_host(kind, "git.example.com").await.unwrap();
        assert_eq!(factory.builds.load(Ordering::SeqCst), 2);

        drivers.invalidate(kind, "git.example.com:3000");
        drivers
            .for_host(kind, "git.example.com:3000")
            .await
            .unwrap();
        assert_eq!(factory.builds.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_build_overtaken_by_an_invalidation_is_not_cached() {
        let factory = CountingFactory::new();
        let drivers = Arc::new(SourceControlDrivers::new([
            factory.clone() as Arc<dyn DriverFactory>
        ]));
        let kind = SourceControlProviderKind::Forgejo;
        let weak = Arc::downgrade(&drivers);
        let _ = factory.during_build.set(Box::new(move || {
            if let Some(drivers) = weak.upgrade() {
                drivers.invalidate(kind, "git.example.com");
            }
        }));

        drivers.for_host(kind, "git.example.com").await.unwrap();
        drivers.for_host(kind, "git.example.com").await.unwrap();
        assert_eq!(factory.builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_kind_without_a_factory_is_unsupported() {
        let drivers = SourceControlDrivers::new([CountingFactory::new() as Arc<dyn DriverFactory>]);
        assert!(matches!(
            drivers
                .for_host(SourceControlProviderKind::Gitlab, "gitlab.com")
                .await,
            Err(SourceControlError::Unsupported { .. })
        ));
        assert!(
            drivers
                .definition(SourceControlProviderKind::Gitlab)
                .is_none()
        );
    }
}

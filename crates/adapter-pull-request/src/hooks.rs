//! Keeping a declared instance's organization webhooks signed with the secret
//! its `connections` entry declares.

use std::sync::Arc;

use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_ports::source_control::{HookTarget, InstalledHook, SourceControlError};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::Actor;
use moatless_types::source_control::{SourceControlProviderKind, SourceControlRepo};
use sha2::{Digest, Sha256};

/// What [`HookProvisioning::reconcile`] did to one organization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookReconciliation {
    pub hook: InstalledHook,
    /// `false` when the hook already delivered to the current URL.
    pub created: bool,
    /// Moatless hooks removed: stale ones, and duplicates of the kept one.
    pub deleted: usize,
}

/// Installs and replaces webhooks as an instance's bot.
pub struct HookProvisioning {
    drivers: Arc<SourceControlDrivers>,
}

impl HookProvisioning {
    pub fn new(drivers: Arc<SourceControlDrivers>) -> Self {
        Self { drivers }
    }

    /// Leaves `org` with one Moatless hook, delivering to [`webhook_url`] and
    /// signed with `secret`, read and written as `bot_user_id`. A Moatless
    /// hook whose URL carries another fingerprint, or that lacks an event, is
    /// deleted and recreated rather than edited: Forgejo 15's PATCH drops the
    /// `action_run_*` events a POST keeps.
    pub async fn reconcile(
        &self,
        provider: SourceControlProviderKind,
        host: &str,
        bot_user_id: &str,
        org: &str,
        base_url: &str,
        secret: &str,
    ) -> Result<HookReconciliation, AdapterError> {
        let host = host.to_ascii_lowercase();
        let api = |e: SourceControlError| SharedAdapterError::AdapterApi(e.to_string());
        let driver = self
            .drivers
            .for_host(provider, &host)
            .await
            .map_err(|e| SharedAdapterError::AdapterApi(e.to_string()))?;
        let events = driver.events.clone().ok_or_else(|| {
            SharedAdapterError::BadRequest(format!("{provider} webhooks are not read"))
        })?;
        let token = driver
            .credentials
            .token(
                &Actor::of(bot_user_id),
                &SourceControlRepo::new(provider, &host, org, ""),
            )
            .await
            .map_err(|e| {
                SharedAdapterError::BadRequest(format!(
                    "the bot has no {provider} token for {host}: {e}"
                ))
            })?;
        let target = HookTarget::Organization(org.to_string());
        let url = webhook_url(base_url, provider, &host, secret);
        let suffix = webhook_path("", provider, &host);
        let hooks = events.hooks(&target, &token).await.map_err(api)?;
        let (kept, stale) = plan(hooks, &url, &suffix);
        // Created before the stale ones go, so a failed create leaves the
        // old hooks delivering.
        let (hook, created) = match kept {
            Some(hook) => (hook, false),
            None => (
                events
                    .install_hook(&target, &url, secret, &token)
                    .await
                    .map_err(api)?,
                true,
            ),
        };
        for id in &stale {
            events
                .delete_hook(&target, *id, &token)
                .await
                .map_err(api)?;
        }
        Ok(HookReconciliation {
            hook,
            created,
            deleted: stale.len(),
        })
    }
}

/// `{base_url}/api/v1/adapters/{provider}/{host}/webhook?k=<fingerprint>`.
///
/// The fingerprint is the first 16 hex digits of `secret`'s SHA-256, so a
/// hook signed with an older secret has another URL and is replaced, without
/// the secret appearing anywhere it is read back.
pub fn webhook_url(
    base_url: &str,
    provider: SourceControlProviderKind,
    host: &str,
    secret: &str,
) -> String {
    let digest = hex::encode(Sha256::digest(secret.as_bytes()));
    format!(
        "{}?k={}",
        webhook_path(base_url, provider, host),
        &digest[..16]
    )
}

fn webhook_path(base_url: &str, provider: SourceControlProviderKind, host: &str) -> String {
    format!(
        "{}/api/v1/adapters/{provider}/{host}/webhook",
        base_url.trim_end_matches('/')
    )
}

/// The hook to keep, a current one delivering to exactly `url`, and the ids
/// of every other Moatless hook: one whose path ends in `suffix`, whatever its
/// origin, so a hook installed through another base URL is replaced too.
fn plan(hooks: Vec<InstalledHook>, url: &str, suffix: &str) -> (Option<InstalledHook>, Vec<u64>) {
    let mut kept = None;
    let mut stale = Vec::new();
    for hook in hooks {
        let path = hook.url.split('?').next().unwrap_or_default();
        if !path.ends_with(suffix) {
            continue;
        }
        if kept.is_none() && hook.url == url && hook.current {
            kept = Some(hook);
        } else {
            stale.push(hook.id);
        }
    }
    (kept, stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://app.example/";

    fn hook(id: u64, url: &str, current: bool) -> InstalledHook {
        InstalledHook {
            id,
            url: url.to_string(),
            active: true,
            current,
        }
    }

    fn url(secret: &str) -> String {
        webhook_url(
            BASE,
            SourceControlProviderKind::Forgejo,
            "git.acme.dev",
            secret,
        )
    }

    #[test]
    fn the_url_names_a_fingerprint_and_not_the_secret() {
        let url = url("s3cret");
        assert!(
            url.starts_with("https://app.example/api/v1/adapters/forgejo/git.acme.dev/webhook?k="),
            "{url}"
        );
        assert!(!url.contains("s3cret"), "{url}");
        assert_ne!(url, super::tests::url("other"));
    }

    const SUFFIX: &str = "/api/v1/adapters/forgejo/git.acme.dev/webhook";

    #[test]
    fn a_hook_on_another_origin_is_moatless_by_its_path_and_replaced() {
        let current = url("new");
        let (kept, stale) = plan(
            vec![
                hook(
                    1,
                    "http://moatless-backend.moatless:8080/api/v1/adapters/forgejo/git.acme.dev/webhook",
                    true,
                ),
                hook(
                    2,
                    "http://moatless-backend.moatless:8080/api/v1/adapters/forgejo/other.dev/webhook",
                    true,
                ),
            ],
            &current,
            SUFFIX,
        );
        assert_eq!(kept, None);
        assert_eq!(stale, vec![1]);
    }

    #[test]
    fn a_current_hook_on_the_url_is_kept_and_every_other_moatless_hook_goes() {
        let current = url("new");
        let path = current.split('?').next().unwrap().to_string();
        let (kept, stale) = plan(
            vec![
                hook(1, &path, true),
                hook(2, &url("old"), true),
                hook(3, &current, true),
                hook(4, &current, true),
                hook(5, "https://ci.example/hook", true),
            ],
            &current,
            SUFFIX,
        );
        assert_eq!(kept.map(|h| h.id), Some(3));
        assert_eq!(stale, vec![1, 2, 4]);
    }

    #[test]
    fn a_hook_on_the_url_missing_an_event_is_replaced() {
        let current = url("new");
        let (kept, stale) = plan(vec![hook(7, &current, false)], &current, SUFFIX);
        assert_eq!(kept, None);
        assert_eq!(stale, vec![7]);
    }
}

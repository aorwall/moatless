//! The reconciliation poll for watched pull requests.
//!
//! Each one's fingerprint is read on a cadence, and what changed since the
//! last read is delivered as its webhook would have been. Webhooks stay the primary path; this recovers a delivery
//! the provider dropped. A redelivered event is dropped per Task by its
//! external id, so overlapping a webhook is harmless.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_ports::source_control::{
    PullRequestEvent, PullRequestEventKind, PullRequestState, WatchFingerprint,
};
use moatless_source_control::SourceControlDrivers;
use moatless_types::access_control::{Actor, ScopeContext};
use moatless_types::adapter::{AdapterConnection, TaskBinding};
use moatless_types::pull_request_key::{
    LEGACY_GITHUB_PR_SUBJECT_KIND, PULL_REQUEST_SUBJECT_KIND, parse_pull_request_key,
};
use serde_json::{Value, json};
use tracing::warn;

use super::router::PullRequestRouter;
use super::webhook::BOT_USER_ID_KEY;

/// How often every watched pull request is read.
pub const RECONCILE_INTERVAL: Duration = Duration::from_mins(10);

/// The `metadata` key holding the last fingerprint read and when.
const WATCH_KEY: &str = "watch";

/// Reaches back past the last read, for a comment a provider timestamps a
/// little before it becomes readable.
const SINCE_OVERLAP: chrono::Duration = chrono::Duration::minutes(2);

/// What a fresh fingerprint says against the one a binding stored.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    /// Nothing stored: the reading starts here, as webhooks covered before.
    First,
    Same,
    Moved {
        /// Comments or reviews changed since `since`.
        remarks: bool,
        /// State, mergeability or head changed.
        status: bool,
        since: DateTime<Utc>,
    },
}

fn compare(stored: Option<&Value>, fresh: &WatchFingerprint) -> Change {
    let Some(stored) = stored else {
        return Change::First;
    };
    let field = |name: &str| stored.get(name).and_then(Value::as_str);
    let Some(since) = field("checked_at")
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc))
    else {
        return Change::First;
    };
    let remarks = field("remarks") != Some(fresh.remarks.as_str());
    let status = field("status") != Some(fresh.status.as_str());
    if remarks || status {
        Change::Moved {
            remarks,
            status,
            since,
        }
    } else {
        Change::Same
    }
}

fn stored(fresh: &WatchFingerprint, at: DateTime<Utc>) -> Value {
    json!({ WATCH_KEY: {
        "status": fresh.status,
        "remarks": fresh.remarks,
        "checked_at": at.to_rfc3339(),
    }})
}

/// Reads every watched pull request binding, whichever provider hosts it.
pub struct PullRequestReconciler {
    router: Arc<PullRequestRouter>,
    drivers: Arc<SourceControlDrivers>,
    frontend_url: String,
}

impl PullRequestReconciler {
    pub fn new(
        router: Arc<PullRequestRouter>,
        drivers: Arc<SourceControlDrivers>,
        frontend_url: String,
    ) -> Self {
        Self {
            router,
            drivers,
            frontend_url,
        }
    }

    /// One pass over every watched binding; a failing one is logged and
    /// read again next pass. Safe to drop mid-pass: the fingerprint is stored
    /// after delivery, and an event delivered twice is dropped by its id.
    pub async fn tick(&self) {
        let bindings = match self
            .router
            .task_bindings
            .watched(&[PULL_REQUEST_SUBJECT_KIND, LEGACY_GITHUB_PR_SUBJECT_KIND])
            .await
        {
            Ok(bindings) => bindings,
            Err(error) => {
                warn!(%error, "Failed to list watched pull request bindings");
                return;
            }
        };
        for binding in bindings {
            if let Err(error) = self.reconcile(&binding).await {
                warn!(binding_id = %binding.id, %error, "Pull request reconciliation failed");
            }
        }
    }

    async fn reconcile(&self, binding: &TaskBinding) -> Result<(), AdapterError> {
        let Some(pull_request) = parse_pull_request_key(&binding.subject_key) else {
            return Ok(());
        };
        let Some(connection) = self
            .router
            .adapter_connections
            .by_id_trusted(&binding.connection_id)
            .await
            .map_err(SharedAdapterError::from)?
        else {
            return Ok(());
        };
        let driver = self
            .drivers
            .for_host(pull_request.provider, &pull_request.host)
            .await
            .map_err(|e| SharedAdapterError::AdapterApi(e.to_string()))?;
        let (Some(pulls), Some(events)) = (driver.pull_requests.clone(), driver.events.clone())
        else {
            return Ok(());
        };
        let Some(reader) = self.reader(binding, &connection).await else {
            return Ok(());
        };
        let repo = pull_request.source_control_repo();
        let api = |e: moatless_ports::source_control::SourceControlError| {
            SharedAdapterError::AdapterApi(e.to_string())
        };
        let token = driver
            .credentials
            .token(&Actor::of(&reader), &repo)
            .await
            .map_err(|e| SharedAdapterError::AdapterApi(e.to_string()))?;
        let Some(fresh) = pulls
            .watch_fingerprint(&repo, pull_request.number, &token)
            .await
            .map_err(api)?
        else {
            return Ok(());
        };
        let now = Utc::now();
        let change = compare(binding.metadata.get(WATCH_KEY), &fresh);
        if let Change::Moved {
            remarks,
            status,
            since,
        } = change
        {
            let mut missed = Vec::new();
            if remarks {
                missed = events
                    .since(&pull_request, since - SINCE_OVERLAP, &token)
                    .await
                    .map_err(api)?;
            }
            if status
                && let Some(pr) = pulls
                    .get(&repo, pull_request.number, Some(&token))
                    .await
                    .map_err(api)?
                && pr.state != PullRequestState::Open
            {
                missed.push(PullRequestEvent {
                    pull_request: pull_request.clone(),
                    sender: String::new(),
                    author: pr.author,
                    title: pr.title,
                    html_url: pr.html_url,
                    activity: PullRequestEventKind::Closed {
                        merged: pr.state == PullRequestState::Merged,
                    },
                });
            }
            for event in &missed {
                self.router
                    .deliver(&connection, event, None, &self.frontend_url)
                    .await?;
            }
        }
        if change != Change::Same {
            self.router
                .task_bindings
                .merge_metadata(&binding.id, &stored(&fresh, now))
                .await
                .map_err(|e| SharedAdapterError::Internal(e.to_string()))?;
        }
        Ok(())
    }

    /// Who reads the pull request: the instance bot where the connection
    /// names one, else the Task's run-as user, else its owner.
    async fn reader(
        &self,
        binding: &TaskBinding,
        connection: &AdapterConnection,
    ) -> Option<String> {
        if let Some(bot) = connection
            .transport_config
            .get(BOT_USER_ID_KEY)
            .and_then(Value::as_str)
        {
            return Some(bot.to_string());
        }
        task_reader(&self.router, &binding.task_id).await
    }
}

/// The user a background read of `task_id`'s pull request goes out as: its
/// run-as user, else its owner.
pub(crate) async fn task_reader(router: &PullRequestRouter, task_id: &str) -> Option<String> {
    #[expect(
        clippy::disallowed_methods,
        reason = "a background read with no caller; it reads only who owns the Task"
    )]
    let system = ScopeContext::system();
    let task = router.tasks.describe(task_id, &system).await.ok()??;
    task.run_as_user_id.or(task.owner_user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint(status: &str, remarks: &str) -> WatchFingerprint {
        WatchFingerprint {
            status: status.into(),
            remarks: remarks.into(),
        }
    }

    #[test]
    fn a_first_read_only_records() {
        assert_eq!(compare(None, &fingerprint("open", "1")), Change::First);
    }

    #[test]
    fn a_changed_part_is_named_and_read_from_the_last_check() {
        let at = Utc::now();
        let before = stored(&fingerprint("open", "1"), at);
        let before = before.get(WATCH_KEY);
        assert_eq!(compare(before, &fingerprint("open", "1")), Change::Same);
        let Change::Moved {
            remarks,
            status,
            since,
        } = compare(before, &fingerprint("open", "2"))
        else {
            panic!("a new comment moves the fingerprint");
        };
        assert!(remarks && !status);
        assert_eq!(since.timestamp(), at.timestamp());
        assert!(matches!(
            compare(before, &fingerprint("merged", "1")),
            Change::Moved {
                remarks: false,
                status: true,
                ..
            }
        ));
    }
}

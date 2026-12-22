//! Which limits this sandbox is near now, and when the backend is told.
//!
//! [`crate::resource_watch`] measures and calls this. A report is absolute and
//! re-sent until it is accepted, so the backend's copy converges.

use std::time::Duration;

use sandbox_proto::{ReportResourcePressureRequest, ResourcePressure};
use tokio::time::Instant;
use tracing::debug;

use crate::backend_client::BackendClient;

/// The share of a limit that starts an episode.
const ENTER_PERCENT: u64 = 90;
/// The share usage must fall under to end one, so hovering at 90% does not
/// flash the warning.
const LEAVE_PERCENT: u64 = 85;
/// How long an OOM kill holds the memory warning. The kill frees the memory
/// that caused it, so usage alone would read as calm on the next tick.
const OOM_HOLD: Duration = Duration::from_mins(10);
/// How often a standing warning is repeated: three chances inside
/// `moatless_types::sandbox::SANDBOX_PRESSURE_LEASE`.
const REPEAT: Duration = Duration::from_secs(60);
/// How far usage moves, in percent of the limit, before its numbers are sent
/// again.
const RESEND_PERCENT: i64 = 5;

/// One resource against its limit, across an episode.
#[derive(Debug, Default)]
struct Level {
    current: Option<ResourcePressure>,
}

impl Level {
    /// `held` keeps or starts an episode whatever the usage.
    fn read(&mut self, used: u64, limit: u64, held: bool) {
        let percent = used.saturating_mul(100) / limit.max(1);
        let threshold = match self.current {
            Some(_) => LEAVE_PERCENT,
            None => ENTER_PERCENT,
        };
        self.current = (held || percent >= threshold).then(|| ResourcePressure {
            since_unix_ms: self
                .current
                .as_ref()
                .map_or_else(now_unix_ms, |current| current.since_unix_ms),
            used_bytes: i64::try_from(used).unwrap_or(i64::MAX),
            limit_bytes: i64::try_from(limit).unwrap_or(i64::MAX),
        });
    }
}

#[derive(Debug, Clone, Copy)]
struct OomKill {
    at: Instant,
    at_unix_ms: i64,
}

#[derive(Debug, Default)]
pub(crate) struct PressureReporter {
    memory: Level,
    disk: Level,
    oom: Option<OomKill>,
    /// The last accepted report and when it went.
    sent: Option<(ReportResourcePressureRequest, Instant)>,
    /// A backend from before the RPC; it is not asked again.
    unsupported: bool,
}

impl PressureReporter {
    pub(crate) fn oom_killed(&mut self) {
        self.oom = Some(OomKill {
            at: Instant::now(),
            at_unix_ms: now_unix_ms(),
        });
    }

    pub(crate) fn memory(&mut self, used: u64, limit: u64) {
        self.oom = self.oom.filter(|kill| kill.at.elapsed() < OOM_HOLD);
        self.memory.read(used, limit, self.oom.is_some());
    }

    pub(crate) fn disk(&mut self, used: u64, limit: u64) {
        self.disk.read(used, limit, false);
    }

    /// Send the current state when the backend's copy differs or is due a
    /// repeat. The first call always sends, which clears what a replaced pod
    /// left behind. A failed send is tried again on the next call.
    pub(crate) async fn send_if_due(&mut self, backend: &dyn BackendClient, task_id: &str) {
        let report = self.report(task_id);
        if self.unsupported || !self.is_due(&report) {
            return;
        }
        match backend.report_resource_pressure(report.clone()).await {
            Ok(()) => self.sent = Some((report, Instant::now())),
            Err(status) if status.code() == tonic::Code::Unimplemented => {
                debug!("the backend stores no resource pressure; not reporting it");
                self.unsupported = true;
            }
            Err(error) => debug!(%error, "reporting resource pressure failed; retrying"),
        }
    }

    fn report(&self, task_id: &str) -> ReportResourcePressureRequest {
        ReportResourcePressureRequest {
            task_id: task_id.to_string(),
            memory: self.memory.current,
            oom_killed_at_unix_ms: self.oom.map(|kill| kill.at_unix_ms),
            disk: self.disk.current,
        }
    }

    fn is_due(&self, report: &ReportResourcePressureRequest) -> bool {
        let Some((sent, at)) = &self.sent else {
            return true;
        };
        let standing = report.memory.is_some() || report.disk.is_some();
        moved(sent.memory.as_ref(), report.memory.as_ref())
            || moved(sent.disk.as_ref(), report.disk.as_ref())
            || sent.oom_killed_at_unix_ms != report.oom_killed_at_unix_ms
            || (standing && at.elapsed() >= REPEAT)
    }
}

fn moved(sent: Option<&ResourcePressure>, now: Option<&ResourcePressure>) -> bool {
    match (sent, now) {
        (None, None) => false,
        (Some(sent), Some(now)) => {
            sent.since_unix_ms != now.since_unix_ms
                || sent.limit_bytes != now.limit_bytes
                || (sent.used_bytes - now.used_bytes).abs()
                    >= now.limit_bytes / 100 * RESEND_PERCENT
        }
        _ => true,
    }
}

fn now_unix_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Records each report, or refuses it with `refusal`.
    #[derive(Default)]
    struct Backend {
        reports: Mutex<Vec<ReportResourcePressureRequest>>,
        refusal: Mutex<Option<tonic::Code>>,
    }

    #[async_trait::async_trait]
    impl BackendClient for Backend {
        async fn report_resource_pressure(
            &self,
            report: ReportResourcePressureRequest,
        ) -> Result<(), tonic::Status> {
            self.reports.lock().expect("reports").push(report);
            match *self.refusal.lock().expect("refusal") {
                Some(code) => Err(tonic::Status::new(code, "refused")),
                None => Ok(()),
            }
        }
    }

    impl Backend {
        /// Whether each report since the last call named memory and disk.
        fn taken(&self) -> Vec<(bool, bool)> {
            std::mem::take(&mut *self.reports.lock().expect("reports"))
                .iter()
                .map(|report| (report.memory.is_some(), report.disk.is_some()))
                .collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn each_resource_enters_at_90_and_leaves_under_85() {
        let backend = Backend::default();
        let mut reporter = PressureReporter::default();
        let mut seen = Vec::new();
        for (memory, disk) in [(50, 50), (91, 50), (86, 89), (84, 90), (84, 85), (84, 84)] {
            reporter.memory(memory, 100);
            reporter.disk(disk, 100);
            reporter.send_if_due(&backend, "t1").await;
            seen.extend(backend.taken());
        }
        assert_eq!(
            seen,
            [
                (false, false),
                (true, false),
                (true, false),
                (false, true),
                (false, true),
                (false, false)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_oom_kill_holds_the_warning_after_the_memory_is_free() {
        let backend = Backend::default();
        let mut reporter = PressureReporter::default();
        reporter.oom_killed();
        reporter.memory(10, 100);
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken(), [(true, false)]);

        tokio::time::advance(OOM_HOLD).await;
        reporter.memory(10, 100);
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken(), [(false, false)]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_standing_warning_is_repeated() {
        let backend = Backend::default();
        let mut reporter = PressureReporter::default();
        reporter.disk(50, 100);
        reporter.send_if_due(&backend, "t1").await;
        tokio::time::advance(REPEAT).await;
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken(), [(false, false)]);

        reporter.disk(95, 100);
        reporter.send_if_due(&backend, "t1").await;
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken(), [(false, true)]);
        tokio::time::advance(REPEAT).await;
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken(), [(false, true)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_report_is_retried_and_an_old_backend_is_left_alone() {
        let backend = Backend::default();
        let mut reporter = PressureReporter::default();
        *backend.refusal.lock().expect("refusal") = Some(tonic::Code::Unavailable);
        reporter.send_if_due(&backend, "t1").await;
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken().len(), 2);

        *backend.refusal.lock().expect("refusal") = Some(tonic::Code::Unimplemented);
        reporter.send_if_due(&backend, "t1").await;
        reporter.send_if_due(&backend, "t1").await;
        assert_eq!(backend.taken().len(), 1);
    }

    #[test]
    fn a_warning_is_repeated_well_inside_the_readers_lease() {
        assert!(REPEAT * 2 < moatless_types::sandbox::SANDBOX_PRESSURE_LEASE);
    }
}

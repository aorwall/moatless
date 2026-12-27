//! Root supervision for the backend's long-lived tasks.
//!
//! Every server and background worker is registered with the single
//! [`Supervisor`] built in `main` under a declared [`Criticality`].
//!
//! The supervisor owns each [`JoinHandle`], so a task that returns early or
//! panics becomes a structured [`TaskExit`] instead of vanishing into a
//! discarded handle. Only the policy and the registration front-end are
//! local; the rest comes from `moatless_supervisor`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use moatless_supervisor::{Completion, Joined, Outcome, Policy, classify, drain, watch};
pub use moatless_supervisor::{ExitCause, SupervisorHealth, TaskExit};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// What the root supervisor does when a supervised task terminates before
/// shutdown was requested.
///
/// Declared at registration so an optional worker's exit policy is visible in
/// the composition root rather than inferred from a dropped handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Criticality {
    /// The process cannot do its job without this task. Its early termination
    /// cancels every other supervised task and fails `main`.
    Fatal,
    /// The replica can still serve in-flight work, but `/ready` reports
    /// unavailable until the task has been restarted and has kept running for
    /// [`STABLE_AFTER`]; `/health` keeps answering.
    ///
    /// Chosen over [`Fatal`](Self::Fatal): failing on a panic would trade one
    /// stopped worker for a crash loop that also takes serving down.
    Readiness,
    /// Losing this task degrades one non-essential capability. Nothing else
    /// changes.
    Optional,
}

impl Policy for Criticality {
    fn on_early_exit(self, name: &'static str, cause: &ExitCause) -> Outcome {
        match self {
            Self::Fatal => {
                error!(task = name, %cause, "Critical task terminated; shutting the process down");
                Outcome {
                    fatal: true,
                    degraded: false,
                }
            }
            Self::Readiness => {
                error!(task = name, %cause, "Required task terminated; reporting not ready");
                Outcome {
                    fatal: false,
                    degraded: true,
                }
            }
            Self::Optional => {
                warn!(task = name, %cause, "Optional task terminated");
                Outcome {
                    fatal: false,
                    degraded: false,
                }
            }
        }
    }
}

/// The delay before a worker's first restart; each further restart doubles it.
const RESTART_DELAY: Duration = Duration::from_secs(1);

/// The longest wait between two restarts of a worker that keeps failing.
const MAX_RESTART_DELAY: Duration = Duration::from_mins(5);

/// How long a restarted worker must run before it counts as recovered.
///
/// Longer than any [`Criticality::Readiness`] worker waits before its first
/// pass: with a shorter one, a worker that fails on every pass would report
/// ready between two failures.
pub const STABLE_AFTER: Duration = Duration::from_mins(2);

type Supervised = moatless_supervisor::Supervised<Criticality>;

/// The root supervisor: owns every long-lived task's join handle and applies
/// its declared [`Criticality`] when it terminates.
pub struct Supervisor {
    cancel: CancellationToken,
    health: Arc<SupervisorHealth>,
    tasks: Vec<Supervised>,
}

impl Supervisor {
    /// Create a supervisor driven by the process-wide cancellation token.
    ///
    /// The same token must be handed to every supervised task so root
    /// cancellation reaches all of them.
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            health: Arc::new(SupervisorHealth::default()),
            tasks: Vec::new(),
        }
    }

    /// The readiness view to wire into the `/ready` probe.
    pub fn health(&self) -> Arc<SupervisorHealth> {
        Arc::clone(&self.health)
    }

    /// Take ownership of an already-spawned task under a declared policy.
    ///
    /// `name` identifies the task in logs, in the readiness body, and in the
    /// straggler report, so it should match how the task is known
    /// operationally.
    pub fn supervise(
        &mut self,
        name: &'static str,
        criticality: Criticality,
        handle: JoinHandle<()>,
    ) {
        info!(task = name, ?criticality, "Supervising background task");
        self.tasks.push(Supervised {
            name,
            criticality,
            completion: Completion::RunsUntilShutdown,
            handle,
        });
    }

    /// Start a worker, and start it again whenever it ends before shutdown,
    /// waiting longer between restarts for as long as it keeps failing.
    ///
    /// `start` is called with a clone of `state` for every run, so anything
    /// that must survive a restart belongs behind an `Arc` in `state`. Not for
    /// [`Criticality::Fatal`]: such a task ends the process instead.
    pub fn supervise_restarting<S: Clone + Send + 'static>(
        &mut self,
        name: &'static str,
        criticality: Criticality,
        state: S,
        start: impl Fn(S, CancellationToken) -> JoinHandle<()> + Send + 'static,
    ) {
        let cancel = self.cancel.clone();
        // Started here rather than inside the keeper, so workers start in the
        // order they are registered.
        let first = start(state.clone(), cancel.clone());
        let restart_cancel = cancel.clone();
        let keeper = tokio::spawn(keep_running(
            name,
            criticality,
            Arc::clone(&self.health),
            cancel,
            first,
            move || start(state.clone(), restart_cancel.clone()),
        ));
        self.supervise(name, criticality, keeper);
    }

    /// [`Self::supervise`] for a task with a finite job: a clean return is
    /// success, and only a panic applies `criticality`.
    pub fn supervise_finite(
        &mut self,
        name: &'static str,
        criticality: Criticality,
        handle: JoinHandle<()>,
    ) {
        info!(
            task = name,
            ?criticality,
            "Supervising finite background task"
        );
        self.tasks.push(Supervised {
            name,
            criticality,
            completion: Completion::Finite,
            handle,
        });
    }

    /// Watch supervised tasks until a [`Criticality::Fatal`] one exits early
    /// or the root token cancels, then cancel and join the rest within
    /// `join_deadline`.
    ///
    /// Returns the fatal exit that ended the process, if any; a task that
    /// outlives the deadline is reported by name and left running.
    pub async fn run(self, join_deadline: Duration) -> Result<(), TaskExit> {
        let Self {
            cancel,
            health,
            tasks,
        } = self;

        let mut outstanding: BTreeSet<&'static str> = BTreeSet::new();
        let mut watching: JoinSet<Joined<Criticality>> = JoinSet::new();
        for task in tasks {
            watch(task, &mut watching, &mut outstanding);
        }
        info!(tasks = outstanding.len(), "Root supervisor running");

        let mut fatal: Option<TaskExit> = None;
        while !outstanding.is_empty() && fatal.is_none() && !cancel.is_cancelled() {
            tokio::select! {
                () = cancel.cancelled() => break,
                joined = watching.join_next() => {
                    let Some(joined) = joined else { break };
                    fatal = classify(joined, cancel.is_cancelled(), &health, &mut outstanding);
                }
            }
        }

        // Root cancellation reaches every owned task, whether shutdown was
        // requested by a signal or forced by a fatal exit.
        cancel.cancel();

        drain(watching, &health, outstanding, join_deadline).await;

        match fatal {
            Some(exit) => Err(exit),
            None => Ok(()),
        }
    }
}

/// Await `running`, and replace it with `restart` each time it ends, until
/// `cancel`.
async fn keep_running(
    name: &'static str,
    criticality: Criticality,
    health: Arc<SupervisorHealth>,
    cancel: CancellationToken,
    mut running: JoinHandle<()>,
    restart: impl Fn() -> JoinHandle<()> + Send,
) {
    let mut delay = RESTART_DELAY;
    loop {
        let ended = tokio::select! {
            ended = &mut running => ended,
            () = tokio::time::sleep(STABLE_AFTER) => {
                delay = RESTART_DELAY;
                health.recover(name);
                (&mut running).await
            }
        };
        let cause = ExitCause::from_join(ended);
        if cancel.is_cancelled() {
            if !matches!(cause, ExitCause::EarlyReturn) {
                warn!(task = name, %cause, "Supervised task ended abnormally during shutdown");
            }
            return;
        }

        if criticality.on_early_exit(name, &cause).degraded {
            health.record(name);
        }
        info!(
            task = name,
            delay_secs = delay.as_secs(),
            "Restarting supervised task"
        );
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(MAX_RESTART_DELAY);
        running = restart();
    }
}

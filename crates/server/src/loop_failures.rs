//! Loop Task failure streaks, exported as `LoopTaskFailing`'s gauges.
//!
//! Turn outcomes, a missing Turn output and stranded-inbox re-wakes count them.
//! Alertmanager owns the rest: one notification while a streak holds and one
//! when it resolves.
//!
//! Every replica exports the same rows from `loop_task_failures`, so the alert
//! takes `max` and a replica that dies or loses its turn leaves nothing stale.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use moatless_loops::loops::operations::Loops;
use moatless_tasks::task::loop_failures::{FailureStreak, LoopFailures};
use moatless_tasks::turn_output::service::TurnOutputs;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// How often each replica re-reads the streaks into its gauges.
const REFRESH: Duration = Duration::from_mins(1);

/// The most streaks exported, longest first: the bound on the gauges'
/// `task_id` cardinality.
const MAX_EXPORTED: u32 = 200;

/// How much of the last error the `error` label carries.
const ERROR_LABEL_CHARS: usize = 200;

const FAILURES: &str = "moatless_loop_task_failures";
const UNHANDLED: &str = "moatless_loop_task_unhandled_messages";
const LAST_ERROR: &str = "moatless_loop_task_last_error_info";

/// A turn of `task_id` ended in `error`.
pub async fn turn_failed(failures: &LoopFailures, task_id: &str, error: &str) {
    record_failure(failures, task_id, error).await;
}

/// The stranded-inbox pass re-woke `task_id`: a message has waited
/// `waiting_minutes` with no turn running for it, as when the agent cannot start.
pub async fn inbox_stranded(failures: &LoopFailures, task_id: &str, waiting_minutes: i64) {
    let error =
        format!("A message has waited {waiting_minutes} minutes and no turn is running for it");
    record_failure(failures, task_id, &error).await;
}

/// A turn of `task_id` completed. That ends its streak, unless the task owes
/// the result an output schema asks for: the turn that was asked counts as a
/// failure, and one after it leaves the streak as it is.
pub async fn turn_completed(
    failures: &LoopFailures,
    outputs: &TurnOutputs,
    task_id: &str,
    turn_number: Option<i32>,
) {
    let owed = match outputs.owed_at(task_id, turn_number).await {
        Ok(owed) => owed.filter(|owed| !owed.submitted),
        Err(error) => {
            warn!(task_id, %error, "Could not read whether a Loop task owes a result");
            None
        }
    };
    if let Some(owed) = owed {
        if turn_number == Some(owed.turn_number) {
            let error = format!(
                "Turn {} completed without the result its output schema asks for",
                owed.turn_number
            );
            record_failure(failures, task_id, &error).await;
        }
        return;
    }
    match failures.record_success(task_id).await {
        Ok(true) => info!(
            task_id,
            "Loop task completed a turn, ending its failure streak"
        ),
        Ok(false) => {}
        Err(error) => warn!(task_id, %error, "Could not end a Loop task's failure streak"),
    }
}

async fn record_failure(failures: &LoopFailures, task_id: &str, error: &str) {
    if let Err(e) = failures.record_failure(task_id, error, Utc::now()).await {
        warn!(task_id, error = %e, "Could not count a Loop task's failure");
    }
}

/// Export the streaks every [`REFRESH`] until cancelled.
pub fn spawn_gauges(
    failures: Arc<LoopFailures>,
    loops: Arc<Loops>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(REFRESH);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut exported = Exported::default();
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = ticker.tick() => refresh(&failures, &loops, &mut exported).await,
            }
        }
        info!("Loop failure gauges stopped");
    })
}

async fn refresh(failures: &LoopFailures, loops: &Loops, exported: &mut Exported) {
    let streaks = match failures.open_streaks(MAX_EXPORTED).await {
        Ok(streaks) => streaks,
        Err(error) => {
            // Keeps the last values: zeroing them would resolve a firing alert.
            warn!(%error, "Could not read Loop task failure streaks");
            return;
        }
    };
    let mut names = HashMap::new();
    for streak in &streaks {
        if names.contains_key(&streak.loop_id) {
            continue;
        }
        let name = match loops.name(&streak.loop_id).await {
            Ok(name) => name.unwrap_or_else(|| streak.loop_id.clone()),
            Err(error) => {
                warn!(loop_id = %streak.loop_id, %error, "Could not read a Loop's name");
                streak.loop_id.clone()
            }
        };
        names.insert(streak.loop_id.clone(), name);
    }
    let next = Exported::of(&streaks, &names);
    for series in exported.gone(&next) {
        metrics::gauge!(series.metric, &series.labels).set(0.0);
    }
    for (series, value) in &next.0 {
        metrics::gauge!(series.metric, &series.labels).set(*value);
    }
    *exported = next;
}

/// One gauge series: its name and labels.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Series {
    metric: &'static str,
    labels: Vec<(&'static str, String)>,
}

/// The series one refresh set, with their values.
#[derive(Debug, Default)]
struct Exported(BTreeMap<Series, f64>);

impl Exported {
    fn of(streaks: &[FailureStreak], names: &HashMap<String, String>) -> Self {
        let mut series = BTreeMap::new();
        for streak in streaks {
            let task = || {
                vec![
                    (
                        "loop",
                        names
                            .get(&streak.loop_id)
                            .cloned()
                            .unwrap_or_else(|| streak.loop_id.clone()),
                    ),
                    ("task_id", streak.task_id.clone()),
                ]
            };
            series.insert(
                Series {
                    metric: FAILURES,
                    labels: task(),
                },
                f64::from(streak.failures),
            );
            #[expect(
                clippy::cast_precision_loss,
                reason = "a message count stays far below 2^52"
            )]
            series.insert(
                Series {
                    metric: UNHANDLED,
                    labels: task(),
                },
                streak.unhandled as f64,
            );
            let mut labels = task();
            labels.push(("error", error_label(&streak.last_error)));
            series.insert(
                Series {
                    metric: LAST_ERROR,
                    labels,
                },
                1.0,
            );
        }
        Self(series)
    }

    /// The series this export set that `next` does not: a streak that ended,
    /// or an error label a later failure replaced. Each is set to 0 rather
    /// than left at its last value, which would hold the alert firing.
    fn gone<'a>(&'a self, next: &Self) -> BTreeSet<&'a Series> {
        self.0
            .keys()
            .filter(|series| !next.0.contains_key(*series))
            .collect()
    }
}

/// `error` on one line, cut to [`ERROR_LABEL_CHARS`].
fn error_label(error: &str) -> String {
    let line = error.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(ERROR_LABEL_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    fn streak(task_id: &str, failures: i32, error: &str) -> FailureStreak {
        FailureStreak {
            task_id: task_id.into(),
            loop_id: "loop-1".into(),
            failures,
            last_error: error.into(),
            first_failed_at: Utc::now(),
            unhandled: 6,
        }
    }

    fn names() -> HashMap<String, String> {
        HashMap::from([("loop-1".to_string(), "alerts-staging".to_string())])
    }

    fn value(exported: &Exported, metric: &str) -> Vec<(Vec<(&'static str, String)>, f64)> {
        exported
            .0
            .iter()
            .filter(|(s, _)| s.metric == metric)
            .map(|(s, v)| (s.labels.clone(), *v))
            .collect()
    }

    #[test]
    fn a_streak_exports_its_failures_unhandled_messages_and_last_error() {
        let exported = Exported::of(
            &[streak(
                "t1",
                3,
                "ACP session/set_config_option failed:\nUnknown model ID",
            )],
            &names(),
        );

        let task = vec![
            ("loop", "alerts-staging".to_string()),
            ("task_id", "t1".to_string()),
        ];
        assert_eq!(value(&exported, FAILURES), [(task.clone(), 3.0)]);
        assert_eq!(value(&exported, UNHANDLED), [(task.clone(), 6.0)]);
        let mut with_error = task;
        with_error.push((
            "error",
            "ACP session/set_config_option failed: Unknown model ID".to_string(),
        ));
        assert_eq!(value(&exported, LAST_ERROR), [(with_error, 1.0)]);
    }

    #[test]
    fn an_ended_streak_and_a_replaced_error_are_zeroed() {
        let before = Exported::of(&[streak("t1", 3, "first"), streak("t2", 4, "x")], &names());
        let after = Exported::of(&[streak("t1", 4, "second")], &names());

        let gone: Vec<_> = before
            .gone(&after)
            .into_iter()
            .map(|s| {
                let task = &s.labels[1].1;
                (s.metric, task.clone(), s.labels.get(2).map(|l| l.1.clone()))
            })
            .collect();

        assert_eq!(
            gone,
            [
                (FAILURES, "t2".to_string(), None),
                (LAST_ERROR, "t1".to_string(), Some("first".to_string())),
                (LAST_ERROR, "t2".to_string(), Some("x".to_string())),
                (UNHANDLED, "t2".to_string(), None),
            ]
        );
    }

    #[test]
    fn the_error_label_is_one_line_and_bounded() {
        let long = "å".repeat(ERROR_LABEL_CHARS + 5);
        assert_eq!(
            error_label(&long).chars().count(),
            ERROR_LABEL_CHARS + 1,
            "cut, plus the ellipsis"
        );
        assert_eq!(error_label("a\n  b"), "a b");
    }
}

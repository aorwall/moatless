//! The data gate: which rows a Sandbox caller reads.
//!
//! A Task query narrows a Sandbox to its reach in SQL through
//! [`crate::db::access_control::access_filter`]; a record read passes each row
//! through a [`RecordGate`]. While a Sandbox's clearance is not enforced, both
//! read every row and log, once per call, the rows they would hide.

use std::sync::Arc;

use moatless_access::{DECISION_LOG, LeverKey, TaskAccess};

use crate::http_auth::{SandboxAccessError, SandboxAccessReader};
use moatless_types::access_control::{
    Breadth, Clearance, Isolation, RecordLabel, SandboxClearance, ScopeContext, UNRESOLVED_PROFILE,
};

/// Whether the data gate hides what it refuses. False for the log-only
/// release: every Sandbox read is admitted and logged.
pub const ENFORCED: bool = false;

/// How many hidden row ids one decision-log line names.
const SAMPLES: usize = 5;

/// The clearance of the Sandbox `sandbox_id`, whose Tasks are `members`, in
/// the Workspace `workspace_id`; when unread, no reach or no breadth.
///
/// `access` is `None` when it could not be read: the Sandbox is then
/// [`Isolation::Unknown`], deliberately rather than Trusted, so it reads no
/// Sealed row and no other Sandbox reads what it writes.
pub fn of_sandbox(
    sandbox_id: &str,
    access: Option<&TaskAccess>,
    members: Option<Vec<String>>,
    workspace_id: Option<String>,
) -> Clearance {
    let breadth = match access.map(|access| level(access, LeverKey::TasksRead)) {
        Some("any") => Breadth::Any,
        Some("workspace") => workspace_id.map_or(Breadth::Reach, Breadth::Workspace),
        _ => Breadth::Reach,
    };
    Clearance::Sandbox(SandboxClearance {
        sandbox_id: sandbox_id.to_string(),
        isolation: access.map_or(Isolation::Unknown, isolation_of),
        reach: members.map(Arc::from),
        breadth,
        feedback_read: access.is_some_and(|access| level(access, LeverKey::FeedbackRead) == "true"),
        enforced: ENFORCED,
    })
}

/// The isolation class a Task with `access` labels its records with.
///
/// A Sealed access with no profile, which an ambiguous meet compiles, is
/// [`Isolation::Unknown`] deliberately: no Sandbox, its own included, reads
/// what it writes, rather than every Sandbox Sealed on no profile sharing it.
pub fn isolation_of(access: &TaskAccess) -> Isolation {
    match access.sealed_profile() {
        None => Isolation::Trusted,
        Some(UNRESOLVED_PROFILE) => Isolation::Unknown,
        Some(profile) => Isolation::Sealed {
            profile: profile.to_string(),
        },
    }
}

/// The name `access` sets on the level lever `key`; a lever it omits reads
/// as its narrowest.
fn level(access: &TaskAccess, key: LeverKey) -> &'static str {
    access.levers().get(key).level_name(key).unwrap_or_default()
}

/// The clearance of the Sandbox `sandbox_id`, read through `reader`. A failed
/// read narrows it, as [`of_sandbox`] says; a failed reach read also writes
/// one `reach_unavailable` decision-log line.
pub async fn read(reader: &dyn SandboxAccessReader, sandbox_id: &str) -> Clearance {
    let access = reader
        .access(sandbox_id)
        .await
        .inspect_err(
            |error| tracing::warn!(%error, sandbox_id, "Could not read the sandbox's Task access"),
        )
        .ok();
    let tasks_read = access
        .as_ref()
        .map_or("task", |access| level(access, LeverKey::TasksRead));
    let tree = tasks_read != "task";
    let workspace_id = if tasks_read == "workspace" {
        reader
            .workspace(sandbox_id)
            .await
            .inspect_err(
                |error| tracing::warn!(%error, sandbox_id, "Could not read the sandbox's Workspace"),
            )
            .ok()
    } else {
        None
    };
    let members = reader
        .members(sandbox_id, tree)
        .await
        .inspect_err(|error| {
            tracing::warn!(
                target: DECISION_LOG,
                gate = "data",
                sandbox_id,
                verdict = "reach_unavailable",
                cause = if timed_out(error) { "statement_timeout" } else { "error" },
                enforced = ENFORCED,
                %error,
                "Task access decision: the Sandbox's reach could not be read, so it reads no row"
            );
        })
        .ok();
    of_sandbox(sandbox_id, access.as_ref(), members, workspace_id)
}

fn timed_out(error: &SandboxAccessError) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(sqlx) = cause.downcast_ref::<sqlx::Error>() {
            return crate::db::is_statement_timeout(sqlx);
        }
        source = cause.source();
    }
    false
}

/// Whether `ctx` reads the `record` row `id`, labelled `label`, as one
/// [`RecordGate::admits`] call.
pub fn admits(ctx: &ScopeContext, record: &'static str, id: &str, label: RecordLabel<'_>) -> bool {
    RecordGate::new(ctx, record).admits(id, label)
}

/// The data gate over the `record` rows one call reads. Dropping it writes
/// one decision-log line for the rows it hid, or would hide while it only
/// logs, naming at most [`SAMPLES`] of them.
pub struct RecordGate<'a> {
    sandbox: Option<&'a SandboxClearance>,
    record: &'static str,
    loop_of: Option<&'a str>,
    hidden: usize,
    samples: Vec<String>,
}

impl<'a> RecordGate<'a> {
    pub fn new(ctx: &'a ScopeContext, record: &'static str) -> Self {
        let sandbox = match &ctx.clearance {
            Clearance::Sandbox(sandbox) => Some(sandbox),
            Clearance::Unnarrowed => None,
        };
        Self {
            sandbox,
            record,
            loop_of: None,
            hidden: 0,
            samples: Vec::new(),
        }
    }

    /// The same gate over rows in the Loop scope of the Task `task_id`, or
    /// in another scope when `None`. Every run of a Loop on one profile then
    /// reads the Sealed rows the others wrote there, once `task_id` is in
    /// the caller's reach.
    #[must_use]
    pub fn in_loop_of(mut self, task_id: Option<&'a str>) -> Self {
        self.loop_of = task_id;
        self
    }

    /// Whether the caller reads the row `id`, labelled `label`.
    ///
    /// A Sandbox reads a Trusted row, and a Sealed one only from the same
    /// profile and, when a Task wrote it, with that Task in its reach or the
    /// row in its own Loop's scope ([`Self::in_loop_of`]). While clearance
    /// only logs, it admits the row anyway.
    pub fn admits(&mut self, id: &str, label: RecordLabel<'_>) -> bool {
        let Some(sandbox) = self.sandbox else {
            return true;
        };
        if sandbox.reach.is_none() {
            return !sandbox.enforced;
        }
        if reads(sandbox, label, self.loop_of) {
            return true;
        }
        self.hidden += 1;
        if self.samples.len() < SAMPLES {
            self.samples.push(id.to_string());
        }
        !sandbox.enforced
    }
}

impl Drop for RecordGate<'_> {
    fn drop(&mut self) {
        if let Some(sandbox) = self.sandbox.filter(|_| self.hidden > 0) {
            hidden(sandbox, self.record, self.hidden, &self.samples);
        }
    }
}

fn reads(sandbox: &SandboxClearance, label: RecordLabel<'_>, loop_of: Option<&str>) -> bool {
    let Some(reach) = &sandbox.reach else {
        return false;
    };
    let reached = |task: &str| reach.iter().any(|t| t == task);
    match (label.sealed_profile, &sandbox.isolation) {
        (None, _) => true,
        (Some(UNRESOLVED_PROFILE), _) => false,
        (Some(row), Isolation::Sealed { profile }) => {
            row == profile
                && (label.writer_task_id.is_none_or(reached) || loop_of.is_some_and(reached))
        }
        (Some(_), Isolation::Trusted | Isolation::Unknown) => false,
    }
}

/// Whether a Task isolated as `reader` reads what one isolated as `writer`
/// writes: a Trusted write always, a Sealed one only on the same profile.
pub fn reads_isolation(reader: &Isolation, writer: &Isolation) -> bool {
    match (writer, reader) {
        (Isolation::Trusted, _) => true,
        (Isolation::Sealed { profile: w }, Isolation::Sealed { profile: r }) => {
            w == r && w != UNRESOLVED_PROFILE
        }
        _ => false,
    }
}

/// `ctx`, with the Task `task_id` in its Sandbox's reach for posting to it.
///
/// Grant it only for a Task that created the Sandbox's,
/// through any chain of children, and that reads what the Sandbox writes
/// ([`reads_isolation`]): a child reports to its parent without reading it.
pub fn posting_to(ctx: &ScopeContext, task_id: &str) -> ScopeContext {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return ctx.clone();
    };
    let mut sandbox = sandbox.clone();
    if let Some(reach) = &sandbox.reach {
        let mut tasks = reach.to_vec();
        tasks.push(task_id.to_string());
        sandbox.reach = Some(Arc::from(tasks));
    }
    ScopeContext {
        clearance: Clearance::Sandbox(sandbox),
        ..ctx.clone()
    }
}

/// Logs, in one line, the `task_ids` a log-only Sandbox's reach would have
/// hidden from the Task `query` it just ran.
///
/// Does nothing for any other caller, for one whose reach is unavailable,
/// which [`read`] logged, or for one with a [`Breadth`], whose rows past its
/// reach this cannot tell apart from those its breadth reads.
pub fn log_unreached(ctx: &ScopeContext, query: &'static str, task_ids: &[&str]) {
    let Some(sandbox) = ctx.clearance.logged() else {
        return;
    };
    if sandbox.breadth != Breadth::Reach {
        return;
    }
    let Some(reach) = &sandbox.reach else {
        return;
    };
    let unreached: Vec<&str> = task_ids
        .iter()
        .filter(|task_id| !reach.iter().any(|t| t == *task_id))
        .copied()
        .collect();
    if !unreached.is_empty() {
        let samples: Vec<String> = unreached
            .iter()
            .take(SAMPLES)
            .map(|id| (*id).to_string())
            .collect();
        hidden(sandbox, query, unreached.len(), &samples);
    }
}

/// Whether `ctx` reads the `record` `id` that `task_ids` are bound to.
///
/// A Sandbox must have one of them in its reach, as a Task read does. An
/// unbound record, and a person, read it. Logs a refusal; refuses only while
/// clearance is enforced.
pub fn reads_a_bound_task(
    ctx: &ScopeContext,
    record: &'static str,
    id: &str,
    task_ids: &[&str],
) -> bool {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return true;
    };
    let Some(reach) = &sandbox.reach else {
        return !sandbox.enforced;
    };
    if task_ids.is_empty() || task_ids.iter().any(|t| reach.iter().any(|r| r == t)) {
        return true;
    }
    tracing::warn!(
        target: DECISION_LOG,
        gate = "data",
        sandbox_id = %sandbox.sandbox_id,
        isolation = sandbox.isolation.class(),
        record,
        record_id = %id,
        bound_tasks = ?task_ids.iter().take(SAMPLES).collect::<Vec<_>>(),
        verdict = "refuse",
        enforced = sandbox.enforced,
        lever = "TaskReads",
        "Task access decision: the caller reads no task bound to the record"
    );
    !sandbox.enforced
}

/// A right the data gate checks beside a Sandbox's reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Right {
    /// Listing feedback, which `feedback.read` grants.
    FeedbackRead,
    /// Setting feedback status, which no Sandbox holds: triage is a person's.
    FeedbackStatus,
}

impl Right {
    fn lever(self) -> &'static str {
        match self {
            Self::FeedbackRead => "feedback.read",
            Self::FeedbackStatus => "feedback.status",
        }
    }
}

/// Whether `ctx` is refused `right` on `target`. Logs a Sandbox's refusal;
/// refuses only while clearance is enforced, and never a person.
pub fn refuses(ctx: &ScopeContext, right: Right, target: &str) -> bool {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return false;
    };
    let granted = match right {
        Right::FeedbackRead => sandbox.feedback_read,
        Right::FeedbackStatus => false,
    };
    if granted {
        return false;
    }
    tracing::warn!(
        target: DECISION_LOG,
        gate = "data",
        sandbox_id = %sandbox.sandbox_id,
        record_id = %target,
        verdict = "refuse",
        enforced = sandbox.enforced,
        lever = right.lever(),
        "Task access decision: the Sandbox's access lacks the right"
    );
    sandbox.enforced
}

/// Writes the decision-log line for the `count` `record` rows, sampled by
/// `samples`, that `sandbox`'s clearance hides, or would hide while it only
/// logs.
fn hidden(sandbox: &SandboxClearance, record: &'static str, count: usize, samples: &[String]) {
    tracing::warn!(
        target: DECISION_LOG,
        gate = "data",
        sandbox_id = %sandbox.sandbox_id,
        isolation = sandbox.isolation.class(),
        record,
        hidden = count,
        record_ids = ?samples,
        verdict = "refuse",
        enforced = sandbox.enforced,
        lever = "TaskReads",
        "Task access decision: clearance does not cover the writer"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(isolation: Isolation, enforced: bool) -> ScopeContext {
        ScopeContext::user("driver").with_clearance(Clearance::Sandbox(SandboxClearance {
            sandbox_id: "sbx".to_string(),
            isolation,
            reach: Some(Arc::from(vec!["own".to_string()])),
            breadth: Breadth::Reach,
            feedback_read: false,
            enforced,
        }))
    }

    #[test]
    fn a_record_bound_to_no_task_the_caller_reaches_is_refused_only_when_enforced() {
        let read = |enforced, bound: &[&str]| {
            reads_a_bound_task(&sandbox(sealed("p"), enforced), "linear_issue", "i1", bound)
        };
        assert!(read(true, &[]), "an unbound record follows the levers");
        assert!(read(true, &["other", "own"]));
        assert!(!read(true, &["other"]));
        assert!(read(false, &["other"]), "log-only admits it");
        assert!(reads_a_bound_task(
            &ScopeContext::user("person"),
            "linear_issue",
            "i1",
            &["other"]
        ));
    }

    fn sealed(profile: &str) -> Isolation {
        Isolation::Sealed {
            profile: profile.to_string(),
        }
    }

    fn label<'a>(writer: &'a str, sealed_profile: Option<&'a str>) -> RecordLabel<'a> {
        RecordLabel {
            writer_task_id: Some(writer),
            sealed_profile,
        }
    }

    #[test]
    fn a_sandbox_takes_its_isolation_from_its_access_and_reaches_its_members() {
        let open = of_sandbox(
            "sbx",
            Some(&TaskAccess::open()),
            Some(vec!["t1".to_string()]),
            None,
        );
        let Clearance::Sandbox(open) = open else {
            panic!("a sandbox clearance")
        };
        assert_eq!(open.isolation, Isolation::Trusted);
        assert_eq!(open.reach.as_deref(), Some(&["t1".to_string()][..]));
        assert!(!open.enforced);
        let stored = serde_json::json!({
            "levers": {}, "profile": null, "sealed": {"serviceProxy": false}, "version": 1,
        });
        let unnamed = TaskAccess::from_stored(&stored).expect("a stored access");
        assert_eq!(unnamed.sealed_profile(), Some(""));
        assert_eq!(isolation_of(&unnamed), Isolation::Unknown);
        let Clearance::Sandbox(unread) = of_sandbox("sbx", None, None, None) else {
            panic!("a sandbox clearance")
        };
        assert_eq!(unread.isolation, Isolation::Unknown);
        assert_eq!(unread.reach, None);
    }

    /// A Sandbox whose access sets `levers`, and which records the `tree` it
    /// was asked for.
    struct Levered {
        levers: serde_json::Value,
        tree: std::sync::Mutex<Option<bool>>,
    }

    #[async_trait::async_trait]
    impl SandboxAccessReader for Levered {
        async fn access(
            &self,
            _sandbox_id: &str,
        ) -> Result<TaskAccess, crate::http_auth::SandboxAccessError> {
            let stored = serde_json::json!({
                "levers": self.levers, "profile": null, "sealed": null, "version": 1,
            });
            Ok(TaskAccess::from_stored(&stored).expect("a stored access"))
        }

        async fn members(
            &self,
            _sandbox_id: &str,
            tree: bool,
        ) -> Result<Vec<String>, crate::http_auth::SandboxAccessError> {
            *self.tree.lock().expect("unpoisoned") = Some(tree);
            Ok(vec!["t1".to_string()])
        }

        async fn message_task(
            &self,
            _message_id: &str,
        ) -> Result<Option<String>, crate::http_auth::SandboxAccessError> {
            Ok(None)
        }

        async fn workspace(
            &self,
            _sandbox_id: &str,
        ) -> Result<String, crate::http_auth::SandboxAccessError> {
            Ok("ws".to_string())
        }
    }

    async fn levered(levers: serde_json::Value) -> (SandboxClearance, bool) {
        let reader = Levered {
            levers,
            tree: std::sync::Mutex::new(None),
        };
        let Clearance::Sandbox(clearance) = read(&reader, "sbx").await else {
            panic!("a sandbox clearance")
        };
        let tree = reader
            .tree
            .lock()
            .expect("unpoisoned")
            .expect("members read");
        (clearance, tree)
    }

    #[tokio::test]
    async fn the_tasks_read_and_feedback_read_levers_widen_a_sandbox_clearance() {
        let (narrow, tree) = levered(serde_json::json!({})).await;
        assert!(!tree, "a missing tasks.read reads as task");
        assert!(
            !narrow.feedback_read,
            "a missing feedback.read reads as false"
        );
        let (wide, tree) =
            levered(serde_json::json!({"tasks.read": "tree", "feedback.read": "true"})).await;
        assert!(tree);
        assert!(wide.feedback_read);
        assert_eq!(wide.breadth, Breadth::Reach);
        let (workspace, tree) = levered(serde_json::json!({"tasks.read": "workspace"})).await;
        assert!(tree, "a breadth reads the tree too");
        assert_eq!(workspace.breadth, Breadth::Workspace("ws".to_string()));
        let (any, tree) = levered(serde_json::json!({"tasks.read": "any"})).await;
        assert!(tree);
        assert_eq!(any.breadth, Breadth::Any);
    }

    #[test]
    fn a_loop_run_reads_the_sealed_rows_another_run_wrote_in_its_loop_scope() {
        let ctx = sandbox(sealed("p"), true);
        let earlier_run = label("earlier", Some("p"));
        assert!(!admits(&ctx, "memory", "m1", earlier_run));
        let mut own_loop = RecordGate::new(&ctx, "memory").in_loop_of(Some("own"));
        assert!(own_loop.admits("m1", earlier_run));
        assert!(
            !own_loop.admits("m2", label("earlier", Some("q"))),
            "only on the same profile"
        );
        let mut unreached = RecordGate::new(&ctx, "memory").in_loop_of(Some("other"));
        assert!(
            !unreached.admits("m1", earlier_run),
            "the Loop scope of a Task out of reach"
        );
        let trusted = sandbox(Isolation::Trusted, true);
        let mut trusted_loop = RecordGate::new(&trusted, "memory").in_loop_of(Some("own"));
        assert!(!trusted_loop.admits("m1", earlier_run));
    }

    #[test]
    fn a_sealed_write_is_read_only_on_its_profile() {
        let (p, q) = (sealed("p"), sealed("q"));
        assert!(reads_isolation(&Isolation::Trusted, &Isolation::Trusted));
        assert!(reads_isolation(&p, &Isolation::Trusted));
        assert!(reads_isolation(&p, &p));
        assert!(!reads_isolation(&q, &p));
        assert!(!reads_isolation(&Isolation::Trusted, &p));
        assert!(!reads_isolation(&p, &Isolation::Unknown));
        assert!(!reads_isolation(&sealed(""), &sealed("")));
    }

    #[test]
    fn posting_to_a_task_adds_it_to_the_reach_alone() {
        let ctx = sandbox(Isolation::Trusted, true);
        let posting = posting_to(&ctx, "parent");
        assert_eq!(
            posting.clearance.enforced_reach(),
            Some(&["own".to_string(), "parent".to_string()][..])
        );
        assert_eq!(
            ctx.clearance.enforced_reach(),
            Some(&["own".to_string()][..])
        );
        let person = ScopeContext::user("someone");
        assert_eq!(
            posting_to(&person, "parent").clearance,
            Clearance::Unnarrowed
        );
    }

    #[test]
    fn a_person_reads_every_row() {
        let person = ScopeContext::user("someone");
        assert!(admits(&person, "memory", "m1", label("other", Some("p"))));
        assert!(admits(&person, "memory", "m1", label("other", Some(""))));
    }

    #[test]
    fn an_enforced_sandbox_reads_a_trusted_writer_but_no_unresolved_row() {
        let ctx = sandbox(Isolation::Trusted, true);
        assert!(admits(&ctx, "memory", "m1", label("other", None)));
        assert!(!admits(&ctx, "memory", "m2", label("other", Some(""))));
        assert!(!admits(&ctx, "memory", "m3", label("other", Some("p"))));
    }

    #[test]
    fn a_sealed_writer_is_read_only_from_its_profile_and_within_reach() {
        let ctx = sandbox(sealed("p"), true);
        assert!(admits(&ctx, "memory", "m1", label("own", Some("p"))));
        assert!(!admits(&ctx, "memory", "m2", label("other", Some("p"))));
        assert!(!admits(&ctx, "memory", "m3", label("own", Some("q"))));
        assert!(!admits(
            &sandbox(Isolation::Trusted, true),
            "memory",
            "m4",
            label("own", Some("p"))
        ));
    }

    #[test]
    fn a_persons_sealed_row_is_read_from_its_profile_alone() {
        let person = |profile| RecordLabel {
            writer_task_id: None,
            sealed_profile: Some(profile),
        };
        assert!(admits(
            &sandbox(sealed("p"), true),
            "memory",
            "m1",
            person("p")
        ));
        assert!(!admits(
            &sandbox(sealed("q"), true),
            "memory",
            "m1",
            person("p")
        ));
        assert!(!admits(
            &sandbox(Isolation::Trusted, true),
            "memory",
            "m1",
            person("p")
        ));
    }

    #[test]
    fn no_sandbox_sets_feedback_status_and_only_a_granted_one_lists_feedback() {
        let person = ScopeContext::user("someone");
        assert!(!refuses(&person, Right::FeedbackStatus, "fb"));
        let ctx = sandbox(Isolation::Trusted, true);
        assert!(refuses(&ctx, Right::FeedbackStatus, "fb"));
        assert!(refuses(&ctx, Right::FeedbackRead, "inbox"));
        assert!(!refuses(
            &sandbox(Isolation::Trusted, false),
            Right::FeedbackStatus,
            "fb"
        ));
    }

    #[test]
    fn a_log_only_clearance_admits_what_it_would_hide() {
        let ctx = sandbox(sealed("p"), false);
        assert!(admits(&ctx, "memory", "m2", label("other", Some("p"))));
        assert!(admits(&ctx, "memory", "m3", label("other", Some(""))));
        assert_eq!(ctx.clearance.enforced_reach(), None);
    }

    #[test]
    fn no_sandbox_reads_an_unresolved_row_and_an_unknown_one_reads_no_sealed_row() {
        let unresolved = label("own", Some(UNRESOLVED_PROFILE));
        assert!(!admits(
            &sandbox(sealed(""), true),
            "memory",
            "m1",
            unresolved
        ));
        let unknown = sandbox(Isolation::Unknown, true);
        assert!(!admits(&unknown, "memory", "m1", unresolved));
        assert!(!admits(&unknown, "memory", "m2", label("own", Some("p"))));
        assert!(admits(&unknown, "memory", "m3", label("own", None)));
    }

    #[test]
    fn a_sandbox_whose_reach_is_unavailable_reads_no_row_once_enforced() {
        let unreached =
            |enforced| ScopeContext::user("driver").with_clearance(of_sandbox_unreached(enforced));
        assert!(!admits(
            &unreached(true),
            "memory",
            "m1",
            label("own", None)
        ));
        assert!(admits(
            &unreached(false),
            "memory",
            "m1",
            label("own", Some("p"))
        ));
        assert_eq!(unreached(true).clearance.enforced_reach(), Some(&[][..]));
    }

    fn of_sandbox_unreached(enforced: bool) -> Clearance {
        let Clearance::Sandbox(mut clearance) =
            of_sandbox("sbx", Some(&TaskAccess::open()), None, None)
        else {
            unreachable!()
        };
        clearance.enforced = enforced;
        Clearance::Sandbox(clearance)
    }

    #[test]
    fn a_gate_counts_every_row_it_hides_but_samples_a_few() {
        let ctx = sandbox(sealed("p"), false);
        let mut gate = RecordGate::new(&ctx, "memory");
        for id in 0..12 {
            assert!(gate.admits(&id.to_string(), label("other", Some("p"))));
        }
        assert!(gate.admits("mine", label("own", Some("p"))));
        assert_eq!(gate.hidden, 12);
        assert_eq!(gate.samples.len(), SAMPLES);
    }
}

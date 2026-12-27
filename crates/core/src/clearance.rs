//! The data gate: which rows a Sandbox caller reads.
//!
//! A Sandbox reads the Tasks its owner sees, within its isolation, and writes
//! its own and their descendants: its reach. A Task query narrows it in SQL
//! through [`crate::db::access_control::access_filter`]; a record read passes
//! each row through a [`RecordGate`], by isolation alone. While a Sandbox's
//! clearance is not enforced, both read every row and log what they would hide.

use std::sync::Arc;

use moatless_access::{DECISION_LOG, LeverKey, Names, TaskAccess};

use crate::http_auth::{SandboxAccessError, SandboxAccessReader};
use moatless_types::access_control::{
    Clearance, Isolation, RecordLabel, SandboxClearance, ScopeContext, UNRESOLVED_PROFILE,
};

/// Whether the data gate hides what it refuses. False for the log-only
/// release: every Sandbox read is admitted and logged.
pub const ENFORCED: bool = false;

/// How many hidden row ids one decision-log line names.
const SAMPLES: usize = 5;

/// The clearance of the Sandbox `sandbox_id`, whose Tasks and their
/// descendants are `members`.
///
/// An unread `access` is [`Isolation::Unknown`], deliberately rather than
/// Trusted: it then reads no Task past its reach and no Sealed row, and no
/// other Sandbox reads what it writes.
pub fn of_sandbox(
    sandbox_id: &str,
    access: Option<&TaskAccess>,
    members: Option<Vec<String>>,
) -> Clearance {
    Clearance::Sandbox(SandboxClearance {
        sandbox_id: sandbox_id.to_string(),
        isolation: access.map_or(Isolation::Unknown, isolation_of),
        reach: members.map(Arc::from),
        feedback_handle: access.is_some_and(|access| {
            access
                .levers()
                .get(LeverKey::FeedbackHandle)
                .level_name(LeverKey::FeedbackHandle)
                == Some("true")
        }),
        handles_all_feedback: access
            .is_some_and(|access| access.policy_grants(LeverKey::FeedbackHandle)),
        enforced: ENFORCED,
        trusted_senders: match access.map(TaskAccess::trusted_senders) {
            Some(Names::Any) => None,
            Some(Names::Only(logins)) => Some(logins.into_iter().collect()),
            None => Some(Arc::from([])),
        },
    })
}

/// The clearance of the Sandbox `sandbox_id` where nothing can read its access
/// or its reach.
pub fn unread(sandbox_id: &str) -> Clearance {
    of_sandbox(sandbox_id, None, None)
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
    let members = reader
        .members(sandbox_id, true)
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
                "Task access decision: the Sandbox's reach could not be read, so it writes no Task"
            );
        })
        .ok();
    of_sandbox(sandbox_id, access.as_ref(), members)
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
            hidden: 0,
            samples: Vec::new(),
        }
    }

    /// Whether the caller reads the row `id`, labelled `label`.
    ///
    /// A Sandbox reads a Trusted row, and a Sealed one only from the same
    /// profile, whoever wrote it. While clearance only logs, it admits the
    /// row anyway.
    pub fn admits(&mut self, id: &str, label: RecordLabel<'_>) -> bool {
        let Some(sandbox) = self.sandbox else {
            return true;
        };
        if reads(&sandbox.isolation, label) {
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
            hidden(
                sandbox,
                self.record,
                self.hidden,
                &self.samples,
                "TaskReads",
            );
        }
    }
}

fn reads(isolation: &Isolation, label: RecordLabel<'_>) -> bool {
    match (label.sealed_profile, isolation) {
        (None, _) => true,
        (Some(UNRESOLVED_PROFILE), _) => false,
        (Some(row), Isolation::Sealed { profile }) => row == profile,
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
/// kept the Task write `query` it just ran from.
///
/// Does nothing for any other caller, or for one whose reach is unavailable,
/// which [`read`] logged. Only a write: a read past the reach is decided by
/// isolation, which Task ids alone do not show.
pub fn log_unreached(ctx: &ScopeContext, query: &'static str, task_ids: &[&str]) {
    let Some(sandbox) = ctx.clearance.logged() else {
        return;
    };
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
        hidden(sandbox, query, unreached.len(), &samples, "TaskWrites");
    }
}

/// `ctx` as the data gate reads it once it enforces, to ask a scoped query
/// what a log-only read would hide.
pub fn enforced(ctx: &ScopeContext) -> ScopeContext {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return ctx.clone();
    };
    let clearance = Clearance::Sandbox(SandboxClearance {
        enforced: true,
        ..sandbox.clone()
    });
    ctx.clone().with_clearance(clearance)
}

/// Whether `ctx` reads the `record` `id` that `task_ids` are bound to;
/// `reads_one` is whether [`enforced`] `ctx` reads one of them as a Task.
///
/// An unbound record, and a person, read it. Logs a refusal; refuses only
/// while clearance is enforced.
pub fn reads_a_bound_task(
    ctx: &ScopeContext,
    record: &'static str,
    id: &str,
    task_ids: &[&str],
    reads_one: bool,
) -> bool {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return true;
    };
    if task_ids.is_empty() || reads_one {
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

/// Whether `ctx` reads the workspace (files and logs) of a Task in the
/// Sandbox `sandbox_id`, Sealed on `sealed_profile` (`None` when Trusted).
///
/// A Sandbox reads its own, and another only as [`RecordGate::admits`] reads
/// a row. Refuses whatever [`ENFORCED`] says, deliberately rather than only
/// logging: the files are the Sealed content itself, not a row about it.
pub fn reads_workspace(ctx: &ScopeContext, sandbox_id: &str, sealed_profile: Option<&str>) -> bool {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return true;
    };
    let label = RecordLabel {
        writer_task_id: None,
        sealed_profile,
    };
    if sandbox.sandbox_id == sandbox_id || reads(&sandbox.isolation, label) {
        return true;
    }
    tracing::warn!(
        target: DECISION_LOG,
        gate = "data",
        sandbox_id = %sandbox.sandbox_id,
        isolation = sandbox.isolation.class(),
        record = "workspace",
        record_id = %sandbox_id,
        verdict = "refuse",
        enforced = true,
        lever = "TaskReads",
        "Task access decision: clearance does not cover the Sealed workspace"
    );
    false
}

/// Whether `ctx` writes into the workspace of the Sandbox `sandbox_id`.
///
/// It writes its own, else one Sealed on `sealed_profile` whose isolation
/// [`reads_isolation`] what the caller writes. Refuses whatever [`ENFORCED`]
/// says, as [`reads_workspace`] does.
pub fn writes_workspace(
    ctx: &ScopeContext,
    sandbox_id: &str,
    sealed_profile: Option<&str>,
) -> bool {
    let Clearance::Sandbox(sandbox) = &ctx.clearance else {
        return true;
    };
    let target = match sealed_profile {
        None => Isolation::Trusted,
        Some(UNRESOLVED_PROFILE) => Isolation::Unknown,
        Some(profile) => Isolation::Sealed {
            profile: profile.to_string(),
        },
    };
    if sandbox.sandbox_id == sandbox_id || reads_isolation(&target, &sandbox.isolation) {
        return true;
    }
    tracing::warn!(
        target: DECISION_LOG,
        gate = "data",
        sandbox_id = %sandbox.sandbox_id,
        isolation = sandbox.isolation.class(),
        record = "workspace",
        record_id = %sandbox_id,
        verdict = "refuse",
        enforced = true,
        lever = "TaskWrites",
        "Task access decision: the workspace's Task does not read what the Sandbox writes"
    );
    false
}

/// A right the data gate checks beside a Sandbox's reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Right {
    /// Listing feedback and setting its status, which `feedback.handle` grants.
    FeedbackHandle,
}

impl Right {
    fn lever(self) -> &'static str {
        match self {
            Self::FeedbackHandle => "feedback.handle",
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
        Right::FeedbackHandle => sandbox.feedback_handle,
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
fn hidden(
    sandbox: &SandboxClearance,
    record: &'static str,
    count: usize,
    samples: &[String],
    lever: &'static str,
) {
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
        lever,
        "Task access decision: clearance does not cover the row"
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
            feedback_handle: false,
            handles_all_feedback: false,
            enforced,
            trusted_senders: Default::default(),
        }))
    }

    #[test]
    fn a_record_bound_to_no_task_the_caller_reads_is_refused_only_when_enforced() {
        let read = |enforced, bound: &[&str], reads_one| {
            let ctx = sandbox(sealed("p"), enforced);
            reads_a_bound_task(&ctx, "linear_issue", "i1", bound, reads_one)
        };
        assert!(
            read(true, &[], false),
            "an unbound record follows the levers"
        );
        assert!(read(true, &["other"], true));
        assert!(!read(true, &["other"], false));
        assert!(read(false, &["other"], false), "log-only admits it");
        let person = ScopeContext::user("person");
        assert!(reads_a_bound_task(
            &person,
            "linear_issue",
            "i1",
            &["other"],
            false
        ));
    }

    #[test]
    fn the_enforced_context_keeps_the_sandbox_and_drops_the_admin_role() {
        let mut ctx = sandbox(sealed("p"), false);
        ctx.is_admin = true;
        let enforced = enforced(&ctx);
        assert_eq!(
            enforced.clearance.enforced_reach(),
            Some(&["own".to_string()][..])
        );
        assert!(!enforced.is_admin);
        let person = ScopeContext::admin("someone");
        assert!(super::enforced(&person).is_admin);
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
        );
        let Clearance::Sandbox(open) = open else {
            panic!("a sandbox clearance")
        };
        assert_eq!(open.isolation, Isolation::Trusted);
        assert_eq!(open.reach.as_deref(), Some(&["t1".to_string()][..]));
        assert!(!open.enforced);
        let stored = serde_json::json!({
            "levers": {}, "profile": null, "sealed": {}, "version": 1,
        });
        let unnamed = TaskAccess::from_stored(&stored).expect("a stored access");
        assert_eq!(unnamed.sealed_profile(), Some(""));
        assert_eq!(isolation_of(&unnamed), Isolation::Unknown);
        let Clearance::Sandbox(unread) = of_sandbox("sbx", None, None) else {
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
    async fn a_sandbox_reaches_its_tree_and_feedback_handle_grants_the_right() {
        let (narrow, tree) = levered(serde_json::json!({})).await;
        assert!(tree, "the reach always holds the descendants");
        assert!(
            !narrow.feedback_handle,
            "a missing feedback.handle reads as false"
        );
        let (wide, _) = levered(serde_json::json!({"feedback.handle": "true"})).await;
        assert!(wide.feedback_handle);
    }

    #[test]
    fn a_sealed_workspace_is_refused_past_its_profile_even_while_the_gate_logs() {
        let trusted = sandbox(Isolation::Trusted, false);
        assert!(!reads_workspace(&trusted, "other", Some("p")));
        assert!(reads_workspace(&trusted, "other", None));
        assert!(reads_workspace(&trusted, "sbx", Some("p")), "its own");
        let on_p = sandbox(sealed("p"), false);
        assert!(reads_workspace(&on_p, "other", Some("p")));
        assert!(!reads_workspace(&on_p, "other", Some("q")));
        assert!(!reads_workspace(&on_p, "other", Some(UNRESOLVED_PROFILE)));
        let unknown = sandbox(Isolation::Unknown, false);
        assert!(!reads_workspace(&unknown, "other", Some("p")));
        let person = ScopeContext::user("person");
        assert!(reads_workspace(&person, "other", Some("p")));
    }

    #[test]
    fn a_sealed_sandbox_writes_into_no_workspace_off_its_profile() {
        let on_p = sandbox(sealed("p"), false);
        assert!(!writes_workspace(&on_p, "other", None), "a Trusted one");
        assert!(!writes_workspace(&on_p, "other", Some("q")));
        assert!(writes_workspace(&on_p, "other", Some("p")));
        assert!(writes_workspace(&on_p, "sbx", None), "its own");
        let trusted = sandbox(Isolation::Trusted, false);
        assert!(writes_workspace(&trusted, "other", Some("p")));
        assert!(writes_workspace(&trusted, "other", None));
        assert!(writes_workspace(
            &trusted,
            "other",
            Some(UNRESOLVED_PROFILE)
        ));
        let unknown = sandbox(Isolation::Unknown, false);
        assert!(!writes_workspace(&unknown, "other", None));
        let person = ScopeContext::user("person");
        assert!(writes_workspace(&person, "other", None));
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
    fn a_sealed_row_is_read_from_its_profile_whoever_wrote_it() {
        let ctx = sandbox(sealed("p"), true);
        assert!(admits(&ctx, "memory", "m1", label("own", Some("p"))));
        assert!(admits(&ctx, "memory", "m2", label("other", Some("p"))));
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
    fn only_a_sandbox_granted_feedback_handle_handles_feedback() {
        let person = ScopeContext::user("someone");
        assert!(!refuses(&person, Right::FeedbackHandle, "fb"));
        let ctx = sandbox(Isolation::Trusted, true);
        assert!(refuses(&ctx, Right::FeedbackHandle, "fb"));
        let mut granted = sandbox(Isolation::Trusted, true);
        if let Clearance::Sandbox(s) = &mut granted.clearance {
            s.feedback_handle = true;
        }
        assert!(!refuses(&granted, Right::FeedbackHandle, "fb"));
        assert!(!refuses(
            &sandbox(Isolation::Trusted, false),
            Right::FeedbackHandle,
            "fb"
        ));
    }

    #[test]
    fn a_log_only_clearance_admits_what_it_would_hide() {
        let ctx = sandbox(sealed("p"), false);
        assert!(admits(&ctx, "memory", "m2", label("other", Some("q"))));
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
    fn a_sandbox_whose_reach_is_unavailable_writes_no_task_but_reads_by_isolation() {
        let unreached =
            |enforced| ScopeContext::user("driver").with_clearance(of_sandbox_unreached(enforced));
        assert!(admits(&unreached(true), "memory", "m1", label("own", None)));
        assert!(!admits(
            &unreached(true),
            "memory",
            "m2",
            label("own", Some("p"))
        ));
        assert_eq!(unreached(true).clearance.enforced_reach(), Some(&[][..]));
    }

    fn of_sandbox_unreached(enforced: bool) -> Clearance {
        let Clearance::Sandbox(mut clearance) = of_sandbox("sbx", Some(&TaskAccess::open()), None)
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
            assert!(gate.admits(&id.to_string(), label("other", Some("q"))));
        }
        assert!(gate.admits("mine", label("own", Some("p"))));
        assert_eq!(gate.hidden, 12);
        assert_eq!(gate.samples.len(), SAMPLES);
    }
}

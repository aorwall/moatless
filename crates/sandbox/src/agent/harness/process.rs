//! Private Agent-process port.
//!
//! This is an internal seam, not a public harness trait: production Claude and
//! Codex adapters (tickets 05/07) and the scripted mock (this ticket) implement
//! it, and the shared ordering driver consumes it. Keeping it `pub(crate)`
//! prevents a public universal harness trait from forming — callers receive the
//! concrete [`super::HarnessRuntime`], never a process handle.

use tokio_util::sync::CancellationToken;

use super::content::CanonicalContentBlock;
use super::error::HarnessError;
use super::signal::{
    Activity, ContextWindow, Input, InputId, RunTotals, SessionId, SlashCommandList,
};

/// How an Agent process ended on its own.
///
/// Cancellation is not represented here: the driver requests it via
/// [`AgentProcess::cancel`] and owns mapping the resulting termination to a
/// cancelled outcome, so a process never reports "cancelled" itself.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProcessTermination {
    /// The process finished its work normally.
    Completed,
    /// The process failed with a classified error.
    Failed(HarnessError),
}

/// A raw event from an Agent process, before the ordering driver applies the
/// external contract (execution-start gating, early-output buffering, and the
/// exactly-one-terminal guarantee).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProcessEvent {
    /// The process is ready and its real Session identity is known; reports an
    /// execution opened by the most recently submitted input.
    ///
    /// `agent_turn_id` is the harness's native turn id when known at
    /// announcement (Codex's `turn/start` id, which a fork later cuts the
    /// thread on); Claude has none and reports `None`.
    SessionReady {
        session: SessionId,
        agent_turn_id: Option<String>,
    },
    /// A harness-internal execution began (a CLI wakeup or Monitor): a known
    /// Session with no pending input behind it, so no `InputAccepted` follows.
    /// Persistent transports only.
    InternalStart { session: SessionId },
    /// The process accepted a unit of input. When it follows a `SessionReady`
    /// with no intervening acceptance it opens that execution; when it arrives
    /// while an execution is already active it is injected into that execution.
    InputAccepted { input: InputId },
    /// The process took an injected input into the conversation, reported in
    /// place of `InputAccepted` by a harness that can tell. See
    /// [`Signal::InputRead`](super::signal::Signal::InputRead).
    InputRead {
        input: InputId,
        follows_answer: bool,
    },
    /// One native content block.
    Block(CanonicalContentBlock),
    /// Liveness / tool progress.
    Activity(Activity),
    /// What the harness reported about its own context window.
    ContextWindow(ContextWindow),
    /// See [`Signal::SlashCommands`](super::signal::Signal::SlashCommands).
    SlashCommands(SlashCommandList),
    /// The completed run's authoritative token/cost totals, emitted just before
    /// the terminal. The driver captures the most recent one and attaches it to
    /// the `Completed` outcome, so it never rides a `Failed` or `Cancelled`
    /// end.
    RunTotals(RunTotals),
    /// The current execution reached its single terminal while the process
    /// stays alive to host later executions. Persistent transports only; a
    /// one-shot process reports `Terminated` at the end of its single execution
    /// instead.
    ExecutionEnded { termination: ProcessTermination },
    /// The process ended on its own.
    Terminated { termination: ProcessTermination },
    /// The agent's prediction of the person's next message, after a completed
    /// `Terminated`. See [`AgentProcess::awaits_prompt_suggestion`].
    PromptSuggestion(String),
}

/// One Agent process implementation.
#[async_trait::async_trait]
pub(crate) trait AgentProcess: Send {
    /// Deliver input to the process. An error is a pre-start / input failure
    /// the driver surfaces as `InputRejected` (before execution start) or a
    /// failed terminal (after execution start).
    async fn submit(&mut self, input: Input) -> Result<(), HarnessError>;

    /// Whether input submitted while an execution is active is injected into it
    /// (`InputAccepted` or `InputRead`) rather than waiting for a later one.
    ///
    /// Consulted only by the one-execution-per-process driver; a process
    /// that opens a fresh execution per submit must leave this `false`.
    fn accepts_injection(&self) -> bool {
        false
    }

    /// Whether a completed `Terminated` may be followed by a
    /// `PromptSuggestion` before EOF. The driver reads on past the terminal
    /// only when this is `true`, so a process that never sends one or EOF
    /// would hold the driver until the next input.
    fn awaits_prompt_suggestion(&self) -> bool {
        false
    }

    /// Request cancellation of the process tree. Idempotent; the process is
    /// expected to terminate afterwards.
    async fn cancel(&mut self);

    /// A handle that cancels the process tree without borrowing it.
    ///
    /// [`AgentProcess::cancel`] can't be reached while `submit` still holds
    /// the process, so a transport whose open blocks on the Agent (Codex)
    /// must override this or a Stop can't land until open finishes. The
    /// default no-op token is correct only when `submit` can't block.
    fn cancel_handle(&self) -> CancellationToken {
        CancellationToken::new()
    }

    /// Await the next raw event, or `None` when the process stream is closed
    /// (EOF) — an EOF with no prior `Terminated` is an unexpected exit.
    async fn next(&mut self) -> Option<ProcessEvent>;
}

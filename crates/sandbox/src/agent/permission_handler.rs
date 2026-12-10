//! Interactive permission handler for `AskUserQuestion` and `ExitPlanMode`.
//!
//! When the agent encounters `AskUserQuestion` or `ExitPlanMode`, the handler
//! creates a oneshot channel, stores it as a pending prompt in `AgentState`,
//! and blocks until a response is received (or the agent is cancelled).
//!
//! In plan mode, write tools (Write, Edit, Bash, etc.) are blocked until
//! `ExitPlanMode` has been approved. With an [`ApprovalGate`], every other
//! call the CLI asks about waits for a person's decision.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use claude_agent_sdk::api::permissions::{
    PermissionContext, PermissionUpdate, PermissionUpdateDestination,
};
use claude_agent_sdk::{PermissionMode, PermissionResult};
use moatless_types::activity::{
    ApprovalDecision, ApprovalKind, ApprovalRequested, ApprovalResolved,
};
use moatless_types::agent::{AgentSubType, RuntimeMode};
use serde_json::{Map, Value};

use super::agent_state::AgentState;
use super::prompt::{ApprovalAnswer, PendingPrompt, PromptResponse, PromptToolName};
use crate::config::Config;
use crate::events::GrpcEventPublisher;

/// Tools that require plan approval before use.
const WRITE_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit", "Bash"];

/// Permission handler that intercepts `AskUserQuestion` and `ExitPlanMode`.
pub struct InteractivePermissionHandler {
    pub agent_state: Arc<AgentState>,
    /// When true, write tools are blocked pending `ExitPlanMode` approval.
    pub plan_mode_active: Arc<AtomicBool>,
    /// Set when the Task's runtime mode asks a person; `None` allows every
    /// call the CLI asks about.
    pub approvals: Option<ApprovalGate>,
}

/// Where a parked call is announced, so a person can answer it.
pub struct ApprovalGate {
    pub task_id: String,
    /// `None` in tests, which have no backend; a call is still parked.
    pub events: Option<GrpcEventPublisher>,
}

impl InteractivePermissionHandler {
    /// Create a handler with plan mode enforcement.
    pub fn with_plan_mode(agent_state: Arc<AgentState>, plan_mode: bool) -> Self {
        Self {
            agent_state,
            plan_mode_active: Arc::new(AtomicBool::new(plan_mode)),
            approvals: None,
        }
    }

    /// Park every call the CLI asks about on `gate` rather than allowing it.
    #[must_use]
    pub fn with_approvals(mut self, gate: ApprovalGate) -> Self {
        self.approvals = Some(gate);
        self
    }

    /// Create a handler without plan mode (all non-interactive tools
    /// auto-allowed).
    pub fn new(agent_state: Arc<AgentState>) -> Self {
        Self::with_plan_mode(agent_state, false)
    }
}

#[async_trait::async_trait]
impl claude_agent_sdk::PermissionHandler for InteractivePermissionHandler {
    async fn can_use_tool(
        &self,
        tool_name: &str,
        input: &serde_json::Map<String, serde_json::Value>,
        context: claude_agent_sdk::api::permissions::PermissionContext,
    ) -> claude_agent_sdk::PermissionResult {
        if let Some(prompt_tool) = PromptToolName::from_tool_name(tool_name) {
            let input_value = serde_json::Value::Object(input.clone());

            let (tx, rx) = tokio::sync::oneshot::channel();

            let prompt = PendingPrompt {
                tool_name: prompt_tool,
                tool_use_id: context.tool_use_id.clone(),
                input: input_value.clone(),
                sender: tx,
            };

            // Store the pending prompt. A question already standing keeps its
            // place: answering it is what lets the run continue, and there is
            // one panel to answer it in.
            if !self.agent_state.set_pending_prompt(prompt).await {
                return claude_agent_sdk::PermissionResult::Deny {
                    message: "Another question is already waiting to be answered. \
                              Ask this one again once that answer arrives."
                        .to_string(),
                    interrupt: None,
                };
            }

            // Nothing is running while this waits, and the idle reaper asks the
            // agent before pulling the plug: reported as running, a parked run
            // holds its pod past every TTL. The status is restored on the way
            // out so the rest of the turn reports itself normally.
            self.agent_state.begin_waiting().await;

            // Wait for the response (blocks until user responds or agent is
            // cancelled). No timeout: a person answering while the sandbox
            // is alive continues the same turn; a reclaimed sandbox leaves
            // the question stored, and answering it later starts a fresh
            // turn carrying it.
            let response = rx.await;
            self.agent_state.end_waiting().await;
            match response {
                Ok(response) => {
                    let result_json = match &response {
                        PromptResponse::AskUserAnswer { answers } => {
                            serde_json::json!({ "answers": answers })
                        }
                        PromptResponse::AskUserResponse { response } => {
                            serde_json::json!({ "response": response })
                        }
                        PromptResponse::PlanApproved => {
                            serde_json::json!({ "approved": true })
                        }
                        PromptResponse::PlanRejected { feedback } => {
                            serde_json::json!({ "approved": false, "feedback": feedback })
                        }
                    };

                    if matches!(response, PromptResponse::PlanApproved) {
                        self.plan_mode_active.store(false, Ordering::SeqCst);
                    }

                    let mut updated_input = input.clone();
                    if let serde_json::Value::Object(map) = result_json {
                        for (k, v) in map {
                            updated_input.insert(k, v);
                        }
                    }

                    claude_agent_sdk::PermissionResult::Allow {
                        updated_input: Some(updated_input),
                        updated_permissions: None,
                    }
                }
                Err(_) => {
                    // Channel closed — agent was cancelled
                    claude_agent_sdk::PermissionResult::Deny {
                        message: "Agent was cancelled".to_string(),
                        interrupt: Some(true),
                    }
                }
            }
        } else if self.plan_mode_active.load(Ordering::SeqCst) && WRITE_TOOLS.contains(&tool_name) {
            claude_agent_sdk::PermissionResult::Deny {
                message: "Plan mode: use ExitPlanMode to get plan approval before making changes."
                    .to_string(),
                interrupt: None,
            }
        } else if let Some(gate) = &self.approvals {
            self.ask_approval(gate, tool_name, input, context).await
        } else {
            // Not an interactive tool, not blocked by plan mode — auto-allow
            claude_agent_sdk::PermissionResult::Allow {
                updated_input: None,
                updated_permissions: None,
            }
        }
    }
}

impl InteractivePermissionHandler {
    /// Park the call until a person answers it through
    /// [`AgentState::resolve_approval`]; the turn ending first denies it.
    async fn ask_approval(
        &self,
        gate: &ApprovalGate,
        tool_name: &str,
        input: &Map<String, Value>,
        context: PermissionContext,
    ) -> PermissionResult {
        let request_id = context.tool_use_id.clone();
        let suggestions = context.suggestions.unwrap_or_default();
        let answer = self.agent_state.park_approval(&request_id).await;
        let requested = ApprovalRequested {
            request_id: request_id.clone(),
            tool_name: tool_name.to_string(),
            kind: approval_kind(tool_name),
            input: Value::Object(input.clone()),
            detail: approval_detail(input),
            reason: context.decision_reason,
            session_grant: !suggestions.is_empty(),
        };
        if !self
            .announce(gate, AgentSubType::ApprovalRequested, &requested)
            .await
        {
            self.agent_state.withdraw_approval(&request_id).await;
            return PermissionResult::Deny {
                message: format!("{tool_name} needs approval, and the request could not be sent."),
                interrupt: None,
            };
        }

        self.agent_state.begin_waiting().await;
        let answer = answer.await.unwrap_or(ApprovalAnswer {
            decision: ApprovalDecision::Cancel,
            feedback: None,
        });
        self.agent_state.end_waiting().await;
        let resolved = ApprovalResolved {
            request_id,
            decision: answer.decision,
            feedback: answer.feedback.clone(),
        };
        self.announce(gate, AgentSubType::ApprovalResolved, &resolved)
            .await;
        approval_result(answer, suggestions)
    }

    /// Publish on the running run, so the backend files it under its turn.
    /// Returns whether the outbox took it; with no publisher, `true`.
    async fn announce(
        &self,
        gate: &ApprovalGate,
        sub_type: AgentSubType,
        payload: &impl serde::Serialize,
    ) -> bool {
        let Some(events) = &gate.events else {
            return true;
        };
        let events = match self.agent_state.current_run_id().await {
            Some(run_id) => events.for_run(&run_id),
            None => events.clone(),
        };
        let payload = serde_json::to_value(payload).unwrap_or_default();
        events
            .publish_agent_event(&gate.task_id, sub_type, payload)
            .await
    }
}

/// The Task's runtime mode, where this run can honour it; `None` leaves the
/// configured `SANDBOX_PERMISSION_MODE`.
///
/// tmux launches the TUI with `--dangerously-skip-permissions`, and a headless
/// run has nobody to approve a call, so both run with full access rather than
/// parking a call forever.
pub(super) fn runtime_mode(config: &Config, requested: Option<RuntimeMode>) -> Option<RuntimeMode> {
    let mode = requested?;
    if mode != RuntimeMode::FullAccess && (config.use_tmux || config.headless) {
        tracing::warn!(
            task_id = %config.task_id,
            %mode,
            use_tmux = config.use_tmux,
            headless = config.headless,
            "Runtime mode needs a person to approve calls; running with full access"
        );
        return Some(RuntimeMode::FullAccess);
    }
    Some(mode)
}

/// The CLI permission mode outside plan mode: the one that asks about the
/// calls `runtime_mode` gates.
pub(super) fn permission_mode(
    config: &Config,
    runtime_mode: Option<RuntimeMode>,
) -> PermissionMode {
    match runtime_mode {
        None => config.permission_mode.clone(),
        Some(RuntimeMode::FullAccess) => PermissionMode::BypassPermissions,
        Some(RuntimeMode::AutoAcceptEdits) => PermissionMode::AcceptEdits,
        Some(RuntimeMode::ApprovalRequired) => PermissionMode::Default,
    }
}

fn approval_kind(tool_name: &str) -> ApprovalKind {
    match tool_name {
        "Bash" => ApprovalKind::Command,
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => ApprovalKind::FileChange,
        "Read" | "Grep" | "Glob" | "LS" => ApprovalKind::FileRead,
        _ => ApprovalKind::Permission,
    }
}

/// The input field that says what the call would do, for the built-in tools
/// that have one.
fn approval_detail(input: &Map<String, Value>) -> Option<String> {
    [
        "command",
        "file_path",
        "notebook_path",
        "url",
        "query",
        "pattern",
        "path",
    ]
    .iter()
    .find_map(|key| input.get(*key)?.as_str())
    .map(str::to_string)
}

/// `AcceptForSession` hands back the CLI's own suggestions, kept to the
/// session: a suggestion bound for a settings file would outlive the Task.
fn approval_result(answer: ApprovalAnswer, suggestions: Vec<PermissionUpdate>) -> PermissionResult {
    match answer.decision {
        ApprovalDecision::Accept => PermissionResult::Allow {
            updated_input: None,
            updated_permissions: None,
        },
        ApprovalDecision::AcceptForSession => PermissionResult::Allow {
            updated_input: None,
            updated_permissions: Some(suggestions.into_iter().map(for_session).collect()),
        },
        ApprovalDecision::Decline => PermissionResult::Deny {
            message: answer
                .feedback
                .filter(|feedback| !feedback.trim().is_empty())
                .unwrap_or_else(|| "The user declined this tool call.".to_string()),
            interrupt: None,
        },
        ApprovalDecision::Cancel => PermissionResult::Deny {
            message: "The user cancelled this tool call.".to_string(),
            interrupt: Some(true),
        },
    }
}

fn for_session(update: PermissionUpdate) -> PermissionUpdate {
    let destination = PermissionUpdateDestination::Session;
    match update {
        PermissionUpdate::AddRules {
            rules, behavior, ..
        } => PermissionUpdate::AddRules {
            rules,
            behavior,
            destination,
        },
        PermissionUpdate::ReplaceRules {
            rules, behavior, ..
        } => PermissionUpdate::ReplaceRules {
            rules,
            behavior,
            destination,
        },
        PermissionUpdate::RemoveRules {
            rules, behavior, ..
        } => PermissionUpdate::RemoveRules {
            rules,
            behavior,
            destination,
        },
        PermissionUpdate::SetMode { mode, .. } => PermissionUpdate::SetMode { mode, destination },
        PermissionUpdate::AddDirectories { directories, .. } => PermissionUpdate::AddDirectories {
            directories,
            destination,
        },
        PermissionUpdate::RemoveDirectories { directories, .. } => {
            PermissionUpdate::RemoveDirectories {
                directories,
                destination,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_agent_sdk::PermissionHandler;
    use claude_agent_sdk::api::permissions::PermissionContext;
    use tokio_util::sync::CancellationToken;

    use super::super::types::AgentStatus;

    fn test_context() -> PermissionContext {
        PermissionContext {
            tool_use_id: "tu-1".to_string(),
            agent_id: None,
            suggestions: None,
            blocked_path: None,
            decision_reason: None,
        }
    }

    fn empty_input() -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    fn test_handler(state: Arc<AgentState>) -> InteractivePermissionHandler {
        InteractivePermissionHandler::new(state)
    }

    fn test_handler_with_plan_mode(
        state: Arc<AgentState>,
        plan_mode: bool,
    ) -> InteractivePermissionHandler {
        InteractivePermissionHandler::with_plan_mode(state, plan_mode)
    }

    #[tokio::test]
    async fn plan_mode_denies_write_tool() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler_with_plan_mode(state, true);
        let result = handler
            .can_use_tool("Write", &empty_input(), test_context())
            .await;
        assert!(
            matches!(result, claude_agent_sdk::PermissionResult::Deny { .. }),
            "Write should be denied in plan mode"
        );
    }

    #[tokio::test]
    async fn plan_mode_denies_bash_tool() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler_with_plan_mode(state, true);
        let result = handler
            .can_use_tool("Bash", &empty_input(), test_context())
            .await;
        assert!(matches!(
            result,
            claude_agent_sdk::PermissionResult::Deny { .. }
        ));
    }

    #[tokio::test]
    async fn plan_mode_denies_edit_tool() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler_with_plan_mode(state, true);
        let result = handler
            .can_use_tool("Edit", &empty_input(), test_context())
            .await;
        assert!(matches!(
            result,
            claude_agent_sdk::PermissionResult::Deny { .. }
        ));
    }

    #[tokio::test]
    async fn plan_mode_allows_read_tool() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler_with_plan_mode(state, true);
        let result = handler
            .can_use_tool("Read", &empty_input(), test_context())
            .await;
        assert!(
            matches!(result, claude_agent_sdk::PermissionResult::Allow { .. }),
            "Read should be allowed even in plan mode"
        );
    }

    #[tokio::test]
    async fn no_plan_mode_allows_write_tool() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler_with_plan_mode(state, false);
        let result = handler
            .can_use_tool("Write", &empty_input(), test_context())
            .await;
        assert!(matches!(
            result,
            claude_agent_sdk::PermissionResult::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn non_interactive_tool_auto_allowed() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler(state);
        let result = handler
            .can_use_tool("Grep", &empty_input(), test_context())
            .await;
        assert!(matches!(
            result,
            claude_agent_sdk::PermissionResult::Allow {
                updated_input: None,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn ask_user_question_creates_pending_prompt() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler(Arc::clone(&state));

        let handle = tokio::spawn(async move {
            handler
                .can_use_tool("AskUserQuestion", &empty_input(), test_context())
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(state.has_pending_prompt().await, "Prompt should be pending");

        let prompt = state.take_pending_prompt().await.unwrap();
        let _ = prompt.sender.send(PromptResponse::AskUserAnswer {
            answers: serde_json::json!({ "Which colour?": "blue" }),
        });

        let result = handle.await.unwrap();
        assert!(
            matches!(result, claude_agent_sdk::PermissionResult::Allow { .. }),
            "AskUserQuestion should be allowed after response"
        );
    }

    /// Where each shape of answer lands in the input the tool is finally run
    /// with. The questions it was asked with survive both, because the merge
    /// starts from that input: the CLI needs them to render what was answered.
    #[tokio::test]
    async fn an_answer_lands_in_the_field_the_cli_reads_it_from() {
        let asked = || {
            let mut input = serde_json::Map::new();
            input.insert(
                "questions".into(),
                serde_json::json!([{ "question": "Which store?" }]),
            );
            input
        };

        for (sent, field, expected) in [
            (
                PromptResponse::AskUserAnswer {
                    answers: serde_json::json!({ "Which store?": "Postgres" }),
                },
                "answers",
                serde_json::json!({ "Which store?": "Postgres" }),
            ),
            (
                PromptResponse::AskUserResponse {
                    response: "use Postgres".to_string(),
                },
                "response",
                serde_json::json!("use Postgres"),
            ),
        ] {
            let state = Arc::new(AgentState::new());
            let handler = test_handler(Arc::clone(&state));
            let handle = tokio::spawn(async move {
                handler
                    .can_use_tool("AskUserQuestion", &asked(), test_context())
                    .await
            });

            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let prompt = state.take_pending_prompt().await.unwrap();
            let _ = prompt.sender.send(sent);

            let claude_agent_sdk::PermissionResult::Allow {
                updated_input: Some(input),
                ..
            } = handle.await.unwrap()
            else {
                panic!("an answered question runs the tool");
            };
            assert_eq!(input[field], expected);
            assert_eq!(input["questions"][0]["question"], "Which store?");
        }
    }

    #[tokio::test]
    async fn exit_plan_mode_deactivates_plan_mode() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler_with_plan_mode(Arc::clone(&state), true);
        let plan_mode = Arc::clone(&handler.plan_mode_active);

        assert!(plan_mode.load(std::sync::atomic::Ordering::SeqCst));

        let handle = tokio::spawn(async move {
            handler
                .can_use_tool("ExitPlanMode", &empty_input(), test_context())
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let prompt = state.take_pending_prompt().await.unwrap();
        let _ = prompt.sender.send(PromptResponse::PlanApproved);

        let result = handle.await.unwrap();
        assert!(matches!(
            result,
            claude_agent_sdk::PermissionResult::Allow { .. }
        ));
        assert!(
            !plan_mode.load(std::sync::atomic::Ordering::SeqCst),
            "Plan mode should be deactivated after approval"
        );
    }

    #[tokio::test]
    async fn cancelled_prompt_returns_deny() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler(Arc::clone(&state));

        let handle = tokio::spawn(async move {
            handler
                .can_use_tool("AskUserQuestion", &empty_input(), test_context())
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Drop the prompt sender to simulate cancellation
        let prompt = state.take_pending_prompt().await.unwrap();
        drop(prompt.sender);

        let result = handle.await.unwrap();
        assert!(
            matches!(
                result,
                claude_agent_sdk::PermissionResult::Deny {
                    interrupt: Some(true),
                    ..
                }
            ),
            "Cancelled prompt should return Deny with interrupt"
        );
    }

    #[tokio::test]
    async fn an_interactive_call_parks_the_prompt() {
        let state = Arc::new(AgentState::new());
        let handler = test_handler(Arc::clone(&state));

        let handle = tokio::spawn(async move {
            handler
                .can_use_tool("ExitPlanMode", &empty_input(), test_context())
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(state.has_pending_prompt().await, "the prompt still parks");

        let prompt = state.take_pending_prompt().await.unwrap();
        let _ = prompt.sender.send(PromptResponse::PlanApproved);
        handle.await.unwrap();
    }

    /// Two interactive calls in one message reach the handler together;
    /// permission decisions run off the SDK's read loop.
    ///
    /// The one already waiting on a person keeps its place — replacing it drops
    /// the sender its own run awaits, reading as a cancellation.
    #[tokio::test]
    async fn a_second_question_is_refused_while_the_first_is_unanswered() {
        let state = Arc::new(AgentState::new());
        let first = test_handler(Arc::clone(&state));
        let parked = tokio::spawn(async move {
            first
                .can_use_tool("AskUserQuestion", &empty_input(), test_context())
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(state.has_pending_prompt().await);

        let second = test_handler(Arc::clone(&state));
        let result = second
            .can_use_tool("ExitPlanMode", &empty_input(), test_context())
            .await;
        assert!(
            matches!(
                result,
                claude_agent_sdk::PermissionResult::Deny {
                    interrupt: None,
                    ..
                }
            ),
            "the second call is refused, and the turn is not interrupted"
        );

        // The first question is untouched, and answering it still works.
        let prompt = state.take_pending_prompt().await.expect("still parked");
        assert!(matches!(prompt.tool_name, PromptToolName::AskUserQuestion));
        let _ = prompt.sender.send(PromptResponse::AskUserAnswer {
            answers: serde_json::json!({ "Which colour?": "blue" }),
        });
        assert!(matches!(
            parked.await.unwrap(),
            claude_agent_sdk::PermissionResult::Allow { .. }
        ));
    }

    fn gated_handler(state: Arc<AgentState>) -> InteractivePermissionHandler {
        test_handler(state).with_approvals(ApprovalGate {
            task_id: "task-1".to_string(),
            events: None,
        })
    }

    fn suggesting(context: PermissionContext) -> PermissionContext {
        PermissionContext {
            suggestions: Some(vec![PermissionUpdate::SetMode {
                mode: claude_agent_sdk::PermissionMode::AcceptEdits,
                destination: PermissionUpdateDestination::LocalSettings,
            }]),
            ..context
        }
    }

    /// Park a `Write` on a gated handler, answer it with `decision`, and
    /// return what the CLI is told.
    /// `begin_waiting` flips only a running turn, so `parked` needs one.
    async fn running_state() -> Arc<AgentState> {
        let state = Arc::new(AgentState::new());
        state.set_running(CancellationToken::new()).await;
        state
    }

    async fn parked(state: &AgentState) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while state.status().await != AgentStatus::Waiting {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the call parked on a person");
    }

    async fn answer_with(decision: ApprovalDecision, feedback: Option<&str>) -> PermissionResult {
        let state = running_state().await;
        let handler = gated_handler(Arc::clone(&state));
        let call = tokio::spawn(async move {
            handler
                .can_use_tool("Write", &empty_input(), suggesting(test_context()))
                .await
        });
        let answer = ApprovalAnswer {
            decision,
            feedback: feedback.map(str::to_string),
        };
        parked(&state).await;
        assert!(
            state.resolve_approval("tu-1", answer).await,
            "the call was parked under its tool-use id"
        );
        call.await.unwrap()
    }

    #[tokio::test]
    async fn a_gated_call_runs_once_accepted() {
        assert!(matches!(
            answer_with(ApprovalDecision::Accept, None).await,
            PermissionResult::Allow {
                updated_permissions: None,
                ..
            }
        ));
    }

    /// A suggestion the CLI would write to a settings file is kept to the
    /// session instead.
    #[tokio::test]
    async fn accept_for_session_keeps_the_grant_to_the_session() {
        let PermissionResult::Allow {
            updated_permissions: Some(updates),
            ..
        } = answer_with(ApprovalDecision::AcceptForSession, None).await
        else {
            panic!("an accepted call runs");
        };
        assert!(matches!(
            updates.as_slice(),
            [PermissionUpdate::SetMode {
                destination: PermissionUpdateDestination::Session,
                ..
            }]
        ));
    }

    #[tokio::test]
    async fn a_decline_tells_the_agent_why_without_ending_the_turn() {
        let PermissionResult::Deny { message, interrupt } =
            answer_with(ApprovalDecision::Decline, Some("use a branch")).await
        else {
            panic!("a declined call does not run");
        };
        assert_eq!(message, "use a branch");
        assert_eq!(interrupt, None);
    }

    #[tokio::test]
    async fn a_cancel_ends_the_turn() {
        assert!(matches!(
            answer_with(ApprovalDecision::Cancel, None).await,
            PermissionResult::Deny {
                interrupt: Some(true),
                ..
            }
        ));
    }

    /// The turn ending drops every parked call, which reads as a cancel.
    #[tokio::test]
    async fn a_turn_ending_cancels_a_parked_call() {
        let state = running_state().await;
        let handler = gated_handler(Arc::clone(&state));
        let call = tokio::spawn(async move {
            handler
                .can_use_tool("Bash", &empty_input(), test_context())
                .await
        });
        parked(&state).await;
        state.set_idle().await;
        assert!(matches!(
            call.await.unwrap(),
            PermissionResult::Deny {
                interrupt: Some(true),
                ..
            }
        ));
    }

    #[test]
    fn a_call_is_described_by_the_field_that_says_what_it_does() {
        let mut input = empty_input();
        input.insert("command".into(), serde_json::json!("git push"));
        input.insert("description".into(), serde_json::json!("Push"));
        assert_eq!(approval_detail(&input).as_deref(), Some("git push"));
        assert_eq!(approval_kind("Bash"), ApprovalKind::Command);
        assert_eq!(approval_kind("Edit"), ApprovalKind::FileChange);
        assert_eq!(approval_kind("WebFetch"), ApprovalKind::Permission);
    }

    /// No mode leaves the configured one; each other picks the CLI mode that
    /// asks about the calls it gates.
    #[test]
    fn a_runtime_mode_picks_the_cli_permission_mode() {
        let mut config = crate::config::test_support::minimal_config();
        config.permission_mode = PermissionMode::AcceptEdits;
        for (mode, expected) in [
            (None, PermissionMode::AcceptEdits),
            (
                Some(RuntimeMode::FullAccess),
                PermissionMode::BypassPermissions,
            ),
            (
                Some(RuntimeMode::AutoAcceptEdits),
                PermissionMode::AcceptEdits,
            ),
            (Some(RuntimeMode::ApprovalRequired), PermissionMode::Default),
        ] {
            assert_eq!(permission_mode(&config, mode), expected, "{mode:?}");
        }
    }

    /// Nobody can answer a parked call under tmux or headless, so a gating
    /// mode there runs with full access.
    #[test]
    fn tmux_and_headless_runs_ignore_a_gating_runtime_mode() {
        for (use_tmux, headless) in [(true, false), (false, true)] {
            let mut config = crate::config::test_support::minimal_config();
            config.use_tmux = use_tmux;
            config.headless = headless;
            assert_eq!(
                runtime_mode(&config, Some(RuntimeMode::ApprovalRequired)),
                Some(RuntimeMode::FullAccess),
                "use_tmux={use_tmux} headless={headless}"
            );
        }
    }
}

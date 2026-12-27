use super::{ClaudeConfig, classify, fork, session};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use claude_agent_sdk::api::content::{ApiMessage, ContentBlock, Usage};
use claude_agent_sdk::api::messages::{
    MessagePriority, PromptState, ResultMessage, ResultSuccess, UserMessage,
};
use claude_agent_sdk::{QueryHandle, SdkMessage, query};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::agent::options::build_options;
use crate::agent::types::{AgentRunRequest, ResumeSession};

use crate::agent::harness::error::{ErrorClass, FailureStage, HarnessError, SessionImpact};
use crate::agent::harness::process::{AgentProcess, ProcessEvent, ProcessTermination};
use crate::agent::harness::signal::{
    ContextWindow, Input, InputId, RunTotals, SessionId, SlashCommand, SlashCommandList,
};
use crate::agent::harness::trajectory::ClaudeSessionFormat;
use crate::trajectory_tail::TurnTrajectory;
use moatless_types::message::is_slash_command;

use super::normalize::{Normalizer, assistant_blocks, user_blocks};

/// How long the CLI may run past a completed Turn's result to predict the
/// person's next message. The CLI's own shutdown waits up to 30s for one.
const PROMPT_SUGGESTION_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// What the turn's last main-thread response says about the context window.
///
/// `max_tokens` is the largest window across all models used in the run (a
/// sub-agent's smaller window must not decide the meter); `used_tokens` comes
/// only from `last_response` (sub-agent usage skipped), clamped to
/// `max_tokens`, and is `None` before any main-thread response lands.
fn context_window(result: &ResultMessage, last_response: Option<&Usage>) -> Option<ContextWindow> {
    let model_usage = match result {
        ResultMessage::Success(success) => &success.model_usage,
        ResultMessage::Error(error) => &error.model_usage,
    };
    let max_tokens = model_usage
        .values()
        .map(|usage| usage.context_window)
        .max()
        .filter(|window| *window > 0)
        .map(|window| i64::try_from(window).unwrap_or(i64::MAX));

    let usage = last_response?;
    let used = usage.input_tokens
        + usage.cache_creation_input_tokens.unwrap_or(0)
        + usage.cache_read_input_tokens.unwrap_or(0)
        + usage.output_tokens;
    let used = i64::try_from(used).unwrap_or(i64::MAX);
    Some(ContextWindow {
        used_tokens: max_tokens.map_or(used, |max| used.min(max)),
        max_tokens,
    })
}

/// The run's authoritative token and cost totals from the terminal result.
///
/// Cost is always `Some` (Claude prices the run itself); `model` is the
/// `modelUsage` key with the most output, used only as a label;
/// `reasoning_output_tokens` is always `0` since Claude reports none.
fn run_totals(result: &ResultMessage) -> RunTotals {
    let (usage, model_usage, cost, num_turns, duration_ms, duration_api_ms) = match result {
        ResultMessage::Success(s) => (
            &s.usage,
            &s.model_usage,
            s.total_cost_usd,
            s.num_turns,
            s.duration_ms,
            s.duration_api_ms,
        ),
        ResultMessage::Error(e) => (
            &e.usage,
            &e.model_usage,
            e.total_cost_usd,
            e.num_turns,
            e.duration_ms,
            e.duration_api_ms,
        ),
    };
    let clamp = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let model = model_usage
        .iter()
        .max_by_key(|(_, u)| u.output_tokens)
        .map(|(name, _)| name.clone());
    RunTotals {
        input_tokens: clamp(usage.input_tokens),
        output_tokens: clamp(usage.output_tokens),
        cache_creation_input_tokens: clamp(usage.cache_creation_input_tokens.unwrap_or(0)),
        cache_read_input_tokens: clamp(usage.cache_read_input_tokens.unwrap_or(0)),
        reasoning_output_tokens: 0,
        total_cost_usd: Some(cost),
        num_turns: Some(num_turns),
        duration_ms: Some(duration_ms),
        duration_api_ms: Some(duration_api_ms),
        model,
        model_usage: serde_json::to_value(model_usage).ok(),
    }
}

/// Add an answer's totals to those of `result`, the next one in the same Turn.
///
/// The CLI counts usage, turns and `duration_ms` per result, and the SDK nets
/// the cost to one; `duration_api_ms` already runs over the whole process.
fn add_answered(result: &mut ResultMessage, answered: &ResultSuccess) {
    let (usage, model_usage, cost, num_turns, duration_ms) = match result {
        ResultMessage::Success(r) => (
            &mut r.usage,
            &mut r.model_usage,
            &mut r.total_cost_usd,
            &mut r.num_turns,
            &mut r.duration_ms,
        ),
        ResultMessage::Error(r) => (
            &mut r.usage,
            &mut r.model_usage,
            &mut r.total_cost_usd,
            &mut r.num_turns,
            &mut r.duration_ms,
        ),
    };
    let sum = |a: Option<u64>, b: Option<u64>| a.map_or(b, |a| Some(a + b.unwrap_or(0)));
    usage.input_tokens += answered.usage.input_tokens;
    usage.output_tokens += answered.usage.output_tokens;
    usage.cache_creation_input_tokens = sum(
        usage.cache_creation_input_tokens,
        answered.usage.cache_creation_input_tokens,
    );
    usage.cache_read_input_tokens = sum(
        usage.cache_read_input_tokens,
        answered.usage.cache_read_input_tokens,
    );
    *cost += answered.total_cost_usd;
    *num_turns += answered.num_turns;
    *duration_ms += answered.duration_ms;
    for (model, before) in &answered.model_usage {
        let Some(usage) = model_usage.get_mut(model) else {
            model_usage.insert(model.clone(), before.clone());
            continue;
        };
        usage.input_tokens += before.input_tokens;
        usage.output_tokens += before.output_tokens;
        usage.cache_read_input_tokens += before.cache_read_input_tokens;
        usage.cache_creation_input_tokens += before.cache_creation_input_tokens;
        usage.web_search_requests += before.web_search_requests;
        usage.cost_usd += before.cost_usd;
    }
}

/// One Claude CLI subprocess for a single Turn.
pub(crate) struct ClaudeProcess {
    cfg: ClaudeConfig,
    cancel_token: CancellationToken,
    handle: Option<QueryHandle>,
    /// Pre-emitted events (a `SessionReady` is always paired with an
    /// `InputAccepted`) waiting to be drained one at a time by [`Self::next`].
    pending: VecDeque<ProcessEvent>,
    input_id: Option<InputId>,
    /// What the next result answers includes a CLI command, whose result
    /// carries no model turn.
    slash_command: bool,
    /// Injected inputs the CLI has not taken into the conversation, each with
    /// whether it is a CLI command. Keyed by the uuid the CLI reports it under.
    unread: HashMap<String, bool>,
    /// The answers of this Turn so far, summed.
    answered: Option<Box<ResultSuccess>>,
    /// The result that ends the Turn unless the CLI takes an unread input after
    /// it. A completed one then joins `answered`, since the CLI answers that
    /// input next; a failed one ends the Turn, whose retry answers it.
    held: Option<(ResultMessage, ProcessTermination)>,
    /// The CLI was asked for a prompt suggestion after this Turn's result.
    suggests_prompt: bool,
    session_ready: bool,
    input_accepted: bool,
    /// Session id reported by the CLI's `System` init, needed to address a
    /// mid-execution injection at the running Session.
    session_id: Option<String>,
    /// Whether this launch requested a resume — decides whether a startup
    /// failure is a lost Session or a plain process/config failure.
    resuming: bool,
    /// Shared native-block normalizer (collision-safe ids + Session tracking).
    normalizer: Normalizer,
    /// Usage from the newest main-thread model response, which is what the
    /// context window holds. See [`context_window`].
    last_response: Option<Usage>,
    trajectory: Option<TurnTrajectory>,
    /// The commands this process's `initialize` listed, reported once its
    /// Session is known.
    slash_commands: Vec<SlashCommand>,
}

/// Build the `UserMessage` frame for an input injected into a running Session.
///
/// `Next` is load-bearing: the message joins the next model request, or, past
/// the last one, gets an answer with a `Result` of its own. `Now` means
/// *interrupt* and would abandon in-flight work. The `uuid` makes the CLI
/// report when it takes the message.
fn user_message(input: &Input, session_id: &str) -> UserMessage {
    UserMessage {
        uuid: Some(input.id.0.clone()),
        session_id: session_id.to_string(),
        message: ApiMessage {
            role: "user".to_string(),
            content: vec![ContentBlock::Text {
                text: input.text.clone(),
            }],
            usage: None,
            model: None,
            id: None,
            stop_reason: None,
            stop_sequence: None,
        },
        parent_tool_use_id: None,
        is_synthetic: None,
        tool_use_result: None,
        is_meta: None,
        is_compact_summary: None,
        is_visible_in_transcript_only: None,
        plan_content: None,
        thinking_metadata: None,
        todos: None,
        summarize_metadata: None,
        source_tool_assistant_uuid: None,
        source_tool_use_id: None,
        permission_mode: None,
        priority: MessagePriority::Next,
    }
}

impl ClaudeProcess {
    pub(crate) fn new(cfg: ClaudeConfig) -> Self {
        Self {
            cfg,
            cancel_token: CancellationToken::new(),
            handle: None,
            pending: VecDeque::new(),
            input_id: None,
            slash_command: false,
            unread: HashMap::new(),
            answered: None,
            held: None,
            suggests_prompt: false,
            session_ready: false,
            input_accepted: false,
            session_id: None,
            resuming: false,
            normalizer: Normalizer::new(),
            last_response: None,
            trajectory: None,
            slash_commands: Vec::new(),
        }
    }

    /// Turn one `SdkMessage` into zero or more `ProcessEvent`s, appended to the
    /// pending queue in native order.
    ///
    /// One-shot lifecycle: the first `System` init proves the process is up
    /// (Session known + input accepted at spawn), and the terminal `Result`
    /// ends the single execution by ending the process.
    fn absorb(&mut self, msg: SdkMessage) {
        match msg {
            SdkMessage::System(init) => {
                let session = SessionId(init.session_id.clone());
                self.session_id = Some(init.session_id.clone());
                self.normalizer.set_session(session.clone());
                if let Some(trajectory) = self.trajectory.as_mut() {
                    trajectory.record(&init.session_id);
                }
                if !self.session_ready {
                    self.session_ready = true;
                    // Claude carries no native turn id; a fork cuts its transcript
                    // by Message uuid instead.
                    self.pending.push_back(ProcessEvent::SessionReady {
                        session,
                        agent_turn_id: None,
                    });
                    if !self.slash_commands.is_empty() {
                        let commands = std::mem::take(&mut self.slash_commands);
                        self.pending
                            .push_back(ProcessEvent::SlashCommands(SlashCommandList {
                                harness: moatless_types::agent::Harness::ClaudeCode,
                                commands,
                            }));
                    }
                }
                // The one-shot CLI accepted the prompt at spawn; the init proves
                // the process is up, so acceptance is known now.
                if !self.input_accepted {
                    self.input_accepted = true;
                    if let Some(input) = self.input_id.clone() {
                        self.pending
                            .push_back(ProcessEvent::InputAccepted { input });
                    }
                }
            }
            SdkMessage::Assistant(assistant) => {
                if assistant.parent_tool_use_id.is_none()
                    && let Some(usage) = assistant.message.usage.clone()
                {
                    self.last_response = Some(usage);
                }
                for event in assistant_blocks(&assistant) {
                    self.pending.push_back(ProcessEvent::Block(event));
                }
            }
            SdkMessage::User(user) => {
                for event in user_blocks(&user) {
                    self.pending.push_back(ProcessEvent::Block(event));
                }
            }
            SdkMessage::ToolProgress(progress) => {
                self.pending.push_back(ProcessEvent::Activity(
                    self.normalizer.progress_activity(&progress),
                ));
            }
            SdkMessage::PromptLifecycle(prompt) => {
                self.absorb_prompt_state(prompt.command_uuid, prompt.state);
            }
            SdkMessage::Result(mut result) => {
                if let Some(window) = context_window(&result, self.last_response.as_ref()) {
                    self.pending.push_back(ProcessEvent::ContextWindow(window));
                }
                let termination = classify::classify_result(&result, self.slash_command);
                if let Some(answered) = self.answered.take() {
                    add_answered(&mut result, &answered);
                }
                self.held = Some((result, termination));
                if self.unread.is_empty() {
                    self.terminate();
                }
            }
            SdkMessage::PromptSuggestion(suggestion) => {
                self.pending
                    .push_back(ProcessEvent::PromptSuggestion(suggestion.suggestion));
            }
            // Partial streaming frames, replays, and system subtypes carry no
            // committed content block for this path.
            _ => {}
        }
    }

    fn absorb_prompt_state(&mut self, uuid: String, state: PromptState) {
        if state == PromptState::Queued {
            return;
        }
        let Some(is_command) = self.unread.remove(&uuid) else {
            return;
        };
        // One the CLI dropped stays with the driver, which submits it again.
        // `Completed` alone also counts as read: the CLI is done with it.
        if state != PromptState::Dropped {
            let answer = self.held.take_if(|(result, termination)| {
                matches!(result, ResultMessage::Success(_))
                    && *termination == ProcessTermination::Completed
            });
            let follows_answer = answer.is_some();
            if let Some((ResultMessage::Success(answer), _)) = answer {
                self.answered = Some(Box::new(answer));
            }
            self.slash_command = is_command || (self.slash_command && !follows_answer);
            self.pending.push_back(ProcessEvent::InputRead {
                input: InputId(uuid),
                follows_answer,
            });
        }
        if self.unread.is_empty() {
            self.terminate();
        }
    }

    /// End the process on the `held` result, returning whether there was one.
    /// The `ResultMessage` is the only trustworthy source of the run's cost and
    /// token totals: Claude's per-message `output_tokens` is sampled before the
    /// response finished.
    fn terminate(&mut self) -> bool {
        let Some((result, termination)) = self.held.take() else {
            return false;
        };
        self.pending
            .push_back(ProcessEvent::RunTotals(run_totals(&result)));
        self.pending
            .push_back(ProcessEvent::Terminated { termination });
        true
    }

    /// Resolve the resume mode for this input.
    ///
    /// `start_fresh` always wins; a `Last` (`--continue`) request downgrades to
    /// fresh when there is no on-disk transcript, because `--continue` against
    /// an empty project dir makes the CLI exit immediately.
    async fn resolve_resume(&self, input: &Input) -> Option<ResumeSession> {
        // A fork's first Turn resumes a truncated copy of the parent's
        // transcript, not the parent's Session, and rides ahead of
        // `start_fresh` (a fork also sets it, as the version-skew guard
        // for a pod too old to know `fork`). Falls through to a fresh
        // Session when the cut fails (no transcript, or anchor missing).
        if let Some(fork) = &input.fork {
            if let Some(anchor) = &fork.source_message_uuid
                && let Some(new_session_id) = fork::write_forked_transcript(
                    &self.cfg.config.workspace_dir,
                    &self.cfg.config.claude_config_dir,
                    &fork.source_session_id,
                    anchor,
                )
                .await
            {
                return Some(ResumeSession::WithId(new_session_id));
            }
            return None;
        }
        if input.start_fresh {
            return None;
        }
        match &input.resume {
            Some(ResumeSession::WithId(id)) => Some(ResumeSession::WithId(id.clone())),
            Some(ResumeSession::Last) => {
                match claude_agent_sdk::has_resumable_transcript(
                    Some(&self.cfg.config.workspace_dir),
                    Some(&self.cfg.config.claude_config_dir),
                )
                .await
                {
                    Ok(false) => None,
                    Ok(true) => Some(ResumeSession::Last),
                    Err(error) => {
                        warn!(error = %error, "transcript probe failed; keeping --continue");
                        Some(ResumeSession::Last)
                    }
                }
            }
            None => None,
        }
    }
}

#[async_trait::async_trait]
impl AgentProcess for ClaudeProcess {
    async fn submit(&mut self, input: Input) -> Result<(), HarnessError> {
        // A live handle means an earlier input's execution is still running:
        // write into that Session instead of launching a second CLI. The write
        // proves nothing: during its last answer the CLI only holds the message.
        // `InputRead` follows when it takes it (see `user_message`).
        if let Some(handle) = self.handle.as_ref() {
            let session_id = self.session_id.clone().unwrap_or_default();
            handle
                .send_user_message(&user_message(&input, &session_id))
                .await
                .map_err(|error| {
                    HarnessError::new(
                        FailureStage::Input,
                        ErrorClass::ProcessExit,
                        SessionImpact::Intact,
                        format!("failed to inject input into the running Session: {error}"),
                    )
                })?;
            self.unread
                .insert(input.id.0, is_slash_command(&input.text));
            return Ok(());
        }

        self.trajectory = TurnTrajectory::new(
            self.cfg.trajectory.as_ref(),
            Arc::new(ClaudeSessionFormat),
            &self.cfg.config,
            &self.cfg.config.claude_config_dir,
            &input,
        );
        let fork_session = match self.trajectory.as_mut() {
            Some(trajectory) => trajectory.write_out(&input).await?,
            None => None,
        };
        session::ensure_explicit_resume_is_available(
            &self.cfg.config,
            &input.resume,
            input.start_fresh,
        )
        .await?;
        let resume = match fork_session {
            Some(id) => Some(ResumeSession::WithId(id)),
            None => self.resolve_resume(&input).await,
        };
        self.resuming = resume.is_some();

        let request = AgentRunRequest {
            content: Vec::new(),
            model: input.model.clone(),
            system_prompt: input.system_prompt.clone(),
            resume,
            agent_profile: self.cfg.agent_profile.clone(),
            agent_mode: input.mode.clone(),
            effort: input.effort.clone(),
            max_budget_usd: input.max_budget_usd,
            runtime_mode: input.runtime_mode,
        };
        let mut options = build_options(
            &self.cfg.config,
            &request,
            self.cancel_token.clone(),
            Arc::clone(&self.cfg.agent_state),
            input.env.clone(),
            self.cfg.events.clone(),
        );
        // A slash command's result has no model turn to predict a reply to.
        let suggests_prompt = input.prompt_suggestions && !is_slash_command(&input.text);
        options.prompt_suggestion_wait = suggests_prompt.then_some(PROMPT_SUGGESTION_WAIT);

        match query(&input.text, options).await {
            Ok(mut handle) => {
                self.slash_commands = std::mem::take(&mut handle.slash_commands)
                    .into_iter()
                    .map(|command| SlashCommand {
                        name: command.name,
                        description: command.description,
                        argument_hint: command.argument_hint,
                    })
                    .collect();
                self.input_id = Some(input.id);
                self.slash_command = is_slash_command(&input.text);
                self.suggests_prompt = suggests_prompt;
                self.handle = Some(handle);
                Ok(())
            }
            Err(error) => Err(classify::classify_startup_error(&error, self.resuming)),
        }
    }

    fn accepts_injection(&self) -> bool {
        true
    }

    fn awaits_prompt_suggestion(&self) -> bool {
        self.suggests_prompt
    }

    async fn cancel(&mut self) {
        if let Some(handle) = self.handle.as_ref() {
            // Graceful in-band turn stop first; the token cancel then guarantees
            // the process tree is torn down so the stream reaches its terminal.
            if let Err(error) = handle.interrupt().await {
                warn!(error = %error, "claude interrupt failed; forcing teardown");
            }
            handle.close();
        }
        self.cancel_token.cancel();
    }

    async fn next(&mut self) -> Option<ProcessEvent> {
        let event = self.next_event().await;
        if matches!(event, None | Some(ProcessEvent::Terminated { .. }))
            && let Some(trajectory) = &self.trajectory
        {
            trajectory.flush().await;
        }
        event
    }
}

impl ClaudeProcess {
    async fn next_event(&mut self) -> Option<ProcessEvent> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                return Some(event);
            }
            let handle = self.handle.as_mut()?;
            match handle.messages.recv().await {
                Some(Ok(msg)) => self.absorb(msg),
                Some(Err(_)) | None if self.terminate() => {}
                Some(Err(error)) => {
                    return Some(ProcessEvent::Terminated {
                        termination: ProcessTermination::Failed(classify::classify_stream_error(
                            &error,
                        )),
                    });
                }
                // EOF with no `Result`: the driver maps this to an unexpected exit.
                None => return None,
            }
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

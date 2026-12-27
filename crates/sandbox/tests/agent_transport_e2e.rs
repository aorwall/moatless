//! E2E test of the production agent path (`spawn_agent`) over a real CLI.
//!
//! Tests drive the coordinator with a no-op `BackendClient` and a real `claude`
//! or `codex`, asserting `Idle` with no error. Gated behind `CLAUDE_SDK_E2E=1` /
//! `CODEX_E2E=1` and `#[ignore]`; binaries resolve from `CLAUDE_CLI_PATH` /
//! `CODEX_CLI_PATH`.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests panic on failure and print diagnostics"
)]
#![expect(
    clippy::ignore_without_reason,
    reason = "the module doc gives the one reason every test is ignored"
)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use moatless_sandbox::agent::agent_state::AgentState;
use moatless_sandbox::agent::handle::{AgentHandle, spawn_agent};
use moatless_sandbox::agent::harness::{
    ClaudeConfig, ErrorClass, HarnessError, HarnessRuntime, Input, Outcome, Rejection,
    SessionImpact, Signal,
};
use moatless_sandbox::agent::types::{AgentStatus, ResumeSession, StopSource};
use moatless_sandbox::backend_client::BackendClient;
use moatless_sandbox::config::{AgentConfig, Config};
use moatless_sandbox::credentials::Dispatcher;
use moatless_sandbox::credentials::recovery::CredentialFailureDetector;
use moatless_sandbox::events::GrpcEventPublisher;

use sandbox_proto::{GetCredentialsResponse, PublishEventRequest};
use tempfile::TempDir;
use tokio::sync::RwLock;

#[path = "support/codex_hub.rs"]
mod codex_hub;

/// Cheapest model — keeps E2E cost low. `CLAUDE_TEST_MODEL` overrides it to
/// check an upgraded CLI against the model a deployment actually runs.
const DEFAULT_CLAUDE_TEST_MODEL: &str = "claude-haiku-4-5-20251001";

fn claude_test_model() -> String {
    std::env::var("CLAUDE_TEST_MODEL").unwrap_or_else(|_| DEFAULT_CLAUDE_TEST_MODEL.to_string())
}

/// A no-tool prompt.
///
/// `build_options` installs an interactive permission handler (not
/// `--dangerously-skip-permissions`), so a tool-using prompt would stall on a permission gate.
const TEST_PROMPT: &str = "What is 2+2? Reply with only the number.";

/// Codex model under test: the backend's default unless `CODEX_TEST_MODEL`
/// pins a cheaper one. The sandbox refuses a Codex turn without a model.
fn codex_test_model() -> String {
    std::env::var("CODEX_TEST_MODEL").unwrap_or_else(|_| {
        moatless_types::model::CodexModel::Gpt6Astra
            .id()
            .to_string()
    })
}

/// The proxy Codex routes through, read the way `Config::from_env` reads it.
///
/// `Some` puts the CLI on `OPENAI_API_KEY` against the proxy, like a pod;
/// `None` falls back to `api.openai.com` on `auth.json`'s ChatGPT tokens — a
/// path no deployment runs.
fn codex_base_url() -> Option<String> {
    std::env::var("OPENAI_BASE_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
}

/// The backend whose model gateway the CLIs route through, like a pod's:
/// `BACKEND_API_URL`, keyed by the task token in `MOATLESS_E2E_TOKEN_FILE`
/// (default `/run/moatless/.user_auth_token`). `None` falls back to the
/// `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` env path.
fn gateway() -> Option<(String, std::path::PathBuf)> {
    let backend = std::env::var("BACKEND_API_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())?;
    let token_file = std::env::var("MOATLESS_E2E_TOKEN_FILE")
        .unwrap_or_else(|_| "/run/moatless/.user_auth_token".to_string());
    let token_file = std::path::PathBuf::from(token_file);
    token_file.is_file().then_some((backend, token_file))
}

// ── Auth token from the host environment ────────────────────────────────────

/// Auth credentials forwarded to the agent subprocess.
///
/// The coordinator's input build calls `get_credentials` and overwrites the in-
/// pod credentials map, so preloading the `credentials` `RwLock` alone would be
/// clobbered; the token must come from here.
fn auth_credentials() -> HashMap<String, String> {
    let mut creds = HashMap::new();
    if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        creds.insert("CLAUDE_CODE_OAUTH_TOKEN".to_string(), token);
    }
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        creds.insert("ANTHROPIC_API_KEY".to_string(), key);
    }
    // The CI hub; Codex takes its base URL from `config.toml` instead.
    if let Ok(url) = std::env::var("ANTHROPIC_BASE_URL") {
        creds.insert("ANTHROPIC_BASE_URL".to_string(), url);
    }
    // Codex CLI auth: an API key is forwarded to the app-server child env;
    // CODEX_AUTH_JSON (ChatGPT-account tokens) is written to ~/.codex/auth.json.
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        creds.insert("OPENAI_API_KEY".to_string(), key);
    }
    if let Ok(json) = std::env::var("CODEX_AUTH_JSON") {
        creds.insert("CODEX_AUTH_JSON".to_string(), json);
    }
    creds
}

// ── No-op backend ───────────────────────────────────────────────────────────

/// Minimal `BackendClient` for driving the coordinator without a real backend.
///
/// `get_credentials` returns the host auth token; events are recorded as
/// `"<event_type>/<sub_type>"` strings, since polling can miss a short
/// Running window.
struct NoopBackend {
    credentials: HashMap<String, String>,
    events: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl BackendClient for NoopBackend {
    async fn publish_event(&self, req: PublishEventRequest) -> Result<(), tonic::Status> {
        self.events
            .lock()
            .expect("event log poisoned")
            .push(format!(
                "{}/{}",
                req.event_type().as_str_name(),
                req.sub_type
            ));
        Ok(())
    }

    async fn get_credentials(
        &self,
        _task_id: &str,
    ) -> Result<GetCredentialsResponse, tonic::Status> {
        Ok(GetCredentialsResponse {
            credentials: self.credentials.clone(),
            ..Default::default()
        })
    }
}

// ── Actor wiring ────────────────────────────────────────────────────────────

fn test_config(tmp: &TempDir, agent_profile: &str) -> Config {
    let home = tmp.path().join("home");
    Config {
        port: 0,
        grpc_port: 0,
        task_id: "agent-transport-e2e".to_string(),
        sandbox_id: "agent-transport-e2e".to_string(),
        // The Sandbox's fixed harness. `None` reaches `resolve_agent_harness` as
        // `""`, which it rejects — every session then fails to start with
        // `invalid_configuration` before any CLI is spawned.
        agent_profile: Some(agent_profile.to_string()),
        workspace_dir: tmp.path().join("workspace").display().to_string(),
        repo_dir: tmp.path().join("workspace").display().to_string(),
        data_dir: tmp.path().join("data").display().to_string(),
        runtime_dir: tmp.path().join("run").display().to_string(),
        upload_dir: tmp.path().join("uploads").display().to_string(),
        log_level: "info".to_string(),
        backend_grpc_url: "http://localhost:50051".to_string(),
        backend_api_url: gateway().map(|(backend, _)| backend),
        user_auth_token: None,
        bootstrap_token: None,
        grpc_key: None,
        agent_config: AgentConfig::default(),
        claude_cli_path: std::env::var("CLAUDE_CLI_PATH")
            .unwrap_or_else(|_| "/usr/local/bin/claude".to_string()),
        shared_browser_bin: None,
        codex_cli_path: std::env::var("CODEX_CLI_PATH")
            .unwrap_or_else(|_| "/usr/local/bin/codex".to_string()),
        frontend_url: None,
        default_model: None,
        command_default_timeout_secs: moatless_sandbox::config::DEFAULT_COMMAND_TIMEOUT_SECS,
        home_dir: home.display().to_string(),
        codex_home_dir: home.join(".codex").display().to_string(),
        pi_home_dir: home.join(".pi/agent").display().to_string(),
        zone_ca_file: None,
        // Deliberately OUTSIDE `home/.claude` to mirror the cluster, where
        // CLAUDE_CONFIG_DIR=/opt/moatless/.claude but HOME=/home/moatless. This
        // is what shows a lookup of the wrong directory: the SDK must resolve the transcript dir from CLAUDE_CONFIG_DIR, not $HOME.
        claude_config_dir: tmp.path().join("claude-config").display().to_string(),
        continues_last_session: true,
        git_clone_url: None,
        git_branch: None,
        git_provider: "github".to_string(),
        repos: Vec::new(),
        github_upstreams: Default::default(),
        repo_config_raw: None,
        setup_commands: vec![],
        plugins: vec![],
        removed_plugins: Vec::new(),
        language_servers: vec![],
        search_path: None,
        http: moatless_sandbox::config::SandboxHttpConfig::default(),
        clone_stall_secs: moatless_sandbox::config::DEFAULT_CLONE_STALL_SECS,
        permission_mode: claude_agent_sdk::PermissionMode::BypassPermissions,
        workspace_sync_enabled: false,
        workspace_restore_if_empty: false,
        headless: false,
        claude_disallowed_tools: None,
        turn_time_limit: None,
        repo_instructions_max_bytes:
            moatless_workspace_types::instructions::DEFAULT_INSTRUCTIONS_MAX_BYTES,
        credential_refresh_interval: std::time::Duration::from_mins(15),
        transcript_sync_interval: None,
        workspace_sync_interval: None,
        workspace_limit: None,
        kubectl_unauthenticated: false,
        shell: "/bin/bash".to_string(),
    }
}

/// Event log recorded by the no-op backend: `"<EVENT_TYPE>/<sub_type>"`.
type EventLog = Arc<std::sync::Mutex<Vec<String>>>;

/// Spawn the production agent lifecycle task wired with a no-op backend.
/// Returns the handle, the shared agent state, the published-event log, and the
/// `TempDir` (kept alive by the caller).
fn spawn_test_agent(agent_profile: &str) -> (AgentHandle, Arc<AgentState>, EventLog, TempDir) {
    let tmp = TempDir::new().expect("create tempdir");
    // The harness persists credential files under these dirs. `claude-config`
    // is the cold CLAUDE_CONFIG_DIR (outside HOME) — see `test_config`.
    for sub in [
        "workspace",
        "data",
        "uploads",
        "home/.claude",
        "home/.codex",
        "claude-config",
        "run",
    ] {
        std::fs::create_dir_all(tmp.path().join(sub)).expect("create test dir");
    }
    // In a pod `init` writes both of these; these tests drive `spawn_agent`
    // directly and never run init. Codex reads its base URL from `config.toml`
    // alone — it has no `ANTHROPIC_BASE_URL` equivalent — so without the file
    // the CLI ignores `OPENAI_BASE_URL` and sends every turn to api.openai.com.
    // Gateway mode copies the task token to `persisted_user_token_path`, where
    // Claude's `apiKeyHelper`, Codex's `auth.command` and Pi's key helper read it.
    let config_toml = if let Some((backend, token_file)) = gateway() {
        let token_path = tmp.path().join("run/.user_auth_token");
        std::fs::copy(&token_file, &token_path).expect("copy task token");
        let base_url = moatless_sandbox::init::codex_config::gateway_base_url(&backend);
        moatless_sandbox::init::codex_config::render_config_toml(Some(
            &moatless_sandbox::init::codex_config::ModelRoute {
                base_url: &base_url,
                token_file: &token_path,
            },
        ))
    } else {
        codex_hub::config_toml(codex_base_url().as_deref())
    };
    std::fs::write(tmp.path().join("home/.codex/config.toml"), config_toml)
        .expect("write Codex config.toml");
    if let Ok(auth_json) = std::env::var("CODEX_AUTH_JSON") {
        std::fs::write(tmp.path().join("home/.codex/auth.json"), auth_json)
            .expect("write Codex auth.json");
    }
    let (handle, agent_state, events) = spawn_test_agent_in(&tmp, agent_profile);
    (handle, agent_state, events, tmp)
}

/// Spawn a fresh actor against an EXISTING test dir — used by the restart-
/// resume test to simulate a pod restart (new actor, same on-disk transcripts).
fn spawn_test_agent_in(
    tmp: &TempDir,
    agent_profile: &str,
) -> (AgentHandle, Arc<AgentState>, EventLog) {
    use moatless_sandbox::agent::scheduled_job::{LateInjector, ScheduledJobRegistry};

    let event_log: EventLog = Arc::new(std::sync::Mutex::new(Vec::new()));

    let backend: Arc<dyn BackendClient> = Arc::new(NoopBackend {
        credentials: auth_credentials(),
        events: Arc::clone(&event_log),
    });

    let (outbox, _drainer) = moatless_sandbox::outbox::EventOutbox::spawn(
        Arc::clone(&backend),
        "test-task".to_string(),
        tokio_util::sync::CancellationToken::new(),
    );
    let events = GrpcEventPublisher::new(outbox);
    let config = Arc::new(test_config(tmp, agent_profile));

    // Mirrors the cluster: the `claude` child inherits CLAUDE_CONFIG_DIR from
    // the process env, not `options.env`. Set it here, different from
    // $HOME/.claude, deliberately: that's what catches a transcript lookup in
    // the wrong directory.
    #[expect(
        unsafe_code,
        reason = "the SDK and the CLI read CLAUDE_CONFIG_DIR from the process env"
    )]
    // SAFETY: sound only under `--test-threads=1`, which every documented run
    // of these `#[ignore]`d tests passes; a parallel run races another test's
    // env read. See `docs/deferred-changes.md`.
    unsafe {
        std::env::set_var("CLAUDE_CONFIG_DIR", &config.claude_config_dir);
    }
    let agent_state = Arc::new(AgentState::new());
    let credentials = Arc::new(RwLock::new(HashMap::new()));

    let late_injector = Arc::new(LateInjector::new());
    let scheduled_jobs = Arc::new(ScheduledJobRegistry::new(Arc::clone(&late_injector) as _));

    let credential_failures = CredentialFailureDetector::default();
    let credential_dispatcher = Arc::new(Dispatcher::new());
    let system_prompt_cache: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));

    let commands = Arc::new(moatless_sandbox::commands::CommandRegistry::new(
        std::time::Duration::from_mins(1),
        std::env::temp_dir().join("moat-cmd-it"),
        "task-1".to_string(),
    ));

    let handle = spawn_agent(
        Arc::clone(&config),
        Arc::clone(&agent_state),
        events,
        Arc::clone(&credentials),
        Arc::clone(&backend),
        Arc::clone(&scheduled_jobs),
        commands,
        credential_failures,
        Arc::clone(&credential_dispatcher),
        Arc::clone(&system_prompt_cache),
        moatless_sandbox::agent::heartbeat::Heartbeat::new(),
        moatless_sandbox::workspace_sync::WorkspaceSyncTracker::new(),
        moatless_sandbox::init::SetupGate::opened(),
    );
    late_injector.set(Box::new(handle.clone()));

    (handle, agent_state, event_log)
}

// ── Shared run body ─────────────────────────────────────────────────────────

/// Initialize tracing for test output (idempotent).
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("moatless_sandbox=debug".parse().unwrap())
                .add_directive("claude_agent_sdk=debug".parse().unwrap()),
        )
        .with_test_writer()
        .try_init();
}

/// Poll until the agent leaves `Running` (turn finished): `AgentHandle` has no
/// completion oneshot. The actor sets Idle (success) or `Idle+last_error`
/// (failure) after the SDK `Result` message.
async fn wait_until_not_running(agent_state: &AgentState, timeout: Duration, what: &str) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !matches!(agent_state.status().await, AgentStatus::Running) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{what}: agent did not finish within timeout"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn run_agent_roundtrip() {
    init_tracing();
    let (handle, agent_state, events, _tmp) = spawn_test_agent("claude-code");

    // `send` resolves on SessionInit (session started), not on completion.
    let ack = handle.send(
        TEST_PROMPT.to_string(),
        Some(claude_test_model()),
        None,  // agent_profile → claude-code
        None,  // agent_mode
        None,  // effort
        None,  // resume_session_id
        false, // start_fresh
        None,  // fork
        false, // switch_harness
        None,  // max_budget_usd
        None,  // runtime_mode
        false, // prompt_suggestions
        false, // background_compaction
    );
    let ack = tokio::time::timeout(Duration::from_secs(90), ack)
        .await
        .expect("timed out waiting for session start")
        .expect("session failed to start (ack sender dropped)")
        .session_id;
    assert!(!ack.is_empty(), "expected a non-empty session id");

    wait_until_not_running(&agent_state, Duration::from_mins(2), "roundtrip").await;

    let error = agent_state.last_error().await;
    assert!(error.is_none(), "agent finished with error: {error:?}");
    assert_eq!(agent_state.status().await, AgentStatus::Idle);

    // Regression guard: a first turn on a brand-new task must be a clean single
    // spawn — no `--continue` fallback failing and retrying fresh (which would
    // publish `session_context_lost` and wrap the prompt in context recovery).
    let published = events.lock().expect("event log poisoned").clone();
    assert!(
        !published.iter().any(|e| e.contains("session_context_lost")),
        "first turn must not report lost session context: {published:?}"
    );

    drop(handle.stop(StopSource::User).await);
}

/// Drives `spawn_agent` with `agent_profile = "codex"`, routing through the real
/// `codex app-server --stdio` subprocess.
///
/// Mirrors `run_agent_roundtrip` minus the Claude-specific
/// `session_context_lost` assertion.
async fn run_codex_roundtrip() {
    init_tracing();
    let (handle, agent_state, _events, _tmp) = spawn_test_agent("codex");

    let ack = handle.send(
        TEST_PROMPT.to_string(),
        Some(codex_test_model()),
        Some("codex".to_string()),
        None,  // agent_mode
        None,  // effort
        None,  // resume_session_id
        false, // start_fresh
        None,  // fork
        false, // switch_harness
        None,  // max_budget_usd
        None,  // runtime_mode
        false, // prompt_suggestions
        false, // background_compaction
    );
    let session_id = tokio::time::timeout(Duration::from_secs(90), ack)
        .await
        .expect("timed out waiting for Codex session start")
        .expect("Codex session failed to start (ack sender dropped)")
        .session_id;
    assert!(
        !session_id.is_empty(),
        "expected a non-empty Codex session id"
    );

    // Codex's first turn (cold auth + model warmup) can be slower than Claude.
    wait_until_not_running(&agent_state, Duration::from_mins(3), "codex roundtrip").await;

    let error = agent_state.last_error().await;
    assert!(
        error.is_none(),
        "Codex agent finished with error: {error:?}"
    );
    assert_eq!(agent_state.status().await, AgentStatus::Idle);

    drop(handle.stop(StopSource::User).await);
}

/// Restart-resume body: turn 1 runs on actor A, A is stopped (pod-restart
/// analogue), and turn 2 resumes via `resume_session_id` on a fresh actor B.
async fn run_agent_resume() {
    init_tracing();
    let (handle, agent_state, _events, tmp) = spawn_test_agent("claude-code");

    // ── Turn 1: fresh session on actor A ────────────────────────────────────
    let ack = handle.send(
        TEST_PROMPT.to_string(),
        Some(claude_test_model()),
        None,  // agent_profile → claude-code
        None,  // agent_mode
        None,  // effort
        None,  // resume_session_id → fresh
        false, // start_fresh
        None,  // fork
        false, // switch_harness
        None,  // max_budget_usd
        None,  // runtime_mode
        false, // prompt_suggestions
        false, // background_compaction
    );
    let session_id = tokio::time::timeout(Duration::from_secs(90), ack)
        .await
        .expect("turn 1: timed out waiting for session start")
        .expect("turn 1: session failed to start (ack sender dropped)")
        .session_id;
    assert!(!session_id.is_empty(), "expected a non-empty session id");

    wait_until_not_running(&agent_state, Duration::from_mins(2), "turn 1").await;
    let error = agent_state.last_error().await;
    assert!(error.is_none(), "turn 1 finished with error: {error:?}");

    // ── Simulated pod restart: stop actor A, spawn actor B on the same dirs ──
    drop(handle.stop(StopSource::User).await);
    let (handle, agent_state, _events2) = spawn_test_agent_in(&tmp, "claude-code");

    // ── Turn 2: resume the turn-1 session by id on actor B ───────────────────
    let ack = handle.send(
        "What is 3+3? Reply with only the number.".to_string(),
        Some(claude_test_model()),
        None,                     // agent_profile → claude-code
        None,                     // agent_mode
        None,                     // effort
        Some(session_id.clone()), // resume_session_id → resume turn 1
        false,                    // start_fresh
        None,                     // fork
        false,                    // switch_harness
        None,                     // max_budget_usd
        None,                     // runtime_mode
        false,                    // prompt_suggestions
        false,                    // background_compaction
    );
    let resumed_id = tokio::time::timeout(Duration::from_secs(90), ack)
        .await
        .expect("turn 2: timed out waiting for session start")
        .expect("turn 2: session failed to start (ack sender dropped)")
        .session_id;
    assert!(
        !resumed_id.is_empty(),
        "expected a non-empty resumed session id"
    );

    wait_until_not_running(&agent_state, Duration::from_mins(2), "turn 2").await;

    let error = agent_state.last_error().await;
    assert!(
        error.is_none(),
        "turn 2 (resume) finished with error: {error:?}"
    );
    assert_eq!(agent_state.status().await, AgentStatus::Idle);

    drop(handle.stop(StopSource::User).await);
}

// ── Tests ───────────────────────────────────────────────────────────────────

/// Subprocess transport (`-p` / NDJSON). Gated on `CLAUDE_SDK_E2E=1`.
#[tokio::test]
#[ignore]
async fn test_spawn_agent_subprocess() {
    if std::env::var("CLAUDE_SDK_E2E").as_deref() != Ok("1") {
        eprintln!("Skipping subprocess E2E test (set CLAUDE_SDK_E2E=1 to run)");
        return;
    }
    run_agent_roundtrip().await;
}

/// Turn 1 on actor A; A is stopped (pod-restart analogue); turn 2 on a fresh
/// actor B resumes by `session_id`. Gated on `CLAUDE_SDK_E2E=1`.
#[tokio::test]
#[ignore]
async fn test_resume_agent_subprocess() {
    if std::env::var("CLAUDE_SDK_E2E").as_deref() != Ok("1") {
        eprintln!("Skipping resume E2E test (set CLAUDE_SDK_E2E=1 to run)");
        return;
    }
    run_agent_resume().await;
}

/// A restore with no session on disk, then a real `--resume`, must classify as
/// `(UnavailableSession, Lost)`, not start a fresh session.
///
/// The classification itself is unit-tested in `claude::classify`; this drives
/// the real binary so the spawn→classify join is exercised end to end.
async fn run_missing_session_resume_is_lost() {
    let tmp = TempDir::new().expect("create tempdir");
    for sub in [
        "workspace",
        "data",
        "uploads",
        "home/.claude",
        "claude-config",
    ] {
        tokio::fs::create_dir_all(tmp.path().join(sub))
            .await
            .expect("create dir");
    }
    let config = test_config(&tmp, "claude-code");

    // The absent restore target: the fresh, isolated CLAUDE_CONFIG_DIR holds no
    // sessions, so `projects/` (where the CLI writes and looks up transcripts,
    // per `transcript_sync::transcript_dir`) does not exist and the resumed
    // session id cannot resolve to any transcript.
    let projects_dir = std::path::Path::new(&config.claude_config_dir).join("projects");
    assert!(
        !tokio::fs::try_exists(&projects_dir)
            .await
            .expect("inspect isolated Claude project directory"),
        "the isolated session store must contain no transcript to resume"
    );

    let mut harness = HarnessRuntime::claude(ClaudeConfig {
        config: Arc::new(config),
        agent_state: Arc::new(AgentState::new()),
        agent_profile: Some("claude-code".to_string()),
        events: None,
        trajectory: None,
    });

    // A syntactically valid session id with no transcript under the isolated
    // store above — so the resume target is provably absent.
    harness
        .submit(Input {
            resume: Some(ResumeSession::WithId(
                "00000000-0000-0000-0000-000000000000".to_string(),
            )),
            ..Input::text("resume-missing", "Continue the prior conversation.")
        })
        .await
        .expect("submit to open harness");

    // The startup failure surfaces as a classified error, whether the harness
    // rejects the input pre-start or the opened execution fails.
    let err = tokio::time::timeout(Duration::from_secs(90), async {
        while let Some(signal) = harness.next_signal().await {
            match signal {
                Signal::InputRejected {
                    reason: Rejection::Failed(err),
                    ..
                }
                | Signal::ExecutionFinished {
                    outcome: Outcome::Failed(err),
                } => return err,
                other => eprintln!("resume-missing: intermediate signal {other:?}"),
            }
        }
        panic!("harness closed without a classified failure for the absent resume");
    })
    .await
    .expect("resume-missing classification timed out");

    let HarnessError {
        class,
        session_impact,
        diagnostic,
        ..
    } = err;
    assert_eq!(
        session_impact,
        SessionImpact::Lost,
        "resuming an absent transcript must classify the Session as Lost (got {diagnostic})"
    );
    assert_eq!(
        class,
        ErrorClass::UnavailableSession,
        "an absent resume target is an unavailable Session (got {diagnostic})"
    );
}

/// Missing-restore → `Lost` through the production harness. The harness rejects
/// the absent restored transcript before spawning the CLI, so this regression
/// is deterministic and needs neither credentials nor an installed executable.
#[tokio::test]
async fn test_missing_session_resume_classifies_lost() {
    run_missing_session_resume_is_lost().await;
}

/// Codex CLI transport (`codex app-server --stdio` subprocess). Gated on
/// `CODEX_E2E=1`. Needs the `codex` CLI on PATH (baked into the sandbox base
/// image) and [`gateway`], `OPENAI_API_KEY` or `CODEX_AUTH_JSON`.
#[tokio::test]
#[ignore]
async fn test_spawn_agent_codex() {
    if std::env::var("CODEX_E2E").as_deref() != Ok("1") {
        eprintln!("Skipping Codex E2E test (set CODEX_E2E=1 to run)");
        return;
    }
    run_codex_roundtrip().await;
}

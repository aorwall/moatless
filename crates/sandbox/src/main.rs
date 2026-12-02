/// Where the Claude CLI writes its debug logs, under the temp dir, to work
/// around an SDK lazy-init race; child CLI processes inherit it.
///
/// Kubernetes never runs the image entrypoint (the pod `command` in
/// `sandbox-k8s/src/pod_builder/containers.rs` replaces it), so the binary
/// sets it itself.
const CLAUDE_CODE_DEBUG_LOGS_FILE: &str = "claude-debug.log";

/// jemalloc rather than glibc malloc: under glibc every workspace snapshot left
/// freed pack buffers in per-thread arenas, so RSS grew with each one and was
/// never returned until the container ran out of memory.
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    if let Some(code) = moatless_sandbox::reaper::supervise_if_pid1() {
        std::process::exit(code);
    }
    // Set before the Tokio runtime exists: `set_var` is only sound while the
    // process is single-threaded, and every consumer is a CLI child process
    // spawned much later, so the pre-runtime prologue is the one safe place.
    #[expect(
        unsafe_code,
        reason = "std::env::set_var is unsafe; sound here because the process is still single-threaded"
    )]
    // SAFETY: no runtime, no worker threads, and no other thread of any kind has
    // been created yet, so nothing can concurrently read the environment.
    unsafe {
        std::env::set_var(
            "CLAUDE_CODE_DEBUG_LOGS_DIR",
            std::env::temp_dir().join(CLAUDE_CODE_DEBUG_LOGS_FILE),
        );
        // Exported here rather than onto one child's env map so that every
        // spawn inherits the cap — the agent CLI, a `moat cmd` build, a
        // terminal — since any of them can be the process that hits it.
        for (key, value) in
            moatless_sandbox::limits::memory_env_exports(std::env::var_os("NODE_OPTIONS").is_some())
        {
            std::env::set_var(key, value);
        }
        // `gh` passes git `!"$GH_PATH" auth git-credential` as its only helper.
        // Unset, that is `gh` itself, which holds a placeholder token, so
        // `gh pr checkout` fails `Invalid username or token`; the helper script
        // answers it from the broker. K8s skips the entrypoint that set it.
        let helper = moatless_sandbox::credentials::broker::BROKER_HELPER_PATH;
        if std::env::var_os("GH_PATH").is_none() && std::path::Path::new(helper).exists() {
            std::env::set_var("GH_PATH", helper);
        }
    }

    // Read here rather than through `Config::from_env()`: that call panics if
    // `BACKEND_GRPC_URL` is unset, and a one-shot mode carries no such thing.
    let log_level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    moatless_sandbox::app::initialize_logging(&log_level);
    // Rescue pods omit BACKEND_GRPC_URL; select this path before app::run
    // loads Config::from_env(), which requires the backend connection.
    let mode = std::env::var("SANDBOX_ONESHOT")
        .ok()
        .filter(|mode| !mode.is_empty());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        match mode.as_deref() {
            None => moatless_sandbox::app::run().await,
            Some("sync") => {
                let config = moatless_sandbox::config::RescueConfig::from_env()?;
                moatless_sandbox::workspace_sync::rescue(config).await
            }
            Some(other) => Err(format!("unknown SANDBOX_ONESHOT mode: {other}").into()),
        }
    });
    if let Err(error) = &result
        && let Some(error) = error.downcast_ref::<moatless_sandbox::init::InitError>()
    {
        std::process::exit(match error {
            moatless_sandbox::init::InitError::Permanent(_) => 78,
            moatless_sandbox::init::InitError::Transient(_) => 1,
            // sysexits `EX_NOPERM`; `pod_watcher::event::TOKENS_EXPIRED_EXIT_CODE`.
            moatless_sandbox::init::InitError::TokensExpired(_) => 77,
        });
    }
    result
}

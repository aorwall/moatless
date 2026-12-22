//! Launch and end the shared Chromium.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tracing::warn;

use super::lifecycle::BrowserError;

const START_TIMEOUT: Duration = Duration::from_secs(8);
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// What Playwright passes when it launches this browser itself, so a page
/// behaves the same in the shared one. The window size is Playwright's default
/// viewport.
const ARGS: &[&str] = &[
    "--headless",
    "--no-sandbox",
    "--disable-dev-shm-usage",
    "--window-size=1280,720",
    "--hide-scrollbars",
    "--mute-audio",
    "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
    "--force-color-profile=srgb",
    "--password-store=basic",
    "--use-mock-keychain",
    "--enable-unsafe-swiftshader",
    "--allow-pre-commit-input",
    "--no-first-run",
    "--no-default-browser-check",
    "--no-service-autorun",
    "--metrics-recording-only",
    "--disable-field-trial-config",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-back-forward-cache",
    "--disable-breakpad",
    "--disable-client-side-phishing-detection",
    "--disable-component-extensions-with-background-pages",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-extensions",
    "--disable-hang-monitor",
    "--disable-ipc-flooding-protection",
    "--disable-popup-blocking",
    "--disable-prompt-on-repost",
    "--disable-search-engine-choice-screen",
    "--disable-sync",
    "--disable-features=AvoidUnnecessaryBeforeUnloadCheckSync,DestroyProfileOnBrowserClose,HttpsUpgrades,HttpsFirstBalancedModeAutoEnable,LensOverlay,MediaRouter,PaintHolding,ThirdPartyStoragePartitioning,Translate,AvoidCorsURLLoaderRestartOnRedirect,OptimizationHints",
    "--enable-features=CDPScreenshotNewSurface",
];

/// What the sandbox process authenticates to the backend with.
pub(super) const SANDBOX_TOKENS: [&str; 3] = [
    sandbox_proto::auth::SANDBOX_GRPC_KEY_ENV,
    "SANDBOX_BOOTSTRAP_TOKEN",
    moatless_types::credential_key::USER_AUTH_TOKEN,
];

pub(super) struct BrowserProcess {
    child: Child,
    websocket_url: String,
    profile: ProfileDir,
}

/// A profile that lives as long as its browser. Under the system's temporary
/// directory, so no page a person signs in to reaches the workspace snapshot.
struct ProfileDir(std::path::PathBuf);

impl ProfileDir {
    fn create() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        let path = std::env::temp_dir().join(format!("moatless-browser-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for ProfileDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            warn!(%error, path = %self.0.display(), "Could not remove a browser profile");
        }
    }
}

/// What a line of Chromium's stderr says about its debugging port, if anything.
pub(super) fn listening_url(line: &str, port: u16) -> Option<Result<String, BrowserError>> {
    let taken = || BrowserError::Start(format!("port {port} is taken"));
    if line.contains("Cannot start http server for devtools") {
        return Some(Err(taken()));
    }
    let url = line.strip_prefix("DevTools listening on ")?.trim();
    // Chromium falls back to `[::1]` when 127.0.0.1's port is taken, and the
    // CLI would then join the browser of whoever holds it.
    let ours = url.starts_with(&format!("ws://127.0.0.1:{port}/"));
    Some(ours.then(|| url.to_string()).ok_or_else(taken))
}

/// The browser without the sandbox's own tokens or the Task's fetched
/// credentials (`child_env`), because nothing in it calls git or an API. It
/// runs as the sandbox's user, so this is tidiness rather than a boundary.
pub(super) fn command(executable: &Path, port: u16, profile: &Path, task_id: &str) -> Command {
    let mut command = Command::new(executable);
    command
        .args(ARGS)
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank")
        .env("TASK_ID", task_id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for token in SANDBOX_TOKENS {
        command.env_remove(token);
    }
    command
}

impl BrowserProcess {
    /// Start `executable` listening for its debugging protocol on loopback
    /// `port`.
    pub(super) async fn launch(
        executable: &Path,
        port: u16,
        task_id: &str,
    ) -> Result<Self, BrowserError> {
        let start = |error: std::io::Error| BrowserError::Start(error.to_string());
        let profile = ProfileDir::create().map_err(start)?;
        let mut child = command(executable, port, &profile.0, task_id)
            .spawn()
            .map_err(start)?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| BrowserError::Start("it has no stderr".to_string()))?;
        let mut lines = BufReader::new(stderr).lines();
        let listening = async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(answer) = listening_url(&line, port) {
                    return answer;
                }
            }
            Err(BrowserError::Start("it exited".to_string()))
        };
        let websocket_url = tokio::time::timeout(START_TIMEOUT, listening)
            .await
            .map_err(|_| BrowserError::Start("it timed out".to_string()))??;
        // Chromium blocks on a full stderr pipe, so read it for as long as it runs.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Ok(Self {
            child,
            websocket_url,
            profile,
        })
    }

    pub(super) fn websocket_url(&self) -> &str {
        &self.websocket_url
    }

    /// End the browser and wait for it, so its port is free for the next one.
    pub(super) async fn stop(&mut self) {
        // A clean end first: SIGKILL orphans the renderers for a moment, and
        // they still write to the profile being removed.
        if let Some(pid) = self.child.id().and_then(|pid| i32::try_from(pid).ok()) {
            let pid = nix::unistd::Pid::from_raw(pid);
            let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        }
        if tokio::time::timeout(STOP_TIMEOUT, self.child.wait())
            .await
            .is_err()
        {
            warn!(profile = %self.profile.0.display(), "Shared browser ignored SIGTERM");
            let _ = self.child.kill().await;
        }
    }
}

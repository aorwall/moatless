//! A Task's running Scripts as the dev servers T3's Servers panel lists, and
//! stopping one from there.
//!
//! Only a Script declaring a `port` is a server here: the Sandbox is not
//! scanned for listeners, so every server listed is one this module can stop,
//! by ending the Script's session. A row's `pid` is that session's process.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::dao::ConversationDao;
use crate::scripts::{self, ScriptsError, ScriptsState};
use crate::subscription::{StreamResult, StreamSink};
use crate::terminal::{TerminalError, TerminalHub};
use moatless_types::access_control::ScopeContext;
use moatless_workspace_types::schemas::workspace::ScriptConfig;
use sandbox_proto::client::SandboxConnector;
use sandbox_proto::terminal_attach_stream_event::Event as ProtoEvent;
use sandbox_proto::{TerminalAttachRequest, TerminalSessionStatus};

/// How often a subscription re-reads which Scripts are running.
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The contract's `subscribeDiscoveredLocalServers` input, of the fields read.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscoverInput {
    /// Fork: the one Thread to list. Absent, nothing is listed: a Moatless
    /// environment has no single machine whose servers it could name.
    pub(crate) thread_id: Option<String>,
}

/// The contract's `PreviewStopLocalServerInput`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StopInput {
    pid: u32,
    port: u16,
    /// Fork: the Thread whose Script serves `port`; ports repeat across Tasks.
    thread_id: Option<String>,
}

/// Why `preview.stopLocalServer` did not stop anything.
#[derive(Debug)]
pub(crate) enum StopError {
    /// No running Script of a Thread the viewer reads serves this port under
    /// this pid, which is also the answer for a Thread they cannot read.
    NotFound,
    /// The request named no Thread.
    Unsupported,
    /// The session could not be ended.
    Terminal(TerminalError),
}

/// The `DiscoveredLocalServerList` with no servers in it.
pub(crate) fn empty_list() -> Value {
    list(Vec::new())
}

fn list(servers: Vec<Value>) -> Value {
    json!({
        "servers": servers,
        "scannedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })
}

/// Push the Task's running Script servers whenever the set changes.
///
/// `urls` caches each Script's published address for the life of the
/// subscription, so a poll publishes a port once rather than every tick.
pub(crate) async fn watch(
    sink: StreamSink,
    state: ScriptsState,
    sandboxes: Arc<dyn SandboxConnector>,
    viewer: ScopeContext,
    task_id: String,
) -> StreamResult {
    let mut urls = HashMap::new();
    let mut last = None;
    loop {
        match discover(&state, sandboxes.as_ref(), &viewer, &task_id, &mut urls).await {
            Ok(servers) if last.as_ref() != Some(&servers) => {
                if !sink.send(list(servers.clone())).await {
                    return Ok(());
                }
                last = Some(servers);
            }
            Ok(_) => {}
            Err(error) => warn!(%error, task_id, "A task's script servers were not read"),
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// The Task's Scripts with a port whose session is running, as the contract's
/// `DiscoveredLocalServer`.
async fn discover(
    state: &ScriptsState,
    sandboxes: &dyn SandboxConnector,
    viewer: &ScopeContext,
    task_id: &str,
    urls: &mut HashMap<String, String>,
) -> Result<Vec<Value>, ScriptsError> {
    let resolved = match scripts::resolve(state, sandboxes, viewer, task_id).await {
        Ok(resolved) => resolved.scripts,
        Err(ScriptsError::NotFound) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut servers = Vec::new();
    for script in resolved {
        let script = script.config;
        let Some(port) = script.port else { continue };
        let terminal_id = scripts::terminal_id(&script.name);
        let Some(pid) = running_pid(sandboxes, task_id, &terminal_id).await else {
            continue;
        };
        let url = if let Some(url) = urls.get(&script.name) {
            url.clone()
        } else {
            let url = published_url(state, task_id, &script.name, port).await;
            urls.insert(script.name.clone(), url.clone());
            url
        };
        servers.push(json!({
            "host": "localhost",
            "port": port,
            "url": url,
            "processName": script.label.as_deref().unwrap_or(&script.name),
            "pid": pid,
            "terminal": { "threadId": task_id, "terminalId": terminal_id },
        }));
    }
    Ok(servers)
}

/// Where a browser reaches the Script's port: the address `scripts.run`
/// published, or the Sandbox's own loopback where nothing is published.
async fn published_url(state: &ScriptsState, task_id: &str, name: &str, port: u16) -> String {
    match state.ports.publish_port(task_id, name, port).await {
        Ok(Some(url)) => url,
        Ok(None) => format!("http://localhost:{port}/"),
        Err(error) => {
            debug!(%error, task_id, script = name, "A script server's port was not published");
            format!("http://localhost:{port}/")
        }
    }
}

/// The pid of the session `terminal_id` while it is running, read from the
/// first frame of an attach rather than the hub, which knows only the sessions
/// this replica saw start.
async fn running_pid(
    sandboxes: &dyn SandboxConnector,
    task_id: &str,
    terminal_id: &str,
) -> Option<u32> {
    let client = sandboxes.sandbox_client(task_id).await.ok()?;
    let request = TerminalAttachRequest {
        thread_id: task_id.to_string(),
        terminal_id: terminal_id.to_string(),
        ..Default::default()
    };
    let mut stream = client.terminal_attach(request).await.ok()?;
    match stream.next().await?.ok()?.event? {
        ProtoEvent::Snapshot(snapshot)
            if snapshot.status == TerminalSessionStatus::Running as i32 =>
        {
            snapshot.pid
        }
        _ => None,
    }
}

/// End the Script session serving `input.port` in `input.thread_id`, if it is
/// still the process `input.pid` the client listed.
///
/// The pid check keeps a stale row from stopping a later run of the Script.
pub(crate) async fn stop(
    state: &ScriptsState,
    conversations: &dyn ConversationDao,
    sandboxes: &dyn SandboxConnector,
    hub: &TerminalHub,
    viewer: &ScopeContext,
    input: &StopInput,
) -> Result<(), StopError> {
    let task_id = input.thread_id.as_deref().ok_or(StopError::Unsupported)?;
    let resolved = scripts::resolve(state, sandboxes, viewer, task_id)
        .await
        .map_err(|_| StopError::NotFound)?;
    let name = serving(
        resolved.scripts.iter().map(|script| &script.config),
        input.port,
    )
    .ok_or(StopError::NotFound)?
    .to_string();
    let running = running_pid(sandboxes, task_id, &scripts::terminal_id(&name)).await;
    if !still_listed(running, input.pid) {
        return Err(StopError::NotFound);
    }
    scripts::stop(conversations, sandboxes, hub, viewer, task_id, &name)
        .await
        .map_err(StopError::Terminal)
}

/// The name of the Script that declares `port`.
fn serving<'a>(scripts: impl IntoIterator<Item = &'a ScriptConfig>, port: u16) -> Option<&'a str> {
    scripts
        .into_iter()
        .find(|script| script.port == Some(port))
        .map(|script| script.name.as_str())
}

/// Whether the session still runs the process the client listed as `listed`.
fn still_listed(running: Option<u32>, listed: u32) -> bool {
    running == Some(listed)
}

/// The contract's `PreviewStopLocalServerError` for `reason`.
pub(crate) fn stop_error(reason: &str) -> Value {
    json!({ "_tag": "PreviewStopLocalServerError", "reason": reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(name: &str, port: Option<u16>) -> ScriptConfig {
        ScriptConfig {
            name: name.to_string(),
            command: "run".to_string(),
            port,
            ..ScriptConfig::default()
        }
    }

    #[test]
    fn the_script_declaring_the_port_serves_it() {
        let scripts = [script("test", None), script("web", Some(3000))];
        assert_eq!(serving(&scripts, 3000), Some("web"));
        assert_eq!(serving(&scripts, 4000), None);
    }

    #[test]
    fn a_stale_row_does_not_name_a_later_run() {
        assert!(still_listed(Some(42), 42));
        assert!(
            !still_listed(Some(43), 42),
            "the Script restarted since it was listed"
        );
        assert!(!still_listed(None, 42), "the Script is no longer running");
    }
}

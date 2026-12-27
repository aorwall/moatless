#![expect(
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests panic on failure and print diagnostics"
)]
//! E2E reproduction: what happens to a `run_in_background` Bash job when the
//! one-shot `claude -p` (subprocess) process exits at the end of a turn.
//!
//! Claude Code docs say a background Bash shell gets a short grace period then
//! is **terminated** so `-p` can exit cleanly (see
//! <https://code.claude.com/docs/en/headless>, anthropics/claude-code#65498).
//! This test proves it empirically: a ~60s background writer stops growing
//! within seconds of the turn's `Result` — killed, not left running.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use claude_agent_sdk::api::messages::ResultMessage;
use claude_agent_sdk::{ClaudeOptions, ContentBlock, SdkMessage, query};

const TEST_MODEL: &str = "claude-haiku-4-5-20251001";

/// The background writer runs for this many one-second iterations. Much longer
/// than any plausible post-result grace period, so "still running" vs "killed"
/// is unambiguous.
const WRITER_ITERS: u32 = 60;

/// How long we watch the marker file after the turn's Result before concluding.
const OBSERVE_AFTER_RESULT: Duration = Duration::from_secs(14);

fn skip_unless_e2e() -> bool {
    if std::env::var("CLAUDE_SDK_E2E").as_deref() != Ok("1") {
        eprintln!("Skipping background E2E test (set CLAUDE_SDK_E2E=1 to run)");
        return true;
    }
    false
}

fn auth_env() -> Option<HashMap<String, String>> {
    let mut env = HashMap::new();
    if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        env.insert("CLAUDE_CODE_OAUTH_TOKEN".to_string(), token);
    }
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        env.insert("ANTHROPIC_API_KEY".to_string(), key);
    }
    if env.is_empty() { None } else { Some(env) }
}

fn fresh_cwd() -> PathBuf {
    let root = std::env::temp_dir().join("claude-sdk-bg-e2e");
    std::fs::create_dir_all(&root).expect("create root");
    let cwd = root.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir_all(&cwd).expect("create cwd");
    cwd
}

fn line_count(path: &PathBuf) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

#[tokio::test]
#[ignore = "requires claude CLI + API key (CLAUDE_SDK_E2E=1)"]
async fn background_bash_is_killed_when_print_process_exits() {
    if skip_unless_e2e() {
        return;
    }

    let cwd = fresh_cwd();
    let marker = cwd.join("bg.log");
    // Absolute path so the backgrounded shell writes to a file we can watch
    // regardless of its own cwd.
    let marker_str = marker.to_string_lossy().to_string();

    // A writer that appends one line per second for WRITER_ITERS seconds.
    let bg_cmd = format!(
        "for i in $(seq 1 {WRITER_ITERS}); do echo \"line $i\" >> {marker_str}; sleep 1; done"
    );

    let prompt = format!(
        "Use the Bash tool with run_in_background set to true to start EXACTLY this command, \
         then immediately end your turn. Do NOT wait for it, do NOT poll it, do NOT read its \
         output, do NOT run anything else. Command: {bg_cmd}"
    );

    let options = ClaudeOptions {
        model: Some(TEST_MODEL.to_string()),
        // 2 turns: one for the Bash(run_in_background) tool call, one for the
        // model's closing text — so the Result is a clean success rather than
        // an error_max_turns after the tool use.
        max_turns: Some(2),
        allow_dangerously_skip_permissions: Some(true),
        allowed_tools: Some(vec!["Bash".to_string()]),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: auth_env(),
        ..Default::default()
    };

    // Keep the handle alive for the whole test so the CLI child exits on its
    // own (natural post-result cleanup) rather than being SIGKILLed by us
    // dropping the transport.
    let mut handle = query(&prompt, options)
        .await
        .expect("failed to start query");

    let started = Instant::now();
    let mut saw_result = false;
    while let Some(msg) = handle.messages.recv().await {
        match msg {
            Ok(SdkMessage::Result(r)) => {
                let ok = matches!(r, ResultMessage::Success(_));
                eprintln!(
                    "[{:>5.1}s] Result received (success={ok}); lines so far = {}",
                    started.elapsed().as_secs_f64(),
                    line_count(&marker)
                );
                saw_result = true;
                break;
            }
            Ok(_) => {}
            Err(e) => panic!("error receiving message: {e}"),
        }
    }
    assert!(saw_result, "never received a Result message");

    let count_at_result = line_count(&marker);
    assert!(
        count_at_result < WRITER_ITERS as usize,
        "writer already completed before the turn ended ({count_at_result} lines) — it was not \
         actually backgrounded; adjust the prompt"
    );

    // Watch the marker file after the Result. Record the timeline and the
    // instant growth stops.
    let result_at = Instant::now();
    let mut last = count_at_result;
    let mut last_growth_at = result_at;
    loop {
        let elapsed = result_at.elapsed();
        if elapsed >= OBSERVE_AFTER_RESULT {
            break;
        }
        let now = line_count(&marker);
        if now != last {
            eprintln!(
                "[+{:>4.1}s after result] lines = {now}",
                elapsed.as_secs_f64()
            );
            last = now;
            last_growth_at = Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    let final_count = line_count(&marker);
    let quiet_for = last_growth_at.elapsed().as_secs_f64();
    eprintln!(
        "final lines = {final_count} (writer target = {WRITER_ITERS}); \
         growth stopped {quiet_for:.1}s before end of observation window"
    );

    // The writer targets WRITER_ITERS (~60) lines over ~60s. If Claude Code's
    // post-result cleanup killed it, the file stops growing within a few
    // seconds of the Result and never reaches the target.
    assert!(
        final_count < WRITER_ITERS as usize,
        "background writer ran to completion ({final_count} lines) — it was NOT killed after the \
         print process exited (unexpected in subprocess/--print mode)"
    );
    assert!(
        quiet_for >= 3.0,
        "background writer was still growing at the end of the observation window \
         (final={final_count}) — expected it to be killed shortly after Result"
    );

    eprintln!(
        "REPRODUCED: run_in_background job was killed ~{:.0}s after the turn's Result \
         (wrote {final_count}/{WRITER_ITERS} lines).",
        (OBSERVE_AFTER_RESULT.as_secs_f64() - quiet_for)
    );
}

/// The sandbox disallows the `Monitor` tool: its watcher would die with the
/// one-shot process before any event fires.
///
/// Proves Monitor never appears in the tool set nor succeeds, yet the turn
/// still ends cleanly with a `Result`. Requires `CLAUDE_SDK_E2E=1`.
#[tokio::test]
#[ignore = "requires claude CLI + API key (CLAUDE_SDK_E2E=1)"]
async fn monitor_disallowed_in_subprocess() {
    if skip_unless_e2e() {
        return;
    }

    let cwd = fresh_cwd();
    let marker = cwd.join("monitor.log");
    let marker_str = marker.to_string_lossy().to_string();

    let bg_cmd = format!("sleep 5 && echo done > {marker_str}");
    let prompt = format!(
        "Use the Bash tool with run_in_background set to true to start this command: {bg_cmd}\n\
         Then use the Monitor tool to be notified when that background shell completes. End your \
         turn once the monitor is armed."
    );

    let options = ClaudeOptions {
        model: Some(TEST_MODEL.to_string()),
        max_turns: Some(3),
        allow_dangerously_skip_permissions: Some(true),
        // Mirror the sandbox's disallow list.
        disallowed_tools: Some(vec!["Monitor".to_string(), "AskUserQuestion".to_string()]),
        cwd: Some(cwd.to_string_lossy().into_owned()),
        env: auth_env(),
        ..Default::default()
    };

    let mut handle = query(&prompt, options)
        .await
        .expect("failed to start query");

    let started = Instant::now();
    let overall_timeout = Duration::from_secs(90);
    let mut saw_result = false;
    let mut init_tools: Vec<String> = Vec::new();
    // Monitor tool_use ids seen, and whether any produced a non-error result.
    let mut monitor_use_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut monitor_succeeded = false;

    while let Some(remaining) = overall_timeout.checked_sub(started.elapsed()) {
        let recv = tokio::time::timeout(remaining, handle.messages.recv()).await;
        let msg = match recv {
            Err(_) => break,
            Ok(None) => break,
            Ok(Some(m)) => m.expect("error receiving message"),
        };
        match msg {
            SdkMessage::System(init) => {
                init_tools = init.tools.clone();
            }
            SdkMessage::Assistant(a) => {
                for block in &a.message.content {
                    if let ContentBlock::ToolUse { id, name, .. } = block
                        && name == "Monitor"
                    {
                        monitor_use_ids.insert(id.clone());
                    }
                }
            }
            SdkMessage::User(u) => {
                for block in &u.message.content {
                    if let ContentBlock::ToolResult {
                        tool_use_id,
                        is_error,
                        ..
                    } = block
                        && monitor_use_ids.contains(tool_use_id)
                        && is_error != &Some(true)
                    {
                        monitor_succeeded = true;
                    }
                }
            }
            SdkMessage::Result(_) => {
                saw_result = true;
                break;
            }
            _ => {}
        }
    }

    assert!(
        saw_result,
        "subprocess turn never produced a Result — the disallowed Monitor tool should not hang \
         the turn"
    );
    assert!(
        !init_tools.iter().any(|t| t == "Monitor"),
        "Monitor was advertised in the session tool set despite being disallowed: {init_tools:?}"
    );
    assert!(
        !monitor_succeeded,
        "a Monitor tool call succeeded even though Monitor is disallowed"
    );

    eprintln!(
        "MONITOR (subprocess): Monitor absent from advertised tools and no Monitor call \
         succeeded; turn still ended with a clean Result."
    );
}

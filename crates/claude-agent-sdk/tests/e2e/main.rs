#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "tests panic on failure and print diagnostics"
)]
#![expect(
    clippy::ignore_without_reason,
    reason = "the module doc gives the one reason every test is ignored"
)]
//! End-to-end tests against the real `claude` CLI, one module per capability.
//!
//! Every test here spawns the CLI and makes real API calls, so each is
//! `#[ignore]`d and gated on `CLAUDE_SDK_E2E=1`.
//! `crates/claude-agent-sdk/AGENTS.md` holds the run commands and what they
//! require.

/// Skip the test unless `CLAUDE_SDK_E2E=1` is set.
macro_rules! skip_unless_e2e {
    () => {
        if std::env::var("CLAUDE_SDK_E2E").as_deref() != Ok("1") {
            eprintln!("Skipping E2E test (set CLAUDE_SDK_E2E=1 to run)");
            return;
        }
    };
}

mod diagnostics;
mod harness;
mod permissions;
mod query;
mod sessions;
mod streaming;
mod subagents;

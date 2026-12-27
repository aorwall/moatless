# claude-agent-sdk

## Building and testing

```bash
# Build, test and clippy: the root AGENTS.md lines cover this crate.

# E2E (requires the `claude` CLI and `ANTHROPIC_API_KEY` or
# `CLAUDE_CODE_OAUTH_TOKEN`, ~$0.01-0.05/test)
CLAUDE_SDK_E2E=1 cargo test -p claude-agent-sdk -- --ignored --nocapture

# Smoke: version assertion + roundtrip + per-turn --resume (~$0.005, ~30s)
CLAUDE_SDK_E2E=1 cargo test -p claude-agent-sdk --test smoke -- --ignored --nocapture
# Smoke in Docker against the pinned Claude CLI (catches version-pin drift)
./crates/claude-agent-sdk/scripts/test-docker.sh smoke
```

## Adding an E2E test (`tests/e2e/`)

`main.rs` holds the gating macro and the module list. Put a new test in the
child that owns its subject, and put anything two children need in `harness.rs`.

## Rules

- Deserialize `SdkMessage` with the custom `from_value()`, not `#[serde(tag)]`.
- Cancel through `tokio_util::sync::CancellationToken` inside `tokio::select!`.
- Use `thiserror` only. This is a library crate and takes no `anyhow`.

## Where the flags and the types come from

- The Claude Code CLI reference at https://code.claude.com/docs/en/cli-reference
  is authoritative for supported flags.
- The types mirror the TypeScript SDK at
  `node_modules/@anthropic-ai/claude-agent-sdk/sdk.d.ts`.

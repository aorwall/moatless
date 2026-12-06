//! Quota from a `CLIProxyAPI` hub, published on `subscribeServerConfig` as
//! `usageLimitSourcesUpdated`.
//!
//! No `CLIProxyAPI` release implements T3's own hub protocol
//! (`GET /v0/management/quota-scheduler/status`), so this backend reads the
//! hub's real `GET /v0/management/auth-files` and maps each account itself.
//!
//! Quota is the rate-limit headers the hub last saw for an account, so a
//! window appears only once it's served a request through the hub. Codex
//! accounts also carry their reset credits, read by [`reset_credits`].

mod reset_credits;
mod sources;

pub use sources::UsageLimitSources;

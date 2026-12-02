//! The routes a sandbox-issued `X-User-Token` never reaches, whatever its
//! driver's role. Every other route runs under the driver's own access
//! control, so an agent can do what its driver can, except gain access that
//! outlives the Task or take over a credential or an identity.

use axum::http::Method;

/// True iff a sandbox token may not call `method` on `path`, which carries no
/// query string.
pub(super) fn refused(method: &Method, path: &str) -> bool {
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["api", "v1", rest @ ..] => v1_refused(read, method, rest),
        // Session, client and WebSocket-ticket minting; `/ws` is UI-RPC under
        // the driver's whole identity.
        ["api", "auth", ..] | ["ws"] => true,
        _ => false,
    }
}

fn v1_refused(read: bool, method: &Method, rest: &[&str]) -> bool {
    match rest {
        ["auth", "me"] => *method != Method::GET,
        // Durable access: API keys, sessions, pairing, OAuth, passwords.
        ["auth", ..] => true,
        // Hostnames and connection states only; see `list_forgejo_connections`.
        ["settings", "forgejo", "instances"] => !read,
        // Credentials other sandboxes and services use.
        ["settings", ..]
        | ["workspaces", _, "credentials", ..]
        | ["admin", "users", _, "provider-tokens", ..] => true,
        // App credentials: adapter signing and OAuth secrets, GitHub App keys.
        ["admin", "settings", ..] => !read,
        // A new account, or an identity a login or an adapter resolves by:
        // a password, an email or a provider id.
        ["users"] => *method == Method::POST,
        ["users", _, "password"] => true,
        ["users", _] | ["admin", "users", _] => !read,
        ["users", .., "provider-ids"] | ["users", .., "provider-ids", _] => !read,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sandbox_token_never_reaches_a_credential_or_an_identity() {
        for (method, path) in [
            (Method::POST, "/api/v1/auth/api-keys"),
            (Method::GET, "/api/v1/auth/api-keys"),
            (Method::POST, "/api/v1/auth/token/session"),
            (Method::POST, "/api/v1/auth/pairing-codes"),
            (Method::POST, "/api/v1/auth/logout-all"),
            (Method::PUT, "/api/v1/auth/password"),
            (Method::PATCH, "/api/v1/auth/me"),
            (Method::PUT, "/api/v1/settings/github/pat"),
            (Method::POST, "/api/v1/settings/forgejo/instances"),
            (Method::PUT, "/api/v1/settings/forgejo/pat"),
            (Method::DELETE, "/api/v1/settings/forgejo/pat"),
            (Method::POST, "/api/v1/settings/codex/login"),
            (Method::GET, "/api/v1/workspaces/w1/credentials"),
            (Method::PUT, "/api/v1/workspaces/w1/credentials/k"),
            (
                Method::PUT,
                "/api/v1/admin/users/u1/provider-tokens/forgejo",
            ),
            (
                Method::PUT,
                "/api/v1/admin/settings/apps/slack/signingSecret",
            ),
            (Method::PUT, "/api/v1/admin/settings/github/apps/k1/key"),
            (Method::POST, "/api/v1/admin/settings/github/apps"),
            (Method::POST, "/api/v1/admin/settings/codex/config"),
            (Method::POST, "/api/v1/users"),
            (Method::PUT, "/api/v1/users/alice/password"),
            (Method::PATCH, "/api/v1/users/alice"),
            (Method::PATCH, "/api/v1/admin/users/u1"),
            (Method::PUT, "/api/v1/users/alice/provider-ids/slack"),
            (Method::DELETE, "/api/v1/users/by-id/u1/provider-ids/slack"),
            (Method::POST, "/api/v1/users/by-id/u1/provider-ids"),
            (Method::POST, "/api/auth/websocket-ticket"),
            (Method::GET, "/ws"),
        ] {
            assert!(refused(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn every_other_route_is_left_to_access_control() {
        for (method, path) in [
            (Method::GET, "/api/v1/auth/me"),
            (Method::POST, "/api/v1/tasks"),
            (Method::DELETE, "/api/v1/tasks/t1"),
            (Method::POST, "/api/v1/messages/m1/reply"),
            (Method::GET, "/api/sandbox/v1/tasks/t1/files/read"),
            (Method::POST, "/api/sandbox/v1/tasks/t1/resize"),
            (Method::GET, "/api/sandbox/v1/tasks/t1/resources"),
            (Method::POST, "/api/orchestration/scripts/t1/s1/run"),
            (Method::GET, "/api/v1/users"),
            (Method::GET, "/api/v1/users/alice/provider-ids"),
            (Method::POST, "/api/v1/users/alice/dm"),
            (Method::PUT, "/api/v1/secrets"),
            (Method::POST, "/api/v1/loops/l1/activate"),
            (Method::PATCH, "/api/v1/workspaces/w1"),
            (Method::DELETE, "/api/v1/workspaces/w1"),
            (Method::GET, "/api/v1/admin/settings/apps"),
            (Method::GET, "/api/v1/settings/forgejo/instances"),
            (Method::GET, "/api/v1/unlisted"),
        ] {
            assert!(!refused(&method, path), "{method} {path}");
        }
    }
}

use moatless_types::access_control::Clearance;
use moatless_types::ui_rpc::{UiRpcAuthIdentity, UserRole};

pub use moatless_identity::auth::jwt::{SessionClaims as UiRpcSessionClaims, WS_TICKET_TTL_SECS};

pub fn generate_ws_ticket_jwt(
    identity: &UiRpcAuthIdentity,
    secret: &str,
) -> Result<String, jsonwebtoken::errors::Error> {
    let sandbox_id = match &identity.clearance {
        Clearance::Sandbox(sandbox) => Some(sandbox.sandbox_id.as_str()),
        Clearance::Unnarrowed => None,
    };
    let signed = moatless_types::auth::AuthIdentity {
        user_id: identity.user_id,
        login: identity.login.clone(),
        role: match identity.role {
            UserRole::Admin => moatless_types::user::UserRole::Admin,
            UserRole::User => moatless_types::user::UserRole::User,
        },
        provider: identity.provider.clone(),
    };
    moatless_identity::auth::jwt::generate_ws_ticket_jwt(&signed, sandbox_id, secret)
}

#[cfg(test)]
pub use moatless_identity::auth::jwt::verify_ws_ticket_jwt;

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_core::clearance;

    /// The socket a Sandbox opens reads as that Sandbox, not as its driver.
    #[test]
    fn a_sandboxs_viewer_and_ticket_keep_its_clearance() {
        let mut identity = crate::tests::fixtures::viewer();
        identity.clearance = clearance::unread("sb-1");

        assert_eq!(
            crate::authentication::viewer_scope(&identity).clearance,
            identity.clearance
        );
        let ticket = generate_ws_ticket_jwt(&identity, "secret").unwrap();
        let claims = verify_ws_ticket_jwt(&ticket, "secret").unwrap();
        assert_eq!(claims.sandbox_id.as_deref(), Some("sb-1"));
    }
}

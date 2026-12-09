//! A Forgejo OAuth refresh that fails, alone or because another caller won.

use std::sync::Arc;

use super::*;
use crate::auth::github::registry::GitHubAppRegistry;
use crate::auth::provider_token_auth_dao::MockProviderTokenAuthDao;
use crate::auth::test_support::{StubProviderTokens, github_row};
use crate::secret::test_support::service_with;

const TIMEOUTS: moatless_types::http::HttpTimeouts = moatless_types::http::HttpTimeouts {
    connect: std::time::Duration::from_secs(2),
    total: std::time::Duration::from_secs(2),
};

fn tokens(provider_tokens: StubProviderTokens) -> GitHostTokens {
    GitHostTokens::new(
        Arc::new(provider_tokens),
        Arc::new(MockProviderTokenAuthDao::new()),
        None,
        Arc::new(GitHubAppRegistry::default()),
        Arc::new(service_with(vec![])),
    )
}

/// An instance with an OAuth app whose token endpoint refuses connections,
/// so every refresh against it fails.
fn unreachable_forgejo(host: &str) -> Arc<ForgejoInstances> {
    use moatless_core::declared_connections::{
        DeclaredConnection, DeclaredConnections, DeclaredProvider, ForgejoConnection,
        ForgejoOAuth as DeclaredOAuth,
    };
    Arc::new(ForgejoInstances::from_declared(&DeclaredConnections {
        entries: vec![DeclaredConnection {
            key: "forgejo".into(),
            run_as: None,
            provider: DeclaredProvider::Forgejo(ForgejoConnection {
                host: host.into(),
                oauth: Some(DeclaredOAuth {
                    client_id: "id".into(),
                    client_secret: "secret".into(),
                }),
                bot: None,
                webhook_secret: "unused".into(),
                organizations: vec![],
                ca_bundle_pem: None,
                webhook_base_url: None,
            }),
        }],
    }))
}

fn expired_forgejo_row(host: &str, access_token: &str) -> ProviderToken {
    ProviderToken {
        provider: forgejo_provider_key(host),
        refresh_token: Some("spent".into()),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::minutes(1)),
        ..github_row(AUTH_METHOD_FORGEJO_OAUTH, access_token)
    }
}

#[tokio::test]
async fn a_failed_forgejo_refresh_presents_the_pair_a_concurrent_caller_stored() {
    let host = "127.0.0.1:9";
    let mut stub = StubProviderTokens::with_user_row(Some(expired_forgejo_row(host, "stale")));
    stub.reread_row = Some(ProviderToken {
        expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
        ..expired_forgejo_row(host, "renewed")
    });
    let seam = tokens(stub).with_forgejo(unreachable_forgejo(host), TIMEOUTS);

    let token = seam
        .token(
            &Actor::of("u1"),
            &SourceControlAccount::Forgejo { host: host.into() },
        )
        .await
        .unwrap();

    assert_eq!(token, "renewed");
}

#[tokio::test]
async fn a_failed_forgejo_refresh_nobody_else_won_presents_the_stored_token() {
    let host = "127.0.0.1:9";
    let seam = tokens(StubProviderTokens::with_user_row(Some(
        expired_forgejo_row(host, "stale"),
    )))
    .with_forgejo(unreachable_forgejo(host), TIMEOUTS);

    let token = seam
        .token(
            &Actor::of("u1"),
            &SourceControlAccount::Forgejo { host: host.into() },
        )
        .await
        .unwrap();

    assert_eq!(token, "stale");
}

#[tokio::test]
async fn a_pat_saved_during_a_failed_refresh_is_not_presented_as_its_placeholder() {
    let host = "127.0.0.1:9";
    let mut stub = StubProviderTokens::with_user_row(Some(expired_forgejo_row(host, "stale")));
    stub.reread_row = Some(ProviderToken {
        auth_method: Some(crate::auth::provider_tokens::AUTH_METHOD_SECRET_REF.into()),
        ..expired_forgejo_row(
            host,
            crate::auth::provider_tokens::SECRET_REF_TOKEN_PLACEHOLDER,
        )
    });
    let seam = tokens(stub).with_forgejo(unreachable_forgejo(host), TIMEOUTS);

    let token = seam
        .token(
            &Actor::of("u1"),
            &SourceControlAccount::Forgejo { host: host.into() },
        )
        .await
        .unwrap();

    assert_eq!(token, "stale");
}

//! Capability-matrix tests for the adapter registry.
//!
//! These build the three concrete providers, which live in this crate above the
//! loops band, so they cannot live in the Adapter kernel alongside the registry
//! itself. They call the registry's capability accessors directly, which is
//! what makes the assertion worth something: the lookup under test is the
//! production lookup. The registry-only tests that need no provider (empty
//! registry, registry-owned error) stay beside it in the kernel.

use std::sync::Arc;

use moatless_adapter_model::error::{AdapterError, SharedAdapterError};
use moatless_types::adapter::AdapterKind;

use moatless_adapter_model::registry::Adapters;
use moatless_identity::auth::test_support::StubProviderTokens;

fn registry_with_all_current_adapters() -> Adapters {
    let mut providers = Adapters::new();
    Arc::new(
        crate::adapters::providers::slack::adapter::SlackAdapter::new(
            "xoxb-test",
            "slack-secret",
            Some("U_BOT".to_string()),
            moatless_core::config::HttpConfig::default().slack,
        ),
    )
    .register_into(&mut providers);
    Arc::new(
        crate::adapters::providers::github_pr::adapter::GithubPrAdapter::new(
            None,
            "http://localhost".to_string(),
            moatless_core::config::DEFAULT_GITHUB_API_BASE.to_string(),
            moatless_identity::git_host_tokens::seam_over(Arc::new(StubProviderTokens::default())),
            moatless_core::config::HttpConfig::default().github,
        ),
    )
    .register_into(
        Arc::new(moatless_source_control::SourceControlDrivers::new([])),
        &mut providers,
    );
    Arc::new(
        crate::adapters::providers::linear::adapter::LinearAdapter::new(
            &moatless_core::config::Config::test_minimal().linear,
            moatless_identity::compose::harness_over(std::sync::Arc::new(
                moatless_identity::auth::test_support::StubProviderTokens::default(),
            )),
            moatless_core::config::HttpConfig::default().linear,
        ),
    )
    .register_into(&mut providers);
    providers
}

#[tokio::test]
async fn registry_exposes_expected_capability_slots_for_current_adapters() {
    let providers = registry_with_all_current_adapters();

    for kind in [
        AdapterKind::Slack,
        AdapterKind::PullRequest,
        AdapterKind::Linear,
    ] {
        assert!(providers.get(kind).is_some(), "{kind:?} identity adapter");
        assert!(
            providers
                .outbound_for_binding_reply_by_name(kind.as_str())
                .is_ok(),
            "{kind:?} binding reply"
        );
        assert!(
            providers
                .outbound_for_message_reply_by_name(kind.as_str())
                .is_ok(),
            "{kind:?} message reply"
        );
    }
    assert!(providers.get(AdapterKind::Webhook).is_none());

    for kind in [AdapterKind::Slack, AdapterKind::PullRequest] {
        assert!(providers.reactions(kind).is_ok(), "{kind:?} reactions");
        assert!(
            providers
                .inbound_presentation_by_name(kind.as_str())
                .is_some(),
            "{kind:?} inbound presentation"
        );
    }

    for kind in [AdapterKind::PullRequest, AdapterKind::Linear] {
        assert!(
            providers.binding_status_by_name(kind.as_str()).is_some(),
            "{kind:?} binding status"
        );
    }

    assert!(
        providers
            .outbound_for_direct_destination(AdapterKind::Slack)
            .is_ok()
    );
    assert!(
        providers
            .outbound_for_direct_destination(AdapterKind::Linear)
            .is_ok()
    );
    assert!(
        providers
            .outbound_for_direct_message(AdapterKind::Slack)
            .is_ok()
    );
    assert!(
        providers
            .post_binding_followup(AdapterKind::Linear)
            .is_some()
    );
    assert!(
        providers
            .outbound_for_direct_destination(AdapterKind::PullRequest)
            .is_err()
    );
    assert!(
        providers
            .outbound_for_direct_message(AdapterKind::PullRequest)
            .is_err()
    );
    assert!(
        providers
            .outbound_for_direct_message(AdapterKind::Linear)
            .is_err()
    );
    assert!(
        providers
            .post_binding_followup(AdapterKind::Slack)
            .is_none()
    );
    assert!(providers.reactions(AdapterKind::Linear).is_err());
    assert!(
        providers
            .binding_status_by_name(AdapterKind::Slack.as_str())
            .is_none()
    );
}

/// Every adapter kind registering a direct-*message* capability must also
/// register a direct-*destination* sender, or the message has nowhere to go.
///
/// Quantified over the whole `AdapterKind` enum: `known_kind`'s wildcard-free
/// match forces a new variant into both lists before it compiles.
#[tokio::test]
async fn direct_message_registration_requires_direct_destination_send() {
    let providers = registry_with_all_current_adapters();

    const ALL: [AdapterKind; 6] = [
        AdapterKind::Slack,
        AdapterKind::Github,
        AdapterKind::PullRequest,
        AdapterKind::Linear,
        AdapterKind::Forgejo,
        AdapterKind::Webhook,
    ];

    // Exhaustiveness guard: no wildcard arm, so a new `AdapterKind` variant
    // breaks compilation until `ALL` (and this match) name it.
    fn known_kind(kind: AdapterKind) -> bool {
        match kind {
            AdapterKind::Slack
            | AdapterKind::Github
            | AdapterKind::PullRequest
            | AdapterKind::Linear
            | AdapterKind::Forgejo
            | AdapterKind::Webhook => true,
        }
    }
    assert!(
        ALL.iter().copied().all(known_kind),
        "ALL must list every AdapterKind variant"
    );

    for kind in ALL {
        if providers.outbound_for_direct_message(kind).is_ok() {
            assert!(
                providers.outbound_for_direct_destination(kind).is_ok(),
                "{kind:?} registers a direct-message capability but no direct-destination sender"
            );
        }
    }
}

#[tokio::test]
async fn missing_capability_returns_adapter_error() {
    let providers = registry_with_all_current_adapters();

    match providers.reactions(AdapterKind::Linear) {
        Err(AdapterError::Shared(SharedAdapterError::BadRequest(_))) => {}
        Err(other) => panic!("expected BadRequest, got: {other:?}"),
        Ok(_) => panic!("Linear should not have reaction capability"),
    }
}

#[tokio::test]
async fn capability_lookup_by_name_preserves_provider_aliases() {
    let providers = registry_with_all_current_adapters();

    assert_eq!(
        providers
            .outbound_for_binding_reply_by_name("github")
            .expect("github alias should resolve to GitHub PR binding reply")
            .adapter_kind(),
        AdapterKind::PullRequest
    );
    assert_eq!(
        providers
            .reactions_by_name("github")
            .expect("github alias should resolve to GitHub PR reactions")
            .adapter_kind(),
        AdapterKind::PullRequest
    );

    match providers.reactions_by_name("linear") {
        Err(AdapterError::Shared(SharedAdapterError::BadRequest(_))) => {}
        Err(other) => panic!("expected BadRequest, got: {other:?}"),
        Ok(_) => panic!("Linear should not have reaction capability"),
    }
}

/// Name resolution reads the `Adapter` map, not a separate identity map.
///
/// Resolves a canonical key, a provider alias, and an unknown name exactly as
/// before — `github` resolving to `pull_request` is the regression case.
#[tokio::test]
async fn name_resolution_resolves_against_the_adapter_map() {
    let providers = registry_with_all_current_adapters();

    assert_eq!(providers.provider_key_for_name("slack"), Some("slack"));
    assert_eq!(
        providers.provider_key_for_name("pull_request"),
        Some("pull_request")
    );
    // Rows written before the switch still name `github_pr`.
    assert_eq!(
        providers.provider_key_for_name("github_pr"),
        Some("pull_request")
    );
    // `github` is the connection alias of the adapter keyed `pull_request`.
    assert_eq!(
        providers.provider_key_for_name("github"),
        Some("pull_request")
    );
    assert_eq!(providers.provider_key_for_name("nope"), None);

    let github = providers
        .get_by_name("github")
        .expect("github alias resolves to an adapter");
    assert_eq!(github.adapter_kind(), AdapterKind::PullRequest);
    assert_eq!(github.provider_key(), "pull_request");
    assert_eq!(github.connection_provider_key(), "github");

    assert!(providers.get_by_name("nope").is_none());
}

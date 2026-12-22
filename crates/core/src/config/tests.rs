//! What the environment parses into: CSRF origins, `AuthProvider`, `parse_bool`,
//! validation, and the `Debug` redaction that keeps secrets out of logs.

use super::*;

// =========================================================================
// CSRF trusted origins
// =========================================================================

/// The WebSocket allow-list must not reach the CSRF check: it carries wildcard
/// preview origins, and a preview serves agent-authored code.
#[test]
fn the_websocket_allow_list_is_not_a_source_of_csrf_trust() {
    let origins = csrf_trusted_origins(|name| {
        (name == "T3_UI_RPC_ALLOWED_ORIGINS")
            .then(|| "https://*.preview.example,https://t3.example".to_string())
    });
    assert!(origins.is_empty());
}

#[test]
fn csrf_trust_is_read_from_its_own_variable() {
    let origins = csrf_trusted_origins(|name| {
        (name == "CSRF_TRUSTED_ORIGINS").then(|| "https://t3.example".to_string())
    });
    assert_eq!(
        origins,
        vec![AllowedOrigin::Exact("https://t3.example".into())]
    );
}

// =========================================================================
// AuthProvider parsing
// =========================================================================

#[test]
fn auth_provider_from_str_github_returns_error() {
    assert!("github".parse::<AuthProvider>().is_err());
}

#[test]
fn auth_provider_from_str_auth0() {
    assert_eq!(
        "auth0".parse::<AuthProvider>().unwrap(),
        AuthProvider::Auth0
    );
    assert_eq!(
        "Auth0".parse::<AuthProvider>().unwrap(),
        AuthProvider::Auth0
    );
}

#[test]
fn auth_provider_from_str_unknown_returns_error() {
    assert!("unknown".parse::<AuthProvider>().is_err());
    // A typo must fail closed rather than silently disabling auth.
    assert!("guthub".parse::<AuthProvider>().is_err());
}

#[test]
fn auth_provider_display() {
    assert_eq!(AuthProvider::GitHubApp.to_string(), "github_app");
    assert_eq!(AuthProvider::Auth0.to_string(), "auth0");
    assert_eq!(AuthProvider::Oidc.to_string(), "oidc");
}

// =========================================================================
// env_bool logic
// =========================================================================

#[test]
fn parse_bool_default_false_recognises_true_values() {
    assert!(parse_bool(Some("true"), false));
    assert!(parse_bool(Some("1"), false));
    assert!(!parse_bool(Some("false"), false));
    assert!(!parse_bool(Some("anything"), false));
    assert!(!parse_bool(None, false));
}

#[test]
fn parse_bool_default_true_recognises_false_values() {
    assert!(!parse_bool(Some("false"), true));
    assert!(!parse_bool(Some("0"), true));
    assert!(parse_bool(Some("anything"), true));
    assert!(parse_bool(None, true));
}

// =========================================================================
// Config validation
// =========================================================================

/// Helper to build a minimal valid Config for testing.
fn minimal_config() -> Config {
    let mut config = Config::test_minimal();
    config.sandbox.task_token_keys = Some("task-secret".into());
    config
}

#[test]
fn validate_missing_encryption_key_fails() {
    let mut config = minimal_config();
    config.secrets.encryption_key = None;
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("SECRETS_ENCRYPTION_KEY"));
}

#[test]
fn validate_encryption_key_present_passes() {
    let config = minimal_config();
    // minimal_config() already has encryption_key set
    assert!(config.validate().is_ok());
}

#[test]
fn auth_provider_defaults_to_local() {
    assert_eq!(AuthProvider::default(), AuthProvider::Local);
    assert!(minimal_config().validate().is_ok());
}

#[test]
fn auth_provider_parses_legacy_no_auth_spellings_as_local() {
    for raw in ["", "disabled", "none", "local", "LOCAL"] {
        assert_eq!(raw.parse::<AuthProvider>().unwrap(), AuthProvider::Local);
    }
}

#[test]
fn auth_provider_rejects_unknown_value() {
    assert!("guthub".parse::<AuthProvider>().is_err());
}

#[test]
fn opaque_browser_sessions_do_not_require_a_signing_secret() {
    let mut config = minimal_config();
    config.auth.session_jwt_secret = None;
    assert!(config.validate().is_ok());
}

#[test]
fn validate_local_accepts_task_token_secret_fallback() {
    let mut config = minimal_config();
    config.auth.session_jwt_secret = None;
    config.sandbox.task_token_keys = Some("fallback-secret".into());
    assert!(config.validate().is_ok());
}

#[test]
fn validate_local_requires_database_url() {
    let mut config = minimal_config();
    config.database.url = None;
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("DATABASE_URL"));
}

#[test]
fn validate_local_rejects_short_admin_password() {
    let mut config = minimal_config();
    config.auth.admin_password = Some("short".into());
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("ADMIN_PASSWORD"));
}

#[test]
fn validate_local_accepts_long_admin_password() {
    let mut config = minimal_config();
    config.auth.admin_password = Some("a-sufficiently-long-password".into());
    assert!(config.validate().is_ok());
}

/// Compose passes an unset `ADMIN_PASSWORD` as an empty string. Refusing it is
/// what keeps the generated password out of the container log there.
#[test]
fn validate_local_rejects_an_empty_admin_password() {
    let mut config = minimal_config();
    config.auth.admin_password = Some(String::new());
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("ADMIN_PASSWORD"));
}

#[test]
fn validate_rejects_a_published_session_jwt_secret() {
    let mut config = minimal_config();
    config.auth.session_jwt_secret = Some("your_random_32_character_secret_here".into());
    let err = config.validate().unwrap_err().to_string();
    assert!(err.contains("SESSION_JWT_SECRET"), "{err}");
    assert!(err.contains("openssl rand -hex 32"), "{err}");
}

#[test]
fn validate_rejects_a_short_session_jwt_secret() {
    let mut config = minimal_config();
    config.auth.session_jwt_secret = Some("a".repeat(MIN_SESSION_JWT_SECRET_LEN - 1));
    let err = config.validate().unwrap_err().to_string();
    assert!(err.contains("SESSION_JWT_SECRET"), "{err}");
    assert!(err.contains("openssl rand -hex 32"), "{err}");

    config.auth.session_jwt_secret = Some("a".repeat(MIN_SESSION_JWT_SECRET_LEN));
    assert!(config.validate().is_ok());
}

#[test]
fn a_blank_session_jwt_secret_reads_as_unset() {
    assert_eq!(non_blank(Some(String::new())), None);
    assert_eq!(non_blank(Some("  ".into())), None);
    assert_eq!(non_blank(None), None);
    assert_eq!(non_blank(Some("secret".into())), Some("secret".into()));
}

/// Give `config` the active admin a deployment without local sign-in needs.
fn declare_admin(config: &mut Config, identity: &str) {
    config.auth.declared_users = vec![moatless_types::user::DeclaredUser {
        identity: Some(identity.into()),
        role: Some(moatless_types::user::UserRole::Admin),
        ..Default::default()
    }];
}

fn login_app() -> moatless_types::auth::GitHubAppConfig {
    moatless_types::auth::GitHubAppConfig {
        key: "default".into(),
        app_id: 1,
        private_key: "pem".into(),
        client_id: Some("id".into()),
        client_secret: Some("super_secret_123".into()),
        default_installation_id: None,
    }
}

fn declare_login_app(config: &mut Config) {
    config.auth.declared_github_apps = vec![login_app()];
}

#[test]
fn validate_github_app_sign_in_without_a_login_app_fails() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::GitHubApp;
    config.auth.github_app_callback_url = Some("https://example.com/callback".into());
    declare_admin(&mut config, "github|1");
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("`default` App"), "{err}");
}

#[test]
fn validate_production_with_auth_provider_passes() {
    let mut config = minimal_config();
    config.auth.is_production = true;
    config.auth.provider = AuthProvider::GitHubApp;
    declare_login_app(&mut config);
    config.auth.github_app_callback_url = Some("https://example.com/callback".into());
    config.sandbox.task_token_keys = Some("task-secret".into());
    declare_admin(&mut config, "github|1");
    assert!(config.validate().is_ok());
}

#[test]
fn validate_refuses_more_previous_token_keys_than_a_sandbox_checks() {
    let mut config = minimal_config();
    let previous = |n: usize| (0..n).map(|i| format!("old-{i}")).collect();
    config.sandbox.task_token_keys = Some(TokenKeys::new("new", previous(3)));
    assert!(config.validate().is_ok());
    config.sandbox.task_token_keys = Some(TokenKeys::new("new", previous(4)));
    let err = config.validate().unwrap_err();
    assert!(
        err.to_string().contains("TASK_TOKEN_PREVIOUS_SECRETS"),
        "{err}"
    );
}

#[test]
fn validate_without_task_token_secret_fails_outside_production_too() {
    let mut config = minimal_config();
    config.sandbox.task_token_keys = None;
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("TASK_TOKEN_SECRET"));
}

#[test]
fn validate_github_app_missing_callback_url_fails() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::GitHubApp;
    declare_login_app(&mut config);
    config.auth.github_app_callback_url = None;
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("GITHUB_APP_CALLBACK_URL"));
}

#[test]
fn validate_github_app_complete_passes() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::GitHubApp;
    declare_login_app(&mut config);
    config.auth.github_app_callback_url = Some("https://example.com/callback".into());
    declare_admin(&mut config, "github|1");
    assert!(config.validate().is_ok());
}

#[test]
fn validate_auth0_missing_domain_fails() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::Auth0;
    config.auth.auth0_domain = None;
    config.auth.auth0_client_id = Some("id".into());
    config.auth.auth0_client_secret = Some("secret".into());
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("AUTH0_DOMAIN"));
}

#[test]
fn validate_auth0_complete_passes() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::Auth0;
    config.auth.auth0_domain = Some("test.auth0.com".into());
    config.auth.auth0_client_id = Some("id".into());
    config.auth.auth0_client_secret = Some("secret".into());
    declare_admin(&mut config, "auth0|1");
    assert!(config.validate().is_ok());
}

#[test]
fn validate_oidc_complete_passes() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::Oidc;
    config.auth.oidc = Some(OidcConfig {
        provider_id: "company".into(),
        name: "Company SSO".into(),
        issuer: "https://id.example.com/".into(),
        client_id: "vibe".into(),
        client_secret: "secret".into(),
        callback_url: "https://moatless.example.com/api/v1/auth/oidc/company/callback".into(),
        auto_provision: true,
        auto_link_verified_email: true,
        allowed_domains: vec!["example.com".into()],
    });
    declare_admin(&mut config, "company|1");
    assert!(config.validate().is_ok());
}

#[test]
fn validate_oidc_rejects_empty_issuer() {
    let mut config = minimal_config();
    config.auth.provider = AuthProvider::Oidc;
    config.auth.oidc = Some(OidcConfig {
        provider_id: "company".into(),
        name: "Company SSO".into(),
        issuer: String::new(),
        client_id: "vibe".into(),
        client_secret: "secret".into(),
        callback_url: "https://moatless.example.com/api/v1/auth/oidc/company/callback".into(),
        auto_provision: true,
        auto_link_verified_email: true,
        allowed_domains: Vec::new(),
    });
    assert!(config.validate().is_err());
}

#[test]
fn validate_empty_sandbox_namespace_fails() {
    let mut config = minimal_config();
    config.sandbox.namespace = String::new();
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("SANDBOX_NAMESPACE"));
}

fn valid_fargate_config() -> Config {
    let mut config = minimal_config();
    config.sandbox.compute_mode = KubernetesComputeMode::Fargate;
    config.sandbox.default_pvc_enabled = false;
    config.sandbox.default_s3_enabled = true;
    config.sandbox.run_as_non_root = true;
    config.sandbox.ephemeral_storage = Some("40Gi".into());
    config.sandbox.sandbox_resources_cpu_request = "4".into();
    config.sandbox.sandbox_resources_cpu_limit = "4".into();
    config.sandbox.sandbox_resources_memory_request = "16Gi".into();
    config.sandbox.sandbox_resources_memory_limit = "16Gi".into();
    config.sandbox.resources_cpu_request = "1000m".into();
    config.sandbox.resources_cpu_limit = "1000m".into();
    config.sandbox.resources_memory_request = "1536Mi".into();
    config.sandbox.resources_memory_limit = "1536Mi".into();
    config
}

#[test]
fn fargate_refuses_a_runtime_class() {
    let mut config = valid_fargate_config();
    config.sandbox.runtime_class_name = Some("gvisor".into());
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("K8S_SANDBOX_RUNTIME_CLASS"));
}

#[test]
fn fargate_refuses_a_user_namespace() {
    let mut config = valid_fargate_config();
    config.sandbox.user_namespace = true;
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("K8S_SANDBOX_USER_NAMESPACE"));
}

#[test]
fn validate_fargate_contract_passes() {
    assert!(valid_fargate_config().validate().is_ok());
}

#[test]
fn validate_fargate_rejects_default_pvc_storage() {
    let mut config = valid_fargate_config();
    config.sandbox.default_pvc_enabled = true;
    let error = config.validate().unwrap_err();
    assert!(error.to_string().contains("DEFAULT_PVC=false"));
}

#[test]
fn validate_fargate_rejects_disabled_s3_storage() {
    let mut config = valid_fargate_config();
    config.sandbox.default_s3_enabled = false;
    let error = config.validate().unwrap_err();
    assert!(error.to_string().contains("DEFAULT_S3=true"));
}

#[test]
fn validate_fargate_rejects_burstable_resources() {
    let mut config = valid_fargate_config();
    config.sandbox.sandbox_resources_cpu_request = "1".into();
    let error = config.validate().unwrap_err();
    assert!(error.to_string().contains("equal sandbox CPU"));
}

// =========================================================================
// AuthConfig Debug redaction
// =========================================================================

#[test]
fn validate_test_api_key_missing_prefix_fails() {
    let mut config = minimal_config();
    config.auth.test_api_key = Some("a".repeat(36));
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("TEST_API_KEY"));
    assert!(err.to_string().contains("mvk_"));
}

#[test]
fn validate_test_api_key_too_short_fails() {
    let mut config = minimal_config();
    config.auth.test_api_key = Some("mvk_short".into());
    let err = config.validate().unwrap_err();
    assert!(err.to_string().contains("TEST_API_KEY"));
    assert!(err.to_string().contains("36 characters"));
}

#[test]
fn validate_test_api_key_valid_passes() {
    let mut config = minimal_config();
    config.auth.test_api_key = Some(format!("mvk_{}", "a".repeat(32)));
    assert!(config.validate().is_ok());
}

#[test]
fn auth_config_debug_redacts_secrets() {
    let config = minimal_config();
    let mut auth = config.auth;
    auth.declared_github_apps = vec![login_app()];
    auth.auth0_client_secret = Some("another_secret".into());
    auth.test_api_key = Some(format!("mvk_{}", "x".repeat(32)));
    let debug = format!("{auth:?}");
    assert!(!debug.contains("super_secret_123"));
    assert!(!debug.contains("another_secret"));
    assert!(!debug.contains(&"x".repeat(32)));
    assert!(debug.contains("[REDACTED]"));
}

// =========================================================================
// SlackConfig Debug redaction
// =========================================================================

#[test]
fn slack_config_debug_redacts_secrets() {
    let slack = SlackConfig {
        bot_token: Some("xoxb-real-token".into()),
        signing_secret: Some("real-signing-secret".into()),
        bot_user_id: Some("U12345".into()),
    };
    let debug = format!("{slack:?}");
    assert!(!debug.contains("xoxb-real-token"));
    assert!(!debug.contains("real-signing-secret"));
    assert!(debug.contains("[REDACTED]"));
    assert!(debug.contains("U12345")); // bot_user_id should NOT be redacted
}

// =========================================================================
// DecisionConfig
// =========================================================================

fn decision(
    provider: Option<&str>,
    key: Option<&str>,
    base_url: Option<&str>,
    model: Option<&str>,
) -> Result<DecisionConfig, ConfigError> {
    let owned = |value: Option<&str>| value.map(str::to_string);
    DecisionConfig::parse(owned(provider), owned(key), owned(base_url), owned(model))
}

fn jev(config: DecisionConfig) -> JevConfig {
    match config.provider {
        Some(DecisionProviderConfig::Jev(jev)) => jev,
        None => panic!("expected the Jev provider, got none"),
    }
}

#[test]
fn an_unset_or_blank_decision_provider_disables_decisions_even_with_a_key() {
    for provider in [None, Some(""), Some("   ")] {
        let config = decision(provider, Some("key"), None, None).expect("parses");
        assert!(config.provider.is_none(), "{provider:?}");
    }
}

#[test]
fn jev_defaults_to_the_pinned_model_and_public_endpoint() {
    let jev = jev(decision(Some(" JEV "), Some("key"), Some(""), Some("")).expect("parses"));
    assert_eq!(jev.api_key, "key");
    assert_eq!(jev.model, DEFAULT_JEV_MODEL);
    assert_eq!(jev.base_url, "https://api.typesafe.ai");
}

#[test]
fn jev_model_and_base_url_are_overridable() {
    let jev = jev(decision(
        Some("jev"),
        Some("key"),
        Some("http://127.0.0.1:9/"),
        Some("jev-latest"),
    )
    .expect("parses"));
    assert_eq!(jev.model, "jev-latest");
    assert_eq!(jev.base_url, "http://127.0.0.1:9");
}

#[test]
fn jev_without_a_key_refuses_to_boot() {
    for key in [None, Some(" ")] {
        let err = decision(Some("jev"), key, None, None).expect_err("needs a key");
        assert!(err.to_string().contains("TYPESAFE_API_KEY"), "{err}");
    }
}

#[test]
fn an_unknown_decision_provider_refuses_to_boot() {
    let err = decision(Some("oracle"), Some("key"), None, None).expect_err("unknown");
    assert!(
        err.to_string().contains("DECISION_PROVIDER 'oracle'"),
        "{err}"
    );
}

#[test]
fn jev_config_debug_redacts_the_key() {
    let config = decision(Some("jev"), Some("tsk-real-key"), None, None).expect("parses");
    let debug = format!("{config:?}");
    assert!(!debug.contains("tsk-real-key"), "{debug}");
    assert!(debug.contains("[REDACTED]"));
    assert!(debug.contains(DEFAULT_JEV_MODEL));
}

#[test]
fn t3_gate_parser_accepts_enabled_values() {
    for value in ["1", "true", "TRUE", "yes", "on", " on "] {
        assert!(parse_enabled("T3_UI_RPC_ENABLED", value).unwrap());
    }
}

#[test]
fn t3_gate_parser_accepts_disabled_values() {
    for value in ["0", "false", "FALSE", "no", "off", "", "  "] {
        assert!(!parse_enabled("T3_UI_RPC_ENABLED", value).unwrap());
    }
}

#[test]
fn t3_gate_parser_rejects_invalid_values() {
    let error = parse_enabled("T3_UI_RPC_ENABLED", "sometimes").unwrap_err();

    assert!(matches!(
        error,
        ConfigError::Invalid(message) if message == "T3_UI_RPC_ENABLED must be true or false"
    ));
}

// =========================================================================
// Declared plugins
// =========================================================================

#[test]
fn declared_plugins_parse_from_the_helm_rendered_json() {
    let declared = parse_declared_plugins(Some(
        r#"[{"name":"general","gitUrl":"https://github.com/acme/plugins"}]"#.to_string(),
    ))
    .expect("valid JSON");
    assert_eq!(
        declared,
        vec![DeclaredPlugin {
            name: "general".to_string(),
            git_url: "https://github.com/acme/plugins".to_string(),
            provider: crate::config::plugin_provider_default(),
        }]
    );
}

#[test]
fn a_plugin_declaring_skills_fails_the_load_with_where_they_go() {
    for key in ["activation", "skills"] {
        let err = parse_declared_plugins(Some(format!(
            r#"[{{"name":"general","gitUrl":"https://github.com/acme/plugins","{key}":{{}}}}]"#
        )))
        .expect_err("skills are no longer declared on the plugin");
        assert!(
            err.to_string().contains("workspaceDefaults.skills"),
            "{key}: {err}"
        );
    }
}

#[test]
fn declared_plugins_unset_declare_none() {
    assert!(parse_declared_plugins(None).expect("unset").is_empty());
    assert!(
        parse_declared_plugins(Some("  ".to_string()))
            .expect("blank")
            .is_empty()
    );
}

#[test]
fn malformed_declared_plugins_fail_the_load() {
    assert!(parse_declared_plugins(Some(r#"[{"name":"x"}]"#.to_string())).is_err());
}

#[test]
fn declared_loops_parse_from_the_helm_rendered_json() {
    let declared = parse_declared_loops(Some(
        r#"[{"repo":"https://github.com/acme/ops","loop":"review","runAs":"soap-reviewer"}]"#
            .to_string(),
    ))
    .expect("valid JSON")
    .expect("set");
    assert_eq!(
        declared,
        vec![crate::config::DeclaredLoop {
            repo: "https://github.com/acme/ops".to_string(),
            loop_name: "review".to_string(),
            run_as: "soap-reviewer".to_string(),
        }]
    );
}

#[test]
fn declared_loops_unset_and_empty_both_declare_none() {
    assert!(parse_declared_loops(None).expect("unset").is_none());
    assert!(
        parse_declared_loops(Some(" ".to_string()))
            .expect("blank")
            .is_none()
    );
    assert_eq!(
        parse_declared_loops(Some("[]".to_string())).expect("empty"),
        Some(vec![])
    );
}

#[test]
fn malformed_or_unknown_declared_loop_fields_fail_the_load() {
    assert!(parse_declared_loops(Some("{".to_string())).is_err());
    assert!(
        parse_declared_loops(Some(
            r#"[{"repo":"r","loop":"l","runAs":"u","active":true}]"#.to_string()
        ))
        .is_err()
    );
}

#[test]
fn the_resource_ceiling_parses_from_the_helm_rendered_json() {
    let ceiling = parse_resource_ceiling(Some(
        r#"{"cpu":"8","memory":"32Gi","storage":"100Gi","docker":true}"#.to_string(),
    ))
    .expect("valid JSON")
    .expect("set");
    assert_eq!(
        ceiling.memory.map(|m| m.as_str().to_string()).as_deref(),
        Some("32Gi")
    );
    assert_eq!(ceiling.docker, Some(true));
    assert!(parse_resource_ceiling(None).expect("unset").is_none());
    assert!(
        parse_resource_ceiling(Some(" ".to_string()))
            .expect("blank")
            .is_none()
    );
}

#[test]
fn a_malformed_resource_ceiling_fails_the_load() {
    assert!(parse_resource_ceiling(Some(r#"{"memory":"lots"}"#.to_string())).is_err());
    assert!(parse_resource_ceiling(Some("[".to_string())).is_err());
}

#[test]
fn adapter_task_visibility_defaults_to_public_and_refuses_a_typo() {
    use moatless_types::task::Visibility;
    for (raw, expected) in [
        (None, Visibility::Public),
        (Some(""), Visibility::Public),
        (Some("public"), Visibility::Public),
        (Some("private"), Visibility::Private),
    ] {
        assert_eq!(parse_adapter_task_visibility(raw).unwrap(), expected);
    }
    assert!(parse_adapter_task_visibility(Some("Private!")).is_err());
}

// =========================================================================
// GitHub sender gate
// =========================================================================

#[test]
fn the_github_sender_gate_is_off_unless_set_to_linked() {
    assert_eq!(
        parse_github_sender_gate(None).unwrap(),
        GithubSenderGate::Off
    );
    assert_eq!(
        parse_github_sender_gate(Some(" ")).unwrap(),
        GithubSenderGate::Off
    );
    assert_eq!(
        parse_github_sender_gate(Some("off")).unwrap(),
        GithubSenderGate::Off
    );
    assert_eq!(
        parse_github_sender_gate(Some("linked")).unwrap(),
        GithubSenderGate::Linked
    );
    assert!(parse_github_sender_gate(Some("Linked")).is_err());
}

#[test]
fn declared_actions_parse_groups_and_definitions() {
    let declared = parse_declared_actions(Some(
        r#"{"groups":{"prod-responders":["Alice"]},
            "definitions":[{"name":"restart"}]}"#
            .to_string(),
    ))
    .expect("valid JSON");
    assert_eq!(
        declared.groups["prod-responders"],
        vec!["Alice".to_string()]
    );
    assert_eq!(declared.definitions[0]["name"], "restart");
    assert_eq!(
        parse_declared_actions(None).expect("unset"),
        crate::config::DeclaredActions::default()
    );
    assert!(parse_declared_actions(Some(r#"{"definition":[]}"#.to_string())).is_err());
}

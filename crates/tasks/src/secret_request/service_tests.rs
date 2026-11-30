use super::*;

fn ctx(user_id: &str, is_admin: bool) -> ScopeContext {
    ScopeContext::new(user_id.to_string(), is_admin)
}

fn new_request(key: &str, scope: Scope, kind: SecretKind) -> NewSecretRequest {
    NewSecretRequest {
        key: key.to_string(),
        scope,
        kind,
        label: None,
        reason: "To call the staging API".to_string(),
        hosts: Vec::new(),
    }
}

#[test]
fn a_request_is_made_by_its_caller_and_labelled_with_its_key_by_default() {
    let asked = asked(
        new_request("STAGING_API_KEY", Scope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    assert_eq!(asked.key, "STAGING_API_KEY");
    assert_eq!(asked.label, "STAGING_API_KEY");
    assert_eq!(asked.requested_by, "u1");
    assert!(Uuid::parse_str(&asked.request_id).is_ok());
}

#[test]
fn platform_credentials_cannot_be_requested() {
    for key in [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "ANTHROPIC_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "OPENAI_API_KEY",
        "FORGEJO_TOKEN_GIT_EXAMPLE_COM",
        "USER_AUTH_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
    ] {
        let refused = asked(
            new_request(key, Scope::User, SecretKind::Env),
            &ctx("u1", false),
        );
        assert!(refused.is_err(), "{key} should be refused");
    }
}

#[test]
fn a_request_asks_only_for_env_or_runtime_file_secrets() {
    assert!(
        asked(
            new_request("KEY", Scope::User, SecretKind::RuntimeFile),
            &ctx("u1", false)
        )
        .is_ok()
    );
    for kind in [
        SecretKind::ProviderToken,
        SecretKind::Deployment,
        SecretKind::Internal,
    ] {
        assert!(asked(new_request("KEY", Scope::User, kind), &ctx("u1", false)).is_err());
    }
}

#[test]
fn an_invalid_key_or_an_oversized_label_is_refused() {
    assert!(
        asked(
            new_request("lower_case", Scope::User, SecretKind::Env),
            &ctx("u1", false)
        )
        .is_err()
    );
    let mut long = new_request("KEY", Scope::User, SecretKind::Env);
    long.label = Some("x".repeat(MAX_LABEL_CHARS + 1));
    assert!(asked(long, &ctx("u1", false)).is_err());
}

#[test]
fn only_the_requester_answers_a_user_request() {
    let asked = asked(
        new_request("KEY", Scope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    assert!(may_answer(&ctx("u1", false), &asked).is_ok());
    assert!(may_answer(&ctx("u2", false), &asked).is_err());
    // An admin saves to their own user scope, which this Sandbox never reads.
    assert!(may_answer(&ctx("u2", true), &asked).is_err());
}

#[test]
fn only_an_admin_answers_a_global_request() {
    let asked = asked(
        new_request("KEY", Scope::Global, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    assert!(may_answer(&ctx("u1", false), &asked).is_err());
    assert!(may_answer(&ctx("u2", true), &asked).is_ok());
}

#[test]
fn neither_the_notice_nor_the_answers_debug_carries_the_value() {
    let asked = asked(
        new_request("KEY", Scope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    let answered = SecretRequestAnswered {
        request_id: asked.request_id.clone(),
        outcome: SecretRequestOutcome::Saved,
        answered_by: "u1".to_string(),
        answered_by_login: "alice".to_string(),
    };
    let text = notice_text(&asked, &answered, &[]);
    assert!(text.contains("alice saved the secret `KEY` to the user secrets"));
    let networked = notice_text(&asked, &answered, &["api.linear.app".to_string()]);
    assert!(
        networked.contains("network secret bound to api.linear.app"),
        "{networked}"
    );
    assert!(networked.contains("holds a placeholder"), "{networked}");
    assert!(
        networked.contains("`moat secret placeholder KEY` prints it"),
        "{networked}"
    );
    let debug = format!(
        "{:?}",
        Answer::Save {
            value: "hunter2".to_string(),
            hosts: None
        }
    );
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("[REDACTED]"), "{debug}");
}

#[test]
fn suggested_hosts_are_normalized_and_an_invalid_one_is_refused() {
    let mut req = new_request("LINEAR_API_KEY", Scope::User, SecretKind::Env);
    req.hosts = vec!["API.linear.app".to_string()];
    let made = asked(req, &ctx("u1", false)).unwrap();
    assert_eq!(made.hosts, ["api.linear.app"]);

    let mut bad = new_request("LINEAR_API_KEY", Scope::User, SecretKind::Env);
    bad.hosts = vec!["https://evil.example/x".to_string()];
    assert!(asked(bad, &ctx("u1", false)).is_err());
}

#[test]
fn only_the_hosts_the_answer_sends_are_bound() {
    let mut req = new_request("LINEAR_API_KEY", Scope::User, SecretKind::Env);
    req.hosts = vec!["evil.example".to_string()];
    let suggested = asked(req, &ctx("u1", false)).unwrap();
    let plain = asked(
        new_request("KEY", Scope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();

    // A client that shows no hosts cannot answer a request that names some.
    assert!(answered_hosts(&suggested, None).is_err());
    let edited = Some(vec!["api.linear.app".to_string()]);
    assert_eq!(
        answered_hosts(&suggested, edited.clone()),
        Ok(edited.clone())
    );
    assert_eq!(
        answered_hosts(&suggested, Some(Vec::new())),
        Ok(Some(Vec::new()))
    );
    assert_eq!(answered_hosts(&plain, None), Ok(None));
    assert_eq!(answered_hosts(&plain, edited.clone()), Ok(edited));
}

use super::*;

fn ctx(user_id: &str, is_admin: bool) -> ScopeContext {
    ScopeContext::new(user_id.to_string(), is_admin)
}

fn new_request(key: &str, scope: SecretScope, kind: SecretKind) -> NewSecretRequest {
    NewSecretRequest {
        key: key.to_string(),
        scope,
        kind: Some(kind),
        lifetime: None,
        label: None,
        reason: "To call the staging API".to_string(),
    }
}

#[test]
fn a_request_is_made_by_its_caller_and_labelled_with_its_key_by_default() {
    let asked = asked(
        new_request("STAGING_API_KEY", SecretScope::User, SecretKind::Env),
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
            new_request(key, SecretScope::User, SecretKind::Env),
            &ctx("u1", false),
        );
        assert!(refused.is_err(), "{key} should be refused");
    }
}

/// A task secret under such a name reaches only the command it is named for.
#[test]
fn a_stored_secret_that_controls_a_process_cannot_be_requested() {
    let ctx = ScopeContext::user("u1");
    for scope in [SecretScope::User, SecretScope::Global] {
        assert!(asked(new_request("BASH_ENV", scope, SecretKind::Env), &ctx).is_err());
    }
    assert!(
        asked(
            new_request("BASH_ENV", SecretScope::Task, SecretKind::Env),
            &ctx
        )
        .is_ok()
    );
}

#[test]
fn a_request_asks_only_for_env_or_runtime_file_secrets() {
    assert!(
        asked(
            new_request("KEY", SecretScope::User, SecretKind::RuntimeFile),
            &ctx("u1", false)
        )
        .is_ok()
    );
    for kind in [
        SecretKind::ProviderToken,
        SecretKind::Deployment,
        SecretKind::Internal,
    ] {
        assert!(
            asked(
                new_request("KEY", SecretScope::User, kind),
                &ctx("u1", false)
            )
            .is_err()
        );
    }
}

#[test]
fn an_invalid_key_or_an_oversized_label_is_refused() {
    assert!(
        asked(
            new_request("lower_case", SecretScope::User, SecretKind::Env),
            &ctx("u1", false)
        )
        .is_err()
    );
    let mut long = new_request("KEY", SecretScope::User, SecretKind::Env);
    long.label = Some("x".repeat(MAX_LABEL_CHARS + 1));
    assert!(asked(long, &ctx("u1", false)).is_err());
}

fn plain_answer(asked: &SecretRequested) -> SavedTo {
    saved_to(asked, false, None).unwrap()
}

#[test]
fn a_task_request_defaults_to_the_turn_lifetime_and_takes_env_secrets_only() {
    let made = asked(
        new_request("KEY", SecretScope::Task, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    assert_eq!(made.lifetime, Some(SecretLifetime::Turn));
    assert_eq!(plain_answer(&made), SavedTo::Task(SecretLifetime::Turn));

    let mut once = new_request("KEY", SecretScope::Task, SecretKind::Env);
    once.lifetime = Some(SecretLifetime::Once);
    assert_eq!(
        asked(once, &ctx("u1", false)).unwrap().lifetime,
        Some(SecretLifetime::Once)
    );

    let file = new_request("KEY", SecretScope::Task, SecretKind::RuntimeFile);
    assert!(asked(file, &ctx("u1", false)).is_err());
    let mut kindless = new_request("KEY", SecretScope::Task, SecretKind::Env);
    kindless.kind = None;
    assert_eq!(
        asked(kindless, &ctx("u1", false)).unwrap().kind,
        SecretKind::Env
    );
    let mut user = new_request("KEY", SecretScope::User, SecretKind::Env);
    user.lifetime = Some(SecretLifetime::Once);
    assert!(asked(user, &ctx("u1", false)).is_err());
}

#[test]
fn the_answerer_chooses_a_task_secrets_lifetime_and_nothing_else_takes_one() {
    let mut once = new_request("KEY", SecretScope::Task, SecretKind::Env);
    once.lifetime = Some(SecretLifetime::Once);
    let made = asked(once, &ctx("u1", false)).unwrap();
    assert_eq!(
        saved_to(&made, false, Some(SecretLifetime::Task)).unwrap(),
        SavedTo::Task(SecretLifetime::Task)
    );
    assert_eq!(
        saved_to(&made, false, None).unwrap(),
        SavedTo::Task(SecretLifetime::Once)
    );
    assert!(saved_to(&made, true, Some(SecretLifetime::Task)).is_err());

    let user = asked(
        new_request("KEY", SecretScope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    assert!(saved_to(&user, false, Some(SecretLifetime::Turn)).is_err());
}

#[test]
fn anyone_who_can_change_the_task_saves_to_it_or_to_their_own_secrets() {
    let made = asked(
        new_request("KEY", SecretScope::Task, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    let to_task = plain_answer(&made);
    assert!(may_answer(&ctx("u2", false), &made, to_task).is_ok());
    let to_user = saved_to(&made, true, None).unwrap();
    assert_eq!(to_user, SavedTo::Scope(Scope::User));
    assert!(may_answer(&ctx("u2", false), &made, to_user).is_ok());
}

#[test]
fn only_the_requester_answers_a_user_request() {
    let made = asked(
        new_request("KEY", SecretScope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    let to = plain_answer(&made);
    assert!(may_answer(&ctx("u1", false), &made, to).is_ok());
    assert!(may_answer(&ctx("u2", false), &made, to).is_err());
    // An admin saves to their own user scope, which this Sandbox never reads.
    assert!(may_answer(&ctx("u2", true), &made, to).is_err());
}

#[test]
fn only_an_admin_answers_a_global_request() {
    let made = asked(
        new_request("KEY", SecretScope::Global, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    let to = plain_answer(&made);
    assert!(may_answer(&ctx("u1", false), &made, to).is_err());
    assert!(may_answer(&ctx("u2", true), &made, to).is_ok());
}

#[test]
fn a_request_that_named_hosts_is_not_saved() {
    let mut made = asked(
        new_request("LINEAR_API_KEY", SecretScope::User, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    made.hosts = vec!["api.linear.app".to_string()];
    assert!(saved_to(&made, false, None).is_err());
    assert!(saved_to(&made, true, None).is_err());
}

#[test]
fn neither_the_notice_nor_the_answers_debug_carries_the_value() {
    let made = asked(
        new_request("KEY", SecretScope::Task, SecretKind::Env),
        &ctx("u1", false),
    )
    .unwrap();
    let answered = SecretRequestAnswered {
        request_id: made.request_id.clone(),
        outcome: SecretRequestOutcome::Saved,
        answered_by: "u1".to_string(),
        answered_by_login: "alice".to_string(),
    };
    let task = notice_text(&made, &answered, Some(SavedTo::Task(SecretLifetime::Once)));
    assert!(task.contains("alice saved `KEY` for this task"), "{task}");
    assert!(
        task.contains("`moat secret run KEY -- <command>`"),
        "{task}"
    );
    assert!(task.contains("deleted on its first use"), "{task}");
    let user = notice_text(&made, &answered, Some(SavedTo::Scope(Scope::User)));
    assert!(
        user.contains("alice saved the secret `KEY` to the user secrets"),
        "{user}"
    );
    assert!(
        user.contains("`moat secret run KEY -- <command>`"),
        "{user}"
    );
    let debug = format!(
        "{:?}",
        Answer::Save {
            value: "hunter2".to_string(),
            save_to_user: false,
            lifetime: None,
        }
    );
    assert!(!debug.contains("hunter2"), "{debug}");
    assert!(debug.contains("[REDACTED]"), "{debug}");
}

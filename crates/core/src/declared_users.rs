//! The users a deployment declares in Helm's `auth.users`, read from
//! `DECLARED_USERS_JSON`.

use std::collections::{BTreeMap, HashSet};

use moatless_types::auth::{AuthConfig, AuthProvider};
use moatless_types::user::{DeclaredUser, UserRole, UserStatus};

use crate::config::ConfigError;

/// Parse and validate `DECLARED_USERS_JSON`.
///
/// Every flaw fails the load rather than dropping the entry: a user read as
/// absent is refused sign-in, so a typo would lock that person out silently.
pub fn parse(raw: Option<String>) -> Result<Vec<DeclaredUser>, ConfigError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(vec![]);
    };
    let users: Vec<DeclaredUser> = serde_json::from_str(raw.trim())
        .map_err(|e| invalid(format!("not a list of users: {e}")))?;
    let mut keys = HashSet::new();
    let mut links = HashSet::new();
    for (index, user) in users.iter().enumerate() {
        let key = sign_in_key(index, user)?;
        if !keys.insert(key.clone()) {
            return Err(invalid(format!("`{key}` is declared twice")));
        }
        let (provider, _) = key.split_once('|').unwrap_or_default();
        if user.email.as_deref().is_some_and(|e| !e.contains('@')) {
            return Err(invalid(format!("`{key}` has an email without an `@`")));
        }
        if user.password_env.is_some() && provider != "local" {
            return Err(invalid(format!(
                "`{key}` sets passwordEnv, which only a `local|…` identity may"
            )));
        }
        for (link_provider, id) in &user.provider_ids {
            if link_provider == provider {
                return Err(invalid(format!(
                    "`{key}` repeats its own `{provider}` id under providerIds"
                )));
            }
            if link_provider.is_empty() || id.trim().is_empty() {
                return Err(invalid(format!("`{key}` has an empty providerIds entry")));
            }
            if !links.insert((link_provider.clone(), id.clone())) {
                return Err(invalid(format!(
                    "`{link_provider}` id `{id}` is declared for two users"
                )));
            }
        }
    }
    Ok(users)
}

/// Read the password each `passwordEnv` names from `read`, keyed by the
/// entry's sign-in key.
///
/// A missing or short one fails the load, as `ADMIN_PASSWORD` does, rather
/// than seeding an account nobody can sign in to.
pub fn passwords(
    users: &[DeclaredUser],
    read: impl Fn(&str) -> Option<String>,
) -> Result<BTreeMap<String, String>, ConfigError> {
    let mut passwords = BTreeMap::new();
    for user in users {
        let (Some(env), Some(key)) = (&user.password_env, user.sign_in_key()) else {
            continue;
        };
        let password = read(env)
            .filter(|p| p.chars().count() >= crate::config::MIN_ADMIN_PASSWORD_LEN)
            .ok_or_else(|| {
                invalid(format!(
                    "`{key}` names passwordEnv `{env}`, which is unset or shorter than {} characters",
                    crate::config::MIN_ADMIN_PASSWORD_LEN
                ))
            })?;
        passwords.insert(key, password);
    }
    Ok(passwords)
}

fn sign_in_key(index: usize, user: &DeclaredUser) -> Result<String, ConfigError> {
    if user.identity.is_some() == user.bot.is_some() {
        return Err(invalid(format!(
            "entry {index} must set exactly one of `identity` and `bot`"
        )));
    }
    if user
        .bot
        .as_ref()
        .is_some_and(|b| b.app_key.trim().is_empty())
    {
        return Err(invalid(format!("entry {index} has an empty bot appKey")));
    }
    let key = user.sign_in_key().unwrap_or_default();
    match key.split_once('|') {
        Some((provider, subject)) if !provider.is_empty() && !subject.is_empty() => Ok(key),
        _ => Err(invalid(format!(
            "entry {index}'s identity `{key}` is not `provider|subject`"
        ))),
    }
}

/// Refuse an identity no configured sign-in issues, and a deployment nobody
/// could administer: no active declared admin and no local administrator.
pub fn check(auth: &AuthConfig) -> Result<(), ConfigError> {
    let sign_in = auth.sign_in_provider_key();
    for user in &auth.declared_users {
        let Some(identity) = &user.identity else {
            continue;
        };
        let provider = identity.split_once('|').map_or("", |(p, _)| p);
        if provider != sign_in && provider != "local" {
            return Err(invalid(format!(
                "`{identity}` is not a `{sign_in}|…` or `local|…` identity, so nobody can sign in as it"
            )));
        }
    }
    let local_admin = auth.provider == AuthProvider::Local || auth.break_glass_enabled;
    let declared_admin = auth.declared_users.iter().any(|u| {
        u.effective_role() == UserRole::Admin && u.effective_status() == UserStatus::Active
    });
    if local_admin || declared_admin {
        return Ok(());
    }
    Err(invalid(
        "no active admin is declared and local sign-in is off; add `role: admin` to an \
         `auth.users` entry"
            .into(),
    ))
}

fn invalid(message: String) -> ConfigError {
    ConfigError::Invalid(format!("DECLARED_USERS_JSON: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(json: &str) -> Result<Vec<DeclaredUser>, ConfigError> {
        parse(Some(json.to_string()))
    }

    fn error(json: &str) -> String {
        match parsed(json) {
            Err(ConfigError::Invalid(message)) => message,
            other => panic!("expected an invalid list, got {other:?}"),
        }
    }

    #[test]
    fn the_helm_rendered_list_parses() {
        let users = parsed(
            r#"[{"identity":"github|1","role":"admin","providerIds":{"slack":"U1"}},
                {"identity":"corp|abc","status":"disabled"},
                {"bot":{"appKey":"dev-bot"}}]"#,
        )
        .unwrap();
        assert_eq!(users.len(), 3);
        assert_eq!(users[0].effective_role(), UserRole::Admin);
        assert_eq!(users[1].effective_status(), UserStatus::Disabled);
        assert_eq!(
            users[2].sign_in_key().as_deref(),
            Some("github_app|bot:dev-bot")
        );
    }

    #[test]
    fn unset_or_blank_declares_nobody() {
        assert!(parse(None).unwrap().is_empty());
        assert!(parse(Some("  ".into())).unwrap().is_empty());
    }

    #[test]
    fn malformed_json_and_unknown_fields_fail() {
        assert!(error("{").contains("not a list"));
        assert!(error(r#"[{"identity":"github|1","admin":true}]"#).contains("not a list"));
    }

    #[test]
    fn an_entry_needs_exactly_one_of_identity_and_bot() {
        assert!(error(r#"[{"role":"admin"}]"#).contains("exactly one"));
        assert!(error(r#"[{"identity":"github|1","bot":{"appKey":"b"}}]"#).contains("exactly one"));
    }

    #[test]
    fn an_identity_must_be_provider_and_subject() {
        assert!(error(r#"[{"identity":"github"}]"#).contains("provider|subject"));
        assert!(error(r#"[{"identity":"|1"}]"#).contains("provider|subject"));
    }

    #[test]
    fn a_repeated_identity_or_link_fails() {
        assert!(
            error(r#"[{"identity":"github|1"},{"identity":"github|1"}]"#)
                .contains("declared twice")
        );
        assert!(
            error(
                r#"[{"identity":"github|1","providerIds":{"slack":"U1"}},
                    {"identity":"github|2","providerIds":{"slack":"U1"}}]"#
            )
            .contains("two users")
        );
    }

    #[test]
    fn a_link_may_not_repeat_the_sign_in_provider() {
        assert!(
            error(r#"[{"identity":"github|1","providerIds":{"github":"1"}}]"#)
                .contains("its own `github` id")
        );
    }

    #[test]
    fn only_a_local_identity_may_name_a_password() {
        assert!(error(r#"[{"identity":"github|1","passwordEnv":"P"}]"#).contains("passwordEnv"));
        assert!(parsed(r#"[{"identity":"local|local:a@x.io","passwordEnv":"P"}]"#).is_ok());
    }

    #[test]
    fn a_password_env_must_hold_a_long_enough_password() {
        let users = parsed(r#"[{"identity":"local|local:a@x.io","passwordEnv":"P"}]"#).unwrap();
        let read = |value: &'static str| move |name: &str| (name == "P").then(|| value.to_string());
        assert!(passwords(&users, read("short")).is_err());
        assert_eq!(
            passwords(&users, read("long-enough-password")).unwrap()["local|local:a@x.io"],
            "long-enough-password"
        );
    }

    #[test]
    fn an_identity_must_be_one_the_deployment_issues() {
        let mut auth = crate::config::Config::test_minimal().auth;
        auth.provider = AuthProvider::GitHubApp;
        auth.declared_users =
            parsed(r#"[{"identity":"github|1","role":"admin"},{"identity":"slack|U1"}]"#).unwrap();
        assert!(check(&auth).is_err());
        auth.declared_users.pop();
        assert!(check(&auth).is_ok());
    }

    #[test]
    fn an_oidc_deployment_needs_a_declared_admin() {
        let mut auth = crate::config::Config::test_minimal().auth;
        auth.provider = AuthProvider::Oidc;
        assert!(check(&auth).is_err());
        auth.declared_users = parsed(r#"[{"identity":"oidc|1","role":"admin"}]"#).unwrap();
        assert!(check(&auth).is_ok());
        auth.declared_users[0].status = Some(UserStatus::Disabled);
        assert!(check(&auth).is_err());
        auth.break_glass_enabled = true;
        assert!(check(&auth).is_ok());
    }
}

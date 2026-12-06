//! The GitHub Apps a deployment declares in Helm's
//! `connections[provider=github].apps`, read from the github entries of
//! `DECLARED_CONNECTIONS_JSON`.

use std::collections::HashSet;

use moatless_types::auth::{GITHUB_LOGIN_APP_KEY, GitHubAppConfig};
use serde::Deserialize;

use crate::config::ConfigError;

/// Variables that configured Apps before `connections`, refused at startup
/// rather than read.
const RETIRED: [&str; 3] = [
    "GITHUB_APP_ID",
    "GITHUB_APP_DEFAULT_INSTALLATION_ID",
    "DECLARED_GITHUB_APPS_JSON",
];

/// One declared App as the chart renders it, each secret named by the env var
/// that holds it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeclaredGitHubApp {
    pub key: String,
    pub app_id: u64,
    pub private_key_env: String,
    #[serde(default)]
    pub client_id_env: Option<String>,
    #[serde(default)]
    pub client_secret_env: Option<String>,
    #[serde(default)]
    pub default_installation_id: Option<u64>,
}

/// Validate all of a deployment's declared Apps in one call.
///
/// Keys are unique across them, and each `*Env` secret is read through `read`.
/// A flaw or a retired variable fails the load rather than dropping the entry:
/// a dropped App leaves its bots without a token, and a dropped `default` turns
/// off GitHub sign-in.
pub fn resolve(
    declared: Vec<DeclaredGitHubApp>,
    read: impl Fn(&str) -> Option<String>,
) -> Result<Vec<GitHubAppConfig>, ConfigError> {
    let read = |name: &str| read(name).filter(|value| !value.trim().is_empty());
    let set: Vec<&str> = RETIRED
        .into_iter()
        .filter(|name| read(name).is_some())
        .collect();
    if !set.is_empty() {
        return Err(retired(&set, &read));
    }
    let mut keys = HashSet::new();
    let mut apps = Vec::with_capacity(declared.len());
    for (index, app) in declared.into_iter().enumerate() {
        let key = app.key.trim().to_string();
        if key.is_empty() {
            return Err(invalid(format!("entry {index} has an empty key")));
        }
        if !keys.insert(key.clone()) {
            return Err(invalid(format!("`{key}` is declared twice")));
        }
        if app.app_id == 0 {
            return Err(invalid(format!("`{key}` has no appId")));
        }
        let has_client = app.client_id_env.is_some() || app.client_secret_env.is_some();
        if has_client && key != GITHUB_LOGIN_APP_KEY {
            return Err(invalid(format!(
                "`{key}` sets clientIdEnv or clientSecretEnv, which only `{GITHUB_LOGIN_APP_KEY}` \
                 may: it is the one App people sign in through"
            )));
        }
        if has_client && (app.client_id_env.is_none() || app.client_secret_env.is_none()) {
            return Err(invalid(format!(
                "`{key}` must set both clientIdEnv and clientSecretEnv, or neither"
            )));
        }
        let required = |name: &str, field: &str| {
            read(name)
                .ok_or_else(|| invalid(format!("`{key}` names {field} `{name}`, which is unset")))
        };
        let private_key = required(&app.private_key_env, "privateKeyEnv")?.replace("\\n", "\n");
        let client_id = app
            .client_id_env
            .as_deref()
            .map(|name| required(name, "clientIdEnv"))
            .transpose()?;
        let client_secret = app
            .client_secret_env
            .as_deref()
            .map(|name| required(name, "clientSecretEnv"))
            .transpose()?;
        apps.push(GitHubAppConfig {
            key,
            app_id: app.app_id,
            private_key,
            client_id,
            client_secret,
            default_installation_id: app.default_installation_id,
        });
    }
    Ok(apps)
}

/// The error for a retired variable, naming the `DECLARED_CONNECTIONS_JSON`
/// entry that replaces it, rather than ignoring it and losing the App it
/// configured.
fn retired(set: &[&str], read: &impl Fn(&str) -> Option<String>) -> ConfigError {
    let mut entry = serde_json::json!({
        "key": GITHUB_LOGIN_APP_KEY,
        "appId": read("GITHUB_APP_ID")
            .and_then(|id| id.trim().parse::<u64>().ok())
            .unwrap_or(123_456),
        "privateKeyEnv": "GITHUB_APP_PRIVATE_KEY",
        "clientIdEnv": "GITHUB_APP_CLIENT_ID",
        "clientSecretEnv": "GITHUB_APP_CLIENT_SECRET",
    });
    if let Some(id) =
        read("GITHUB_APP_DEFAULT_INSTALLATION_ID").and_then(|id| id.trim().parse::<u64>().ok())
    {
        entry["defaultInstallationId"] = id.into();
    }
    ConfigError::Invalid(format!(
        "{} set, which no longer configure the GitHub App: unset them and declare it \
         instead, for example DECLARED_CONNECTIONS_JSON=[{{\"provider\":\"github\",\
         \"key\":\"github\",\"apps\":[{entry}]}}] (on Helm: the `default` App in \
         connections[provider=github].apps)",
        set.join(" and ")
    ))
}

fn invalid(message: String) -> ConfigError {
    ConfigError::Invalid(format!("connections[provider=github].apps: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare list of Apps, as one github entry's `apps` renders.
    fn parse(
        raw: Option<String>,
        read: impl Fn(&str) -> Option<String>,
    ) -> Result<Vec<GitHubAppConfig>, ConfigError> {
        let declared = match raw.filter(|r| !r.trim().is_empty()) {
            Some(raw) => serde_json::from_str(raw.trim())
                .map_err(|e| invalid(format!("not a list of GitHub Apps: {e}")))?,
            None => Vec::new(),
        };
        resolve(declared, read)
    }

    fn env(name: &str) -> Option<String> {
        match name {
            "KEY_0" => Some("line one\\nline two".to_string()),
            "CLIENT_ID" => Some("Iv1.abc".to_string()),
            "CLIENT_SECRET" => Some("client-secret".to_string()),
            "BLANK" => Some("  ".to_string()),
            _ => None,
        }
    }

    #[test]
    fn an_entry_reads_its_key_from_the_named_env_var() {
        let apps = parse(
            Some(r#"[{"key":"reviewer","appId":42,"privateKeyEnv":"KEY_0","defaultInstallationId":7}]"#.into()),
            env,
        )
        .expect("parse");
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].key, "reviewer");
        assert_eq!(apps[0].app_id, 42);
        assert_eq!(apps[0].default_installation_id, Some(7));
        assert_eq!(apps[0].private_key, "line one\nline two");
        assert_eq!(apps[0].client_id, None);
    }

    #[test]
    fn the_login_app_reads_its_client_from_the_named_env_vars() {
        let apps = parse(
            Some(r#"[{"key":"default","appId":1,"privateKeyEnv":"KEY_0","clientIdEnv":"CLIENT_ID","clientSecretEnv":"CLIENT_SECRET"}]"#.into()),
            env,
        )
        .expect("parse");
        assert_eq!(apps[0].client_id.as_deref(), Some("Iv1.abc"));
        assert_eq!(apps[0].client_secret.as_deref(), Some("client-secret"));
    }

    #[test]
    fn nothing_declared_is_an_empty_list() {
        assert!(parse(None, env).expect("parse").is_empty());
        assert!(parse(Some("  ".into()), env).expect("parse").is_empty());
    }

    #[test]
    fn a_flawed_entry_fails_the_load() {
        for (raw, needle) in [
            (
                r#"[{"key":"reviewer","appId":1,"privateKeyEnv":"KEY_0","clientIdEnv":"CLIENT_ID","clientSecretEnv":"CLIENT_SECRET"}]"#,
                "only `default` may",
            ),
            (
                r#"[{"key":"default","appId":1,"privateKeyEnv":"KEY_0","clientIdEnv":"CLIENT_ID"}]"#,
                "both clientIdEnv and clientSecretEnv",
            ),
            (
                r#"[{"key":"default","appId":1,"privateKeyEnv":"KEY_0","clientIdEnv":"MISSING","clientSecretEnv":"CLIENT_SECRET"}]"#,
                "clientIdEnv `MISSING`",
            ),
            (
                r#"[{"key":"a","appId":1,"privateKeyEnv":"KEY_0"},{"key":"a","appId":2,"privateKeyEnv":"KEY_0"}]"#,
                "declared twice",
            ),
            (
                r#"[{"key":"a","appId":1,"privateKeyEnv":"MISSING"}]"#,
                "privateKeyEnv `MISSING`",
            ),
            (
                r#"[{"key":"a","appId":1,"privateKeyEnv":"BLANK"}]"#,
                "privateKeyEnv `BLANK`",
            ),
            (
                r#"[{"key":"a","appId":0,"privateKeyEnv":"KEY_0"}]"#,
                "no appId",
            ),
            (
                r#"[{"key":" ","appId":1,"privateKeyEnv":"KEY_0"}]"#,
                "empty key",
            ),
            (
                r#"[{"key":"a","appId":1,"privateKey":"inline"}]"#,
                "not a list",
            ),
        ] {
            let error = parse(Some(raw.into()), env).expect_err(raw).to_string();
            assert!(error.contains(needle), "{raw}: {error}");
        }
    }

    #[test]
    fn a_retired_variable_fails_with_the_line_that_replaces_it() {
        let legacy = |name: &str| match name {
            "GITHUB_APP_ID" => Some("3272279".to_string()),
            "GITHUB_APP_DEFAULT_INSTALLATION_ID" => Some("99".to_string()),
            other => env(other),
        };
        let error = parse(None, legacy).expect_err("retired").to_string();
        assert!(
            error.contains(
                r#""apps":[{"appId":3272279,"clientIdEnv":"GITHUB_APP_CLIENT_ID","clientSecretEnv":"GITHUB_APP_CLIENT_SECRET","defaultInstallationId":99,"key":"default","privateKeyEnv":"GITHUB_APP_PRIVATE_KEY"}]"#
            ),
            "{error}"
        );
        assert!(error.contains("GITHUB_APP_ID and GITHUB_APP_DEFAULT_INSTALLATION_ID"));
    }

    #[test]
    fn a_blank_retired_variable_is_unset() {
        // Compose passes `${GITHUB_APP_ID:-}`, an empty string, when unset.
        let blank = |name: &str| (name == "GITHUB_APP_ID").then(String::new);
        assert!(parse(None, blank).expect("parse").is_empty());
    }
}

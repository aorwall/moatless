//! The Workspaces a deployment declares in Helm, read from
//! `DECLARED_WORKSPACES_JSON` and `WORKSPACE_DEFAULTS_JSON`.
//!
//! Every flaw fails startup: a Workspace read as absent would strand its
//! Tasks, and a misspelled key would be configuration nobody applies.

use std::collections::HashSet;

use moatless_types::user::UserRef;
use moatless_workspace_types::config::{WorkspaceConfig, WorkspaceDefaults};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::config::ConfigError;
use crate::egress_zones::is_host_pattern;
use crate::sandbox_profiles::SandboxProfiles;
use crate::secret_keys::{is_sandbox_floor_key, looks_like_secret_key};
use crate::workspace_sync::valid_slug_part;

/// The prefix of a repository's derived default Workspace's id, before the
/// repository id.
pub const DEFAULT_WORKSPACE_ID_PREFIX: &str = "ws_repo_";

/// The deployment's declared Workspaces.
#[derive(Debug, Clone, Default)]
pub struct DeclaredWorkspaces {
    pub defaults: WorkspaceDefaults,
    pub entries: Vec<WorkspaceConfig>,
}

/// The id of the Workspace declared under `key`.
pub fn workspace_id(key: &str) -> String {
    format!("ws_{key}")
}

/// The id of the default Workspace derived from `repository_id`.
pub fn default_workspace_id(repository_id: &str) -> String {
    format!("{DEFAULT_WORKSPACE_ID_PREFIX}{repository_id}")
}

/// Parse and validate the two env values; unset or blank declares nothing.
pub fn parse(
    entries: Option<String>,
    defaults: Option<String>,
) -> Result<DeclaredWorkspaces, ConfigError> {
    let defaults = match non_blank(defaults) {
        Some(raw) => {
            let defaults: WorkspaceDefaults = strict(&raw, "WORKSPACE_DEFAULTS_JSON")?;
            check_env_vars(defaults.env_vars.as_ref())
                .map_err(|e| ConfigError::Invalid(format!("WORKSPACE_DEFAULTS_JSON: {e}")))?;
            defaults
        }
        None => WorkspaceDefaults::default(),
    };
    let entries = match non_blank(entries) {
        Some(raw) => {
            let values: Vec<Value> = serde_json::from_str(&raw)
                .map_err(|e| invalid(format!("not a list of workspaces: {e}")))?;
            values
                .into_iter()
                .enumerate()
                .map(|(index, value)| {
                    strict_value(
                        value,
                        &format!("DECLARED_WORKSPACES_JSON: workspaces[{index}]"),
                    )
                })
                .collect::<Result<Vec<WorkspaceConfig>, _>>()?
        }
        None => Vec::new(),
    };
    check_entries(&entries).map_err(invalid)?;
    Ok(DeclaredWorkspaces { defaults, entries })
}

impl DeclaredWorkspaces {
    /// Refuse a `profile` `profiles` does not define, `egressHosts` without a
    /// zone, and `services` `defined` does not hold.
    pub fn check(
        &self,
        profiles: &SandboxProfiles,
        defined: impl Fn(&str) -> bool,
    ) -> Result<(), String> {
        for entry in &self.entries {
            let key = &entry.key;
            if let Some(profile) = &entry.profile
                && profiles.get(profile).is_none()
            {
                return Err(format!(
                    "`{key}`: profile `{profile}` is not defined by SANDBOX_PROFILES"
                ));
            }
            if !entry.egress_hosts.is_empty()
                && entry
                    .profile
                    .as_deref()
                    .is_none_or(|profile| profiles.zone(profile).is_none())
            {
                return Err(format!(
                    "`{key}`: egressHosts needs a profile with an egress zone"
                ));
            }
            if let Some(service) = entry.services.iter().flatten().find(|s| !defined(s)) {
                return Err(format!(
                    "`{key}`: services names `{service}`, which SERVICE_PROXIES_JSON does not define"
                ));
            }
        }
        Ok(())
    }
}

fn check_entries(entries: &[WorkspaceConfig]) -> Result<(), String> {
    let ids: HashSet<String> = entries.iter().map(|e| workspace_id(&e.key)).collect();
    let mut keys = HashSet::new();
    let mut previous = HashSet::new();
    for entry in entries {
        let key = &entry.key;
        if !valid_key(key) {
            return Err(format!(
                "`{key}` is not a key: lowercase letters, digits and `-`, at most 64"
            ));
        }
        if !keys.insert(key.as_str()) {
            return Err(format!("`{key}` is declared twice"));
        }
        for id in &entry.previous_ids {
            if !id.starts_with("ws_") || id.starts_with(DEFAULT_WORKSPACE_ID_PREFIX) {
                return Err(format!(
                    "`{key}`: previousIds entry `{id}` is not a `ws_` id of a declared workspace"
                ));
            }
            if ids.contains(id) || !previous.insert(id.as_str()) {
                return Err(format!(
                    "`{key}`: previousIds entry `{id}` names another workspace too"
                ));
            }
        }
        if entry.replaces_default && entry.repos.len() != 1 {
            return Err(format!(
                "`{key}`: replacesDefault needs exactly one repository"
            ));
        }
        if let Some(repo) = entry.repos.iter().find(|r| !absolute_url(&r.url)) {
            return Err(format!(
                "`{key}`: `{}` is not an absolute http(s) repository URL",
                repo.url
            ));
        }
        check_env_vars(entry.env_vars.as_ref()).map_err(|e| format!("`{key}`: {e}"))?;
        for (field, user) in [("owner", &entry.owner), ("runAs", &entry.run_as)] {
            if let Some(user) = user
                && !valid_user(user)
            {
                return Err(format!(
                    "`{key}`: {field} is not a `provider|subject` identity or a bot appKey"
                ));
            }
        }
        if let Some(host) = entry.egress_hosts.iter().find(|h| !is_host_pattern(h)) {
            return Err(format!(
                "`{key}`: egressHosts entry `{host}` is not a lowercase host or .suffix"
            ));
        }
        if let Some(slug) = entry
            .github_policy
            .iter()
            .flat_map(|p| &p.extra_repos)
            .find(|slug| {
                !slug
                    .split_once('/')
                    .is_some_and(|(owner, name)| valid_slug_part(owner) && valid_slug_part(name))
            })
        {
            return Err(format!(
                "`{key}`: githubPolicy.extraRepos names `{slug}`, which is not `owner/name`"
            ));
        }
    }
    Ok(())
}

fn check_env_vars(
    env_vars: Option<&std::collections::HashMap<String, String>>,
) -> Result<(), String> {
    let mut keys: Vec<&String> = env_vars.into_iter().flat_map(|e| e.keys()).collect();
    keys.sort();
    if let Some(key) = keys.iter().find(|k| is_sandbox_floor_key(k)) {
        return Err(format!(
            "envVars sets `{key}`, which the sandbox reserves; set it in the sandbox env"
        ));
    }
    if let Some(key) = keys.iter().find(|k| looks_like_secret_key(k)) {
        return Err(format!(
            "envVars are non-secret config only; move `{key}` to a secret"
        ));
    }
    Ok(())
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && !key.starts_with('-')
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn valid_user(user: &UserRef) -> bool {
    match user {
        UserRef::Identity(identity) => identity
            .split_once('|')
            .is_some_and(|(provider, subject)| !provider.is_empty() && !subject.is_empty()),
        UserRef::Bot(bot) => !bot.app_key.trim().is_empty(),
    }
}

fn absolute_url(url: &str) -> bool {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .is_some_and(|rest| rest.split('/').next().is_some_and(|host| !host.is_empty()))
}

fn non_blank(raw: Option<String>) -> Option<String> {
    raw.filter(|r| !r.trim().is_empty())
}

fn invalid(message: String) -> ConfigError {
    ConfigError::Invalid(format!("DECLARED_WORKSPACES_JSON: {message}"))
}

fn strict<T: DeserializeOwned + Nested>(raw: &str, at: &str) -> Result<T, ConfigError> {
    let value =
        serde_json::from_str(raw).map_err(|e| ConfigError::Invalid(format!("{at}: {e}")))?;
    strict_value(value, at)
}

/// The fields whose types also cross a version skew, so cannot deny unknown
/// fields themselves, as decoded.
trait Nested {
    fn nested(&self) -> [(&'static str, Option<Value>); 3];
}

fn encoded(value: Option<&impl serde::Serialize>) -> Option<Value> {
    // reason: these plain data types always encode; a failure only skips the
    // unknown-key check.
    value.and_then(|v| serde_json::to_value(v).ok())
}

impl Nested for WorkspaceConfig {
    fn nested(&self) -> [(&'static str, Option<Value>); 3] {
        [
            ("scripts", encoded(self.scripts.as_ref())),
            ("resources", encoded(self.resources.as_ref())),
            ("icon", encoded(self.icon.as_ref())),
        ]
    }
}

impl Nested for WorkspaceDefaults {
    fn nested(&self) -> [(&'static str, Option<Value>); 3] {
        [
            ("scripts", encoded(self.scripts.as_ref())),
            ("resources", encoded(self.resources.as_ref())),
            ("icon", None),
        ]
    }
}

/// Decode `value`, then refuse a key inside a [`Nested`] field that the
/// decoded value does not hold.
fn strict_value<T: DeserializeOwned + Nested>(value: Value, at: &str) -> Result<T, ConfigError> {
    let typed: T = serde_json::from_value(value.clone())
        .map_err(|e| ConfigError::Invalid(format!("{at}: {e}")))?;
    let mut unknown = Vec::new();
    for (field, decoded) in typed.nested() {
        if let (Some(input), Some(decoded)) = (value.get(field), decoded) {
            unknown_keys(input, &decoded, field, &mut unknown);
        }
    }
    match unknown.first() {
        Some(path) => Err(ConfigError::Invalid(format!("{at}: unknown key `{path}`"))),
        None => Ok(typed),
    }
}

/// Push the path of each key of `input` that `decoded` lacks. An empty or
/// null value counts as absent, since a decoded default serializes to none.
fn unknown_keys(input: &Value, decoded: &Value, path: &str, out: &mut Vec<String>) {
    match (input, decoded) {
        (Value::Object(input), Value::Object(decoded)) => {
            for (key, value) in input {
                let at = format!("{path}.{key}");
                match decoded.get(key) {
                    Some(inner) => unknown_keys(value, inner, &at, out),
                    None if is_empty(value) => {}
                    None => out.push(at),
                }
            }
        }
        (Value::Array(input), Value::Array(decoded)) => {
            for (i, (value, inner)) in input.iter().zip(decoded).enumerate() {
                unknown_keys(value, inner, &format!("{path}[{i}]"), out);
            }
        }
        _ => {}
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(json: &str) -> Result<Vec<WorkspaceConfig>, String> {
        parse(Some(json.to_string()), None)
            .map(|d| d.entries)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn an_entry_and_the_defaults_parse() {
        let declared = parse(
            Some(
                r#"[{"key":"linear-triage","previousIds":["ws_1"],
                     "repos":[{"url":"https://github.com/acme/ops"}],
                     "scripts":[{"name":"dev","command":"bun dev","port":3000}],
                     "resources":{"requests":{"cpu":"1","memory":"4Gi"}},
                     "owner":{"bot":{"appKey":"ops"}}}]"#
                    .to_string(),
            ),
            Some(r#"{"resources":{"requests":{"cpu":"250m","memory":"1Gi"}}}"#.to_string()),
        )
        .unwrap();
        assert_eq!(declared.entries[0].key, "linear-triage");
        assert!(declared.defaults.resources.is_some());
        assert!(
            parse(None, Some(" ".to_string()))
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn every_flaw_fails_the_load() {
        for (json, expected) in [
            ("{", "not a list"),
            (r#"[{"name":"w"}]"#, "missing field `key`"),
            (r#"[{"key":"Web"}]"#, "is not a key"),
            (r#"[{"key":"w"},{"key":"w"}]"#, "declared twice"),
            (
                r#"[{"key":"w","dockerImg":"x"}]"#,
                "unknown field `dockerImg`",
            ),
            (
                r#"[{"key":"w","scripts":[{"name":"d","command":"c","prot":1}]}]"#,
                "unknown key `scripts[0].prot`",
            ),
            (
                r#"[{"key":"w","resources":{"requests":{"cpu":"1"},"storge":"8Gi"}}]"#,
                "unknown key `resources.storge`",
            ),
            (
                r#"[{"key":"a","previousIds":["ws_1"]},{"key":"b","previousIds":["ws_1"]}]"#,
                "names another workspace",
            ),
            (
                r#"[{"key":"a","previousIds":["ws_b"]},{"key":"b"}]"#,
                "names another",
            ),
            (
                r#"[{"key":"a","previousIds":["ws_repo_1"]}]"#,
                "is not a `ws_` id",
            ),
            (
                r#"[{"key":"a","replacesDefault":true}]"#,
                "exactly one repository",
            ),
            (
                r#"[{"key":"a","repos":[{"url":"acme/web"}]}]"#,
                "not an absolute",
            ),
            (
                r#"[{"key":"a","envVars":{"HTTPS_PROXY":"x"}}]"#,
                "which the sandbox reserves",
            ),
            (r#"[{"key":"a","envVars":{"API_TOKEN":"x"}}]"#, "non-secret"),
            (
                r#"[{"key":"a","owner":{"identity":"google"}}]"#,
                "owner is not",
            ),
            (
                r#"[{"key":"a","egressHosts":["*.x.io"]}]"#,
                "egressHosts entry",
            ),
            (
                r#"[{"key":"a","githubPolicy":{"extraRepos":["ci"]}}]"#,
                "`ci`, which is not `owner/name`",
            ),
        ] {
            let error = entries(json).unwrap_err();
            assert!(error.contains(expected), "{json}: {error}");
        }
        let error = parse(None, Some(r#"{"key":"x"}"#.to_string())).unwrap_err();
        assert!(
            error.to_string().contains("WORKSPACE_DEFAULTS_JSON"),
            "{error}"
        );
    }

    #[test]
    fn an_empty_value_inside_a_nested_object_is_not_an_unknown_key() {
        assert!(entries(r#"[{"key":"a","resources":{"requests":{}}}]"#).is_ok());
    }
}

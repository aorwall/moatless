//! An Access policy as Helm, a Workspace or a `LOOP.md` writes it.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_json::Value as Json;

use crate::lever::{LeverKey, Value, legacy_secrets};

/// The levers one policy sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PolicyBody {
    pub(crate) levers: BTreeMap<LeverKey, Value>,
    /// A warning per deprecated value it was written with, for the loader to log.
    deprecations: Vec<String>,
}

impl PolicyBody {
    /// Parse a policy body: lever keys, each either at the top level
    /// (`services`) or under its group (`budget: {cpu}`).
    pub fn parse(json: &Json) -> Result<PolicyBody, PolicyError> {
        let Json::Object(entries) = json else {
            return Err(PolicyError::NotABody);
        };
        let mut body = PolicyBody::default();
        for (key, value) in entries {
            if let Some(lever) = LeverKey::at(key).filter(|_| !key.contains('.')) {
                body.set(lever, value)?;
                continue;
            }
            if !LeverKey::is_group(key) {
                return Err(PolicyError::UnknownLever(key.clone()));
            }
            let Json::Object(group) = value else {
                return Err(PolicyError::BadValue {
                    lever: key.clone(),
                    reason: "is not a map of levers".to_string(),
                });
            };
            for (inner, value) in group {
                let path = format!("{key}.{inner}");
                let lever = LeverKey::at(&path).ok_or(PolicyError::UnknownLever(path))?;
                body.set(lever, value)?;
            }
        }
        Ok(body)
    }

    fn set(&mut self, lever: LeverKey, json: &Json) -> Result<(), PolicyError> {
        if lever == LeverKey::Secrets
            && let Some((value, warning)) = legacy_secrets(json)
        {
            self.levers.insert(lever, value);
            self.deprecations.push(warning);
            return Ok(());
        }
        let value = Value::parse(lever, json).map_err(|reason| PolicyError::BadValue {
            lever: lever.path().to_string(),
            reason,
        })?;
        self.levers.insert(lever, value);
        Ok(())
    }

    /// The setting this body gives `lever`, if it names it.
    pub fn lever(&self, lever: LeverKey) -> Option<&Value> {
        self.levers.get(&lever)
    }

    /// A body that sets only `levers`.
    pub fn of(levers: impl IntoIterator<Item = (LeverKey, Value)>) -> PolicyBody {
        PolicyBody {
            levers: levers.into_iter().collect(),
            deprecations: Vec::new(),
        }
    }

    /// Why each deprecated value it was written with still loads.
    pub fn deprecations(&self) -> &[String] {
        &self.deprecations
    }
}

impl<'de> Deserialize<'de> for PolicyBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let json = Json::deserialize(deserializer)?;
        PolicyBody::parse(&json).map_err(serde::de::Error::custom)
    }
}

/// Why a policy, or the set of them, does not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyError {
    NotABody,
    UnknownLever(String),
    BadValue {
        lever: String,
        reason: String,
    },
    BadName(String),
    UnknownPolicy {
        name: String,
        named_by: String,
    },
    UnknownProfile {
        policy: String,
        profile: String,
    },
    UnknownService {
        policy: String,
        service: String,
    },
    /// A policy a Workspace or Loop names whose `profiles` mixes Sealed and
    /// Trusted ones; `trusted` is `None` for `any`.
    MixedProfiles {
        policy: String,
        named_by: String,
        sealed: Vec<String>,
        trusted: Option<Vec<String>>,
    },
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PolicyError::NotABody => write!(f, "a policy is a map of levers"),
            PolicyError::UnknownLever(path) => write!(f, "`{path}` is not a lever"),
            PolicyError::BadValue { lever, reason } => write!(f, "`{lever}` {reason}"),
            PolicyError::BadName(name) => write!(
                f,
                "`{name}` is not a policy name: lowercase letters, digits and `-`"
            ),
            PolicyError::UnknownPolicy { name, named_by } => write!(
                f,
                "{named_by} names policy `{name}`, which accessPolicies.policies does not define"
            ),
            PolicyError::UnknownProfile { policy, profile } => write!(
                f,
                "policy `{policy}` lists profile `{profile}`, which sandboxProfiles does not define"
            ),
            PolicyError::UnknownService { policy, service } => write!(
                f,
                "policy `{policy}` lists service `{service}`, which serviceProxies does not define"
            ),
            PolicyError::MixedProfiles {
                policy,
                named_by,
                sealed,
                trusted,
            } => {
                let sealed = sealed.join(", ");
                match trusted {
                    Some(trusted) => write!(
                        f,
                        "policy `{policy}`, which {named_by} names, lists Sealed profiles \
                         ({sealed}) beside Trusted ones ({}): a policy a Workspace or Loop \
                         names lists only Sealed or only Trusted profiles",
                        trusted.join(", ")
                    ),
                    None => write!(
                        f,
                        "policy `{policy}`, which {named_by} names, allows any profile, \
                         Sealed ones ({sealed}) included: a policy a Workspace or Loop names \
                         lists only Sealed or only Trusted profiles"
                    ),
                }
            }
        }
    }
}

impl std::error::Error for PolicyError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_lever_is_set_at_the_top_level_or_under_its_group() {
        let body = PolicyBody::parse(&json!({
            "services": ["grafana"],
            "audience": {"read": "team"},
            "sourceControl": {"capabilities": ["push"]},
        }))
        .expect("parses");
        assert!(body.lever(LeverKey::Services).is_some());
        assert!(body.lever(LeverKey::AudienceRead).is_some());
        assert!(body.lever(LeverKey::AudienceDrive).is_none());
        assert!(body.lever(LeverKey::Capabilities).is_some());
    }

    #[test]
    fn an_unknown_lever_fails_with_its_path() {
        let top = PolicyBody::parse(&json!({"default": "open"}));
        assert_eq!(top, Err(PolicyError::UnknownLever("default".into())));
        let inner = PolicyBody::parse(&json!({"budget": {"outwardWrites": 200}}));
        assert_eq!(
            inner,
            Err(PolicyError::UnknownLever("budget.outwardWrites".into()))
        );
    }

    #[test]
    fn a_dotted_key_is_not_a_lever() {
        let body = PolicyBody::parse(&json!({"audience.read": "team"}));
        assert_eq!(body, Err(PolicyError::UnknownLever("audience.read".into())));
    }

    #[test]
    fn secrets_takes_scopes_and_reads_a_deprecated_word_as_its_scopes() {
        let scopes = |body: &PolicyBody| {
            body.lever(LeverKey::Secrets)
                .map(|v| v.display(LeverKey::Secrets))
        };
        let listed = PolicyBody::parse(&json!({"secrets": ["team", "task"]})).expect("parses");
        assert_eq!(scopes(&listed).as_deref(), Some("task, team"));
        assert!(listed.deprecations().is_empty());
        for (word, read) in [("none", "none"), ("network", "task")] {
            let body = PolicyBody::parse(&json!({"secrets": word})).expect("parses");
            assert_eq!(scopes(&body).as_deref(), Some(read), "{word}");
            assert_eq!(body.deprecations().len(), 1, "{word}");
        }
        assert!(PolicyBody::parse(&json!({"secrets": ["global"]})).is_err());
        assert!(PolicyBody::parse(&json!({"secrets": "plain"})).is_err());
    }

    #[test]
    fn a_removed_lever_is_refused_like_any_unknown_key() {
        for (body, path) in [
            (json!({"tasks": {"read": "tree"}}), "tasks"),
            (json!({"tasks": {"write": "task"}}), "tasks"),
            (
                json!({"sourceControl": {"repositories": "registered"}}),
                "sourceControl.repositories",
            ),
        ] {
            assert_eq!(
                PolicyBody::parse(&body),
                Err(PolicyError::UnknownLever(path.into())),
                "{body}"
            );
        }
    }

    #[test]
    fn extends_is_not_a_lever() {
        let body = PolicyBody::parse(&json!({"extends": "base"}));
        assert_eq!(body, Err(PolicyError::UnknownLever("extends".into())));
    }
}

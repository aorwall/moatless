//! The Task access value a sandbox carries, and its stored form.

use serde_json::{Value as Json, json};

use crate::lever::{LeverKey, Levers, Names, Value};
use crate::operation::SecretScope;

/// The `version` of [`TaskAccess::to_stored`]'s encoding.
const STORED_VERSION: u64 = 1;

/// What one task may do.
///
/// The fields are private so that no other crate can build or widen one; it
/// comes only from [`TaskAccess::open`], [`TaskAccess::of_profile`],
/// [`crate::compile`] or [`TaskAccess::from_stored`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAccess {
    /// The Sandbox profile it was taken from, for [`crate::explain`].
    pub(crate) profile: Option<String>,
    pub(crate) sealed: Option<Sealed>,
    /// Every lever's setting; unrestricted on a value no policy compiled.
    pub(crate) levers: Levers,
}

/// What a sealed profile still lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sealed {
    pub(crate) service_proxy: bool,
}

/// The facts about a Sandbox profile that Task access is taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile<'a> {
    pub name: &'a str,
    /// The profile's egress zone is `sealed`.
    pub sealed: bool,
    /// The zone's gateway relays `/proxy/{service}`: its `egress.services`
    /// is not empty.
    pub services: bool,
}

impl TaskAccess {
    /// The access of a task whose Sandbox profile is not sealed: every
    /// operation today's access control allows.
    pub fn open() -> Self {
        Self {
            profile: None,
            sealed: None,
            levers: Levers::widest(),
        }
    }

    /// The access a task takes from its Workspace's Sandbox profile; `None`
    /// when the Workspace names none.
    pub fn of_profile(profile: Option<Profile<'_>>) -> Self {
        let Some(profile) = profile else {
            return Self::open();
        };
        Self {
            profile: Some(profile.name.to_string()),
            sealed: profile.sealed.then_some(Sealed {
                service_proxy: profile.services,
            }),
            levers: Levers::widest(),
        }
    }

    /// The value's name in the decision log: `sealed` or `open`.
    pub fn name(&self) -> &'static str {
        if self.sealed.is_some() {
            "sealed"
        } else {
            "open"
        }
    }

    pub fn is_sealed(&self) -> bool {
        self.sealed.is_some()
    }

    /// The Sandbox profile it was compiled or taken from.
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// The profile a sealed access was taken from; `None` when it is open.
    pub fn sealed_profile(&self) -> Option<&str> {
        self.sealed
            .map(|_| self.profile.as_deref().unwrap_or_default())
    }

    pub fn levers(&self) -> &Levers {
        &self.levers
    }

    /// The scopes its `secrets` lever lists, in the precedence a key resolves
    /// by; a scope left out is skipped, not just lowered.
    pub fn secret_scopes(&self) -> Vec<SecretScope> {
        let Value::Set(names) = self.levers.get(LeverKey::Secrets) else {
            return Vec::new();
        };
        SecretScope::ALL
            .into_iter()
            .filter(|scope| names.contains(scope.as_str()))
            .collect()
    }

    /// The Linear team keys it reaches.
    pub fn linear_teams(&self) -> Names {
        self.places(LeverKey::Linear)
    }

    /// The Slack channel names it posts new messages to.
    pub fn slack_channels(&self) -> Names {
        self.places(LeverKey::Slack)
    }

    /// A [`Value::Unset`] lever reads as `any` on a Trusted access and none on
    /// a Sealed one.
    fn places(&self, key: LeverKey) -> Names {
        match self.levers.get(key) {
            Value::Set(names) => names.clone(),
            _ if self.sealed.is_some() => Names::Only(Default::default()),
            _ => Names::Any,
        }
    }

    /// The JSON `tasks.access` holds.
    pub fn to_stored(&self) -> Json {
        json!({
            "levers": self.levers.to_stored(),
            "profile": self.profile,
            "sealed": self.sealed.map(|s| json!({"serviceProxy": s.service_proxy})),
            "version": STORED_VERSION,
        })
    }

    /// Read [`Self::to_stored`]'s JSON back.
    pub fn from_stored(stored: &Json) -> Result<TaskAccess, String> {
        match stored.get("version").and_then(Json::as_u64) {
            Some(STORED_VERSION) => {}
            other => return Err(format!("stored access has version {other:?}, not 1")),
        }
        let profile = match stored.get("profile") {
            None | Some(Json::Null) => None,
            Some(Json::String(name)) => Some(name.clone()),
            Some(_) => return Err("stored access names a profile that is not a string".into()),
        };
        let sealed = match stored.get("sealed") {
            None | Some(Json::Null) => None,
            Some(sealed) => Some(Sealed {
                service_proxy: sealed
                    .get("serviceProxy")
                    .and_then(Json::as_bool)
                    .ok_or("stored access is sealed without serviceProxy")?,
            }),
        };
        let levers = Levers::from_stored(stored.get("levers").unwrap_or(&Json::Null))?;
        Ok(TaskAccess {
            profile,
            sealed,
            levers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lever::{LeverKey, Value};

    fn sealed() -> TaskAccess {
        TaskAccess::of_profile(Some(Profile {
            name: "obs",
            sealed: true,
            services: true,
        }))
    }

    #[test]
    fn a_stored_access_reads_back_equal() {
        let mut access = sealed();
        let services = Value::parse(LeverKey::Services, &json!(["grafana"])).expect("parses");
        access.levers.set(LeverKey::Services, services);
        for access in [TaskAccess::open(), access] {
            assert_eq!(TaskAccess::from_stored(&access.to_stored()), Ok(access));
        }
    }

    #[test]
    fn a_stored_access_of_another_version_is_refused() {
        let mut stored = TaskAccess::open().to_stored();
        stored["version"] = json!(2);
        assert!(TaskAccess::from_stored(&stored).is_err());
    }
}

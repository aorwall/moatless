//! The Task access value a sandbox carries, and its stored form.

use serde_json::{Value as Json, json};

use crate::lever::{LeverKey, Levers, Names, Value};
use crate::operation::{SecretScope, SourceControlCapability, SourceControlProxy};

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
    /// Compiled with at least one policy among its sources, so a widest
    /// lever is one a policy granted rather than one nothing narrowed.
    pub(crate) from_policy: bool,
}

/// What a sealed profile still lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sealed {
    pub(crate) service_proxy: bool,
    /// The profile lists `git`: clone, fetch and push through `/git`.
    pub(crate) git: bool,
    /// The profile lists `pullRequests`: the typed pull request routes.
    pub(crate) pull_requests: bool,
}

impl Sealed {
    /// Whether the profile lists `proxy`; never a raw provider API.
    pub(crate) fn lists(self, proxy: SourceControlProxy) -> bool {
        match proxy {
            SourceControlProxy::Git => self.git,
            SourceControlProxy::PullRequests => self.pull_requests,
            SourceControlProxy::GitHub | SourceControlProxy::Forgejo => false,
        }
    }
}

/// A Task access's `delegate` levers; `None` is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelegateLimits {
    /// The most ancestors a Task may have.
    pub depth: Option<u64>,
    /// The most children a Task's parent may have, closed ones included.
    pub children: Option<u64>,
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
    /// The proxies its `sourceControl` lists; read only when `sealed`.
    pub source_control: &'a [SourceControlProxy],
}

impl TaskAccess {
    /// The access of a task whose Sandbox profile is not sealed: every
    /// operation today's access control allows.
    pub fn open() -> Self {
        Self {
            profile: None,
            sealed: None,
            levers: Levers::widest(),
            from_policy: false,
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
                git: profile.source_control.contains(&SourceControlProxy::Git),
                pull_requests: profile
                    .source_control
                    .contains(&SourceControlProxy::PullRequests),
            }),
            levers: Levers::widest(),
            from_policy: false,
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

    /// Whether a policy granted `key` its widest setting. Open access, which
    /// no policy compiled, holds every lever at its widest and grants none.
    pub fn policy_grants(&self, key: LeverKey) -> bool {
        self.from_policy && *self.levers.get(key) == Value::widest(key)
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

    /// Whether its `sourceControl.capabilities` lists `capability`.
    pub fn has_capability(&self, capability: SourceControlCapability) -> bool {
        matches!(self.levers.get(LeverKey::Capabilities), Value::Set(names) if names.contains(capability.as_str()))
    }

    /// Its `delegate.depth` and `delegate.children` limits.
    pub fn delegate_limits(&self) -> DelegateLimits {
        let limit = |key| match self.levers.get(key) {
            Value::Limit(n) => *n,
            _ => None,
        };
        DelegateLimits {
            depth: limit(LeverKey::DelegateDepth),
            children: limit(LeverKey::DelegateChildren),
        }
    }

    /// The Linear team keys it reaches.
    pub fn linear_teams(&self) -> Names {
        self.places(LeverKey::Linear)
    }

    /// The Slack channel names it posts new messages to.
    pub fn slack_channels(&self) -> Names {
        self.places(LeverKey::Slack)
    }

    /// A [`Value::Unset`] lever reads as `any` on a Trusted access. A Sealed
    /// one reaches only names some policy listed: unset and `any` are none.
    fn places(&self, key: LeverKey) -> Names {
        match (self.sealed.is_some(), self.levers.get(key)) {
            (false, Value::Set(names)) => names.clone(),
            (false, _) => Names::Any,
            (true, Value::Set(Names::Only(names))) => Names::Only(names.clone()),
            (true, _) => Names::Only(Default::default()),
        }
    }

    /// The JSON `tasks.access` holds.
    pub fn to_stored(&self) -> Json {
        json!({
            "levers": self.levers.to_stored(),
            "fromPolicy": self.from_policy,
            "profile": self.profile,
            "sealed": self.sealed.map(|s| {
                let listed: Vec<&str> = [
                    (SourceControlProxy::Git, s.git),
                    (SourceControlProxy::PullRequests, s.pull_requests),
                ]
                .into_iter()
                .filter_map(|(proxy, listed)| listed.then_some(proxy.as_str()))
                .collect();
                json!({"serviceProxy": s.service_proxy, "sourceControl": listed})
            }),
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
                git: stored_lists(sealed, SourceControlProxy::Git),
                pull_requests: stored_lists(sealed, SourceControlProxy::PullRequests),
            }),
        };
        let levers = Levers::from_stored(stored.get("levers").unwrap_or(&Json::Null))?;
        // A row stored before the key reads as open: it widens nothing.
        let from_policy = stored
            .get("fromPolicy")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        Ok(TaskAccess {
            profile,
            sealed,
            levers,
            from_policy,
        })
    }
}

/// A row stored before profiles listed proxies has no `sourceControl`, and
/// reads as listing none, which is what its profile gave it.
fn stored_lists(sealed: &Json, proxy: SourceControlProxy) -> bool {
    sealed
        .get("sourceControl")
        .and_then(Json::as_array)
        .is_some_and(|listed| listed.iter().any(|p| p.as_str() == Some(proxy.as_str())))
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
            source_control: &[SourceControlProxy::Git],
        }))
    }

    #[test]
    fn a_stored_access_reads_back_equal() {
        let mut access = sealed();
        let services = Value::parse(LeverKey::Services, &json!(["grafana"])).expect("parses");
        access.levers.set(LeverKey::Services, services);
        let mut compiled = TaskAccess::open();
        compiled.from_policy = true;
        for access in [TaskAccess::open(), access, compiled] {
            assert_eq!(TaskAccess::from_stored(&access.to_stored()), Ok(access));
        }
    }

    #[test]
    fn a_sealed_access_stored_before_profiles_listed_proxies_reaches_none() {
        let mut stored = sealed().to_stored();
        stored["sealed"]
            .as_object_mut()
            .expect("sealed")
            .remove("sourceControl");
        let read = TaskAccess::from_stored(&stored).expect("reads");
        assert_eq!(
            read.sealed.map(|s| (s.git, s.pull_requests)),
            Some((false, false))
        );
    }

    #[test]
    fn only_a_policy_grants_a_lever_open_access_holds_widest() {
        assert!(!TaskAccess::open().policy_grants(LeverKey::FeedbackRead));
        let mut compiled = TaskAccess::open();
        compiled.from_policy = true;
        assert!(compiled.policy_grants(LeverKey::FeedbackRead));
        let mut stored = compiled.to_stored();
        stored.as_object_mut().expect("object").remove("fromPolicy");
        let read = TaskAccess::from_stored(&stored).expect("reads");
        assert!(!read.policy_grants(LeverKey::FeedbackRead));
    }

    #[test]
    fn a_stored_access_of_another_version_is_refused() {
        let mut stored = TaskAccess::open().to_stored();
        stored["version"] = json!(2);
        assert!(TaskAccess::from_stored(&stored).is_err());
    }
}

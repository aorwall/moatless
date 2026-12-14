//! The Task access value a sandbox carries, and its stored form.

use serde_json::{Value as Json, json};

use crate::lever::{BOT_PROVIDER_TOKENS, LeverKey, Levers, Names, Value};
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
    /// A Trusted profile's `sourceControl`, the only proxies its tasks reach;
    /// `None` when the profile leaves the key out (every proxy) or is Sealed.
    pub(crate) proxies: Option<Vec<SourceControlProxy>>,
    /// Every lever's setting; unrestricted on a value no policy compiled.
    pub(crate) levers: Levers,
    /// Compiled with at least one policy among its sources, so a widest
    /// lever is one a policy granted rather than one nothing narrowed.
    pub(crate) from_policy: bool,
}

/// What a sealed profile still lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sealed {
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
    /// The most open children a Task's parent may have.
    pub children: Option<u64>,
}

/// The facts about a Sandbox profile that Task access is taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile<'a> {
    pub name: &'a str,
    /// The profile's egress zone is `sealed`.
    pub sealed: bool,
    /// The proxies its `sourceControl` lists; `None` when it leaves the key
    /// out, so a Sealed profile reaches no proxy and a Trusted one every proxy.
    pub source_control: Option<&'a [SourceControlProxy]>,
}

impl TaskAccess {
    /// The access of a task whose Sandbox profile is not sealed: every
    /// operation today's access control allows.
    pub fn open() -> Self {
        Self {
            profile: None,
            sealed: None,
            proxies: None,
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
        let listed = profile.source_control.unwrap_or_default();
        Self {
            profile: Some(profile.name.to_string()),
            sealed: profile.sealed.then_some(Sealed {
                git: listed.contains(&SourceControlProxy::Git),
                pull_requests: listed.contains(&SourceControlProxy::PullRequests),
            }),
            proxies: profile
                .source_control
                .filter(|_| !profile.sealed)
                .map(<[_]>::to_vec),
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

    /// Whether a policy's `credentials` lever lists `botProviderTokens`. Open
    /// access holds every lever at its widest, so it requires `from_policy`.
    pub fn writes_bot_provider_tokens(&self) -> bool {
        self.from_policy
            && matches!(self.levers.get(LeverKey::Credentials), Value::Set(names) if names.contains(BOT_PROVIDER_TOKENS))
    }

    /// Whether a Trusted task's profile lets it reach `proxy`; a Sealed task's
    /// proxies are [`crate::decide`]'s sealed arms' to judge.
    pub fn reaches(&self, proxy: SourceControlProxy) -> bool {
        self.proxies
            .as_ref()
            .is_none_or(|listed| listed.contains(&proxy))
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

    /// The logins whose linked writers it reads unwrapped: `any` is every
    /// linked writer, as a Trusted task with no policy listing one reads.
    pub fn trusted_senders(&self) -> Names {
        self.places(LeverKey::TrustedSenders)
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
                json!({"sourceControl": listed})
            }),
            "sourceControl": self.proxies.as_ref().map(|listed| {
                listed.iter().map(|p| p.as_str()).collect::<Vec<_>>()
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
                git: stored_lists(sealed, SourceControlProxy::Git),
                pull_requests: stored_lists(sealed, SourceControlProxy::PullRequests),
            }),
        };
        // A row stored before Trusted profiles listed proxies reaches every one.
        let proxies = match stored.get("sourceControl") {
            None | Some(Json::Null) => None,
            Some(listed) => Some(
                SourceControlProxy::ALL
                    .into_iter()
                    .filter(|&proxy| stored_lists_in(listed, proxy))
                    .collect(),
            ),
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
            proxies,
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
        .is_some_and(|listed| stored_lists_in(listed, proxy))
}

fn stored_lists_in(listed: &Json, proxy: SourceControlProxy) -> bool {
    listed
        .as_array()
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
            source_control: Some(&[SourceControlProxy::Git]),
        }))
    }

    #[test]
    fn a_stored_access_reads_back_equal() {
        let mut access = sealed();
        let delegate = Value::parse(LeverKey::DelegateDepth, &json!(2)).expect("parses");
        access.levers.set(LeverKey::DelegateDepth, delegate);
        let mut compiled = TaskAccess::open();
        compiled.from_policy = true;
        let trusted = TaskAccess::of_profile(Some(Profile {
            name: "open-internet",
            sealed: false,
            source_control: Some(&[SourceControlProxy::PullRequests]),
        }));
        for access in [TaskAccess::open(), access, compiled, trusted] {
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
    fn a_trusted_profile_limits_proxies_only_when_it_lists_them() {
        let trusted = |source_control| {
            TaskAccess::of_profile(Some(Profile {
                name: "open-internet",
                sealed: false,
                source_control,
            }))
        };
        let none = trusted(Some(&[]));
        let unlisted = trusted(None);
        for proxy in SourceControlProxy::ALL {
            assert!(!none.reaches(proxy), "{proxy:?}");
            assert!(unlisted.reaches(proxy), "{proxy:?}");
        }
        let mut stored = none.to_stored();
        stored
            .as_object_mut()
            .expect("object")
            .remove("sourceControl");
        let read = TaskAccess::from_stored(&stored).expect("reads");
        assert!(
            read.reaches(SourceControlProxy::Git),
            "a row stored before the key"
        );
    }

    #[test]
    fn only_a_policy_grants_a_lever_open_access_holds_widest() {
        assert!(!TaskAccess::open().policy_grants(LeverKey::FeedbackHandle));
        let mut compiled = TaskAccess::open();
        compiled.from_policy = true;
        assert!(compiled.policy_grants(LeverKey::FeedbackHandle));
        let mut stored = compiled.to_stored();
        stored.as_object_mut().expect("object").remove("fromPolicy");
        let read = TaskAccess::from_stored(&stored).expect("reads");
        assert!(!read.policy_grants(LeverKey::FeedbackHandle));
    }

    #[test]
    fn a_stored_access_of_another_version_is_refused() {
        let mut stored = TaskAccess::open().to_stored();
        stored["version"] = json!(2);
        assert!(TaskAccess::from_stored(&stored).is_err());
    }
}

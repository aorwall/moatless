//! Compiling a Task's access: the meet of every policy that bounds it, and
//! the Sandbox profile it runs on.

use crate::access::{Profile, Sealed, TaskAccess};
use crate::lever::{LeverKey, Levers, Names, Value};
use crate::operation::SourceControlProxy;
use crate::policies::Resolved;

/// One policy a Task's access meets, labelled for a refusal and `explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// What it is: `ceiling`, `workspace member`, `parent task`.
    pub label: String,
    pub levers: Levers,
    /// Whether the profile the Task runs on must be in this source's
    /// `profiles` however it is picked, a role default included.
    pub pins_profile: bool,
    /// A policy, rather than the ceiling or a parent's access: only these
    /// make a widest lever a grant, see [`TaskAccess::policy_grants`].
    pub(crate) policy: bool,
}

impl Source {
    pub fn policy(label: impl Into<String>, policy: &Resolved) -> Source {
        Source {
            label: label.into(),
            levers: policy.levers().clone(),
            pins_profile: false,
            policy: true,
        }
    }

    /// The deployment `ceiling`, which narrows only the levers it names: an
    /// unset `linear` or `slack` there reads as `any`, rather than as the
    /// none a Sealed Task's meet would take it for.
    pub fn ceiling(policy: &Resolved) -> Source {
        let mut levers = policy.levers().clone();
        unset_places_as_any(&mut levers);
        Source {
            label: "ceiling".to_string(),
            levers,
            pins_profile: false,
            policy: false,
        }
    }

    /// The stored access of the Task that creates this one, on every lever.
    /// A Sealed parent allows only its own profile, none when unresolved,
    /// rather than every one its policies list, which may be Trusted. A
    /// Trusted parent's unset place lever reads as `any`.
    pub fn parent(label: impl Into<String>, access: &TaskAccess) -> Source {
        let mut levers = access.levers.clone();
        match access.sealed_profile() {
            Some(own) => {
                let own = Some(own).filter(|p| !p.is_empty()).map(str::to_string);
                levers.set(
                    LeverKey::Profiles,
                    Value::Set(Names::Only(own.into_iter().collect())),
                );
            }
            None => unset_places_as_any(&mut levers),
        }
        Source {
            label: label.into(),
            levers,
            pins_profile: true,
            policy: false,
        }
    }

    fn allows_profile(&self, profile: Option<&str>) -> bool {
        match (self.levers.get(LeverKey::Profiles), profile) {
            (Value::Set(Names::Only(names)), Some(name)) => names.contains(name),
            (Value::Set(Names::Only(_)), None) => false,
            _ => true,
        }
    }
}

/// Why a Task's sources leave it nothing to run with, or nothing to run on
/// the profile it would run on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    pub reason: Unrunnable,
    /// Each source and the profiles it allows.
    pub profiles: Vec<(String, String)>,
}

/// What [`CompileError`] refuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unrunnable {
    /// The meet allows no profile.
    NoProfile,
    /// The profile the Task would run on, which the meet, or a source that
    /// pins it, does not allow.
    Outside(String),
    /// The Task would run on no profile, and a source that pins it lists
    /// some.
    Unprofiled,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.reason {
            Unrunnable::NoProfile => {
                f.write_str("no Sandbox profile is allowed by every policy this task meets:")?;
            }
            Unrunnable::Outside(profile) => write!(
                f,
                "the Sandbox profile {profile} this task runs on is not allowed by every policy it meets:"
            )?,
            Unrunnable::Unprofiled => f.write_str(
                "this task runs on no Sandbox profile, which a policy it meets does not allow:",
            )?,
        }
        for (label, allows) in &self.profiles {
            write!(f, " {label} allows {allows};")?;
        }
        Ok(())
    }
}

impl std::error::Error for CompileError {}

/// The profile a Task's pod runs on by today's rules, which compiling does
/// not change yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Today<'s> {
    /// The Workspace names it, so a meet that does not allow it refuses:
    /// the pod would run there whatever the stored access says.
    Workspace(&'s str),
    /// The role default, for a Workspace that names none.
    RoleDefault(&'s str),
    None,
}

impl<'s> Today<'s> {
    pub fn profile(self) -> Option<&'s str> {
        match self {
            Today::Workspace(name) | Today::RoleDefault(name) => Some(name),
            Today::None => None,
        }
    }
}

/// The levers whose unset reads by isolation class.
const PLACE_KEYS: [LeverKey; 3] = [LeverKey::Linear, LeverKey::Slack, LeverKey::TrustedSenders];

/// `levers` with each unset place lever read as `any`, as a Trusted Task reads it.
fn unset_places_as_any(levers: &mut Levers) {
    for key in PLACE_KEYS {
        if matches!(levers.get(key), Value::Unset) {
            levers.set(key, Value::Set(Names::Any));
        }
    }
}

/// A Sealed Task's reach on the place lever `key`: a source leaving it unset
/// gives none, and `any` alone grants nothing, so only a policy naming a team
/// or channel grants one and no Trusted `any` widens it.
fn sealed_places(sources: &[Source], key: LeverKey) -> Value {
    let reach = sources
        .iter()
        .fold(Names::Any, |acc, s| match s.levers.get(key) {
            Value::Set(names) => acc.meet(names),
            _ => Names::Only(Default::default()),
        });
    Value::Set(match reach {
        Names::Any => Names::Only(Default::default()),
        listed => listed,
    })
}

/// The meet of `sources`, and the Sandbox profile it runs on.
///
/// `today`'s profile when the meet allows it, else its single profile, else
/// none, sealed if any it allows or `today`'s is. Refuses a meet allowing no
/// profile, one that does not allow the Workspace's, and `today`'s outside a
/// source that pins it; one `facts` does not know is never picked.
pub fn compile<'a>(
    sources: &[Source],
    today: Today<'_>,
    facts: impl Fn(&str) -> Option<Profile<'a>>,
) -> Result<TaskAccess, CompileError> {
    let mut levers = sources
        .iter()
        .fold(Levers::widest(), |acc, s| acc.meet(&s.levers));
    let allowed = match levers.get(LeverKey::Profiles) {
        Value::Set(names) => names.clone(),
        _ => Names::Any,
    };
    let allows = |name: &str| match &allowed {
        Names::Any => true,
        Names::Only(names) => names.contains(name),
    };
    let pinned = |profile| {
        sources
            .iter()
            .all(|s| !s.pins_profile || s.allows_profile(profile))
    };
    let reason = match today {
        Today::Workspace(name) if !allows(name) => Some(Unrunnable::Outside(name.to_string())),
        _ if matches!(&allowed, Names::Only(names) if names.is_empty()) => {
            Some(Unrunnable::NoProfile)
        }
        Today::RoleDefault(name) if !pinned(Some(name)) => {
            Some(Unrunnable::Outside(name.to_string()))
        }
        Today::None if !pinned(None) => Some(Unrunnable::Unprofiled),
        _ => None,
    };
    if let Some(reason) = reason {
        return Err(CompileError {
            reason,
            profiles: sources
                .iter()
                .map(|s| {
                    (
                        s.label.clone(),
                        s.levers.get(LeverKey::Profiles).display(LeverKey::Profiles),
                    )
                })
                .collect(),
        });
    }
    let candidates: Vec<Profile<'a>> = match &allowed {
        Names::Only(names) => names.iter().filter_map(|n| facts(n)).collect(),
        Names::Any => Vec::new(),
    };
    let current = today.profile();
    let picked =
        current
            .filter(|name| allows(name))
            .and_then(&facts)
            .or(match candidates.as_slice() {
                [single] => Some(*single),
                _ => None,
            });
    // The pod runs on `today`'s profile whatever is picked, so a sealed one
    // seals the access too.
    let mut possible = match picked {
        Some(profile) => vec![profile],
        None => candidates,
    };
    if let Some(current) = current.and_then(&facts)
        && picked.map(|p| p.name) != Some(current.name)
    {
        possible.push(current);
    }
    // A proxy only every possible sealed profile lists, rather than any one:
    // the pod may land on the profile that leaves it out.
    let lists = |proxy| {
        possible
            .iter()
            .filter(|p| p.sealed)
            .all(|p| p.source_control.unwrap_or_default().contains(&proxy))
    };
    let sealed = possible.iter().any(|p| p.sealed).then(|| Sealed {
        git: lists(SourceControlProxy::Git),
        pull_requests: lists(SourceControlProxy::PullRequests),
    });
    let listing: Vec<&[SourceControlProxy]> =
        possible.iter().filter_map(|p| p.source_control).collect();
    let proxies = (sealed.is_none() && !listing.is_empty()).then(|| {
        SourceControlProxy::ALL
            .into_iter()
            .filter(|proxy| listing.iter().all(|listed| listed.contains(proxy)))
            .collect()
    });
    if sealed.is_some() {
        for key in PLACE_KEYS {
            levers.set(key, sealed_places(sources, key));
        }
    }
    // Stored as unset when it grants what unset grants, so that only a Task
    // whose policies name a sender needs a reader that knows the lever.
    let senders = levers.get(LeverKey::TrustedSenders);
    let as_unset = match (&sealed, senders) {
        (None, Value::Set(Names::Any)) => true,
        (Some(_), Value::Set(Names::Only(names))) => names.is_empty(),
        _ => false,
    };
    if as_unset {
        levers.set(LeverKey::TrustedSenders, Value::Unset);
    }
    Ok(TaskAccess {
        profile: picked.map(|p| p.name.to_string()),
        sealed,
        proxies,
        levers,
        from_policy: sources.iter().any(|s| s.policy),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const PROFILES: [Profile<'static>; 3] = [
        Profile {
            name: "nonprod",
            sealed: false,
            source_control: None,
        },
        Profile {
            name: "reader",
            sealed: false,
            source_control: None,
        },
        Profile {
            name: "obs",
            sealed: true,
            source_control: Some(&[]),
        },
    ];

    fn facts(name: &str) -> Option<Profile<'static>> {
        PROFILES.iter().copied().find(|p| p.name == name)
    }

    /// A source setting only `profiles` (`None` leaves it unrestricted).
    fn source(label: &str, profiles: Option<&[&str]>) -> Source {
        let mut levers = Levers::widest();
        if let Some(p) = profiles {
            levers.set(
                LeverKey::Profiles,
                Value::parse(LeverKey::Profiles, &json!(p)).expect("parses"),
            );
        }
        Source {
            label: label.to_string(),
            levers,
            pins_profile: false,
            policy: true,
        }
    }

    #[test]
    fn a_widest_lever_is_a_grant_only_when_a_policy_compiled_it() {
        let granted = compile(&[source("member", None)], Today::None, facts).expect("compiles");
        assert!(granted.policy_grants(LeverKey::FeedbackHandle));
        let ceiling = Source {
            policy: false,
            ..source("ceiling", None)
        };
        let open = compile(&[ceiling], Today::None, facts).expect("compiles");
        assert!(!open.policy_grants(LeverKey::FeedbackHandle));
        assert!(
            !compile(&[], Today::None, facts)
                .expect("compiles")
                .policy_grants(LeverKey::FeedbackHandle)
        );
    }

    struct Case {
        name: &'static str,
        sources: Vec<Source>,
        today: Today<'static>,
        profile: Option<&'static str>,
        sealed: bool,
    }

    #[test]
    fn the_profile_is_todays_choice_when_allowed_else_the_single_one() {
        let cases = [
            Case {
                name: "open sources keep today's choice",
                sources: vec![source("ceiling", None), source("role", None)],
                today: Today::RoleDefault("reader"),
                profile: Some("reader"),
                sealed: false,
            },
            Case {
                name: "open sources and no choice leave none",
                sources: vec![source("ceiling", None)],
                today: Today::None,
                profile: None,
                sealed: false,
            },
            Case {
                name: "a workspace naming its profile keeps it",
                sources: vec![source("workspace", Some(&["obs"]))],
                today: Today::Workspace("obs"),
                profile: Some("obs"),
                sealed: true,
            },
            Case {
                name: "a role default outside the meet gives way to its single profile",
                sources: vec![
                    source("workspace", Some(&["nonprod", "reader"])),
                    source("member", Some(&["reader", "obs"])),
                ],
                today: Today::RoleDefault("nonprod"),
                profile: Some("reader"),
                sealed: false,
            },
            Case {
                name: "an ambiguous meet picks none but reads sealed if any is",
                sources: vec![source("member", Some(&["reader", "obs"]))],
                today: Today::RoleDefault("nonprod"),
                profile: None,
                sealed: true,
            },
            Case {
                name: "a sealed role default outside the meet seals the access it gives way to",
                sources: vec![source("member", Some(&["nonprod"]))],
                today: Today::RoleDefault("obs"),
                profile: Some("nonprod"),
                sealed: true,
            },
            Case {
                name: "an undefined profile is never picked",
                sources: vec![source("member", Some(&["gone", "reader"]))],
                today: Today::Workspace("gone"),
                profile: Some("reader"),
                sealed: false,
            },
        ];
        for case in cases {
            let access = compile(&case.sources, case.today, facts).expect(case.name);
            assert_eq!(access.profile(), case.profile, "{}", case.name);
            assert_eq!(access.is_sealed(), case.sealed, "{}", case.name);
        }
    }

    fn with_secrets(mut source: Source, scopes: &[&str]) -> Source {
        source.levers.set(
            LeverKey::Secrets,
            Value::parse(LeverKey::Secrets, &json!(scopes)).expect("parses"),
        );
        source
    }

    #[test]
    fn every_lever_is_the_meet_of_the_sources() {
        let sources = [
            with_secrets(source("ceiling", None), &["task", "user"]),
            with_secrets(source("member", None), &["user"]),
            source("loop", None),
        ];
        let access = compile(&sources, Today::None, facts).expect("compiles");
        assert_eq!(
            access.levers().get(LeverKey::Secrets),
            &Value::Set(Names::Only(["user".to_string()].into()))
        );
        let none = compile(&[], Today::None, facts).expect("compiles");
        assert_eq!(none, TaskAccess::open());
    }

    #[test]
    fn a_trusted_access_reaches_only_the_proxies_its_profile_lists() {
        let open_internet = Profile {
            name: "open-internet",
            sealed: false,
            source_control: Some(&[]),
        };
        let facts = |name: &str| {
            (name == "open-internet")
                .then_some(open_internet)
                .or(facts(name))
        };
        let sources = [source("workspace", Some(&["open-internet"]))];
        let access = compile(&sources, Today::Workspace("open-internet"), facts).expect("compiles");
        assert!(!access.reaches(SourceControlProxy::Git));
        let nonprod = [source("workspace", Some(&["nonprod"]))];
        let access = compile(&nonprod, Today::Workspace("nonprod"), facts).expect("compiles");
        assert!(
            access.reaches(SourceControlProxy::Git),
            "nonprod lists none"
        );
    }

    #[test]
    fn a_meet_that_allows_no_profile_is_refused_naming_each_source() {
        let sources = [
            source("workspace prod-logs", Some(&["obs"])),
            source("member", Some(&["nonprod"])),
            source("ceiling", None),
        ];
        let err = compile(&sources, Today::Workspace("obs"), facts).expect_err("no profile");
        let message = err.to_string();
        for expected in [
            "workspace prod-logs allows obs",
            "member allows nonprod",
            "ceiling allows any",
        ] {
            assert!(message.contains(expected), "{message}");
        }
    }

    fn with_linear(mut source: Source, linear: serde_json::Value) -> Source {
        let value = Value::parse(LeverKey::Linear, &linear).expect("parses");
        source.levers.set(LeverKey::Linear, value);
        source
    }

    #[test]
    fn a_sealed_task_reaches_only_teams_a_policy_names_and_no_trusted_any_widens_it() {
        let reach = |sources: &[Source]| {
            compile(sources, Today::Workspace("obs"), facts)
                .expect("compiles")
                .linear_teams()
        };
        let none = Names::Only(Default::default());
        let op = Names::Only(["OP".to_string()].into());
        let workspace = || source("workspace prod-logs", Some(&["obs"]));
        let ceiling = Source::ceiling(&crate::policies::Resolved::base(true));

        // The reviewer's case: the Sealed Workspace policy leaves `linear`
        // unset and the owner's user policy says `any`.
        let user_any = with_linear(source("user", None), json!("any"));
        assert_eq!(reach(&[workspace(), user_any.clone()]), none);
        assert_eq!(
            reach(&[with_linear(workspace(), json!("any")), user_any.clone()]),
            none,
            "`any` alone grants a Sealed task nothing"
        );
        let listed = with_linear(workspace(), json!(["OP"]));
        assert_eq!(reach(&[listed.clone(), user_any, ceiling.clone()]), op);
        assert_eq!(
            reach(&[listed.clone(), source("user", None)]),
            none,
            "a policy leaving it unset takes part in a Sealed task's meet"
        );
        assert_eq!(
            reach(&[listed.clone(), ceiling]),
            op,
            "the ceiling narrows only what it names"
        );
        assert_eq!(
            reach(&[listed, Source::parent("parent", &TaskAccess::open())]),
            op,
            "a Trusted parent's unset reads as any"
        );

        let trusted = compile(&[source("user", None)], Today::None, facts).expect("compiles");
        assert_eq!(
            trusted.linear_teams(),
            Names::Any,
            "a Trusted task keeps unset = any"
        );
    }

    fn with_trusted(mut source: Source, logins: serde_json::Value) -> Source {
        let value = Value::parse(LeverKey::TrustedSenders, &logins).expect("parses");
        source.levers.set(LeverKey::TrustedSenders, value);
        source
    }

    #[test]
    fn trusted_senders_are_the_logins_every_policy_lists_and_unset_reads_by_isolation() {
        let trusted = |sources: &[Source], today| {
            compile(sources, today, facts)
                .expect("compiles")
                .trusted_senders()
        };
        let none = Names::Only(Default::default());
        let only = |logins: &[&str]| Names::Only(logins.iter().map(|l| (*l).to_string()).collect());
        let sealed = Today::Workspace("obs");
        let workspace = with_trusted(
            source("workspace prod-logs", Some(&["obs"])),
            json!(["aorwall", "martsam-fp"]),
        );
        let ceiling = Source::ceiling(&crate::policies::Resolved::base(true));

        assert_eq!(
            trusted(
                &[
                    workspace.clone(),
                    with_trusted(source("user", None), json!(["aorwall", "eve"])),
                    ceiling.clone(),
                ],
                sealed,
            ),
            only(&["aorwall"]),
            "only a login every policy lists, and the ceiling narrows only what it names"
        );
        assert_eq!(
            trusted(&[workspace.clone(), source("user", None)], sealed),
            none,
            "a policy leaving it out takes part in a Sealed task's meet"
        );
        assert_eq!(
            trusted(&[with_trusted(workspace, json!("any"))], sealed),
            none,
            "`any` alone trusts no one on a Sealed task"
        );

        assert_eq!(
            trusted(&[source("user", None)], Today::None),
            Names::Any,
            "a Trusted task no policy sets it on trusts every linked writer"
        );
        assert_eq!(
            trusted(
                &[
                    with_trusted(source("user", None), json!(["aorwall"])),
                    ceiling
                ],
                Today::None,
            ),
            only(&["aorwall"]),
            "a Trusted task whose policy lists senders trusts only them"
        );
    }

    #[test]
    fn only_a_task_whose_policies_name_a_sender_stores_the_lever() {
        let stored = |sources: &[Source], today| {
            let levers = compile(sources, today, facts)
                .expect("compiles")
                .to_stored();
            levers["levers"].get("trustedSenders").cloned()
        };
        let listed = with_trusted(source("user", None), json!(["aorwall"]));
        let sealed = Today::Workspace("obs");
        let workspace = source("workspace prod-logs", Some(&["obs"]));
        let ceiling = Source::ceiling(&crate::policies::Resolved::base(true));

        assert_eq!(
            stored(&[source("user", None), ceiling.clone()], Today::None),
            None
        );
        assert_eq!(
            stored(&[workspace.clone(), source("user", None)], sealed),
            None
        );
        assert_eq!(
            stored(&[listed.clone(), ceiling], Today::None),
            Some(json!(["aorwall"]))
        );
        assert_eq!(
            stored(
                &[with_trusted(workspace, json!(["aorwall"])), listed],
                sealed
            ),
            Some(json!(["aorwall"]))
        );
    }

    fn sealed_parent() -> TaskAccess {
        compile(&[source("workspace a", Some(&["obs"]))], Today::None, facts)
            .expect("parent compiles")
    }

    #[test]
    fn a_child_runs_only_on_a_profile_its_parent_allows() {
        let parent = sealed_parent();
        let cases = [
            (
                Today::Workspace("nonprod"),
                Unrunnable::Outside("nonprod".into()),
            ),
            (
                Today::RoleDefault("reader"),
                Unrunnable::Outside("reader".into()),
            ),
            (Today::None, Unrunnable::Unprofiled),
        ];
        for (today, reason) in cases {
            let sources = [
                source("workspace b", None),
                Source::parent("parent task p1", &parent),
            ];
            let err = compile(&sources, today, facts).expect_err("outside the parent");
            assert_eq!(err.reason, reason, "{today:?}");
            assert!(
                err.to_string().contains("parent task p1 allows obs"),
                "{err}"
            );
        }

        let sibling = compile(
            &[Source::parent("parent task p1", &parent)],
            Today::Workspace("obs"),
            facts,
        )
        .expect("the parent's own profile");
        assert_eq!(sibling.profile(), Some("obs"));
        let open = compile(
            &[Source::parent("parent task p1", &TaskAccess::open())],
            Today::RoleDefault("reader"),
            facts,
        )
        .expect("an open parent allows any profile");
        assert_eq!(open.profile(), Some("reader"));
    }

    #[test]
    fn a_sealed_parent_whose_policies_list_a_trusted_profile_still_allows_only_its_own() {
        let parent = compile(
            &[source("member", Some(&["obs", "nonprod"]))],
            Today::Workspace("obs"),
            facts,
        )
        .expect("parent compiles");
        assert_eq!(parent.sealed_profile(), Some("obs"));
        let child = |today| compile(&[Source::parent("parent task p1", &parent)], today, facts);
        for today in [Today::Workspace("nonprod"), Today::RoleDefault("nonprod")] {
            let err = child(today).expect_err("a Trusted child of a Sealed parent");
            assert_eq!(
                err.reason,
                Unrunnable::Outside("nonprod".into()),
                "{today:?}"
            );
        }
        let own = child(Today::Workspace("obs")).expect("its own profile");
        assert_eq!(own.sealed_profile(), Some("obs"));

        let unresolved = compile(
            &[source("member", Some(&["obs", "reader"]))],
            Today::RoleDefault("nonprod"),
            facts,
        )
        .expect("an ambiguous Sealed parent compiles");
        assert_eq!(unresolved.sealed_profile(), Some(""));
        let err = compile(
            &[Source::parent("parent task p2", &unresolved)],
            Today::Workspace("obs"),
            facts,
        )
        .expect_err("a Sealed parent on no profile allows none");
        assert_eq!(err.reason, Unrunnable::Outside("obs".into()));
    }

    #[test]
    fn a_workspace_profile_outside_the_meet_is_refused_rather_than_stored_as_another() {
        let sources = [
            source("workspace prod-logs", Some(&["obs"])),
            source("member", Some(&["nonprod", "obs"])),
            source("loop", Some(&["nonprod"])),
        ];
        let err = compile(&sources, Today::Workspace("obs"), facts).expect_err("obs is outside");
        assert_eq!(err.reason, Unrunnable::Outside("obs".into()));
        assert!(err.to_string().contains("loop allows nonprod"), "{err}");

        let member_only = [source("member", Some(&["nonprod"]))];
        let err = compile(&member_only, Today::Workspace("obs"), facts).expect_err("outside");
        assert!(
            err.to_string()
                .starts_with("the Sandbox profile obs this task runs on"),
            "{err}"
        );
    }
}

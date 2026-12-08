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
}

impl Source {
    pub fn policy(label: impl Into<String>, policy: &Resolved) -> Source {
        Source {
            label: label.into(),
            levers: policy.levers().clone(),
            pins_profile: false,
        }
    }

    /// The stored access of the Task that creates this one, on every lever:
    /// a child runs only on a profile its parent's `profiles` allows, so a
    /// sealed parent cannot hand work to a trusted zone.
    pub fn parent(label: impl Into<String>, access: &TaskAccess) -> Source {
        Source {
            label: label.into(),
            levers: access.levers.clone(),
            pins_profile: true,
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
    let levers = sources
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
            .all(|p| p.source_control.contains(&proxy))
    };
    let sealed = possible.iter().any(|p| p.sealed).then(|| Sealed {
        service_proxy: possible.iter().any(|p| p.sealed && p.services),
        git: lists(SourceControlProxy::Git),
        pull_requests: lists(SourceControlProxy::PullRequests),
    });
    Ok(TaskAccess {
        profile: picked.map(|p| p.name.to_string()),
        sealed,
        levers,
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
            services: false,
            source_control: &[],
        },
        Profile {
            name: "reader",
            sealed: false,
            services: false,
            source_control: &[],
        },
        Profile {
            name: "obs",
            sealed: true,
            services: true,
            source_control: &[],
        },
    ];

    fn facts(name: &str) -> Option<Profile<'static>> {
        PROFILES.iter().copied().find(|p| p.name == name)
    }

    /// A source setting only `profiles` (`None` leaves it unrestricted) and
    /// `services`.
    fn source(label: &str, profiles: Option<&[&str]>, services: Option<&[&str]>) -> Source {
        let mut levers = Levers::widest();
        if let Some(p) = profiles {
            levers.set(
                LeverKey::Profiles,
                Value::parse(LeverKey::Profiles, &json!(p)).expect("parses"),
            );
        }
        if let Some(s) = services {
            levers.set(
                LeverKey::Services,
                Value::parse(LeverKey::Services, &json!(s)).expect("parses"),
            );
        }
        Source {
            label: label.to_string(),
            levers,
            pins_profile: false,
        }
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
                sources: vec![source("ceiling", None, None), source("role", None, None)],
                today: Today::RoleDefault("reader"),
                profile: Some("reader"),
                sealed: false,
            },
            Case {
                name: "open sources and no choice leave none",
                sources: vec![source("ceiling", None, None)],
                today: Today::None,
                profile: None,
                sealed: false,
            },
            Case {
                name: "a workspace naming its profile keeps it",
                sources: vec![source("workspace", Some(&["obs"]), None)],
                today: Today::Workspace("obs"),
                profile: Some("obs"),
                sealed: true,
            },
            Case {
                name: "a role default outside the meet gives way to its single profile",
                sources: vec![
                    source("workspace", Some(&["nonprod", "reader"]), None),
                    source("member", Some(&["reader", "obs"]), None),
                ],
                today: Today::RoleDefault("nonprod"),
                profile: Some("reader"),
                sealed: false,
            },
            Case {
                name: "an ambiguous meet picks none but reads sealed if any is",
                sources: vec![source("member", Some(&["reader", "obs"]), None)],
                today: Today::RoleDefault("nonprod"),
                profile: None,
                sealed: true,
            },
            Case {
                name: "a sealed role default outside the meet seals the access it gives way to",
                sources: vec![source("member", Some(&["nonprod"]), None)],
                today: Today::RoleDefault("obs"),
                profile: Some("nonprod"),
                sealed: true,
            },
            Case {
                name: "an undefined profile is never picked",
                sources: vec![source("member", Some(&["gone", "reader"]), None)],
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

    #[test]
    fn every_lever_is_the_meet_of_the_sources() {
        let sources = [
            source("ceiling", None, Some(&["grafana", "linear"])),
            source("member", None, Some(&["linear", "sentry"])),
            source("loop", None, None),
        ];
        let access = compile(&sources, Today::None, facts).expect("compiles");
        assert_eq!(
            access.levers().get(LeverKey::Services),
            &Value::Set(Names::Only(["linear".to_string()].into()))
        );
        let none = compile(&[], Today::None, facts).expect("compiles");
        assert_eq!(none, TaskAccess::open());
    }

    #[test]
    fn a_meet_that_allows_no_profile_is_refused_naming_each_source() {
        let sources = [
            source("workspace prod-logs", Some(&["obs"]), None),
            source("member", Some(&["nonprod"]), None),
            source("ceiling", None, None),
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

    fn sealed_parent() -> TaskAccess {
        compile(
            &[source("workspace a", Some(&["obs"]), None)],
            Today::None,
            facts,
        )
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
                source("workspace b", None, None),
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
    fn a_workspace_profile_outside_the_meet_is_refused_rather_than_stored_as_another() {
        let sources = [
            source("workspace prod-logs", Some(&["obs"]), None),
            source("member", Some(&["nonprod", "obs"]), None),
            source("loop", Some(&["nonprod"]), None),
        ];
        let err = compile(&sources, Today::Workspace("obs"), facts).expect_err("obs is outside");
        assert_eq!(err.reason, Unrunnable::Outside("obs".into()));
        assert!(err.to_string().contains("loop allows nonprod"), "{err}");

        let member_only = [source("member", Some(&["nonprod"]), None)];
        let err = compile(&member_only, Today::Workspace("obs"), facts).expect_err("outside");
        assert!(
            err.to_string()
                .starts_with("the Sandbox profile obs this task runs on"),
            "{err}"
        );
    }
}

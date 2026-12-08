//! Compiling a Task's access: the meet of every policy that bounds it, and
//! the Sandbox profile it runs on.

use crate::access::{Profile, Sealed, TaskAccess};
use crate::lever::{LeverKey, Levers, Names, Value};
use crate::policies::{Isolation, Resolved};

/// One policy a Task's access meets, labelled for a refusal and `explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// What it is: `ceiling`, `workspace member`, `parent task`.
    pub label: String,
    pub levers: Levers,
}

impl Source {
    pub fn policy(label: impl Into<String>, policy: &Resolved) -> Source {
        Source {
            label: label.into(),
            levers: policy.levers().clone(),
        }
    }

    /// The stored access of the Task that created this one, on every lever
    /// but `profiles`: a child runs on its own Workspace's profile. The Pod
    /// gate removes this exception; [`outside_parent`] logs each use of it.
    pub fn parent(label: impl Into<String>, access: &TaskAccess) -> Source {
        let mut levers = access.levers.clone();
        levers.set(LeverKey::Profiles, Value::widest(LeverKey::Profiles));
        Source {
            label: label.into(),
            levers,
        }
    }
}

/// A child whose profile its parent's `profiles` does not allow: what
/// [`Source::parent`] lets through during the rollout, and the Pod gate is to
/// refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideParent {
    pub parent_profile: Option<String>,
    pub parent_isolation: Isolation,
    /// The parent's `profiles` setting, as `explain` shows it.
    pub parent_profiles: String,
    pub child_profile: Option<String>,
    pub child_isolation: Isolation,
}

/// The [`OutsideParent`] `child` is, if its parent's `profiles` does not
/// allow the profile it compiled to; a child with no profile is outside any
/// list.
pub fn outside_parent(parent: &TaskAccess, child: &TaskAccess) -> Option<OutsideParent> {
    let profiles = parent.levers.get(LeverKey::Profiles);
    let allowed = match (profiles, child.profile()) {
        (Value::Set(Names::Any), _) => true,
        (Value::Set(Names::Only(names)), Some(name)) => names.contains(name),
        _ => false,
    };
    let isolation = |a: &TaskAccess| {
        if a.is_sealed() {
            Isolation::Sealed
        } else {
            Isolation::Trusted
        }
    };
    (!allowed).then(|| OutsideParent {
        parent_profile: parent.profile.clone(),
        parent_isolation: isolation(parent),
        parent_profiles: profiles.display(LeverKey::Profiles),
        child_profile: child.profile.clone(),
        child_isolation: isolation(child),
    })
}

/// Why a Task's sources leave it nothing to run with, or nothing to run on
/// its Workspace's profile with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// The Workspace's profile, when the meet allows others but not it.
    pub workspace_profile: Option<String>,
    /// Each source and the profiles it allows.
    pub profiles: Vec<(String, String)>,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.workspace_profile {
            Some(profile) => write!(
                f,
                "the Workspace's Sandbox profile {profile} is not allowed by every policy this task meets:"
            )?,
            None => {
                f.write_str("no Sandbox profile is allowed by every policy this task meets:")?;
            }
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
/// profile, and one that does not allow the Workspace's; one `facts` does not
/// know is never picked.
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
    let outside = match today {
        Today::Workspace(name) if !allows(name) => Some(name.to_string()),
        _ => None,
    };
    if outside.is_some() || matches!(&allowed, Names::Only(names) if names.is_empty()) {
        return Err(CompileError {
            workspace_profile: outside,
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
    let sealed = possible.iter().any(|p| p.sealed).then(|| Sealed {
        service_proxy: possible.iter().any(|p| p.sealed && p.services),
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
        },
        Profile {
            name: "reader",
            sealed: false,
            services: false,
        },
        Profile {
            name: "obs",
            sealed: true,
            services: true,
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

    #[test]
    fn a_child_on_another_workspace_runs_on_its_own_workspaces_profile() {
        let parent = compile(
            &[source("workspace a", Some(&["obs"]), None)],
            Today::None,
            facts,
        )
        .expect("parent compiles");
        let sources = [
            source("workspace b", Some(&["nonprod"]), None),
            Source::parent("parent task", &parent),
        ];
        let child = compile(&sources, Today::Workspace("nonprod"), facts).expect("child compiles");
        assert_eq!(child.profile(), Some("nonprod"));
        assert!(!child.is_sealed());

        let unnamed = compile(
            &[Source::parent("parent task", &parent)],
            Today::RoleDefault("reader"),
            facts,
        )
        .expect("compiles");
        assert_eq!(unnamed.profile(), Some("reader"));
    }

    #[test]
    fn a_sealed_parents_child_on_another_profile_is_outside_its_parent() {
        let parent = compile(
            &[source("workspace a", Some(&["obs"]), None)],
            Today::None,
            facts,
        )
        .expect("parent compiles");
        let child = compile(
            &[
                source("workspace b", Some(&["nonprod"]), None),
                Source::parent("parent task", &parent),
            ],
            Today::Workspace("nonprod"),
            facts,
        )
        .expect("child compiles");
        assert_eq!(
            outside_parent(&parent, &child),
            Some(OutsideParent {
                parent_profile: Some("obs".into()),
                parent_isolation: Isolation::Sealed,
                parent_profiles: "obs".into(),
                child_profile: Some("nonprod".into()),
                child_isolation: Isolation::Trusted,
            })
        );
        let sibling = compile(
            &[Source::parent("parent task", &parent)],
            Today::Workspace("obs"),
            facts,
        )
        .expect("compiles");
        assert_eq!(outside_parent(&parent, &sibling), None);
        assert_eq!(outside_parent(&TaskAccess::open(), &child), None);
    }

    #[test]
    fn a_workspace_profile_outside_the_meet_is_refused_rather_than_stored_as_another() {
        let sources = [
            source("workspace prod-logs", Some(&["obs"]), None),
            source("member", Some(&["nonprod", "obs"]), None),
            source("loop", Some(&["nonprod"]), None),
        ];
        let err = compile(&sources, Today::Workspace("obs"), facts).expect_err("obs is outside");
        assert_eq!(err.workspace_profile.as_deref(), Some("obs"));
        assert!(err.to_string().contains("loop allows nonprod"), "{err}");

        let member_only = [source("member", Some(&["nonprod"]), None)];
        let err = compile(&member_only, Today::Workspace("obs"), facts).expect_err("outside");
        assert!(
            err.to_string()
                .starts_with("the Workspace's Sandbox profile obs"),
            "{err}"
        );
    }
}

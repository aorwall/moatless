//! Every Access policy a deployment defines, each resolved to a setting on
//! every lever, with where each setting came from.

use std::collections::{BTreeMap, BTreeSet};

use crate::lever::{LeverKey, Levers, Names, Value};
use crate::policy::{PolicyBody, PolicyError};

/// The prefix of every compatibility policy's name. A declared name cannot
/// carry it, since `:` is not in one.
pub const COMPATIBILITY_PREFIX: &str = "compatibility:";

/// Where one lever's setting in a resolved policy came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Set by this policy.
    Policy(String),
    /// Unmentioned in a closed policy: the lever's narrowest setting.
    Narrowest,
    /// Unmentioned in an open policy: no restriction.
    Unrestricted,
    /// Unmentioned, on a lever the task's profile decides: [`Value::Unset`].
    ByProfile,
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Policy(name) => f.write_str(name),
            Origin::Narrowest => f.write_str("unset: narrowest"),
            Origin::Unrestricted => f.write_str("unset: unrestricted"),
            Origin::ByProfile => f.write_str("unset: by profile"),
        }
    }
}

/// A policy resolved to a setting on every lever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    levers: Levers,
    origins: BTreeMap<LeverKey, Origin>,
}

impl Resolved {
    pub(crate) fn base(open: bool) -> Resolved {
        let (levers, origin) = if open {
            (Levers::widest(), Origin::Unrestricted)
        } else {
            (Levers::narrowest(), Origin::Narrowest)
        };
        let origin = |key| {
            if *levers.get(key) == Value::Unset {
                Origin::ByProfile
            } else {
                origin.clone()
            }
        };
        Resolved {
            origins: LeverKey::all().map(|k| (k, origin(k))).collect(),
            levers,
        }
    }

    fn overlay(mut self, name: &str, body: &PolicyBody) -> Resolved {
        for (key, value) in &body.levers {
            self.levers.set(*key, value.clone());
            self.origins.insert(*key, Origin::Policy(name.to_string()));
        }
        self
    }

    pub fn levers(&self) -> &Levers {
        &self.levers
    }

    pub fn origin(&self, key: LeverKey) -> &Origin {
        self.origins.get(&key).unwrap_or(&Origin::Narrowest)
    }

    /// Each lever, its setting and where it came from, in `explain` order.
    pub fn rows(&self) -> Vec<LeverRow> {
        LeverKey::all()
            .map(|key| LeverRow {
                lever: key.path(),
                value: self.levers.get(key).display(key),
                source: self.origin(key).to_string(),
            })
            .collect()
    }
}

/// One line of `moat policy explain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeverRow {
    pub lever: &'static str,
    pub value: String,
    pub source: String,
}

/// A Sandbox profile's isolation class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Isolation {
    Trusted,
    /// An enforced egress zone: named routes and approved model access only.
    Sealed,
}

impl Isolation {
    pub fn as_str(self) -> &'static str {
        match self {
            Isolation::Trusted => "trusted",
            Isolation::Sealed => "sealed",
        }
    }
}

/// What a policy may name: the Sandbox profiles, each with its isolation
/// class, and the service proxies.
#[derive(Debug, Clone, Default)]
pub struct Known {
    pub profiles: BTreeMap<String, Isolation>,
    pub services: BTreeSet<String>,
}

/// The policies Helm declares under `accessPolicies`: `ceiling` and the
/// closed `policies`.
#[derive(Debug, Clone, Default)]
pub struct Declared {
    pub ceiling: Option<PolicyBody>,
    pub policies: BTreeMap<String, PolicyBody>,
}

/// Every policy a deployment defines, resolved.
#[derive(Debug, Clone)]
pub struct Policies {
    resolved: BTreeMap<String, Resolved>,
    ceiling: Resolved,
    known: Known,
}

impl Default for Policies {
    fn default() -> Self {
        Policies {
            resolved: BTreeMap::new(),
            ceiling: Resolved::base(true),
            known: Known::default(),
        }
    }
}

impl Policies {
    /// Resolve the declared policies, which are closed, beside the generated
    /// `compatibility` ones and the ceiling, which are open.
    pub fn new(
        declared: Declared,
        compatibility: BTreeMap<String, PolicyBody>,
        known: Known,
    ) -> Result<Policies, PolicyError> {
        let mut this = Policies {
            resolved: BTreeMap::new(),
            ceiling: Resolved::base(true),
            known,
        };
        for (name, body) in &declared.policies {
            let valid = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            if !valid {
                return Err(PolicyError::BadName(name.clone()));
            }
            this.check_body(name, body)?;
            let resolved = Resolved::base(false).overlay(name, body);
            this.resolved.insert(name.clone(), resolved);
        }
        for (name, body) in &compatibility {
            this.check_body(name, body)?;
            let resolved = Resolved::base(true).overlay(name, body);
            this.resolved.insert(name.clone(), resolved);
        }
        if let Some(ceiling) = &declared.ceiling {
            let label = "accessPolicies.ceiling";
            this.check_body(label, ceiling)?;
            this.ceiling = Resolved::base(true).overlay(label, ceiling);
        }
        Ok(this)
    }

    fn check_body(&self, name: &str, body: &PolicyBody) -> Result<(), PolicyError> {
        if let Some(Value::Set(Names::Only(profiles))) = body.lever(LeverKey::Profiles)
            && let Some(profile) = profiles
                .iter()
                .find(|p| !self.known.profiles.contains_key(*p))
        {
            return Err(PolicyError::UnknownProfile {
                policy: name.to_string(),
                profile: profile.clone(),
            });
        }
        if let Some(Value::Set(Names::Only(services))) = body.lever(LeverKey::Services)
            && let Some(service) = services.iter().find(|s| !self.known.services.contains(*s))
        {
            return Err(PolicyError::UnknownService {
                policy: name.to_string(),
                service: service.clone(),
            });
        }
        Ok(())
    }

    /// The policy `name`, which `named_by` names.
    pub fn named(&self, name: &str, named_by: &str) -> Result<&Resolved, PolicyError> {
        self.get(name).ok_or_else(|| PolicyError::UnknownPolicy {
            name: name.to_string(),
            named_by: named_by.to_string(),
        })
    }

    /// The isolation class of the policy `name`: `Sealed` when its `profiles`
    /// lists only Sealed profiles, `Trusted` when it allows only Trusted ones,
    /// `any` included while no profile is Sealed; `None` when it mixes them,
    /// lists none, or no such policy exists.
    pub fn policy_isolation(&self, name: &str) -> Option<Isolation> {
        let (sealed, trusted) = self.split_profiles(self.get(name)?);
        match (sealed.is_empty(), trusted) {
            (false, Some(trusted)) if trusted.is_empty() => Some(Isolation::Sealed),
            (true, Some(trusted)) if trusted.is_empty() => None,
            (true, _) => Some(Isolation::Trusted),
            (false, _) => None,
        }
    }

    /// Check that the policy `name`, which the Workspace or Loop `named_by`
    /// names, does not mix Sealed and Trusted profiles. A generated
    /// `compatibility:` policy is exempt, as are the ceiling and a policy only
    /// users name: the Workspace term picks one profile for each Task.
    pub fn check_placed(&self, name: &str, named_by: &str) -> Result<(), PolicyError> {
        if name.starts_with(COMPATIBILITY_PREFIX) {
            return Ok(());
        }
        let (sealed, trusted) = self.split_profiles(self.named(name, named_by)?);
        let mixed = !sealed.is_empty() && trusted.as_ref().is_none_or(|t| !t.is_empty());
        if mixed {
            return Err(PolicyError::MixedProfiles {
                policy: name.to_string(),
                named_by: named_by.to_string(),
                sealed,
                trusted,
            });
        }
        Ok(())
    }

    /// The policy `name` with its `profiles` cut to those of `family`, `any`
    /// read as every known one of it: the term a mixing policy contributes
    /// where the Workspace already fixed the family.
    pub fn in_family(
        &self,
        name: &str,
        named_by: &str,
        family: Isolation,
    ) -> Result<Resolved, PolicyError> {
        let mut resolved = self.named(name, named_by)?.clone();
        let (sealed, trusted) = self.split_profiles(&resolved);
        let kept = match family {
            Isolation::Sealed => sealed,
            Isolation::Trusted => trusted.unwrap_or_else(|| {
                let known = self.known.profiles.iter();
                known
                    .filter(|(_, isolation)| **isolation == Isolation::Trusted)
                    .map(|(profile, _)| profile.clone())
                    .collect()
            }),
        };
        let kept = Value::Set(Names::Only(kept.into_iter().collect()));
        resolved.levers.set(LeverKey::Profiles, kept);
        Ok(resolved)
    }

    /// The Sealed profiles `policy` allows, and the Trusted ones, `None` for
    /// `any`.
    fn split_profiles(&self, policy: &Resolved) -> (Vec<String>, Option<Vec<String>>) {
        let is_sealed = |p: &String| self.isolation(p) == Some(Isolation::Sealed);
        if let Value::Set(Names::Only(names)) = policy.levers.get(LeverKey::Profiles) {
            let (sealed, trusted) = names.iter().cloned().partition(|p| is_sealed(p));
            (sealed, Some(trusted))
        } else {
            let sealed = self.known.profiles.keys().filter(|p| is_sealed(p));
            (sealed.cloned().collect(), None)
        }
    }

    /// The isolation class of the Sandbox profile `name`.
    pub fn isolation(&self, profile: &str) -> Option<Isolation> {
        self.known.profiles.get(profile).copied()
    }

    /// The policy named `name`, declared or generated.
    pub fn get(&self, name: &str) -> Option<&Resolved> {
        self.resolved.get(name)
    }

    /// Every policy's name, declared ones and generated ones alike.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.resolved.keys().map(String::as_str)
    }

    pub fn ceiling(&self) -> &Resolved {
        &self.ceiling
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(json: serde_json::Value) -> PolicyBody {
        PolicyBody::parse(&json).expect("body parses")
    }

    fn known() -> Known {
        Known {
            profiles: [
                ("nonprod".to_string(), Isolation::Trusted),
                ("prod-observability".to_string(), Isolation::Sealed),
                ("sealed-test".to_string(), Isolation::Sealed),
            ]
            .into(),
            services: ["grafana".to_string(), "grafana-prod".to_string()].into(),
        }
    }

    fn declared(policies: serde_json::Value) -> Declared {
        let serde_json::Value::Object(map) = policies else {
            panic!("a map of policies");
        };
        Declared {
            ceiling: None,
            policies: map.into_iter().map(|(k, v)| (k, body(v))).collect(),
        }
    }

    fn load(policies: serde_json::Value) -> Result<Policies, PolicyError> {
        Policies::new(declared(policies), BTreeMap::new(), known())
    }

    fn row(policies: &Policies, name: &str, lever: &str) -> (String, String) {
        let rows = policies.get(name).expect("policy").rows();
        let row = rows.iter().find(|r| r.lever == lever).expect("lever row");
        (row.value.clone(), row.source.clone())
    }

    #[test]
    fn an_unmentioned_lever_is_at_its_narrowest_and_names_no_policy() {
        let policies = load(json!({"member": {"services": ["grafana"]}})).expect("loads");
        assert_eq!(
            row(&policies, "member", "services"),
            ("grafana".into(), "member".into())
        );
        assert_eq!(
            row(&policies, "member", "audience.read"),
            ("owner".into(), "unset: narrowest".into())
        );
        assert_eq!(
            row(&policies, "member", "budget.turnMinutes"),
            ("0 min".into(), "unset: narrowest".into())
        );
    }

    #[test]
    fn an_unknown_name_or_a_bad_name_fails_the_load() {
        let policies = load(json!({"member": {}})).expect("loads");
        assert!(matches!(
            policies.named("missing", "workspaces[api]"),
            Err(PolicyError::UnknownPolicy { .. })
        ));
        assert!(matches!(
            load(json!({"Admin": {}})),
            Err(PolicyError::BadName(_))
        ));
        assert!(matches!(
            load(json!({"a": {"profiles": ["prod"]}})),
            Err(PolicyError::UnknownProfile { .. })
        ));
        assert!(matches!(
            load(json!({"a": {"services": ["linear"]}})),
            Err(PolicyError::UnknownService { .. })
        ));
    }

    #[test]
    fn a_mixing_policy_in_one_family_keeps_only_that_familys_profiles() {
        let unattended = json!({"unattended": {"profiles": ["nonprod", "prod-observability"]}});
        let anywhere = BTreeMap::from([("anywhere".to_string(), body(json!({})))]);
        let policies = Policies::new(declared(unattended), anywhere, known()).expect("loads");
        let profiles = |name, family| {
            let cut = policies.in_family(name, "test", family).expect("declared");
            cut.levers()
                .get(LeverKey::Profiles)
                .display(LeverKey::Profiles)
        };
        assert_eq!(profiles("unattended", Isolation::Trusted), "nonprod");
        assert_eq!(
            profiles("unattended", Isolation::Sealed),
            "prod-observability"
        );
        assert_eq!(profiles("anywhere", Isolation::Trusted), "nonprod");
        assert_eq!(
            profiles("anywhere", Isolation::Sealed),
            "prod-observability, sealed-test"
        );
    }

    #[test]
    fn a_policy_may_name_trusted_and_sealed_profiles_side_by_side() {
        let policies = load(json!({
            "observe": {"profiles": ["nonprod", "prod-observability"]},
        }))
        .expect("loads");
        assert_eq!(
            policies.isolation("prod-observability"),
            Some(Isolation::Sealed)
        );
        assert_eq!(policies.isolation("nonprod"), Some(Isolation::Trusted));
    }

    #[test]
    fn a_compatibility_policy_leaves_unmentioned_levers_unrestricted() {
        let compat = [(
            format!("{COMPATIBILITY_PREFIX}workspace:obs"),
            body(json!({"profiles": ["prod-observability"]})),
        )]
        .into();
        let policies = Policies::new(Declared::default(), compat, known()).expect("loads");
        let name = format!("{COMPATIBILITY_PREFIX}workspace:obs");
        assert_eq!(
            row(&policies, &name, "audience.read"),
            ("team".into(), "unset: unrestricted".into())
        );
    }

    #[test]
    fn a_placed_policy_lists_only_sealed_or_only_trusted_profiles() {
        let declared = Declared {
            ceiling: None,
            policies: [
                ("trusted", json!({"profiles": ["nonprod"]})),
                (
                    "sealed",
                    json!({"profiles": ["prod-observability", "sealed-test"]}),
                ),
                (
                    "mixed",
                    json!({"profiles": ["nonprod", "prod-observability"]}),
                ),
                ("nowhere", json!({})),
            ]
            .into_iter()
            .map(|(name, b)| (name.to_string(), body(b)))
            .chain([(
                "any".to_string(),
                PolicyBody::of(vec![(LeverKey::Profiles, Value::Set(Names::Any))]),
            )])
            .collect(),
        };
        let compatibility = [(
            "compatibility:role:admin".to_string(),
            PolicyBody::default(),
        )];
        let policies = Policies::new(declared, compatibility.into(), known()).expect("loads");
        struct Case {
            policy: &'static str,
            isolation: Option<Isolation>,
            refused: Option<&'static str>,
        }
        let cases = [
            Case {
                policy: "trusted",
                isolation: Some(Isolation::Trusted),
                refused: None,
            },
            Case {
                policy: "sealed",
                isolation: Some(Isolation::Sealed),
                refused: None,
            },
            Case {
                policy: "mixed",
                isolation: None,
                refused: Some(
                    "policy `mixed`, which workspaces `ops` names, lists Sealed profiles \
                     (prod-observability) beside Trusted ones (nonprod)",
                ),
            },
            Case {
                policy: "any",
                isolation: None,
                refused: Some(
                    "policy `any`, which workspaces `ops` names, allows any profile, Sealed \
                     ones (prod-observability, sealed-test) included",
                ),
            },
            Case {
                policy: "nowhere",
                isolation: None,
                refused: None,
            },
            Case {
                policy: "compatibility:role:admin",
                isolation: None,
                refused: None,
            },
        ];
        for case in cases {
            assert_eq!(
                policies.policy_isolation(case.policy),
                case.isolation,
                "{}",
                case.policy
            );
            let checked = policies.check_placed(case.policy, "workspaces `ops`");
            match case.refused {
                None => assert!(checked.is_ok(), "{}: {checked:?}", case.policy),
                Some(prefix) => {
                    let message = checked.expect_err(case.policy).to_string();
                    assert!(message.starts_with(prefix), "{message}");
                }
            }
        }
        assert!(policies.check_placed("gone", "workspaces `ops`").is_err());

        let trusted_only = Known {
            profiles: [("nonprod".to_string(), Isolation::Trusted)].into(),
            services: BTreeSet::new(),
        };
        let declared = Declared {
            ceiling: None,
            policies: [(
                "any".to_string(),
                PolicyBody::of(vec![(LeverKey::Profiles, Value::Set(Names::Any))]),
            )]
            .into(),
        };
        let open = Policies::new(declared, BTreeMap::new(), trusted_only).expect("loads");
        assert_eq!(open.policy_isolation("any"), Some(Isolation::Trusted));
        assert!(open.check_placed("any", "a Loop").is_ok());
    }

    #[test]
    fn the_ceiling_narrows_only_what_it_names() {
        let declared = Declared {
            ceiling: Some(body(json!({"delegate": {"depth": 3}}))),
            policies: BTreeMap::new(),
        };
        let policies = Policies::new(declared, BTreeMap::new(), known()).expect("loads");
        let rows = policies.ceiling().rows();
        let depth = rows.iter().find(|r| r.lever == "delegate.depth");
        assert_eq!(depth.map(|r| r.value.as_str()), Some("3"));
        let read = rows.iter().find(|r| r.lever == "audience.read");
        assert_eq!(read.map(|r| r.value.as_str()), Some("team"));
    }
}

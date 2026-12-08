//! The levers an Access policy sets, their values narrowest first, and how two
//! settings of one lever meet.

use std::collections::BTreeSet;

use serde_json::Value as Json;

/// One lever, named by the key path a policy sets it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LeverKey {
    AudienceRead,
    AudienceDrive,
    Profiles,
    Repositories,
    Capabilities,
    Services,
    Secrets,
    TasksRead,
    TasksWrite,
    ArtifactVisibility,
    FeedbackRead,
    Memory,
    DelegateDepth,
    DelegateChildren,
    TurnMinutes,
    SpendUsd,
    Cpu,
    MemoryBytes,
    Storage,
    Sandboxes,
    Linear,
    Slack,
}

const FLAG: &[&str] = &["false", "true"];
const SCOPES: &[&str] = &["task", "loop"];
/// `secrets`' scopes, in the precedence a key is resolved by.
pub(crate) const SECRET_SCOPES: &[&str] = &["task", "user", "team"];

/// How a lever's settings combine.
#[derive(Debug, Clone, Copy)]
enum Kind {
    /// One of these names, narrowest first; two settings meet at the lower.
    Level(&'static [&'static str]),
    /// A set of names, closed to `Some` members; two settings meet at the
    /// intersection.
    Set(Option<&'static [&'static str]>),
    /// A number in `Unit`; two settings meet at the smaller.
    Limit(Unit),
    /// `none`, `workspace`, a list of patterns, `registered` or `any`.
    Repositories,
    /// A set of names or `any`, or [`Value::Unset`] when no policy sets it:
    /// the only kind an unmentioning closed policy leaves open, since the
    /// task's profile decides it.
    Places,
}

/// What a [`Kind::Limit`] counts, and how a policy writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Count,
    Minutes,
    /// `spendUsd`, kept in cents so a value compares exactly.
    Cents,
    /// `cpu`, a Kubernetes quantity such as `4` or `500m`.
    Millicores,
    /// `memory` and `storage`, a Kubernetes quantity such as `16Gi`.
    Bytes,
}

struct Def {
    path: &'static str,
    kind: Kind,
}

const fn def(path: &'static str, kind: Kind) -> Def {
    Def { path, kind }
}

/// Every lever, in the order `explain` lists them and [`Levers`] stores them,
/// which is declaration order.
const KEYS: [LeverKey; 22] = [
    LeverKey::AudienceRead,
    LeverKey::AudienceDrive,
    LeverKey::Profiles,
    LeverKey::Repositories,
    LeverKey::Capabilities,
    LeverKey::Services,
    LeverKey::Secrets,
    LeverKey::TasksRead,
    LeverKey::TasksWrite,
    LeverKey::ArtifactVisibility,
    LeverKey::FeedbackRead,
    LeverKey::Memory,
    LeverKey::DelegateDepth,
    LeverKey::DelegateChildren,
    LeverKey::TurnMinutes,
    LeverKey::SpendUsd,
    LeverKey::Cpu,
    LeverKey::MemoryBytes,
    LeverKey::Storage,
    LeverKey::Sandboxes,
    LeverKey::Linear,
    LeverKey::Slack,
];

impl LeverKey {
    /// Every lever, in `explain` order.
    pub fn all() -> impl Iterator<Item = LeverKey> {
        KEYS.into_iter()
    }

    /// The key path a policy sets this lever with, such as `tasks.read`.
    pub fn path(self) -> &'static str {
        self.def().path
    }

    /// The lever a policy sets at `path`.
    pub fn at(path: &str) -> Option<LeverKey> {
        Self::all().find(|k| k.path() == path)
    }

    /// True iff some lever's path starts with `group.`.
    pub(crate) fn is_group(group: &str) -> bool {
        Self::all().any(|k| k.path().split_once('.').is_some_and(|(g, _)| g == group))
    }

    /// `access_policies` in the chart's `values.schema.json` mirrors these.
    fn def(self) -> Def {
        const OWNER_TEAM: Kind = Kind::Level(&["owner", "team"]);
        const TASK_TREE: Kind = Kind::Level(&["task", "tree"]);
        // A chain, so the lower of two settings reads only what both read:
        // `workspace` and `any` each add to `tree`'s reach.
        const TASK_READS: Kind = Kind::Level(&["task", "tree", "workspace", "any"]);
        match self {
            LeverKey::AudienceRead => def("audience.read", OWNER_TEAM),
            LeverKey::AudienceDrive => def("audience.drive", OWNER_TEAM),
            LeverKey::Profiles => def("profiles", Kind::Set(None)),
            LeverKey::Repositories => def("sourceControl.repositories", Kind::Repositories),
            LeverKey::Capabilities => def(
                "sourceControl.capabilities",
                Kind::Set(Some(&[
                    "push",
                    "pullRequests",
                    "approve",
                    "merge",
                    "pushTags",
                    "pushDefaultBranch",
                ])),
            ),
            LeverKey::Services => def("services", Kind::Set(None)),
            LeverKey::Secrets => def("secrets", Kind::Set(Some(SECRET_SCOPES))),
            LeverKey::TasksRead => def("tasks.read", TASK_READS),
            LeverKey::TasksWrite => def("tasks.write", TASK_TREE),
            LeverKey::ArtifactVisibility => def(
                "artifacts.visibility",
                Kind::Level(&["none", "private", "team"]),
            ),
            LeverKey::FeedbackRead => def("feedback.read", Kind::Level(FLAG)),
            LeverKey::Memory => def("memory", Kind::Set(Some(SCOPES))),
            LeverKey::DelegateDepth => def("delegate.depth", Kind::Limit(Unit::Count)),
            LeverKey::DelegateChildren => def("delegate.children", Kind::Limit(Unit::Count)),
            LeverKey::TurnMinutes => def("budget.turnMinutes", Kind::Limit(Unit::Minutes)),
            LeverKey::SpendUsd => def("budget.spendUsd", Kind::Limit(Unit::Cents)),
            LeverKey::Cpu => def("budget.cpu", Kind::Limit(Unit::Millicores)),
            LeverKey::MemoryBytes => def("budget.memory", Kind::Limit(Unit::Bytes)),
            LeverKey::Storage => def("budget.storage", Kind::Limit(Unit::Bytes)),
            LeverKey::Sandboxes => def("budget.sandboxes", Kind::Limit(Unit::Count)),
            LeverKey::Linear => def("linear", Kind::Places),
            LeverKey::Slack => def("slack", Kind::Places),
        }
    }

    fn kind(self) -> Kind {
        self.def().kind
    }
}

/// A set lever's value: every name, or only these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Names {
    Any,
    Only(BTreeSet<String>),
}

impl Names {
    /// True iff `name` is in the set.
    pub fn contains(&self, name: &str) -> bool {
        match self {
            Names::Any => true,
            Names::Only(names) => names.contains(name),
        }
    }

    pub(crate) fn meet(&self, other: &Names) -> Names {
        match (self, other) {
            (Names::Any, x) | (x, Names::Any) => x.clone(),
            (Names::Only(a), Names::Only(b)) => Names::Only(a.intersection(b).cloned().collect()),
        }
    }
}

/// The repositories a task reaches. `None` is the narrowest and `Any` the
/// widest; `Registered` and `Patterns` are not ordered against each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repositories {
    None,
    Workspace,
    /// The Workspace's own plus `host/owner/name` patterns, never empty. A
    /// repository must match every list, since each came from a different
    /// source, and with `registered` also be registered in the deployment.
    Patterns {
        lists: BTreeSet<BTreeSet<String>>,
        registered: bool,
    },
    /// Every repository registered in the deployment.
    Registered,
    Any,
}

impl Repositories {
    /// Commutative, idempotent, and exact: the result reaches a repository iff
    /// both sides do.
    fn meet(&self, other: &Repositories) -> Repositories {
        use Repositories as R;
        match (self, other) {
            (R::None, _) | (_, R::None) => R::None,
            (R::Workspace, _) | (_, R::Workspace) => R::Workspace,
            (R::Any, x) | (x, R::Any) => x.clone(),
            (R::Registered, R::Registered) => R::Registered,
            (R::Registered, R::Patterns { lists, .. })
            | (R::Patterns { lists, .. }, R::Registered) => R::Patterns {
                lists: lists.clone(),
                registered: true,
            },
            (
                R::Patterns {
                    lists: a,
                    registered: m,
                },
                R::Patterns {
                    lists: b,
                    registered: n,
                },
            ) => R::Patterns {
                lists: a.union(b).cloned().collect(),
                registered: *m || *n,
            },
        }
    }

    /// A list that names `*/*/*` reaches every repository; an empty one only
    /// the Workspace's own.
    fn parse_patterns(items: &[Json]) -> Result<Repositories, String> {
        let mut patterns = BTreeSet::new();
        for item in items {
            let Json::String(p) = item else {
                return Err("lists something other than a host/owner/name pattern".to_string());
            };
            let segments: Vec<&str> = p.split('/').collect();
            if segments.len() != 3 || segments.iter().any(|s| s.is_empty()) {
                return Err(format!("`{p}` is not a host/owner/name pattern"));
            }
            if segments.iter().all(|s| *s == "*") {
                return Ok(Repositories::Any);
            }
            patterns.insert(p.clone());
        }
        if patterns.is_empty() {
            return Ok(Repositories::Workspace);
        }
        Ok(Repositories::Patterns {
            lists: BTreeSet::from([patterns]),
            registered: false,
        })
    }
}

/// One lever's setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// The index into the lever's names, narrowest first.
    Level(u8),
    Set(Names),
    /// `None` is no limit.
    Limit(Option<u64>),
    Repositories(Repositories),
    /// A [`Kind::Places`] lever no policy set: `any` on a Trusted profile.
    /// The widest setting, so it takes no part in this meet; a Sealed Task's
    /// is `compile::sealed_places` instead.
    Unset,
}

impl Value {
    /// The narrowest setting of `key`.
    pub fn narrowest(key: LeverKey) -> Value {
        match key.kind() {
            Kind::Level(_) => Value::Level(0),
            Kind::Set(_) | Kind::Places => Value::Set(Names::Only(BTreeSet::new())),
            Kind::Limit(_) => Value::Limit(Some(0)),
            Kind::Repositories => Value::Repositories(Repositories::None),
        }
    }

    /// What a closed policy that does not mention `key` gets: its narrowest,
    /// except [`Value::Unset`] on a [`Kind::Places`] lever.
    pub fn unmentioned(key: LeverKey) -> Value {
        match key.kind() {
            Kind::Places => Value::Unset,
            _ => Value::narrowest(key),
        }
    }

    /// The widest setting of `key`: no restriction.
    pub fn widest(key: LeverKey) -> Value {
        match key.kind() {
            Kind::Level(names) => Value::Level(u8::try_from(names.len() - 1).unwrap_or(0)),
            Kind::Set(_) => Value::Set(Names::Any),
            Kind::Limit(_) => Value::Limit(None),
            Kind::Repositories => Value::Repositories(Repositories::Any),
            Kind::Places => Value::Unset,
        }
    }

    /// The narrowest of `self` and `other`, two settings of one lever.
    pub fn meet(&self, other: &Value) -> Value {
        match (self, other) {
            (Value::Unset, x) | (x, Value::Unset) => x.clone(),
            (Value::Level(a), Value::Level(b)) => Value::Level(*a.min(b)),
            (Value::Set(a), Value::Set(b)) => Value::Set(a.meet(b)),
            (Value::Limit(a), Value::Limit(b)) => Value::Limit(match (a, b) {
                (None, x) | (x, None) => *x,
                (Some(a), Some(b)) => Some(*a.min(b)),
            }),
            (Value::Repositories(a), Value::Repositories(b)) => Value::Repositories(a.meet(b)),
            // Two kinds never meet: every Value of one lever has its kind.
            (a, _) => a.clone(),
        }
    }

    /// Parse `json` as a setting of `key`, or say why it is not one.
    pub fn parse(key: LeverKey, json: &Json) -> Result<Value, String> {
        match key.kind() {
            Kind::Level(names) => {
                let word = match json {
                    Json::String(s) => s.as_str(),
                    Json::Bool(true) => "true",
                    Json::Bool(false) => "false",
                    _ => return Err(format!("is not one of {}", names.join(", "))),
                };
                names
                    .iter()
                    .position(|n| *n == word)
                    .and_then(|i| u8::try_from(i).ok())
                    .map(Value::Level)
                    .ok_or_else(|| format!("`{word}` is not one of {}", names.join(", ")))
            }
            Kind::Places if json.as_str() == Some("any") => Ok(Value::Set(Names::Any)),
            Kind::Set(_) | Kind::Places => {
                let members = match key.kind() {
                    Kind::Set(members) => members,
                    _ => None,
                };
                let Json::Array(items) = json else {
                    return Err("is not a list".to_string());
                };
                let mut names = BTreeSet::new();
                for item in items {
                    let Json::String(name) = item else {
                        return Err("lists something other than a name".to_string());
                    };
                    if let Some(members) = members
                        && !members.contains(&name.as_str())
                    {
                        return Err(format!("`{name}` is not one of {}", members.join(", ")));
                    }
                    names.insert(name.clone());
                }
                Ok(Value::Set(Names::Only(names)))
            }
            Kind::Limit(unit) => parse_limit(unit, json).map(|n| Value::Limit(Some(n))),
            Kind::Repositories => match json {
                Json::String(word) => match word.as_str() {
                    "none" => Ok(Repositories::None),
                    "workspace" => Ok(Repositories::Workspace),
                    "registered" => Ok(Repositories::Registered),
                    "any" => Ok(Repositories::Any),
                    other => Err(format!(
                        "`{other}` is not none, workspace, registered, any or a list of patterns"
                    )),
                },
                Json::Array(items) => Repositories::parse_patterns(items),
                _ => {
                    Err("is not none, workspace, registered, any or a list of patterns".to_string())
                }
            }
            .map(Value::Repositories),
        }
    }

    /// How `explain` shows this setting of `key`.
    pub fn display(&self, key: LeverKey) -> String {
        let list = |names: &BTreeSet<String>| {
            if names.is_empty() {
                "none".to_string()
            } else {
                names.iter().cloned().collect::<Vec<_>>().join(", ")
            }
        };
        match (self, key.kind()) {
            (Value::Level(i), Kind::Level(names)) => names
                .get(usize::from(*i))
                .copied()
                .unwrap_or("?")
                .to_string(),
            (Value::Unset, _) => "any on a Trusted profile, none on a Sealed one".to_string(),
            (Value::Set(Names::Any), _) => "any".to_string(),
            (Value::Set(Names::Only(names)), _) => list(names),
            (Value::Limit(None), _) => "unlimited".to_string(),
            (Value::Limit(Some(n)), Kind::Limit(unit)) => show_limit(unit, *n),
            (Value::Repositories(r), _) => match r {
                Repositories::None => "none".to_string(),
                Repositories::Workspace => "workspace".to_string(),
                Repositories::Registered => "registered".to_string(),
                Repositories::Any => "any".to_string(),
                Repositories::Patterns { lists, registered } => {
                    let shown = lists
                        .iter()
                        .map(|l| format!("workspace + {}", list(l)))
                        .collect::<Vec<_>>()
                        .join(" and ");
                    if *registered {
                        format!("{shown}, registered")
                    } else {
                        shown
                    }
                }
            },
            _ => "?".to_string(),
        }
    }

    /// The name of a [`Value::Level`] setting of `key`.
    pub fn level_name(&self, key: LeverKey) -> Option<&'static str> {
        match (self, key.kind()) {
            (Value::Level(i), Kind::Level(names)) => names.get(usize::from(*i)).copied(),
            _ => None,
        }
    }
}

/// The scopes a deprecated `secrets` word reads as, and the warning that says
/// so: `none` is `[]`, and `network` is `[task]`, since route secrets belong
/// to the zone rather than the policy. `None` for any other value.
pub(crate) fn legacy_secrets(json: &Json) -> Option<(Value, String)> {
    let Json::String(word) = json else {
        return None;
    };
    let scopes: &[&str] = match word.as_str() {
        "none" => &[],
        "network" => &["task"],
        _ => return None,
    };
    let names = scopes.iter().map(|s| (*s).to_string()).collect();
    let warning = format!(
        "`secrets: {word}` is deprecated and reads as [{}]: list the scopes a task's \
         stored secrets come from (task, user, team); route secrets belong to the zone",
        scopes.join(", ")
    );
    Some((Value::Set(Names::Only(names)), warning))
}

fn parse_limit(unit: Unit, json: &Json) -> Result<u64, String> {
    let non_negative = "is not a non-negative number".to_string();
    match (unit, json) {
        (Unit::Cents, Json::Number(n)) => n
            .as_f64()
            .filter(|v| *v >= 0.0 && v.is_finite())
            .map(|v| (v * 100.0).round())
            .and_then(|v| format!("{v:.0}").parse().ok())
            .ok_or(non_negative),
        (Unit::Millicores | Unit::Bytes, Json::Number(n)) => n
            .as_u64()
            .and_then(|v| {
                if unit == Unit::Millicores {
                    v.checked_mul(1000)
                } else {
                    Some(v)
                }
            })
            .ok_or(non_negative),
        (Unit::Millicores | Unit::Bytes, Json::String(s)) => {
            quantity(unit, s).ok_or_else(|| format!("`{s}` is not a quantity"))
        }
        (_, Json::Number(n)) => n.as_u64().ok_or(non_negative),
        _ => Err(non_negative),
    }
}

const BINARY: &[(&str, u64)] = &[
    ("Ki", 1 << 10),
    ("Mi", 1 << 20),
    ("Gi", 1 << 30),
    ("Ti", 1 << 40),
];

/// A Kubernetes quantity in millicores or bytes. Only the suffixes a
/// Workspace's `resources` uses: `m` for CPU, `Ki` to `Ti` and `k` to `T`.
fn quantity(unit: Unit, raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if unit == Unit::Millicores {
        if let Some(milli) = raw.strip_suffix('m') {
            return milli.parse().ok();
        }
        return raw.parse::<u64>().ok().and_then(|c| c.checked_mul(1000));
    }
    let decimal: &[(&str, u64)] = &[
        ("k", 1_000),
        ("M", 1_000_000),
        ("G", 1_000_000_000),
        ("T", 1_000_000_000_000),
    ];
    for (suffix, factor) in BINARY.iter().chain(decimal) {
        if let Some(n) = raw.strip_suffix(suffix) {
            return n.parse::<u64>().ok().and_then(|n| n.checked_mul(*factor));
        }
    }
    raw.parse().ok()
}

fn show_limit(unit: Unit, n: u64) -> String {
    match unit {
        Unit::Count => n.to_string(),
        Unit::Minutes => format!("{n} min"),
        Unit::Cents if n.is_multiple_of(100) => format!("${}", n / 100),
        Unit::Cents => format!("${}.{:02}", n / 100, n % 100),
        Unit::Millicores if n.is_multiple_of(1000) => (n / 1000).to_string(),
        Unit::Millicores => format!("{n}m"),
        Unit::Bytes => BINARY
            .iter()
            .rev()
            .find(|(_, f)| n >= *f && n.is_multiple_of(*f))
            .map_or_else(|| n.to_string(), |(s, f)| format!("{}{s}", n / f)),
    }
}

/// A setting for every lever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Levers([Value; KEYS.len()]);

impl Levers {
    /// What a closed policy that mentions no lever gets: see
    /// [`Value::unmentioned`].
    pub fn narrowest() -> Levers {
        Levers(KEYS.map(Value::unmentioned))
    }

    /// Every lever unrestricted: an open policy that mentions none.
    pub fn widest() -> Levers {
        Levers(KEYS.map(Value::widest))
    }

    pub fn get(&self, key: LeverKey) -> &Value {
        &self.0[key as usize]
    }

    pub(crate) fn set(&mut self, key: LeverKey, value: Value) {
        self.0[key as usize] = value;
    }

    /// The narrowest of `self` and `other` on each lever.
    pub fn meet(&self, other: &Levers) -> Levers {
        Levers(KEYS.map(|k| self.get(k).meet(other.get(k))))
    }

    /// Every lever by path, in the stored encoding [`Levers::from_stored`]
    /// reads: a level's name, `"any"` or a sorted list, a limit in its unit
    /// (`null` unlimited), and repositories as a word or `{"patterns": …}`.
    pub(crate) fn to_stored(&self) -> Json {
        Json::Object(
            LeverKey::all()
                .map(|k| (k.path().to_string(), stored(k, self.get(k))))
                .collect(),
        )
    }

    /// Read [`Levers::to_stored`]'s encoding back; a lever it lacks reads as
    /// [`Value::unmentioned`]. That grants nothing, except a place lever
    /// (`linear`, `slack`), which reads as unset: `any` on a Trusted Task.
    pub(crate) fn from_stored(json: &Json) -> Result<Levers, String> {
        let Json::Object(map) = json else {
            return Err("stored levers are not a map".to_string());
        };
        let mut levers = Levers::narrowest();
        for (path, value) in map {
            let key = LeverKey::at(path).ok_or_else(|| format!("`{path}` is not a lever"))?;
            let value = unstored(key, value).map_err(|e| format!("`{path}` {e}"))?;
            levers.set(key, value);
        }
        Ok(levers)
    }
}

fn stored(key: LeverKey, value: &Value) -> Json {
    let names = |n: &BTreeSet<String>| Json::Array(n.iter().cloned().map(Json::String).collect());
    match value {
        Value::Level(_) => Json::String(value.level_name(key).unwrap_or_default().to_string()),
        Value::Set(Names::Any) => Json::String("any".to_string()),
        Value::Set(Names::Only(n)) => names(n),
        Value::Unset => Json::Null,
        Value::Limit(n) => n.map_or(Json::Null, Json::from),
        Value::Repositories(r) => match r {
            Repositories::Patterns { lists, registered } => serde_json::json!({
                "patterns": lists.iter().map(names).collect::<Vec<_>>(),
                "registered": registered,
            }),
            Repositories::None => Json::from("none"),
            Repositories::Workspace => Json::from("workspace"),
            Repositories::Registered => Json::from("registered"),
            Repositories::Any => Json::from("any"),
        },
    }
}

fn unstored(key: LeverKey, json: &Json) -> Result<Value, String> {
    let set = |items: &Vec<Json>| -> Result<BTreeSet<String>, String> {
        items
            .iter()
            .map(|i| {
                i.as_str()
                    .map(str::to_string)
                    .ok_or("lists a non-name".to_string())
            })
            .collect()
    };
    match (key.kind(), json) {
        (Kind::Places, Json::Null) => Ok(Value::Unset),
        (Kind::Set(_) | Kind::Places, Json::String(any)) if any == "any" => {
            Ok(Value::Set(Names::Any))
        }
        // `network` was the widest `secrets` level, so every unrestricted lever
        // stored it; reading it as `[task]` would narrow tasks nothing narrowed.
        (Kind::Set(_), Json::String(word)) if key == LeverKey::Secrets && word == "network" => {
            Ok(Value::Set(Names::Any))
        }
        (Kind::Set(_), Json::String(_)) if key == LeverKey::Secrets => legacy_secrets(json)
            .map(|(value, _)| value)
            .ok_or("is not a stored setting".to_string()),
        (Kind::Set(_) | Kind::Places, Json::Array(items)) => {
            Ok(Value::Set(Names::Only(set(items)?)))
        }
        (Kind::Limit(_), Json::Null) => Ok(Value::Limit(None)),
        (Kind::Limit(_), Json::Number(n)) => n
            .as_u64()
            .map(|n| Value::Limit(Some(n)))
            .ok_or("is not a count".to_string()),
        (Kind::Repositories, Json::Object(o)) => match (o.get("patterns"), o.get("registered")) {
            (Some(Json::Array(lists)), Some(Json::Bool(registered))) if !lists.is_empty() => lists
                .iter()
                .map(|l| {
                    l.as_array()
                        .ok_or("is not a list".to_string())
                        .and_then(set)
                })
                .collect::<Result<_, _>>()
                .map(|lists| {
                    Value::Repositories(Repositories::Patterns {
                        lists,
                        registered: *registered,
                    })
                }),
            _ => Err("is not patterns with `registered`".to_string()),
        },
        (Kind::Level(_) | Kind::Repositories, Json::String(_)) => Value::parse(key, json),
        _ => Err("is not a stored setting".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(key: LeverKey, value: Json) -> Value {
        Value::parse(key, &value).expect("parses")
    }

    #[test]
    fn every_lever_has_one_path_and_every_path_names_it_back() {
        let keys: Vec<_> = LeverKey::all().collect();
        let paths: BTreeSet<_> = keys.iter().map(|k| k.path()).collect();
        assert_eq!(paths.len(), keys.len());
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(LeverKey::at(key.path()), Some(*key));
            assert_eq!(*key as usize, i, "`Levers` indexes by declaration order");
        }
    }

    #[test]
    fn a_level_meets_at_the_lower_and_a_set_at_the_intersection() {
        let task = parse(LeverKey::TasksRead, json!("task"));
        let tree = parse(LeverKey::TasksRead, json!("tree"));
        assert_eq!(tree.meet(&task), task);
        let workspace = parse(LeverKey::TasksRead, json!("workspace"));
        let any = parse(LeverKey::TasksRead, json!("any"));
        assert_eq!(any.meet(&workspace), workspace);
        assert_eq!(workspace.meet(&tree), tree);
        assert_eq!(Value::widest(LeverKey::TasksRead), any);
        assert!(Value::parse(LeverKey::TasksWrite, &json!("workspace")).is_err());
        let a = parse(LeverKey::Services, json!(["grafana", "auth"]));
        let b = parse(LeverKey::Services, json!(["grafana"]));
        assert_eq!(a.meet(&b), b);
        assert_eq!(Value::widest(LeverKey::Services).meet(&a), a);
    }

    #[test]
    fn a_limit_meets_at_the_smaller_and_no_limit_is_the_widest() {
        let a = parse(LeverKey::MemoryBytes, json!("16Gi"));
        let b = parse(LeverKey::MemoryBytes, json!("24Gi"));
        assert_eq!(a.meet(&b), a);
        assert_eq!(Value::widest(LeverKey::MemoryBytes).meet(&b), b);
        assert_eq!(a.display(LeverKey::MemoryBytes), "16Gi");
        let cpu = parse(LeverKey::Cpu, json!("500m"));
        assert_eq!(cpu.meet(&parse(LeverKey::Cpu, json!("4"))), cpu);
        assert_eq!(cpu.display(LeverKey::Cpu), "500m");
        let spend = parse(LeverKey::SpendUsd, json!(12.5));
        assert_eq!(spend.display(LeverKey::SpendUsd), "$12.50");
    }

    fn repositories(raw: Json) -> Value {
        parse(LeverKey::Repositories, raw)
    }

    #[test]
    fn two_pattern_lists_meet_as_both_whatever_the_order() {
        let a = repositories(json!(["github.com/acme/*"]));
        let b = repositories(json!(["github.com/acme/api"]));
        let Value::Repositories(Repositories::Patterns { lists, registered }) = a.meet(&b) else {
            panic!("two lists meet as lists");
        };
        assert_eq!(lists.len(), 2);
        assert!(!registered);
        assert_eq!(a.meet(&b), b.meet(&a));
        assert_eq!(a.meet(&b).meet(&a), a.meet(&b));
        let workspace = repositories(json!("workspace"));
        assert_eq!(a.meet(&workspace), workspace);
        assert_eq!(repositories(json!("any")).meet(&a), a);
    }

    #[test]
    fn registered_and_patterns_meet_narrower_than_either() {
        let a = repositories(json!(["github.com/acme/*"]));
        let registered = repositories(json!("registered"));
        let met = a.meet(&registered);
        assert_ne!(met, a);
        assert_ne!(met, registered);
        assert_eq!(met.meet(&a), met);
        assert_eq!(met.meet(&registered), met);
        assert_eq!(
            met.display(LeverKey::Repositories),
            "workspace + github.com/acme/*, registered"
        );
    }

    #[test]
    fn a_pattern_with_an_empty_segment_is_refused_and_one_of_wildcards_is_any() {
        for raw in [
            json!(["github.com//api"]),
            json!(["/acme/api"]),
            json!(["github.com/acme/"]),
        ] {
            assert!(Value::parse(LeverKey::Repositories, &raw).is_err(), "{raw}");
        }
        assert_eq!(repositories(json!(["*/*/*"])), repositories(json!("any")));
        assert_eq!(repositories(json!([])), repositories(json!("workspace")));
    }

    /// Settings of every kind, to check the meet's laws on.
    fn samples(key: LeverKey) -> Vec<Value> {
        let raws: Vec<Json> = match key {
            LeverKey::Repositories => vec![
                json!("none"),
                json!("workspace"),
                json!(["github.com/acme/*"]),
                json!(["github.com/acme/api", "github.com/acme/web"]),
                json!(["github.com/other/*"]),
                json!("registered"),
                json!("any"),
            ],
            LeverKey::Services => vec![json!([]), json!(["grafana"]), json!(["grafana", "auth"])],
            LeverKey::Memory => vec![json!([]), json!(["task"]), json!(["task", "loop"])],
            LeverKey::Secrets => vec![json!(["task"]), json!(["user", "team"])],
            LeverKey::TasksRead => vec![
                json!("task"),
                json!("tree"),
                json!("workspace"),
                json!("any"),
            ],
            LeverKey::FeedbackRead => vec![json!(false), json!(true)],
            LeverKey::Cpu => vec![json!("500m"), json!("4")],
            LeverKey::DelegateDepth => vec![json!(0), json!(3)],
            LeverKey::Linear | LeverKey::Slack => {
                vec![json!([]), json!(["OP"]), json!(["OP", "SP"]), json!("any")]
            }
            _ => vec![],
        };
        let mut values: Vec<Value> = raws.into_iter().map(|raw| parse(key, raw)).collect();
        values.push(Value::narrowest(key));
        values.push(Value::widest(key));
        values
    }

    #[test]
    fn every_sample_setting_reads_back_from_its_stored_form() {
        for key in LeverKey::all() {
            let mut values = samples(key);
            if key == LeverKey::Repositories {
                values.push(
                    repositories(json!(["github.com/acme/*"]))
                        .meet(&repositories(json!("registered"))),
                );
            }
            for value in values {
                assert_eq!(unstored(key, &stored(key, &value)), Ok(value), "{key:?}");
            }
        }
    }

    #[test]
    fn every_kinds_meet_is_commutative_idempotent_associative_and_bounded() {
        for key in LeverKey::all() {
            let values = samples(key);
            let (narrowest, widest) = (Value::narrowest(key), Value::widest(key));
            for a in &values {
                assert_eq!(a.meet(a), *a, "{key:?} idempotent");
                assert_eq!(a.meet(&widest), *a, "{key:?} widest is the identity");
                assert_eq!(a.meet(&narrowest), narrowest, "{key:?} narrowest absorbs");
                for b in &values {
                    let ab = a.meet(b);
                    assert_eq!(ab, b.meet(a), "{key:?} commutative");
                    assert_eq!(ab.meet(a), ab, "{key:?} narrower than {a:?}");
                    assert_eq!(ab.meet(b), ab, "{key:?} narrower than {b:?}");
                    for c in &values {
                        assert_eq!(ab.meet(c), a.meet(&b.meet(c)), "{key:?} associative");
                    }
                }
            }
        }
    }

    #[test]
    fn an_unset_place_lever_takes_no_part_in_a_meet_and_survives_storage() {
        let teams = parse(LeverKey::Linear, json!(["OP"]));
        assert_eq!(Value::Unset.meet(&teams), teams);
        assert_eq!(
            parse(LeverKey::Linear, json!("any")).meet(&teams),
            teams,
            "any meets a list at the list"
        );
        let closed = Levers::narrowest();
        assert_eq!(closed.get(LeverKey::Slack), &Value::Unset);
        assert_eq!(
            closed.get(LeverKey::Services),
            &Value::narrowest(LeverKey::Services)
        );
        assert_eq!(
            Levers::from_stored(&json!({})).map(|l| l.get(LeverKey::Linear).clone()),
            Ok(Value::Unset)
        );
        assert!(Value::parse(LeverKey::Slack, &json!("all")).is_err());
    }

    #[test]
    fn reading_feedback_is_off_unless_a_policy_turns_it_on() {
        let on = parse(LeverKey::FeedbackRead, json!(true));
        assert_eq!(
            Value::narrowest(LeverKey::FeedbackRead).meet(&on),
            Value::narrowest(LeverKey::FeedbackRead)
        );
        assert_eq!(on.display(LeverKey::FeedbackRead), "true");
    }

    #[test]
    fn a_value_outside_a_levers_names_is_refused() {
        assert!(Value::parse(LeverKey::Secrets, &json!("plain")).is_err());
        assert!(Value::parse(LeverKey::TasksRead, &json!("driver")).is_err());
        assert!(Value::parse(LeverKey::Memory, &json!(["team"])).is_err());
        assert!(Value::parse(LeverKey::Repositories, &json!(["acme"])).is_err());
        assert!(Value::parse(LeverKey::DelegateDepth, &json!(-1)).is_err());
        assert!(Value::parse(LeverKey::Cpu, &json!("four")).is_err());
    }

    #[test]
    fn a_secrets_word_stored_before_scopes_reads_as_what_it_granted() {
        let read = |word| unstored(LeverKey::Secrets, &json!(word));
        assert_eq!(read("none"), Ok(Value::narrowest(LeverKey::Secrets)));
        assert_eq!(read("network"), Ok(Value::widest(LeverKey::Secrets)));
        assert!(read("plain").is_err());
    }

    #[test]
    fn a_quantity_too_large_for_its_unit_is_refused_rather_than_wrapped() {
        for (key, raw) in [
            (LeverKey::MemoryBytes, json!("99999999999Ti")),
            (LeverKey::Cpu, json!("18446744073709552")),
            (LeverKey::Cpu, json!(18_446_744_073_709_552_u64)),
        ] {
            assert!(Value::parse(key, &raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn every_setting_survives_the_stored_encoding() {
        let mut levers = Levers::widest().meet(&Levers::narrowest());
        assert_eq!(Levers::from_stored(&levers.to_stored()), Ok(levers.clone()));
        levers = Levers::widest();
        levers.set(
            LeverKey::Services,
            parse(LeverKey::Services, json!(["grafana"])),
        );
        levers.set(LeverKey::Cpu, parse(LeverKey::Cpu, json!("500m")));
        levers.set(
            LeverKey::Repositories,
            parse(LeverKey::Repositories, json!(["github.com/example/*"])),
        );
        let stored = levers.to_stored();
        assert_eq!(stored["budget.cpu"], json!(500));
        assert_eq!(stored["services"], json!(["grafana"]));
        assert_eq!(Levers::from_stored(&stored), Ok(levers));
        let narrowest = Levers::from_stored(&json!({})).expect("empty map");
        assert_eq!(narrowest, Levers::narrowest());
    }
}

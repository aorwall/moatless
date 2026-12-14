//! The levers an Access policy sets, their values narrowest first, and how two
//! settings of one lever meet.

use std::collections::BTreeSet;

use serde_json::Value as Json;

/// One lever, named by the key path a policy sets it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LeverKey {
    Profiles,
    Capabilities,
    Secrets,
    FeedbackHandle,
    DelegateDepth,
    DelegateChildren,
    Linear,
    Slack,
    TrustedSenders,
    Credentials,
}

const FLAG: &[&str] = &["false", "true"];
/// The credentials a `credentials` lever names a task may write.
pub(crate) const BOT_PROVIDER_TOKENS: &str = "botProviderTokens";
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
    /// A count; two settings meet at the smaller.
    Limit,
    /// A set of names or `any`, or [`Value::Unset`] when no policy sets it:
    /// the only kind an unmentioning closed policy leaves open, since the
    /// task's profile decides it.
    Places,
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
const KEYS: [LeverKey; 10] = [
    LeverKey::Profiles,
    LeverKey::Capabilities,
    LeverKey::Secrets,
    LeverKey::FeedbackHandle,
    LeverKey::DelegateDepth,
    LeverKey::DelegateChildren,
    LeverKey::Linear,
    LeverKey::Slack,
    LeverKey::TrustedSenders,
    LeverKey::Credentials,
];

impl LeverKey {
    /// Every lever, in `explain` order.
    pub fn all() -> impl Iterator<Item = LeverKey> {
        KEYS.into_iter()
    }

    /// The key path a policy sets this lever with, such as `delegate.depth`.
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
        match self {
            LeverKey::Profiles => def("profiles", Kind::Set(None)),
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
            LeverKey::Secrets => def("secrets", Kind::Set(Some(SECRET_SCOPES))),
            LeverKey::FeedbackHandle => def("feedback.handle", Kind::Level(FLAG)),
            LeverKey::DelegateDepth => def("delegate.depth", Kind::Limit),
            LeverKey::DelegateChildren => def("delegate.children", Kind::Limit),
            LeverKey::Linear => def("linear", Kind::Places),
            LeverKey::Slack => def("slack", Kind::Places),
            LeverKey::TrustedSenders => def("trustedSenders", Kind::Places),
            LeverKey::Credentials => def("credentials", Kind::Set(Some(&[BOT_PROVIDER_TOKENS]))),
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

/// One lever's setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// The index into the lever's names, narrowest first.
    Level(u8),
    Set(Names),
    /// `None` is no limit.
    Limit(Option<u64>),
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
            Kind::Limit => Value::Limit(Some(0)),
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
            Kind::Limit => Value::Limit(None),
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
            Kind::Limit => json
                .as_u64()
                .map(|n| Value::Limit(Some(n)))
                .ok_or_else(|| "is not a non-negative number".to_string()),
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
            (Value::Limit(Some(n)), Kind::Limit) => n.to_string(),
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

/// Paths of levers removed unread, which a value stored before then still
/// names. Read past rather than stripped by a migration: every stored access
/// names them, and the backfill rewrites each one without them in pages.
const UNREAD_PATHS: [&str; 10] = [
    "audience.read",
    "audience.drive",
    "artifacts.visibility",
    "memory",
    "budget.turnMinutes",
    "budget.spendUsd",
    "budget.cpu",
    "budget.memory",
    "budget.storage",
    "budget.sandboxes",
];

/// Paths of renamed levers, old to new, which a value stored before the
/// rename still names: read as the new lever, so a stored grant survives
/// until the backfill rewrites the row.
const RENAMED_PATHS: [(&str, &str); 1] = [("feedback.read", "feedback.handle")];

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
    /// reads: a level's name, `"any"` or a sorted list, and a limit in its
    /// unit (`null` unlimited). An unset `trustedSenders` is left out, so a
    /// Task whose policies name no trusted sender reads on a version older
    /// than the lever.
    pub(crate) fn to_stored(&self) -> Json {
        Json::Object(
            LeverKey::all()
                .filter(|&k| k != LeverKey::TrustedSenders || !matches!(self.get(k), Value::Unset))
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
            if UNREAD_PATHS.contains(&path.as_str()) {
                continue;
            }
            let path = RENAMED_PATHS
                .iter()
                .find(|(old, _)| old == path)
                .map_or(path.as_str(), |(_, new)| new);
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
        (Kind::Set(_) | Kind::Places, Json::Array(items)) => {
            Ok(Value::Set(Names::Only(set(items)?)))
        }
        (Kind::Limit, Json::Null) => Ok(Value::Limit(None)),
        (Kind::Limit, Json::Number(n)) => n
            .as_u64()
            .map(|n| Value::Limit(Some(n)))
            .ok_or("is not a count".to_string()),
        (Kind::Level(_), Json::String(_)) => Value::parse(key, json),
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
        let off = parse(LeverKey::FeedbackHandle, json!(false));
        let on = parse(LeverKey::FeedbackHandle, json!(true));
        assert_eq!(on.meet(&off), off);
        assert_eq!(Value::widest(LeverKey::FeedbackHandle), on);
        let a = parse(LeverKey::Profiles, json!(["grafana", "auth"]));
        let b = parse(LeverKey::Profiles, json!(["grafana"]));
        assert_eq!(a.meet(&b), b);
        assert_eq!(Value::widest(LeverKey::Profiles).meet(&a), a);
    }

    #[test]
    fn a_limit_meets_at_the_smaller_and_no_limit_is_the_widest() {
        let a = parse(LeverKey::DelegateChildren, json!(2));
        let b = parse(LeverKey::DelegateChildren, json!(5));
        assert_eq!(a.meet(&b), a);
        assert_eq!(Value::widest(LeverKey::DelegateChildren).meet(&b), b);
        assert_eq!(a.display(LeverKey::DelegateChildren), "2");
        assert_eq!(
            Value::widest(LeverKey::DelegateChildren).display(LeverKey::DelegateChildren),
            "unlimited"
        );
    }

    /// Settings of every kind, to check the meet's laws on.
    fn samples(key: LeverKey) -> Vec<Value> {
        let raws: Vec<Json> = match key {
            LeverKey::Profiles => vec![json!([]), json!(["grafana"]), json!(["grafana", "auth"])],
            LeverKey::Secrets => vec![json!(["task"]), json!(["user", "team"])],
            LeverKey::FeedbackHandle => vec![json!(false), json!(true)],
            LeverKey::Credentials => vec![json!([]), json!(["botProviderTokens"])],
            LeverKey::DelegateDepth => vec![json!(0), json!(3)],
            LeverKey::Linear | LeverKey::Slack | LeverKey::TrustedSenders => {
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
            for value in samples(key) {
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
            closed.get(LeverKey::Profiles),
            &Value::narrowest(LeverKey::Profiles)
        );
        assert_eq!(
            Levers::from_stored(&json!({})).map(|l| l.get(LeverKey::Linear).clone()),
            Ok(Value::Unset)
        );
        assert!(Value::parse(LeverKey::Slack, &json!("all")).is_err());
    }

    #[test]
    fn reading_feedback_is_off_unless_a_policy_turns_it_on() {
        let on = parse(LeverKey::FeedbackHandle, json!(true));
        assert_eq!(
            Value::narrowest(LeverKey::FeedbackHandle).meet(&on),
            Value::narrowest(LeverKey::FeedbackHandle)
        );
        assert_eq!(on.display(LeverKey::FeedbackHandle), "true");
    }

    #[test]
    fn a_value_outside_a_levers_names_is_refused() {
        assert!(Value::parse(LeverKey::Secrets, &json!("plain")).is_err());
        assert!(Value::parse(LeverKey::FeedbackHandle, &json!("maybe")).is_err());
        assert!(Value::parse(LeverKey::Credentials, &json!(["team"])).is_err());
        assert!(Value::parse(LeverKey::DelegateDepth, &json!(-1)).is_err());
        assert!(Value::parse(LeverKey::DelegateDepth, &json!("4")).is_err());
    }

    #[test]
    fn a_stored_secrets_word_does_not_read() {
        for word in ["none", "network"] {
            assert!(unstored(LeverKey::Secrets, &json!(word)).is_err(), "{word}");
        }
    }

    #[test]
    fn every_setting_survives_the_stored_encoding() {
        let mut levers = Levers::widest().meet(&Levers::narrowest());
        assert_eq!(Levers::from_stored(&levers.to_stored()), Ok(levers.clone()));
        levers = Levers::widest();
        levers.set(
            LeverKey::Profiles,
            parse(LeverKey::Profiles, json!(["grafana"])),
        );
        levers.set(
            LeverKey::DelegateDepth,
            parse(LeverKey::DelegateDepth, json!(3)),
        );
        let stored = levers.to_stored();
        assert_eq!(stored["delegate.depth"], json!(3));
        assert_eq!(stored["profiles"], json!(["grafana"]));
        assert_eq!(Levers::from_stored(&stored), Ok(levers));
        let narrowest = Levers::from_stored(&json!({})).expect("empty map");
        assert_eq!(narrowest, Levers::narrowest());
    }

    #[test]
    fn a_stored_path_naming_no_lever_does_not_read() {
        let refused = Levers::from_stored(&json!({"tasks.read": "any"}));
        assert_eq!(refused, Err("`tasks.read` is not a lever".to_string()));
        let refused = Levers::from_stored(&json!({"services": ["grafana"]}));
        assert_eq!(refused, Err("`services` is not a lever".to_string()));
    }

    #[test]
    fn a_stored_lever_removed_unread_is_read_past_and_no_policy_names_it() {
        let mut stored = Levers::narrowest().to_stored();
        for path in UNREAD_PATHS {
            stored[path] = json!("team");
            assert_eq!(LeverKey::at(path), None, "{path}");
        }
        assert_eq!(Levers::from_stored(&stored), Ok(Levers::narrowest()));
    }

    #[test]
    fn a_stored_lever_under_its_old_path_reads_as_the_renamed_one() {
        for (old, new) in RENAMED_PATHS {
            assert_eq!(LeverKey::at(old), None, "{old}");
            let key = LeverKey::at(new).expect(new);
            let mut widest = Levers::narrowest();
            widest.set(key, Value::widest(key));
            let mut stored = widest.to_stored();
            let value = stored.as_object_mut().expect("map").remove(new).expect(new);
            stored[old] = value;
            assert_eq!(Levers::from_stored(&stored), Ok(widest), "{old}");
        }
    }
}

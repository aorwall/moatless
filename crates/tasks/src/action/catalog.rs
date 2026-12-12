//! The Actions a deployment offers and who may approve them, from Helm's
//! `actions`. Read once at startup; a change ships with a redeploy.

use std::collections::BTreeMap;

use moatless_core::config::DeclaredActions;

use super::spec::ActionSpec;

/// Every Action the deployment offers, checked.
#[derive(Debug, Clone, Default)]
pub struct ActionCatalog {
    actions: BTreeMap<String, ActionSpec>,
    groups: BTreeMap<String, Vec<String>>,
}

impl ActionCatalog {
    /// Parse and check every definition. Any bad one fails the whole catalog,
    /// so a typo stops the rollout rather than dropping the Action unseen.
    pub fn from_declared(declared: &DeclaredActions) -> Result<Self, String> {
        let mut actions = BTreeMap::new();
        for (index, raw) in declared.definitions.iter().enumerate() {
            let spec: ActionSpec = serde_json::from_value(raw.clone())
                .map_err(|e| format!("actions.definitions[{index}]: {e}"))?;
            spec.check()
                .map_err(|e| format!("action `{}`: {e}", spec.name))?;
            if !declared.groups.contains_key(&spec.approved_by.group) {
                return Err(format!(
                    "action `{}`: `approvedBy.group` `{}` is not in actions.groups",
                    spec.name, spec.approved_by.group
                ));
            }
            if actions.insert(spec.name.clone(), spec).is_some() {
                return Err(format!("action `{}` is defined twice", raw["name"]));
            }
        }
        Ok(Self {
            actions,
            groups: declared.groups.clone(),
        })
    }

    pub fn get(&self, name: &str) -> Option<&ActionSpec> {
        self.actions.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &ActionSpec> {
        self.actions.values()
    }

    /// Whether `login` may approve a request for `spec`.
    pub fn may_approve(&self, spec: &ActionSpec, login: &str) -> bool {
        self.groups
            .get(&spec.approved_by.group)
            .is_some_and(|members| members.iter().any(|m| m.eq_ignore_ascii_case(login)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn definition(name: &str, group: &str) -> serde_json::Value {
        json!({
            "name": name,
            "title": "Restart",
            "executor": { "kind": "aws-lambda", "function": "arn:aws:lambda:eu-north-1:1:function:f" },
            "inputs": { "target": { "pattern": "^[a-z]+$" } },
            "requestedBy": { "loops": [{ "repo": "https://github.com/acme/ops", "loop": "monitor" }] },
            "approvedBy": { "group": group },
            "expiresAfter": "30m"
        })
    }

    fn declared(definitions: Vec<serde_json::Value>) -> DeclaredActions {
        DeclaredActions {
            groups: BTreeMap::from([("responders".to_string(), vec!["Alice".to_string()])]),
            definitions,
            aws_lambda: Default::default(),
        }
    }

    #[test]
    fn a_valid_catalog_answers_who_may_approve() {
        let catalog =
            ActionCatalog::from_declared(&declared(vec![definition("restart", "responders")]))
                .unwrap();
        let spec = catalog.get("restart").unwrap();
        assert!(catalog.may_approve(spec, "alice"));
        assert!(!catalog.may_approve(spec, "mallory"));
    }

    #[test]
    fn an_unknown_group_a_duplicate_or_a_bad_definition_fails_the_catalog() {
        for definitions in [
            vec![definition("restart", "nobody")],
            vec![
                definition("restart", "responders"),
                definition("restart", "responders"),
            ],
            vec![json!({ "name": "restart" })],
        ] {
            assert!(ActionCatalog::from_declared(&declared(definitions)).is_err());
        }
    }
}

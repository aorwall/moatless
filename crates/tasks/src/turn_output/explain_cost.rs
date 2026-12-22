//! Whether listing why a value does not fit a schema is affordable.
//!
//! `Validator::is_valid` reuses its answers. `Validator::iter_errors` does
//! not: it builds the errors of every `anyOf` branch, so a schema of a few
//! branches that reference each other takes exponential time and memory.

use serde_json::Value;

/// The most (subschema, value) pairs an explanation may visit.
const MAX_VISITS: usize = 20_000;

/// The deepest a walk may go. A reference cycle that never descends into the
/// value ends here rather than in a stack overflow.
const MAX_DEPTH: usize = 256;

/// Whether explaining `value` against `schema` stays within bounds. It counts
/// high, and answers no for a reference it cannot follow.
pub(super) fn affordable(schema: &Value, value: &Value) -> bool {
    // A nested `$id` changes what the references under it point at.
    let ids = schema.to_string().matches("\"$id\"").count();
    if ids > usize::from(schema.get("$id").is_some()) {
        return false;
    }
    let mut walk = Walk {
        root: schema,
        left: MAX_VISITS,
    };
    walk.visit(schema, value, 0).is_some()
}

struct Walk<'a> {
    root: &'a Value,
    left: usize,
}

impl<'a> Walk<'a> {
    /// Count `schema` applied to `value`, `None` once past a bound.
    fn visit(&mut self, schema: &'a Value, value: &Value, depth: usize) -> Option<()> {
        self.spend(1)?;
        if depth > MAX_DEPTH {
            return None;
        }
        let Some(keywords) = schema.as_object() else {
            return Some(());
        };
        for (keyword, argument) in keywords {
            match keyword.as_str() {
                "$defs" | "definitions" | "const" | "default" | "examples" => {}
                "enum" => self.spend(argument.as_array().map_or(0, Vec::len))?,
                "$ref" => {
                    let target = self.root.pointer(argument.as_str()?.strip_prefix('#')?)?;
                    self.visit(target, value, depth + 1)?;
                }
                "$dynamicRef" | "$recursiveRef" => return None,
                "properties" => {
                    for (name, property) in argument.as_object()? {
                        if let Some(child) = value.get(name) {
                            self.visit(property, child, depth + 1)?;
                        }
                    }
                }
                "items" if argument.is_object() => {
                    for child in value.as_array().into_iter().flatten() {
                        self.visit(argument, child, depth + 1)?;
                    }
                }
                "allOf" | "anyOf" | "oneOf" => {
                    for branch in argument.as_array()? {
                        self.visit(branch, value, depth + 1)?;
                    }
                }
                _ => self.visit_other(argument, value, depth)?,
            }
        }
        Some(())
    }

    /// A keyword this walk does not tell apart: every schema in its argument
    /// counts for `value` and for each of its children.
    fn visit_other(&mut self, argument: &'a Value, value: &Value, depth: usize) -> Option<()> {
        let nested: Vec<&Value> = match argument {
            Value::Object(entries) => std::iter::once(argument).chain(entries.values()).collect(),
            Value::Array(entries) => entries.iter().collect(),
            _ => return Some(()),
        };
        let children: Vec<&Value> = match value {
            Value::Object(entries) => entries.values().collect(),
            Value::Array(entries) => entries.iter().collect(),
            _ => Vec::new(),
        };
        for schema in nested.into_iter().filter(|schema| schema.is_object()) {
            self.visit(schema, value, depth + 1)?;
            for child in &children {
                self.visit(schema, child, depth + 1)?;
            }
        }
        Some(())
    }

    fn spend(&mut self, visits: usize) -> Option<()> {
        self.left = self.left.checked_sub(visits)?;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_ordinary_report_is_explained() {
        let schema = json!({
            "type": "object",
            "properties": {
                "findings": { "type": "array", "items": { "$ref": "#/$defs/finding" } },
                "note": { "anyOf": [{ "type": "string" }, { "type": "null" }] }
            },
            "$defs": { "finding": {
                "type": "object",
                "required": ["file"],
                "properties": {
                    "file": { "type": "string" },
                    "line": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
                    "severity": { "enum": ["high", "medium", "low"] }
                },
                "additionalProperties": false
            } }
        });
        let finding = json!({ "file": "src/lib.rs", "line": 3, "severity": "high" });
        let value = json!({ "findings": vec![finding; 200], "note": null });
        assert!(affordable(&schema, &value));
    }

    #[test]
    fn a_long_list_of_inline_objects_is_explained() {
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let fields = |value: Value| -> Value {
            names
                .iter()
                .map(|name| ((*name).to_string(), value.clone()))
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        let schema = json!({
            "type": "array",
            "items": { "type": "object", "properties": fields(json!({ "type": "string" })) }
        });
        assert!(affordable(&schema, &json!(vec![fields(json!("x")); 800])));
    }

    #[test]
    fn references_that_multiply_are_not() {
        let step = json!({ "items": { "$ref": "#/$defs/a" } });
        let recursive = json!({
            "$ref": "#/$defs/a",
            "$defs": { "a": { "anyOf": [step.clone(), step] } }
        });
        let nested = (0..40).fold(json!(1), |inner, _| json!([inner]));
        assert!(!affordable(&recursive, &nested));

        let cycle = json!({ "$ref": "#/$defs/a", "$defs": { "a": { "$ref": "#/$defs/a" } } });
        assert!(!affordable(&cycle, &json!(1)));

        let renamed = json!({ "$defs": { "a": { "$id": "https://example.com/a" } } });
        assert!(!affordable(&renamed, &json!(1)));
    }
}

//! The T3 client's own schema for a thread, and the check that a projected
//! payload matches it.
//!
//! `contract/t3-thread.schema.json` is generated in the T3 fork; its `$comment`
//! names the script and the commit, and the `t3-development` skill says when to
//! refresh it. JSON Schema cannot hold a check the client runs while decoding,
//! such as a trimmed id, so a test asserts those itself.
#![cfg_attr(
    not(test),
    expect(clippy::expect_used, reason = "tests fail by panicking")
)]

use std::sync::LazyLock;

use jsonschema::Validator;
use jsonschema::error::{ValidationError, ValidationErrorKind};
use serde_json::{Value, json};

static THREAD_SHELL: LazyLock<Validator> = LazyLock::new(|| validator("ThreadShell"));
static THREAD_PROJECTION: LazyLock<Validator> = LazyLock::new(|| validator("ThreadProjection"));

/// Keys Moatless sends that the client's schema does not declare, by the last
/// named segment of their object's path. The client drops an undeclared key, so
/// each costs bytes only; listed so a new one still fails.
const UNDECLARED: &[(&str, &[&str])] = &[
    ("thread", &["latestTurn", "session"]),
    ("plans", &["updatedAt"]),
];

fn validator(definition: &str) -> Validator {
    let mut document: Value =
        serde_json::from_str(include_str!("../contract/t3-thread.schema.json"))
            .expect("the checked-in schema is JSON");
    document["$ref"] = json!(format!("#/$defs/{definition}"));
    jsonschema::draft202012::new(&document).expect("the checked-in schema compiles")
}

/// Panics, naming each path, unless the client can decode `thread` as a listing
/// row.
pub fn assert_thread_shell(thread: &Value) {
    assert_matches(&THREAD_SHELL, "thread", thread);
}

/// Panics, naming each path, unless the client can decode `projection` as a
/// whole thread.
pub fn assert_thread_projection(projection: &Value) {
    assert_matches(&THREAD_PROJECTION, "projection", projection);
}

fn assert_matches(schema: &Validator, root: &str, value: &Value) {
    let failures = failures(schema, root, value);
    assert!(
        failures.is_empty(),
        "the {root} does not match the T3 client's schema:\n{}",
        failures.join("\n")
    );
}

/// `root` names `value` in each path, and in [`UNDECLARED`].
fn failures(schema: &Validator, root: &str, value: &Value) -> Vec<String> {
    schema
        .iter_errors(value)
        .flat_map(|error| describe(root, &error))
        .collect()
}

/// The failure itself rather than "matches no branch": a union is read through
/// the branch the value came closest to.
fn describe(root: &str, error: &ValidationError<'_>) -> Vec<String> {
    let path = format!("{root}{}", error.instance_path());
    match error.kind() {
        ValidationErrorKind::AnyOf { context } => context
            .iter()
            .min_by_key(|branch| branch.len())
            .map_or_else(Vec::new, |branch| {
                branch
                    .iter()
                    .flat_map(|error| describe(root, error))
                    .collect()
            }),
        ValidationErrorKind::AdditionalProperties { unexpected } => {
            let known = undeclared_at(&path);
            let new: Vec<&str> = unexpected
                .iter()
                .map(String::as_str)
                .filter(|key| !known.contains(key))
                .collect();
            if new.is_empty() {
                return Vec::new();
            }
            vec![format!("{path}: undeclared {}", new.join(", "))]
        }
        _ => vec![format!("{path}: {}", error.masked())],
    }
}

fn undeclared_at(path: &str) -> &'static [&'static str] {
    let object = path
        .rsplit('/')
        .find(|segment| segment.parse::<usize>().is_err())
        .unwrap_or_default();
    UNDECLARED
        .iter()
        .find(|(name, _)| *name == object)
        .map_or(&[], |(_, keys)| keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threads_undeclared_keys_are_refused_on_the_projection_around_it() {
        let projection = json!({ "session": null, "thread": { "session": null } });

        let undeclared: Vec<String> = failures(&THREAD_PROJECTION, "projection", &projection)
            .into_iter()
            .filter(|failure| failure.contains("undeclared"))
            .collect();

        assert_eq!(undeclared, ["projection: undeclared session"]);
    }
}

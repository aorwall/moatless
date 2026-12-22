//! What makes a JSON Schema usable as a Turn's output schema, and what makes a
//! value fit one.

use jsonschema::{PatternOptions, Validator};
use serde_json::Value;

use moatless_types::message::is_slash_command;

use super::explain_cost::affordable;

/// The largest output schema, in characters of compact JSON. It is repeated in
/// the prompt of the Turn it is asked of.
pub const MAX_SCHEMA_CHARS: usize = 32_000;

/// The largest output value, in characters of compact JSON.
pub const MAX_VALUE_CHARS: usize = 64_000;

/// The most problems one refusal lists.
const MAX_PROBLEMS: usize = 10;

/// The longest a refusal may be: a problem quotes the value it found.
const MAX_REFUSAL_CHARS: usize = 2_000;

/// Why a schema cannot be asked for, or a value does not answer one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OutputSchemaError {
    #[error("An output schema must be a JSON object holding a JSON Schema.")]
    NotAnObject,

    #[error("The output schema is {0} characters; the most is {MAX_SCHEMA_CHARS}.")]
    SchemaTooLarge(usize),

    #[error("The output schema is not a usable JSON Schema: {0}")]
    Unusable(String),

    #[error("A command cannot be asked for a result. Ask for it in a message.")]
    AskedOfCommand,

    #[error("The result is {0} characters; the most is {MAX_VALUE_CHARS}.")]
    ValueTooLarge(usize),

    /// The text lists each place that does not fit, one per line.
    #[error("The result does not fit the output schema:\n{0}")]
    DoesNotFit(String),

    #[error(
        "The result does not fit the output schema, which is too intertwined to say where. \
         Check the value against the schema you were given."
    )]
    DoesNotFitSomewhere,
}

/// Refuse a schema no value could be checked against, saying why.
pub fn check_schema(schema: &Value) -> Result<(), OutputSchemaError> {
    if !schema.is_object() {
        return Err(OutputSchemaError::NotAnObject);
    }
    let chars = compact_chars(schema);
    if chars > MAX_SCHEMA_CHARS {
        return Err(OutputSchemaError::SchemaTooLarge(chars));
    }
    compile(schema).map(|_| ())
}

/// [`check_schema`], for a message whose text is the prompt itself. A slash
/// command is refused too: it would read the instructions as its arguments.
pub fn check_ask(schema: &Value, message: &str) -> Result<(), OutputSchemaError> {
    if is_slash_command(message) {
        return Err(OutputSchemaError::AskedOfCommand);
    }
    check_schema(schema)
}

/// Refuse a value that does not fit `schema`, naming each place it does not.
pub fn check_value(schema: &Value, value: &Value) -> Result<(), OutputSchemaError> {
    let chars = compact_chars(value);
    if chars > MAX_VALUE_CHARS {
        return Err(OutputSchemaError::ValueTooLarge(chars));
    }
    let validator = compile(schema)?;
    if validator.is_valid(value) {
        return Ok(());
    }
    if !affordable(schema, value) {
        return Err(OutputSchemaError::DoesNotFitSomewhere);
    }
    let problems: Vec<String> = validator
        .iter_errors(value)
        .take(MAX_PROBLEMS)
        .map(|problem| {
            let at = problem.instance_path().to_string();
            let at = if at.is_empty() { "(root)" } else { &at };
            format!("- {at}: {problem}")
        })
        .collect();
    Err(OutputSchemaError::DoesNotFit(cut(&problems.join("\n"))))
}

/// The prompt text asking a Turn for a result that fits `schema`.
pub fn instructions(schema: &Value) -> String {
    format!(
        "<output_schema>\n\
         A program reads the result of this turn, not a person. When the work is done, submit \
         one JSON value that fits this JSON Schema:\n\n\
         {schema}\n\n\
         Submit it with `moat tasks submit-output`, which reads the JSON from stdin:\n\n\
         moat tasks submit-output <<'JSON'\n\
         …\n\
         JSON\n\n\
         If you could not finish, still submit, with the fields that say so. A refused \
         submission names what did not fit: correct it and submit again.\n\
         </output_schema>"
    )
}

/// A linear-time regex engine, deliberately: the default one backtracks, so a
/// schema's `pattern` could hold a thread. It refuses look-around.
fn compile(schema: &Value) -> Result<Validator, OutputSchemaError> {
    jsonschema::options()
        .with_pattern_options(PatternOptions::regex())
        .build(schema)
        .map_err(|e| OutputSchemaError::Unusable(cut(&e.to_string())))
}

fn compact_chars(value: &Value) -> usize {
    value.to_string().chars().count()
}

fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_REFUSAL_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn verdict() -> Value {
        json!({
            "type": "object",
            "required": ["verdict"],
            "properties": {
                "verdict": { "enum": ["pass", "fail"] },
                "findings": { "type": "array", "items": { "type": "string" } }
            }
        })
    }

    #[test]
    fn a_value_that_fits_is_taken() {
        check_value(&verdict(), &json!({ "verdict": "pass", "findings": [] })).unwrap();
    }

    #[test]
    fn a_refusal_names_every_place_that_does_not_fit() {
        let refusal = check_value(&verdict(), &json!({ "verdict": "maybe", "findings": [1] }))
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("- /verdict: "), "{refusal}");
        assert!(refusal.contains("- /findings/0: "), "{refusal}");

        let refusal = check_value(&verdict(), &json!({})).unwrap_err().to_string();
        assert!(refusal.contains("- (root): "), "{refusal}");
    }

    #[test]
    fn a_refusal_is_bounded() {
        let schema = json!({ "type": "integer" });
        let refusal = check_value(&schema, &json!("å".repeat(10_000)))
            .unwrap_err()
            .to_string();
        assert!(
            refusal.chars().count() < MAX_REFUSAL_CHARS + 100,
            "{refusal}"
        );
    }

    /// Listing these errors would build two to the power of 100 of them.
    #[test]
    fn a_value_too_costly_to_explain_is_still_refused() {
        let step = |most: usize| json!({ "items": { "$ref": "#/$defs/a" }, "maxItems": most });
        let schema = json!({
            "$ref": "#/$defs/a",
            "$defs": { "a": { "type": "array", "anyOf": [step(1), step(2)] } }
        });
        let value = (0..100).fold(json!(1), |inner, _| json!([inner]));
        assert_eq!(
            check_value(&schema, &value),
            Err(OutputSchemaError::DoesNotFitSomewhere)
        );
    }

    #[test]
    fn a_value_past_the_bound_is_refused_unchecked() {
        let refusal = check_value(&json!({}), &json!("a".repeat(MAX_VALUE_CHARS)))
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("the most is 64000"), "{refusal}");
    }

    #[test]
    fn schemas_nothing_can_be_checked_against_are_refused() {
        for schema in [
            json!([]),
            json!("object"),
            json!({ "type": "nope" }),
            json!({ "$ref": "https://example.com/schema.json" }),
            json!({ "$ref": "file:///etc/passwd" }),
            json!({ "type": "string", "pattern": "(?=a)b" }),
            json!({ "description": "a".repeat(MAX_SCHEMA_CHARS) }),
        ] {
            assert!(check_schema(&schema).is_err(), "{schema}");
        }
        check_schema(&verdict()).unwrap();
        check_schema(&json!({})).unwrap();
    }

    #[test]
    fn the_instructions_carry_the_schema_and_the_command() {
        let text = instructions(&verdict());
        assert!(text.contains(&verdict().to_string()), "{text}");
        assert!(text.contains("moat tasks submit-output"), "{text}");
    }
}

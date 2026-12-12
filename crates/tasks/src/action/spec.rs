//! An Action's definition from Helm's `actions.definitions`: the checks it
//! must pass at startup, and the typed inputs a request is held to.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Longest string input, after trimming.
const MAX_STRING_CHARS: usize = 256;
/// Most items a `list` input takes when it names no `max`.
const DEFAULT_LIST_MAX: usize = 20;
const MIN_EXPIRY_SECS: i64 = 60;
const MAX_EXPIRY_SECS: i64 = 24 * 3600;

/// One entry of Helm's `actions.definitions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActionSpec {
    /// What a request names, e.g. `prod-containment`.
    pub name: String,
    pub title: String,
    /// What the Action does and when to use it: the agent reads it in
    /// `moat actions list`, and the approver on the card.
    #[serde(default)]
    pub description: String,
    pub executor: ExecutorSpec,
    #[serde(default)]
    pub inputs: BTreeMap<String, InputSpec>,
    pub requested_by: RequestedBy,
    pub approved_by: ApprovedBy,
    /// How long a request waits for an answer, e.g. `30m`.
    pub expires_after: String,
    /// How many runs of the Action may be in flight at once.
    #[serde(default = "one")]
    pub concurrency: u32,
}

fn one() -> u32 {
    1
}

/// What runs an approved request. The backend invokes it as the Action's
/// invoker role; no credential reaches a Sandbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum ExecutorSpec {
    #[serde(rename = "aws-lambda", rename_all = "camelCase")]
    AwsLambda {
        /// The function's ARN.
        function: String,
        /// Invoke with `dry_run: true` at request time and show the answer
        /// on the card.
        #[serde(default)]
        dry_run: bool,
        /// The role assumed to invoke `function`. [`ActionCatalog`] fills it
        /// from `awsLambda.roleArn` when unset, and refuses an Action with
        /// neither rather than invoke as the backend.
        ///
        /// [`ActionCatalog`]: super::catalog::ActionCatalog
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role_arn: Option<String>,
    },
}

impl ExecutorSpec {
    pub fn dry_run(&self) -> bool {
        match self {
            Self::AwsLambda { dry_run, .. } => *dry_run,
        }
    }
}

/// One typed input. Exactly one of `enum`, `pattern` and `integer` says what
/// a value is; free text is never an input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InputSpec {
    #[serde(default, rename = "enum", skip_serializing_if = "Option::is_none")]
    pub one_of: Option<Vec<String>>,
    /// Anchored with `^…$`, so it describes the whole value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub integer: bool,
    /// The least integer value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<i64>,
    /// The most items of a `list`, else the greatest integer value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub list: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// Who may request the Action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RequestedBy {
    /// The Loops whose Tasks may request it.
    #[serde(default)]
    pub loops: Vec<LoopRef>,
}

/// One Loop, named as Helm's `loops` entries name it. The repository is part
/// of the name: a `LOOP.md` directory of the same name in another repository
/// is a different Loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopRef {
    /// Git URL of the global repository whose `.moatless/loops/` holds it.
    pub repo: String,
    /// The `LOOP.md` directory name.
    #[serde(rename = "loop")]
    pub loop_name: String,
}

impl std::fmt::Display for LoopRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}` in {}", self.loop_name, self.repo)
    }
}

/// Who may approve a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovedBy {
    /// A group in Helm's `actions.groups`.
    pub group: String,
    #[serde(default = "one")]
    pub approvals: u32,
    /// Where a request is also posted for an answer. `None` shows it only on
    /// the card in its Task's thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackApprovals>,
}

/// Helm's `approvedBy.slack`: the channels an Action's requests may be posted
/// to, with Approve and Decline buttons.
///
/// A request goes to its Task's own Slack thread or Room, read from the Task's
/// Binding, and only when that is in one of `channels`; neither a Loop nor an
/// agent names where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SlackApprovals {
    /// The key of a Slack entry in Helm's `connections`, whose app posts the
    /// request and whose signing secret every click is verified with.
    pub connection: String,
    /// Channel ids, e.g. `C0123ABCD`, not names.
    pub channels: Vec<String>,
}

impl ActionSpec {
    /// Why the definition cannot be used, if it cannot.
    pub fn check(&self) -> Result<(), String> {
        let slug = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if self.name.is_empty() || self.name.len() > 63 || !self.name.chars().all(slug) {
            return Err(format!(
                "`name` `{}` must be 1 to 63 lowercase letters, digits or `-`",
                self.name
            ));
        }
        if self.title.trim().is_empty() {
            return Err("`title` is empty".to_string());
        }
        match &self.executor {
            ExecutorSpec::AwsLambda {
                function, role_arn, ..
            } => {
                if !function.starts_with("arn:aws:lambda:") {
                    return Err("`executor.function` must be a Lambda function ARN".to_string());
                }
                if role_arn
                    .as_deref()
                    .is_some_and(|role| !role.starts_with("arn:aws:iam::"))
                {
                    return Err("`executor.roleArn` must be an IAM role ARN".to_string());
                }
            }
        }
        for (name, input) in &self.inputs {
            input.check().map_err(|e| format!("input `{name}`: {e}"))?;
        }
        if self
            .requested_by
            .loops
            .iter()
            .any(|l| l.repo.trim().is_empty() || l.loop_name.trim().is_empty())
        {
            return Err("every `requestedBy.loops` entry needs a `repo` and a `loop`".to_string());
        }
        if self.requested_by.loops.is_empty() {
            return Err("`requestedBy.loops` names no Loop, so nothing may request it".to_string());
        }
        if self.approved_by.group.trim().is_empty() {
            return Err("`approvedBy.group` is empty".to_string());
        }
        if self.approved_by.approvals != 1 {
            return Err(
                "`approvedBy.approvals` must be 1: the two-person rule is not supported yet"
                    .to_string(),
            );
        }
        if let Some(slack) = &self.approved_by.slack {
            if slack.connection.trim().is_empty() {
                return Err("`approvedBy.slack.connection` is empty".to_string());
            }
            if slack.channels.is_empty() {
                return Err("`approvedBy.slack.channels` is empty".to_string());
            }
            let id = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit();
            for channel in &slack.channels {
                if !(channel.starts_with('C') || channel.starts_with('G'))
                    || !(9..=21).contains(&channel.len())
                    || !channel.chars().all(id)
                {
                    return Err(format!(
                        "`approvedBy.slack.channels` `{channel}` is not a Slack channel id like `C0123ABCD`"
                    ));
                }
            }
        }
        if self.concurrency == 0 {
            return Err("`concurrency` must be at least 1".to_string());
        }
        self.expiry_secs()?;
        Ok(())
    }

    /// `expiresAfter` in seconds: a whole number of `s`, `m` or `h`, from a
    /// minute to a day.
    pub fn expiry_secs(&self) -> Result<i64, String> {
        let raw = self.expires_after.trim();
        let bad = || format!("`expiresAfter` `{raw}` is not like `30m`, `90s` or `2h`");
        let unit = raw.chars().last().ok_or_else(bad)?;
        let count: i64 = raw[..raw.len() - unit.len_utf8()]
            .parse()
            .map_err(|_| bad())?;
        let secs = match unit {
            's' => count,
            'm' => count.saturating_mul(60),
            'h' => count.saturating_mul(3600),
            _ => return Err(bad()),
        };
        if !(MIN_EXPIRY_SECS..=MAX_EXPIRY_SECS).contains(&secs) {
            return Err(format!(
                "`expiresAfter` must be from 1m to 24h, not `{raw}`"
            ));
        }
        Ok(secs)
    }

    /// The request's inputs as the executor receives them, or why they do not
    /// meet the schema. A missing optional input is left out; an unknown one
    /// is refused.
    pub fn validate_inputs(
        &self,
        given: &Map<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        if let Some(unknown) = given.keys().find(|key| !self.inputs.contains_key(*key)) {
            return Err(format!("`{unknown}` is not an input of `{}`", self.name));
        }
        let mut out = Map::new();
        for (name, spec) in &self.inputs {
            match given.get(name) {
                None | Some(Value::Null) if spec.optional => {}
                None | Some(Value::Null) => return Err(format!("input `{name}` is required")),
                Some(value) => {
                    let value = spec
                        .coerce(value)
                        .map_err(|e| format!("input `{name}`: {e}"))?;
                    out.insert(name.clone(), value);
                }
            }
        }
        Ok(out)
    }
}

impl InputSpec {
    fn check(&self) -> Result<(), String> {
        let kinds = [self.one_of.is_some(), self.pattern.is_some(), self.integer];
        if kinds.iter().filter(|set| **set).count() != 1 {
            return Err("give exactly one of `enum`, `pattern` and `integer`".to_string());
        }
        if self.one_of.as_ref().is_some_and(Vec::is_empty) {
            return Err("`enum` is empty".to_string());
        }
        if let Some(pattern) = &self.pattern {
            if !pattern.starts_with('^') || !pattern.ends_with('$') {
                return Err("`pattern` must be anchored with `^` and `$`".to_string());
            }
            Regex::new(pattern).map_err(|e| format!("`pattern` does not compile: {e}"))?;
        }
        if !self.integer && self.min.is_some() {
            return Err("`min` applies only to an `integer`".to_string());
        }
        if !self.integer && !self.list && self.max.is_some() {
            return Err("`max` applies only to an `integer` or a `list`".to_string());
        }
        if self.integer && self.list {
            return Err("an `integer` cannot be a `list`".to_string());
        }
        if self.list && self.max.is_some_and(|max| max < 1) {
            return Err("a `list`'s `max` must be at least 1".to_string());
        }
        Ok(())
    }

    fn coerce(&self, value: &Value) -> Result<Value, String> {
        if !self.list {
            return self.coerce_one(value);
        }
        let items: Vec<&Value> = match value {
            Value::Array(items) => items.iter().collect(),
            single => vec![single],
        };
        let max = self
            .max
            .and_then(|max| usize::try_from(max).ok())
            .unwrap_or(DEFAULT_LIST_MAX);
        if items.is_empty() || items.len() > max {
            return Err(format!("takes 1 to {max} values, not {}", items.len()));
        }
        items
            .into_iter()
            .map(|item| self.coerce_one(item))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array)
    }

    fn coerce_one(&self, value: &Value) -> Result<Value, String> {
        if self.integer {
            let number = match value {
                Value::Number(number) => number.as_i64(),
                Value::String(text) => text.trim().parse().ok(),
                _ => None,
            }
            .ok_or_else(|| "must be an integer".to_string())?;
            if self.min.is_some_and(|min| number < min) || self.max.is_some_and(|max| number > max)
            {
                return Err(format!("{number} is out of range"));
            }
            return Ok(Value::from(number));
        }
        let text = value
            .as_str()
            .map(str::trim)
            .ok_or_else(|| "must be a string".to_string())?;
        if text.is_empty() || text.chars().count() > MAX_STRING_CHARS {
            return Err(format!("must be 1 to {MAX_STRING_CHARS} characters"));
        }
        if let Some(allowed) = &self.one_of
            && !allowed.iter().any(|option| option == text)
        {
            return Err(format!("`{text}` is not one of {}", allowed.join(", ")));
        }
        if let Some(pattern) = &self.pattern {
            // Compiled at startup by `check`; a pattern that no longer compiles
            // refuses every value rather than accepting one.
            let matches = Regex::new(pattern).is_ok_and(|re| re.is_match(text));
            if !matches {
                return Err(format!("`{text}` does not match `{pattern}`"));
            }
        }
        Ok(Value::from(text))
    }
}

/// `sha256:<hex>` over the validated inputs and the dry run's answer: what
/// an approver saw, and what the executor is told was approved.
///
/// Hashed over `{"inputs":…,"preview":…}` with every object's keys sorted,
/// no whitespace and non-ASCII unescaped, so an executor recomputes it with
/// `json.dumps(v, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`.
pub fn approval_hash(inputs: &Value, preview: Option<&Value>) -> String {
    let mut canonical = String::new();
    write_canonical(
        &serde_json::json!({ "inputs": inputs, "preview": preview }),
        &mut canonical,
    );
    format!(
        "sha256:{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    )
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(key.as_str()).to_string());
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

#[cfg(test)]
#[path = "spec_tests.rs"]
mod spec_tests;

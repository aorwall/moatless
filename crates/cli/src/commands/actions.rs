//! `moat actions` — list, request and follow the Actions a task may ask a
//! person to approve. The backend runs an approved one; no credential reaches
//! the sandbox.

use clap::Subcommand;
use serde_json::{Map, Value};

use crate::client::{ClientError, MoatClient};
use crate::config::Config;
use crate::output;

#[derive(Subcommand)]
pub enum ActionsAction {
    /// List the Actions this task may request, with their inputs
    List {
        /// Requesting task; defaults to `$TASK_ID`
        #[arg(long)]
        task: Option<String>,
    },
    /// Ask a person to approve a run of an Action. A card in this task's
    /// thread asks; you get a message when it is answered and when the run
    /// finishes. Prints the request id
    Request {
        /// The Action's name, as `moat actions list` prints it
        name: String,
        /// One input as `key=value`; repeat a key for a list input
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
        /// Why, shown to the approver as your own words
        #[arg(long, default_value = "")]
        reason: String,
        /// Requesting task; defaults to `$TASK_ID`
        #[arg(long)]
        task: Option<String>,
    },
    /// Show where a request stands, and its result once it ran
    Status {
        /// The request id `moat actions request` printed
        request_id: String,
        /// Requesting task; defaults to `$TASK_ID`
        #[arg(long)]
        task: Option<String>,
    },
}

pub async fn run(
    client: &MoatClient,
    action: ActionsAction,
    cfg: &Config,
    json: bool,
) -> Result<(), ClientError> {
    match action {
        ActionsAction::List { task } => {
            let task_id = task_of(cfg, task)?;
            let resp = client
                .raw_get(&format!("/api/v1/tasks/{task_id}/actions"))
                .await?;
            output::emit(json, &resp, || print_list(&resp));
        }
        ActionsAction::Request {
            name,
            inputs,
            reason,
            task,
        } => {
            let task_id = task_of(cfg, task)?;
            let body = serde_json::json!({
                "action": name,
                "inputs": parse_inputs(&inputs)?,
                "reason": reason,
            });
            let resp = client
                .raw_post(&format!("/api/v1/tasks/{task_id}/actions/requests"), &body)
                .await?;
            output::emit(json, &resp, || {
                let id = resp["requestId"].as_str().unwrap_or_default();
                if resp["reused"] == true {
                    println!("An identical request is already waiting: {id}.");
                } else {
                    println!("Requested `{name}` (request {id}).");
                }
                if let Some(preview) = resp.get("preview") {
                    println!("Dry run: {preview}");
                }
                println!(
                    "You get a message when a person answers and when the run finishes; end \
                     your turn rather than waiting."
                );
            });
        }
        ActionsAction::Status { request_id, task } => {
            let task_id = task_of(cfg, task)?;
            let resp = client
                .raw_get(&format!(
                    "/api/v1/tasks/{task_id}/actions/requests/{request_id}"
                ))
                .await?;
            output::emit(json, &resp, || {
                println!(
                    "{} {}: {}",
                    resp["action"].as_str().unwrap_or_default(),
                    request_id,
                    resp["status"].as_str().unwrap_or_default()
                );
                if let Some(by) = resp["answeredBy"].as_str() {
                    println!(
                        "Answered by {by} in {}",
                        resp["answeredVia"].as_str().unwrap_or("?")
                    );
                }
                if let Some(error) = resp["error"].as_str() {
                    println!("Error: {error}");
                }
                if !resp["result"].is_null() {
                    println!("Result: {}", resp["result"]);
                }
            });
        }
    }
    Ok(())
}

fn task_of(cfg: &Config, task: Option<String>) -> Result<String, ClientError> {
    task.or_else(|| cfg.task_id().map(String::from))
        .ok_or_else(|| ClientError::Other("--task is required outside a sandbox".into()))
}

/// `key=value` pairs as an inputs object: a repeated key becomes a list, and
/// the server checks each value against the Action's schema.
fn parse_inputs(pairs: &[String]) -> Result<Map<String, Value>, ClientError> {
    let mut inputs = Map::new();
    for pair in pairs {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| ClientError::Other(format!("`{pair}` is not KEY=VALUE")))?;
        let value = Value::from(value);
        match inputs.get_mut(key) {
            None => {
                inputs.insert(key.to_string(), value);
            }
            Some(Value::Array(items)) => items.push(value),
            Some(first) => *first = Value::Array(vec![first.take(), value]),
        }
    }
    Ok(inputs)
}

fn print_list(resp: &Value) {
    let actions = resp["actions"].as_array().cloned().unwrap_or_default();
    if actions.is_empty() {
        println!("This task may request no Action.");
        return;
    }
    for action in actions {
        println!(
            "{}: {} (approved by `{}`, expires after {})",
            action["name"].as_str().unwrap_or_default(),
            action["title"].as_str().unwrap_or_default(),
            action["approverGroup"].as_str().unwrap_or_default(),
            action["expiresAfter"].as_str().unwrap_or_default(),
        );
        if let Some(description) = action["description"].as_str().filter(|d| !d.is_empty()) {
            println!("  {description}");
        }
        if let Some(inputs) = action["inputs"].as_object() {
            for (name, schema) in inputs {
                println!("  --input {name}=…  {schema}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_key_becomes_a_list() {
        let inputs = parse_inputs(&[
            "action=cordon".into(),
            "targets=a".into(),
            "targets=b".into(),
            "targets=c".into(),
        ])
        .unwrap();
        assert_eq!(
            Value::Object(inputs),
            serde_json::json!({ "action": "cordon", "targets": ["a", "b", "c"] })
        );
        assert!(parse_inputs(&["no-equals".into()]).is_err());
    }
}

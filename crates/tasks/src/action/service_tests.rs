use serde_json::json;

use super::*;

fn spec() -> ActionSpec {
    serde_json::from_value(json!({
        "name": "restart",
        "title": "Restart",
        "executor": { "kind": "aws-lambda", "function": "arn:aws:lambda:eu-north-1:1:function:f" },
        "requestedBy": { "loops": [{ "repo": "https://github.com/acme/ops", "loop": "monitor" }] },
        "approvedBy": { "group": "responders" },
        "expiresAfter": "30m"
    }))
    .unwrap()
}

#[test]
fn a_dry_run_names_no_approver_and_a_run_names_its_approval() {
    let id = Uuid::nil();
    let inputs = json!({ "target": "a" });
    let dry = payload(id, &spec(), &inputs, "task-1", Approval::DryRun);
    assert_eq!(dry["dry_run"], json!(true));
    assert_eq!(dry["approved_by"], Value::Null);

    let run = payload(
        id,
        &spec(),
        &inputs,
        "task-1",
        Approval::Approved {
            login: "alice",
            surface: "task",
        },
    );
    assert_eq!(run["dry_run"], json!(false));
    assert_eq!(run["approved_by"], json!("alice"));
    assert_eq!(run["surface"], json!("task"));
    assert_eq!(run["requested_by_task"], json!("task-1"));
    assert_eq!(run["inputs"], inputs);
}

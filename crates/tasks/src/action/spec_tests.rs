use serde_json::{Map, Value, json};

use super::*;

fn containment() -> ActionSpec {
    serde_json::from_value(json!({
        "name": "prod-containment",
        "title": "Run a prod containment step",
        "description": "Runs one containment step.",
        "executor": {
            "kind": "aws-lambda",
            "function": "arn:aws:lambda:eu-north-1:1:function:containment",
            "dryRun": true
        },
        "inputs": {
            "action": { "enum": ["delete-pod", "cordon"] },
            "namespace": { "enum": ["soap"], "optional": true },
            "targets": { "pattern": "^[a-z0-9.-]{1,63}$", "list": true, "max": 2 },
            "replicas": { "integer": true, "min": 0, "optional": true },
            "inc": { "pattern": "^INC-\\d+$" }
        },
        "requestedBy": { "loops": [{ "repo": "https://github.com/acme/ops", "loop": "alerts-critical-monitor" }] },
        "approvedBy": { "group": "prod-responders", "approvals": 1 },
        "expiresAfter": "30m",
        "concurrency": 1
    }))
    .expect("the design doc's example parses")
}

fn inputs(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

#[test]
fn the_design_docs_example_is_valid() {
    let spec = containment();
    spec.check().unwrap();
    assert!(spec.executor.dry_run());
    assert_eq!(spec.expiry_secs().unwrap(), 1800);
}

#[test]
fn a_name_that_is_not_a_slug_is_refused() {
    let mut spec = containment();
    spec.name = "Prod containment".into();
    assert!(spec.check().unwrap_err().contains("name"));
}

#[test]
fn an_unknown_field_is_refused() {
    let mut raw = serde_json::to_value(containment()).unwrap();
    raw["shell"] = json!("rm -rf /");
    assert!(serde_json::from_value::<ActionSpec>(raw).is_err());
}

#[test]
fn an_input_with_no_type_or_an_unanchored_pattern_is_refused() {
    let mut spec = containment();
    spec.inputs.insert(
        "free".into(),
        InputSpec {
            one_of: None,
            pattern: None,
            integer: false,
            min: None,
            max: None,
            list: false,
            optional: false,
        },
    );
    assert!(spec.check().unwrap_err().contains("free"));

    let mut spec = containment();
    spec.inputs.get_mut("inc").unwrap().pattern = Some("INC-\\d+".into());
    assert!(spec.check().unwrap_err().contains("anchored"));
}

#[test]
fn two_approvals_and_no_requesting_loop_are_refused() {
    let mut spec = containment();
    spec.approved_by.approvals = 2;
    assert!(spec.check().is_err());

    let mut spec = containment();
    spec.requested_by.loops.clear();
    assert!(spec.check().is_err());
}

#[test]
fn expiry_is_bounded() {
    let mut spec = containment();
    for (raw, ok) in [
        ("90s", true),
        ("2h", true),
        ("10s", false),
        ("2d", false),
        ("m", false),
        ("25h", false),
    ] {
        spec.expires_after = raw.into();
        assert_eq!(spec.expiry_secs().is_ok(), ok, "{raw}");
    }
}

#[test]
fn valid_inputs_are_normalised() {
    let spec = containment();
    let out = spec
        .validate_inputs(&inputs(json!({
            "action": "cordon",
            "targets": "ip-10-0-0-1.eu-north-1.compute.internal",
            "replicas": "3",
            "inc": "INC-14"
        })))
        .unwrap();
    assert_eq!(
        Value::Object(out),
        json!({
            "action": "cordon",
            "targets": ["ip-10-0-0-1.eu-north-1.compute.internal"],
            "replicas": 3,
            "inc": "INC-14"
        })
    );
}

#[test]
fn inputs_outside_the_schema_are_refused() {
    let spec = containment();
    let base = json!({ "action": "cordon", "targets": ["a"], "inc": "INC-1" });
    let cases = [
        ("unknown input", json!({ "extra": "x" })),
        ("value outside enum", json!({ "action": "drain" })),
        ("pattern mismatch", json!({ "targets": ["A;rm"] })),
        ("list too long", json!({ "targets": ["a", "b", "c"] })),
        ("integer below min", json!({ "replicas": -1 })),
        ("integer not a number", json!({ "replicas": "two" })),
        ("not a string", json!({ "inc": 14 })),
    ];
    for (case, patch) in cases {
        let mut given = inputs(base.clone());
        given.extend(inputs(patch));
        assert!(spec.validate_inputs(&given).is_err(), "{case}");
    }
    let mut missing = inputs(base);
    missing.remove("inc");
    assert!(
        spec.validate_inputs(&missing)
            .unwrap_err()
            .contains("required")
    );
}

#[test]
fn the_approval_hash_ignores_key_order_and_covers_the_preview() {
    let inputs = json!({ "b": 1, "a": ["x"] });
    let reordered: Value = serde_json::from_str(r#"{"a":["x"],"b":1}"#).unwrap();
    let preview = json!({ "would": "cordon" });
    let hash = approval_hash(&inputs, Some(&preview));
    assert_eq!(approval_hash(&reordered, Some(&preview)), hash);
    assert_ne!(approval_hash(&inputs, None), hash);
    // What Python's `json.dumps(sort_keys=True, separators=(",", ":"))` hashes.
    let python = r#"{"inputs":{"a":["x"],"b":1},"preview":{"would":"cordon"}}"#;
    assert_eq!(
        hash,
        format!(
            "sha256:{}",
            hex::encode(sha2::Sha256::digest(python.as_bytes()))
        )
    );
}

#[test]
fn a_slack_channel_must_be_a_channel_id_on_a_named_connection() {
    let mut spec = containment();
    for (connection, channel, ok) in [
        ("slack-main", "C0123ABCD", true),
        ("slack-main", "G0123ABCDEF", true),
        ("slack-main", "#alerts-critical", false),
        ("slack-main", "c0123abcd", false),
        ("slack-main", "U0123ABCD", false),
        ("slack-main", "C01", false),
        (" ", "C0123ABCD", false),
    ] {
        spec.approved_by.slack = Some(SlackApprovals {
            connection: connection.into(),
            channels: vec!["C0000000001".into(), channel.into()],
        });
        assert_eq!(spec.check().is_ok(), ok, "{connection} {channel}");
    }
}

#[test]
fn approved_by_slack_reads_from_helm_and_refuses_unknown_fields() {
    let mut raw = serde_json::to_value(containment()).unwrap();
    raw["approvedBy"]["slack"] = json!({ "connection": "slack-main", "channels": ["C0123ABCD"] });
    let spec: ActionSpec = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(
        spec.approved_by.slack.as_ref().map(|s| s.channels.clone()),
        Some(vec!["C0123ABCD".to_string()])
    );
    let mut empty = spec.clone();
    if let Some(slack) = empty.approved_by.slack.as_mut() {
        slack.channels.clear();
    }
    assert!(empty.check().is_err(), "no channel to post in is refused");
    raw["approvedBy"]["slack"]["channel"] = json!("C0123ABCD");
    assert!(
        serde_json::from_value::<ActionSpec>(raw.clone()).is_err(),
        "the one-channel shape is refused rather than ignored"
    );
    raw["approvedBy"]["slack"]
        .as_object_mut()
        .unwrap()
        .remove("channel");
    raw["approvedBy"]["slack"]["mention"] = json!("<!channel>");
    assert!(serde_json::from_value::<ActionSpec>(raw).is_err());
}

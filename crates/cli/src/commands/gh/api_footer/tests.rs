//! Which bodies a `gh api` call sends get the task footer, and how.

use super::*;

const FOOTER: &str = "\n\n---\nMoatless task: [Review](https://app/tasks/t1)";

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(ToString::to_string).collect()
}

/// The text of the `body=@<file>` field `args` sends.
fn body_file(args: &[String]) -> String {
    let path = args
        .iter()
        .find_map(|a| a.strip_prefix("body=@"))
        .expect("a body file field");
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn a_raw_body_field_is_sent_from_a_file_with_the_footer() {
    let call = with_footer(
        argv(&[
            "api",
            "repos/o/r/issues/7/comments",
            "-f",
            "body=Looks good",
        ]),
        FOOTER,
    )
    .unwrap();
    assert_eq!(
        &call.args[..3],
        &argv(&["api", "repos/o/r/issues/7/comments", "-F"])
    );
    assert_eq!(body_file(&call.args), format!("Looks good{FOOTER}"));
}

#[test]
fn a_typed_body_field_reads_the_file_it_names() {
    let mut source = tempfile::NamedTempFile::new().unwrap();
    source.write_all(b"from a file\n").unwrap();
    let field = format!("--field=body=@{}", source.path().display());
    let call = with_footer(
        argv(&["api", "repos/o/r/pulls/7/comments", &field, "-F", "line=12"]),
        FOOTER,
    )
    .unwrap();
    assert_eq!(body_file(&call.args), format!("from a file{FOOTER}"));
    assert_eq!(&call.args[4..], &argv(&["-F", "line=12"]));
}

#[test]
fn a_review_payload_footers_its_body_and_each_inline_comment() {
    let mut source = tempfile::NamedTempFile::new().unwrap();
    let payload = serde_json::json!({
        "event": "COMMENT",
        "body": "Two findings.",
        "comments": [
            {"path": "a.rs", "line": 1, "body": "nit"},
            {"path": "b.rs", "line": 2, "body": "bug"}
        ]
    });
    source.write_all(payload.to_string().as_bytes()).unwrap();
    let call = with_footer(
        argv(&[
            "api",
            "repos/o/r/pulls/7/reviews",
            "--input",
            &source.path().to_string_lossy(),
        ]),
        FOOTER,
    )
    .unwrap();
    assert_eq!(call.args[2], "--input");
    let sent: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&call.args[3]).unwrap()).unwrap();
    assert_eq!(sent["event"], "COMMENT");
    assert_eq!(sent["body"], format!("Two findings.{FOOTER}"));
    assert_eq!(sent["comments"][0]["body"], format!("nit{FOOTER}"));
    assert_eq!(sent["comments"][1]["body"], format!("bug{FOOTER}"));
    assert_eq!(sent["comments"][1]["line"], 2);
}

#[test]
fn a_blank_footered_or_oversized_body_is_sent_as_written() {
    assert_eq!(footered("", FOOTER), "");
    let signed = format!("done{FOOTER}");
    assert_eq!(footered(&signed, FOOTER), signed);
    let full = "x".repeat(MAX_COMMENT_CHARS);
    assert_eq!(footered(&full, FOOTER), full);
}

#[test]
fn fields_other_than_body_pass_through() {
    let args = argv(&[
        "api",
        "repos/o/r/pulls/7/comments",
        "-f",
        "commit_id=abc",
        "-H",
        "Accept:application/json",
    ]);
    assert_eq!(with_footer(args.clone(), FOOTER).unwrap().args, args);
}

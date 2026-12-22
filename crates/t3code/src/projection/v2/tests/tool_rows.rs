//! What a tool call's row adds to its raw call: a command's description and a
//! file change's operation.

use super::*;

#[test]
fn a_command_carries_the_description_its_call_gave() {
    let described = json!({ "command": "ls -la", "description": "List files" });
    let blank = json!({ "command": "ls", "description": " " });
    let items = items_for(vec![
        tool_call("bash-1", "Bash", described, None),
        tool_call("bash-2", "Bash", blank, None),
        tool_call("shell-1", "codex.shell", json!({ "command": "ls" }), None),
    ]);
    assert_eq!(items[0]["description"], json!("List files"));
    assert_eq!(items[0]["input"], json!("ls -la"));
    assert_eq!(items[1].get("description"), None);
    assert_eq!(items[2].get("description"), None);
}

/// The two Write results are texts Claude Code recorded, their path shortened.
#[test]
fn a_file_change_names_its_operation_only_where_the_call_tells() {
    let write = |id: &str, result: Option<&str>| {
        let input = json!({ "file_path": "/w/a.txt", "content": "two\n" });
        tool_call(id, "Write", input, result)
    };
    let edit = |id: &str, old: &str| {
        let input = json!({ "file_path": "/w/a.txt", "old_string": old, "new_string": "b" });
        tool_call(id, "Edit", input, Some("ok"))
    };
    let items = items_for(vec![
        write(
            "created",
            Some(
                "File created successfully at: /w/a.txt (file state is current in your context — no need to Read it back)",
            ),
        ),
        write(
            "overwrote",
            Some(
                "The file /w/a.txt has been updated successfully. (file state is current in your context — no need to Read it back)",
            ),
        ),
        write(
            "failed",
            Some("<tool_use_error>File has not been read yet.</tool_use_error>"),
        ),
        write("running", None),
        edit("edited", "\n"),
        edit("filled", ""),
        tool_call(
            "mcp",
            "mcp__fs__write_file",
            json!({ "path": "a.txt" }),
            None,
        ),
    ]);
    let operations: Vec<Option<&str>> = items
        .iter()
        .map(|item| {
            assert_eq!(item["type"], json!("file_change"));
            item.get("operation").and_then(Value::as_str)
        })
        .collect();
    assert_eq!(
        operations,
        [
            Some("create"),
            Some("edit"),
            None,
            None,
            Some("edit"),
            None,
            None
        ]
    );
}

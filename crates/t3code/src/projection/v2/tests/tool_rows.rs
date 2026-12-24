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

/// `null` says the saved output exists and cannot be opened; the path stays
/// off the row, since it is in the harness's home.
#[test]
fn a_cut_command_says_its_saved_output_is_unavailable() {
    let run = |id: &str, facts: Value| {
        let mut call = tool_call(id, "Bash", json!({ "command": "seq 9" }), Some("1"));
        call.payload["typedResult"] = facts;
        call
    };
    let items = items_for(vec![
        run("cut", json!({ "outputCut": true })),
        run("whole", Value::Null),
    ]);
    assert_eq!(items[0].get("savedOutputPath"), Some(&Value::Null));
    assert_eq!(items[1].get("savedOutputPath"), None);
}

#[test]
fn an_image_read_and_an_embedding_message_carry_their_sizes() {
    let size = json!({ "width": 640, "height": 360 });
    let mut read = tool_call("read", "Read", json!({ "file_path": "/w/a.png" }), None);
    read.payload["typedResult"] = json!({ "imageSize": size });
    let mut reply = message("msg-1", Some(1), "![a](a.png)", MessageType::Assistant);
    reply.image_sizes = Some(json!({ "a.png": size }));
    let bare = message("msg-2", Some(1), "![b](b.png)", MessageType::Assistant);
    let transcript = Transcript {
        messages: vec![reply, bare],
        activities: vec![read],
        ..Transcript::default()
    };
    let conversation = open_turn(conversation("task-1"), 1, "active");
    let (items, messages) =
        turn_items_and_messages(&conversation, &transcript, &origins(&HashMap::new()));

    let read = items
        .iter()
        .find(|item| item["type"] == "dynamic_tool")
        .expect("the read");
    assert_eq!(read["viewedImageDimensions"], size);
    assert_eq!(read["viewedImagePath"], json!("/w/a.png"));
    let replies: Vec<&Value> = items
        .iter()
        .filter(|item| item["type"] == "assistant_message")
        .collect();
    assert_eq!(replies[0]["mediaSizes"], json!({ "a.png": size }));
    assert_eq!(replies[1].get("mediaSizes"), None);
    assert_eq!(messages[0]["mediaSizes"], json!({ "a.png": size }));
    assert_eq!(messages[1].get("mediaSizes"), None);
}

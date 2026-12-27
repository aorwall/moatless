//! Reading a file under a cwd, where an unreachable cwd is indistinguishable
//! from an unknown one.

use super::fixtures::*;
use super::*;

/// Each method answers in its contract's shape, not as a defect. A `Die`
/// strips the reason from the panel message, so an actionable refusal must
/// arrive as a `Fail` carrying the sentence.
#[tokio::test]
async fn a_refused_file_request_fails_with_the_method_s_own_error() {
    for (tag, payload, error_tag) in [
        (
            "projects.listEntries",
            json!({ "cwd": "/moatless/workspaces/ws-a" }),
            "ProjectListEntriesError",
        ),
        (
            "projects.readFile",
            json!({ "cwd": "/moatless/workspaces/ws-a", "relativePath": "README.md" }),
            "ProjectReadFileError",
        ),
        (
            "projects.goToDefinition",
            json!({ "cwd": "/moatless/workspaces/ws-a", "relativePath": "src/a.ts", "line": 3, "column": 7 }),
            "ProjectGoToDefinitionError",
        ),
        (
            "projects.searchContents",
            json!({ "cwd": "/moatless/workspaces/ws-a", "query": "needle", "limit": 10, "caseSensitive": false, "wholeWord": false, "useRegex": false }),
            "ProjectSearchContentsError",
        ),
        (
            "projects.listEntries",
            json!({ "cwd": "/moatless/workspaces/ws-a", "directoryPath": "src" }),
            "ProjectListEntriesError",
        ),
    ] {
        let mut connection = connection();
        let output = connection
            .exchange(&request("7", tag, payload), &state(), &viewer())
            .await;
        let exit = &output.frames[0]["exit"];
        assert_eq!(exit["_tag"], "Failure", "{tag}");
        assert_eq!(exit["cause"][0]["_tag"], "Fail", "{tag}");
        assert_eq!(exit["cause"][0]["error"]["_tag"], error_tag);
        assert_eq!(
            exit["cause"][0]["error"]["message"],
            "This conversation has no sandbox, so it has no workspace yet.",
            "a project root is the cwd a thread with no worktree sends"
        );
        assert!(
            exit["cause"][0]["error"].get("failure").is_none(),
            "{tag}: a conversation with no sandbox is not one folder that failed to list"
        );
    }
}

/// A chip's metadata is never refused: a path outside every worktree, or one
/// naming a conversation the viewer cannot read, answers `null` in its place.
#[tokio::test]
async fn metadata_for_paths_nobody_can_read_is_null_in_request_order() {
    let mut connection = connection();
    let output = connection
        .exchange(
            &request(
                "9",
                "filesystem.getMetadata",
                json!({ "paths": ["/etc/passwd", "/moatless/tasks/task-a/src/a.rs"] }),
            ),
            &state(),
            &viewer(),
        )
        .await;
    let exit = &output.frames[0]["exit"];
    assert_eq!(exit["_tag"], "Success");
    assert_eq!(exit["value"], json!({ "entries": [null, null] }));
}

/// The diff panel renders a `GitCommandError`'s detail, so a refused
/// expansion arrives as one, naming the Sandbox call rather than `git`.
#[tokio::test]
async fn a_refused_diff_file_read_is_a_git_command_error() {
    let mut connection = connection();
    let output = connection
        .exchange(
            &request(
                "10",
                "review.getDiffFileContents",
                json!({
                    "cwd": "/moatless/tasks/task-a",
                    "sourceKind": "commit",
                    "changeType": "change",
                    "baseRef": null,
                    "headRef": "abc",
                    "oldPath": "a.rs",
                    "newPath": "a.rs",
                }),
            ),
            &state(),
            &viewer(),
        )
        .await;
    let error = &output.frames[0]["exit"]["cause"][0]["error"];
    assert_eq!(error["_tag"], "GitCommandError");
    assert_eq!(error["command"], "sandbox.GetGitDiffFileContents");
    assert!(
        error["detail"]
            .as_str()
            .unwrap()
            .contains("working tree and branch range"),
        "{error}"
    );
}

/// A `cwd` naming a conversation the viewer's listing does not contain is
/// answered the same way as one naming nothing at all. The stub listing is
/// empty, so this is every conversation.
#[tokio::test]
async fn a_cwd_outside_the_viewer_s_listing_is_indistinguishable_from_an_unknown_one() {
    for cwd in [
        "/moatless/tasks/task-a",
        "/somewhere/else",
        "/moatless/tasks/",
    ] {
        let mut connection = connection();
        let output = connection
            .exchange(
                &request("8", "projects.listEntries", json!({ "cwd": cwd })),
                &state(),
                &viewer(),
            )
            .await;
        let exit = &output.frames[0]["exit"];
        assert_eq!(exit["cause"][0]["_tag"], "Fail", "{cwd}");
        assert_eq!(
            exit["cause"][0]["error"]["message"], "This conversation's workspace is not available.",
            "{cwd} must not report whether the conversation exists"
        );
    }
}

/// A Sandbox that serves only the two file writes, recording each call.
struct WritableSandbox {
    /// Whether its image has `WriteFileIfUnchanged`.
    checks: bool,
    calls: std::sync::Mutex<Vec<String>>,
    url: String,
}

impl WritableSandbox {
    async fn start(checks: bool) -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sandbox = Arc::new(Self {
            checks,
            calls: std::sync::Mutex::default(),
            url: format!("http://{}", listener.local_addr().unwrap()),
        });
        let served = sandbox.clone();
        let router = axum::Router::new()
            .fallback(move |request: axum::extract::Request| served.clone().answer(request));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        sandbox
    }

    async fn answer(
        self: Arc<Self>,
        request: axum::extract::Request,
    ) -> axum::http::Response<tonic::body::Body> {
        let method = request.uri().path().rsplit('/').next().unwrap().to_string();
        self.calls.lock().unwrap().push(method.clone());
        match method.as_str() {
            "WriteFile" => {
                let write =
                    tower::service_fn(|_: tonic::Request<sandbox_proto::WriteFileRequest>| {
                        std::future::ready(Ok::<_, tonic::Status>(tonic::Response::new(
                            sandbox_proto::WriteFileResponse {},
                        )))
                    });
                tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                    .unary(write, request)
                    .await
            }
            "WriteFileIfUnchanged" if self.checks => {
                let write = tower::service_fn(
                    |request: tonic::Request<sandbox_proto::WriteFileIfUnchangedRequest>| {
                        let changed_on_disk = request.get_ref().if_revisions != ["on disk"];
                        std::future::ready(Ok::<_, tonic::Status>(tonic::Response::new(
                            sandbox_proto::WriteFileIfUnchangedResponse { changed_on_disk },
                        )))
                    },
                );
                tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                    .unary(write, request)
                    .await
            }
            _ => tonic::Status::unimplemented(method).into_http(),
        }
    }
}

#[async_trait]
impl SandboxConnector for WritableSandbox {
    async fn sandbox_client(
        &self,
        _task_id: &str,
    ) -> Result<sandbox_proto::client::SandboxClient, SandboxError> {
        sandbox_proto::client::SandboxClient::connect(&self.url)
            .map_err(|e| SandboxError::GrpcClient(e.to_string()))
    }
}

/// The exit of one `projects.writeFile`, and the calls the Sandbox got.
async fn write_file(checks: bool, if_revisions: Value) -> (Value, Vec<String>) {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_readable_by_id()
        .returning(|_, id| Ok(Some(crate::dao::running_conversation(id))));
    conversations
        .expect_writes_conversation()
        .returning(|_, _| Ok(true));
    let sandbox = WritableSandbox::start(checks).await;
    let mut state = state_reading(conversations, MockWorkspaceListing::new());
    state.sandboxes = sandbox.clone();
    let mut payload = json!({
        "cwd": "/moatless/tasks/task-a", "relativePath": "a.txt", "contents": "mine"
    });
    if !if_revisions.is_null() {
        payload["ifRevisions"] = if_revisions;
    }
    let output = connection()
        .exchange(
            &request("11", "projects.writeFile", payload),
            &state,
            &viewer(),
        )
        .await;
    let calls = sandbox.calls.lock().unwrap().clone();
    (output.frames[0]["exit"].clone(), calls)
}

/// An empty `ifRevisions` is a check, unlike an absent one.
#[tokio::test]
async fn a_save_is_checked_only_when_it_names_revisions() {
    for (if_revisions, method, written) in [
        (Value::Null, "WriteFile", true),
        (json!(["on disk"]), "WriteFileIfUnchanged", true),
        (json!(["older"]), "WriteFileIfUnchanged", false),
        (json!([]), "WriteFileIfUnchanged", false),
    ] {
        let (exit, calls) = write_file(true, if_revisions.clone()).await;
        assert_eq!(calls, [method], "{if_revisions}");
        if written {
            assert_eq!(exit["value"], json!({ "relativePath": "a.txt" }));
        } else {
            let error = &exit["cause"][0]["error"];
            assert_eq!(error["_tag"], "ProjectWriteFileError", "{if_revisions}");
            assert_eq!(error["failure"], "changed_on_disk", "{if_revisions}");
        }
    }
}

/// A sandbox image without the check refuses the save; falling back to
/// `WriteFile` would overwrite what nobody compared.
#[tokio::test]
async fn a_checked_save_is_refused_by_a_sandbox_too_old_to_check() {
    let (exit, calls) = write_file(false, json!(["on disk"])).await;
    let error = &exit["cause"][0]["error"];
    assert_eq!(error["_tag"], "ProjectWriteFileError");
    assert!(error.get("failure").is_none(), "{error}");
    assert!(error["message"].as_str().unwrap().contains("Redeploy"));
    assert_eq!(calls, ["WriteFileIfUnchanged"]);
}

/// A Sandbox that serves nothing and keeps the message each call carried.
struct RecordingSandbox {
    messages: std::sync::Mutex<Vec<Vec<u8>>>,
    url: String,
}

impl RecordingSandbox {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sandbox = Arc::new(Self {
            messages: std::sync::Mutex::default(),
            url: format!("http://{}", listener.local_addr().unwrap()),
        });
        let served = sandbox.clone();
        let router =
            axum::Router::new().fallback(move |request: axum::extract::Request| async move {
                let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                    .await
                    .unwrap();
                served.messages.lock().unwrap().push(body.to_vec());
                tonic::Status::unimplemented("recorded").into_http::<tonic::body::Body>()
            });
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        sandbox
    }
}

#[async_trait]
impl SandboxConnector for RecordingSandbox {
    async fn sandbox_client(
        &self,
        _task_id: &str,
    ) -> Result<sandbox_proto::client::SandboxClient, SandboxError> {
        sandbox_proto::client::SandboxClient::connect(&self.url)
            .map_err(|e| SandboxError::GrpcClient(e.to_string()))
    }
}

/// The messages the Sandbox got for one request naming `path`.
async fn sandbox_messages(tag: &str, path: &str) -> Vec<String> {
    let mut conversations = MockConversationDao::new();
    conversations
        .expect_readable_by_id()
        .returning(|_, id| Ok(Some(crate::dao::running_conversation(id))));
    conversations
        .expect_writes_conversation()
        .returning(|_, _| Ok(true));
    let sandbox = RecordingSandbox::start().await;
    let mut state = state_reading(conversations, MockWorkspaceListing::new());
    state.sandboxes = sandbox.clone();
    let payload = json!({
        "cwd": "/moatless/tasks/task-a",
        "relativePath": path, "directoryPath": path, "contents": "mine",
        "line": 1, "column": 1,
        "sourceKind": "working-tree", "changeType": "change",
        "oldPath": path, "newPath": path,
    });
    connection()
        .exchange(&request("12", tag, payload), &state, &viewer())
        .await;
    let messages = sandbox.messages.lock().unwrap();
    messages
        .iter()
        .map(|message| String::from_utf8_lossy(message).into_owned())
        .collect()
}

/// `notes.md ` is a file of its own, beside `notes.md`.
#[tokio::test]
async fn a_path_reaches_the_sandbox_with_the_spaces_in_its_name() {
    for tag in [
        "projects.listEntries",
        "projects.readFile",
        "projects.writeFile",
        "projects.goToDefinition",
        "review.getDiffFileContents",
    ] {
        let messages = sandbox_messages(tag, " notes.md ").await;
        assert!(
            messages.iter().any(|sent| sent.contains(" notes.md ")),
            "{tag} asked for {messages:?}"
        );
    }
}

#[tokio::test]
async fn an_all_blank_file_path_is_refused_before_the_sandbox() {
    for tag in [
        "projects.readFile",
        "projects.writeFile",
        "projects.goToDefinition",
        "review.getDiffFileContents",
    ] {
        let messages = sandbox_messages(tag, "  ").await;
        assert!(messages.is_empty(), "{tag} asked for {messages:?}");
    }
}

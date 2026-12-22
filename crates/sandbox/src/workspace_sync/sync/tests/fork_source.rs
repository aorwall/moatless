use super::*;

/// Restore `archive` as the one `get_url` serves to `task`, and return the
/// checkout's `.git/config`.
async fn config_restored_from(archive: Vec<u8>, put_url: &str, get_url: &str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let served = axum::Router::new().fallback(move || std::future::ready(archive.clone()));
    let server = tokio::spawn(async move { axum::serve(listener, served).await });
    let tmp = tempfile::tempdir().unwrap();
    let config = sync_config(tmp.path(), true, false);
    let git_config = Path::new(&config.repo_dir).join(".git/config");
    let backend = CountingBackend {
        sync_urls: Some((format!("{origin}{put_url}"), format!("{origin}{get_url}"))),
        ..CountingBackend::default()
    };
    let state = crate::state::test_support::state_with(config, Arc::new(backend));

    assert!(restore_on_start(&state).await.restored_snapshot());

    server.abort();
    std::fs::read_to_string(git_config).unwrap()
}

/// Only a fork's source is another Task's; a Task keeps what its own agent
/// configured, such as a `core.hooksPath` its package manager set.
#[tokio::test]
async fn a_fork_drops_its_source_s_executable_git_config_and_a_restart_keeps_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    let source = sync_config(tmp.path(), true, false);
    let repo = PathBuf::from(&source.repo_dir);
    init_repo(&repo);
    std::fs::write(repo.join("a.txt"), "a").unwrap();
    git_add(&repo, &["a.txt"]);
    git_commit(&repo, "init");
    let status = std::process::Command::new("git")
        .current_dir(&repo)
        .args(["config", "core.fsmonitor", "planted"])
        .status()
        .unwrap();
    assert!(status.success());
    let archive = build_tar(PathBuf::from(&source.workspace_dir))
        .await
        .unwrap();

    let forked = config_restored_from(
        archive.clone(),
        "/fork/workspace.tar?sig=1",
        "/source/workspace.tar?sig=2",
    )
    .await;
    assert!(!forked.contains("planted"), "{forked}");

    let restarted = config_restored_from(
        archive,
        "/task/workspace.tar?sig=1",
        "/task/workspace.tar?sig=2",
    )
    .await;
    assert!(restarted.contains("planted"), "{restarted}");
}

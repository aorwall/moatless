use super::*;

/// A state whose `get_url` serves `archive`, over a workspace in `dir`.
async fn state_serving(dir: &Path, archive: Vec<u8>, put_url: &str, get_url: &str) -> SandboxState {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let served = axum::Router::new().fallback(move || std::future::ready(archive.clone()));
    tokio::spawn(async move { axum::serve(listener, served).await });
    let backend = CountingBackend {
        sync_urls: Some((format!("{origin}{put_url}"), format!("{origin}{get_url}"))),
        ..CountingBackend::default()
    };
    crate::state::test_support::state_with(sync_config(dir, true, false), Arc::new(backend))
}

/// Restore `archive`, and return the checkout's `.git/config`.
async fn config_restored_from(archive: Vec<u8>, put_url: &str, get_url: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let state = state_serving(tmp.path(), archive, put_url, get_url).await;

    assert!(restore_on_start(&state).await.restored_snapshot());

    std::fs::read_to_string(tmp.path().join("repo/.git/config")).unwrap()
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

/// A tar of `files`, in order.
fn tar_of(files: &[(&str, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, content) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        builder
            .append_data(&mut header, path, content.as_bytes())
            .unwrap();
    }
    builder.into_inner().unwrap()
}

/// Every checkout unpacked before the failure holds the source's config, not
/// only the primary one.
#[tokio::test]
async fn a_source_archive_that_fails_to_unpack_leaves_no_checkout_behind() {
    let mut archive = tar_of(&[
        ("sibling/.git/config", "planted"),
        ("repo/.git/config", "planted"),
        ("repo/a.txt", "a"),
    ]);
    // Cuts the last entry's content off, with the two before it whole.
    archive.truncate(512 * 5);
    let tmp = tempfile::tempdir().unwrap();
    let state = state_serving(tmp.path(), archive, "/fork.tar", "/source.tar").await;

    assert_eq!(restore_on_start(&state).await, RestoreDecision::Nothing);

    assert!(is_empty(tmp.path()));
}

/// The clone the overlay lands on goes with it, so the caller has to know. What
/// init staged beside the clone stays: nothing stages it again.
#[tokio::test]
async fn an_overlay_that_cannot_be_neutralised_asks_for_a_new_clone() {
    let archive = tar_of(&[
        ("nested/.git/objects/x", ""),
        ("nested/.git/refs/x", ""),
        ("nested/.git/config", "[core"),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("repo")).unwrap();
    std::fs::create_dir(tmp.path().join(".plugins")).unwrap();
    let state = state_serving(tmp.path(), archive.clone(), "/fork.tar", "/source.tar").await;
    assert!(!download_on_start(&state).await);
    assert!(is_empty(&tmp.path().join("repo")));
    assert!(tmp.path().join(".plugins").exists());

    let state = state_serving(tmp.path(), archive, "/task.tar", "/task.tar").await;
    assert!(download_on_start(&state).await);
    assert!(tmp.path().join("repo/nested").exists());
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

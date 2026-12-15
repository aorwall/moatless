//! Bring the skills an agent can load up to date between turns.
//!
//! Re-fetches the pod's plugins, and re-copies the repo's skills into the home
//! skill dirs when the checkout changed them (a pull, a branch switch, an edit).
//!
//! Neither the system prompt nor the live agent process changes: a session is
//! told in its next turn which skills changed, deliberately, because a new
//! `system` on `--resume` invalidates the prompt cache.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use moatless_workspace_types::plugin::PluginDelivery;
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::state::{SandboxState, TaskContext};

/// How long a check stands before the next turn asks the backend again.
const REFRESH_INTERVAL: Duration = Duration::from_mins(5);

/// The most a refresh may add to the turn that runs it.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);

/// `push_system_note` kind.
const NOTE_KIND: &str = "skill-update";

/// What happened to one skill, keyed elsewhere by `namespace:skill` for a
/// plugin skill and by bare name for a repo skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillChange {
    Added,
    Updated,
    Removed,
}

impl SkillChange {
    /// Fold `next` into what a session has not been told yet; `None` when the
    /// two cancel out.
    fn then(self, next: Self) -> Option<Self> {
        match (self, next) {
            (Self::Added, Self::Removed) => None,
            (Self::Added, _) => Some(Self::Added),
            (Self::Removed, Self::Added) => Some(Self::Updated),
            (_, next) => Some(next),
        }
    }
}

type SkillChanges = BTreeMap<String, SkillChange>;

/// When the pod's plugins were last checked, which repo skills the home dirs
/// hold, and the skill changes each Member has not been told about.
#[derive(Debug, Default)]
pub struct SkillRefresh {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    last_checked: Option<Instant>,
    /// The refresh still running, if one is; it outlives a turn that stopped
    /// waiting for it.
    running: Option<AbortHandle>,
    /// Keyed by task id. Only Members present when a refresh ends get an
    /// entry: one that joins later starts its session from the new copies.
    untold: HashMap<String, SkillChanges>,
    /// Digest per repo skill the home dirs hold a copy of; `None` until
    /// [`SkillRefresh::record_repo_skills`]. A home skill of the same name
    /// staged from the image is never in it, so never replaced.
    repo_skills: Option<BTreeMap<String, u64>>,
}

impl SkillRefresh {
    /// Count the boot fetch as a check.
    pub(crate) async fn checked_now(&self) {
        self.inner.lock().await.last_checked = Some(Instant::now());
    }

    /// Record the repo skills `install_repo_skills_to_home` just copied, as
    /// the baseline each turn's [`sync_repo_skills`] compares against.
    pub(crate) async fn record_repo_skills(&self, repo_dir: PathBuf, homes: [PathBuf; 2]) {
        let owned =
            tokio::task::spawn_blocking(move || copied_repo_skills(&repo_dir, &homes)).await;
        match owned {
            Ok(owned) => self.inner.lock().await.repo_skills = Some(owned),
            Err(error) => warn!(%error, "Failed to read repo skills; they stay as copied at boot"),
        }
    }
}

/// Start a plugin refresh when the last check is older than
/// [`REFRESH_INTERVAL`] and none is running, waiting up to [`REFRESH_TIMEOUT`]
/// for it; sync the repo skills; then hold a note for `context`'s turn naming
/// every skill that changed since it was last told. Non-fatal throughout.
pub(crate) async fn refresh_if_due(state: &SandboxState, context: &TaskContext) {
    if !state.config.plugins.is_empty() {
        refresh_plugins_if_due(state).await;
    }
    sync_repo_skills(state).await;
    let untold = state
        .skill_refresh
        .inner
        .lock()
        .await
        .untold
        .remove(&context.task_id);
    if let Some(untold) = untold.filter(|untold| !untold.is_empty()) {
        context.push_system_note(NOTE_KIND, update_note(&untold));
    }
}

async fn refresh_plugins_if_due(state: &SandboxState) {
    let started = {
        let mut inner = state.skill_refresh.inner.lock().await;
        let idle = inner.running.as_ref().is_none_or(AbortHandle::is_finished);
        let due = inner
            .last_checked
            .is_none_or(|checked| checked.elapsed() >= REFRESH_INTERVAL);
        (idle && due).then(|| {
            inner.last_checked = Some(Instant::now());
            let task = tokio::spawn(refresh_and_record(state.clone()));
            inner.running = Some(task.abort_handle());
            task
        })
    };
    if let Some(task) = started {
        match tokio::time::timeout(REFRESH_TIMEOUT, task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "Plugin refresh failed"),
            Err(_) => warn!(
                timeout_secs = REFRESH_TIMEOUT.as_secs(),
                "Plugin refresh still running; its skill changes reach a later turn"
            ),
        }
    }
}

/// Re-copy each repo skill whose checkout copy no longer matches the one the
/// home dirs hold, and record what changed for every Member. Local files
/// only, so it runs every turn.
async fn sync_repo_skills(state: &SandboxState) {
    if state.config.repo_dir.is_empty() {
        return;
    }
    let mut inner = state.skill_refresh.inner.lock().await;
    let Some(baseline) = inner.repo_skills.clone() else {
        return;
    };
    let repo_dir = PathBuf::from(&state.config.repo_dir);
    let homes = home_dirs(state);
    let synced =
        tokio::task::spawn_blocking(move || sync_repo_skill_copies(&repo_dir, &homes, baseline))
            .await;
    let (held, changes) = match synced {
        Ok(synced) => synced,
        Err(error) => {
            warn!(%error, "Failed to sync repo skills");
            return;
        }
    };
    inner.repo_skills = Some(held);
    if changes.is_empty() {
        return;
    }
    info!(skills = ?changes, "Re-copied repo skills the checkout changed");
    let members = member_ids(state).await;
    record(&mut inner, members, &changes);
}

fn home_dirs(state: &SandboxState) -> [PathBuf; 2] {
    crate::init::home_skills::home_skill_dirs(
        Path::new(&state.config.claude_config_dir),
        Path::new(&state.config.codex_home_dir),
    )
}

async fn member_ids(state: &SandboxState) -> HashSet<String> {
    state
        .task_contexts_snapshot()
        .await
        .into_iter()
        .map(|member| member.task_id.clone())
        .collect()
}

/// Drop Members that have left, and hold `changes` for every one present.
fn record(inner: &mut Inner, members: HashSet<String>, changes: &SkillChanges) {
    inner.untold.retain(|task_id, _| members.contains(task_id));
    if !changes.is_empty() {
        for task_id in members {
            merge(inner.untold.entry(task_id).or_default(), changes);
        }
    }
}

/// The repo skills whose Claude home copy matches the checkout's: the ones
/// `install_repo_skills_to_home` copied rather than skipped. Blocking.
fn copied_repo_skills(repo_dir: &Path, homes: &[PathBuf; 2]) -> BTreeMap<String, u64> {
    crate::init::home_skills::repo_skill_sources(repo_dir)
        .into_iter()
        .filter_map(|(name, src)| {
            let digest = dir_digest(&src);
            (dir_digest(&homes[0].join(&name)) == digest).then_some((name, digest))
        })
        .collect()
}

/// Bring the home copies in line with the checkout against `held`, the
/// digests they were last copied at; returns the new `held` and what changed.
/// A new name a home dir already holds is the image's, so it is left alone.
/// Blocking.
fn sync_repo_skill_copies(
    repo_dir: &Path,
    homes: &[PathBuf; 2],
    mut held: BTreeMap<String, u64>,
) -> (BTreeMap<String, u64>, SkillChanges) {
    use crate::init::home_skills::{remove_home_skill, replace_home_skill};

    let sources = crate::init::home_skills::repo_skill_sources(repo_dir);
    let mut changes = SkillChanges::new();
    for (name, src) in &sources {
        let digest = dir_digest(src);
        let change = match held.get(name) {
            Some(old) if *old == digest => continue,
            Some(_) => SkillChange::Updated,
            None if homes[0].join(name).exists() => continue,
            None => SkillChange::Added,
        };
        match replace_home_skill(src, name, homes) {
            Ok(()) => {
                held.insert(name.clone(), digest);
                changes.insert(name.clone(), change);
            }
            Err(error) => warn!(skill = %name, %error, "Failed to re-copy repo skill"),
        }
    }
    let gone: Vec<String> = held
        .keys()
        .filter(|name| !sources.contains_key(*name))
        .cloned()
        .collect();
    for name in gone {
        match remove_home_skill(&name, homes) {
            Ok(()) => {
                held.remove(&name);
                changes.insert(name, SkillChange::Removed);
            }
            Err(error) => warn!(skill = %name, %error, "Failed to remove repo skill"),
        }
    }
    (held, changes)
}

/// Run one refresh to its end and record its changes for every Member.
///
/// Its own task, deliberately: dropped mid-fetch, an archive's unpack would
/// finish without the prune, the version record or the diff, and the changed
/// skills would never be named.
async fn refresh_and_record(state: SandboxState) {
    let changes = refresh(&state).await;
    let members = member_ids(&state).await;
    record(
        &mut *state.skill_refresh.inner.lock().await,
        members,
        &changes,
    );
}

/// One fetch and the skill changes it made on disk.
async fn refresh(state: &SandboxState) -> SkillChanges {
    let plugins_dir = state.config.plugins_dir();
    let plugins = state.config.plugins.clone();
    let before = digests_off_thread(&plugins_dir, &plugins).await;

    let fetched = crate::init::fetch_plugins(&state.config, state.backend_client.as_ref()).await;
    if fetched.downloaded.is_empty() {
        return SkillChanges::new();
    }

    let after = digests_off_thread(&plugins_dir, &plugins).await;
    let changes = match (before, after) {
        (Some(before), Some(after)) => diff(&before, &after),
        // Diffing against a missing side would name every skill.
        _ => SkillChanges::new(),
    };
    info!(plugins = ?fetched.downloaded, skills = ?changes, "Refreshed plugins that moved on since the last check");

    let staged = tokio::task::spawn_blocking(move || {
        crate::init::plugin_skills::stage_plugin_skills_for_codex(&plugins_dir)
    })
    .await;
    if let Err(error) = staged {
        warn!(%error, "Failed to restage plugin skills for Codex");
    }
    changes
}

async fn digests_off_thread(
    plugins_dir: &Path,
    plugins: &[PluginDelivery],
) -> Option<BTreeMap<String, u64>> {
    let (dir, plugins) = (plugins_dir.to_path_buf(), plugins.to_vec());
    tokio::task::spawn_blocking(move || skill_digests(&dir, &plugins))
        .await
        .inspect_err(|error| warn!(%error, "Failed to read plugin skills"))
        .ok()
}

/// Every skill the installed plugins expose, as `namespace:skill`, with a
/// digest of its files. Blocking.
fn skill_digests(plugins_dir: &Path, plugins: &[PluginDelivery]) -> BTreeMap<String, u64> {
    let mut digests = BTreeMap::new();
    for namespace in crate::init::plugin_skills::plugin_namespaces(plugins_dir, plugins) {
        let Ok(entries) = std::fs::read_dir(&namespace.skills_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(skill) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if skill.starts_with('.') || !path.join("SKILL.md").is_file() {
                continue;
            }
            digests.insert(format!("{}:{skill}", namespace.name), dir_digest(&path));
        }
    }
    digests
}

/// A digest of every file under `dir`, stable across walks. Blocking.
fn dir_digest(dir: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    hash_tree(dir, dir, &mut hasher);
    hasher.finish()
}

/// Feed every file under `dir` to `hasher`, by path relative to `root` and in
/// name order, so the digest is stable across walks.
fn hash_tree(root: &Path, dir: &Path, hasher: &mut DefaultHasher) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        path.strip_prefix(root).unwrap_or(&path).hash(hasher);
        if path.is_dir() {
            hash_tree(root, &path, hasher);
        } else if let Ok(bytes) = std::fs::read(&path) {
            bytes.hash(hasher);
        }
    }
}

fn diff(before: &BTreeMap<String, u64>, after: &BTreeMap<String, u64>) -> SkillChanges {
    let mut changes = SkillChanges::new();
    for (skill, digest) in after {
        match before.get(skill) {
            None => {
                changes.insert(skill.clone(), SkillChange::Added);
            }
            Some(old) if old != digest => {
                changes.insert(skill.clone(), SkillChange::Updated);
            }
            Some(_) => {}
        }
    }
    for skill in before.keys().filter(|skill| !after.contains_key(*skill)) {
        changes.insert(skill.clone(), SkillChange::Removed);
    }
    changes
}

fn merge(untold: &mut SkillChanges, changes: &SkillChanges) {
    for (skill, &change) in changes {
        let merged = match untold.get(skill) {
            Some(held) => held.then(change),
            None => Some(change),
        };
        match merged {
            Some(change) => untold.insert(skill.clone(), change),
            None => untold.remove(skill),
        };
    }
}

fn update_note(changes: &SkillChanges) -> String {
    let list = |kind: SkillChange| {
        changes
            .iter()
            .filter(|(_, change)| **change == kind)
            .map(|(skill, _)| format!("`{skill}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines = vec![
        "Skills changed while this sandbox was running: a plugin moved to a newer \
         version, or the repository checkout changed them."
            .to_string(),
    ];
    let updated = list(SkillChange::Updated);
    if !updated.is_empty() {
        lines.push(format!(
            "Updated: {updated}. A copy of one earlier in this conversation is out \
             of date, so load it again with the Skill tool before you follow it."
        ));
    }
    let added = list(SkillChange::Added);
    if !added.is_empty() {
        lines.push(format!(
            "Added: {added}. They show in the skill list only in a new session."
        ));
    }
    let removed = list(SkillChange::Removed);
    if !removed.is_empty() {
        lines.push(format!("Removed: {removed}. Do not follow them any more."));
    }
    format!(
        "<skill-update-note>\n{}\n</skill-update-note>\n\n",
        lines.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn delivery(name: &str) -> PluginDelivery {
        PluginDelivery {
            name: name.to_string(),
            git_url: "https://github.com/acme/plugins".to_string(),
            provider: moatless_workspace_types::repository::SourceControlProviderKind::Github,
            skill_names: Vec::new(),
            frontload_skill_names: Vec::new(),
        }
    }

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn a_diff_names_each_skill_that_changed_on_disk() {
        let root = tempdir().unwrap();
        let skills = root.path().join("agentops/skills");
        write(&skills.join("review/SKILL.md"), "v1");
        write(&skills.join("lint/SKILL.md"), "v1");
        write(&skills.join("gone/SKILL.md"), "v1");
        write(&skills.join("lint/references/rules.md"), "v1");
        let plugins = [delivery("agentops")];
        let before = skill_digests(root.path(), &plugins);

        std::fs::remove_dir_all(skills.join("gone")).unwrap();
        write(&skills.join("lint/references/rules.md"), "v2");
        write(&skills.join("new/SKILL.md"), "v1");
        let after = skill_digests(root.path(), &plugins);

        assert_eq!(
            diff(&before, &after),
            SkillChanges::from([
                ("agentops:gone".to_string(), SkillChange::Removed),
                ("agentops:lint".to_string(), SkillChange::Updated),
                ("agentops:new".to_string(), SkillChange::Added),
            ])
        );
    }

    /// Answers `fetch_plugin` with `version` of a two-skill plugin after
    /// `delay`, `Unchanged` to a caller that already holds it.
    struct SlowPluginBackend {
        version: &'static str,
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl crate::backend_client::BackendClient for SlowPluginBackend {
        async fn fetch_plugin(
            &self,
            _task_id: &str,
            _plugin_name: &str,
            known_version: Option<&str>,
        ) -> Result<crate::backend_client::PluginFetch, tonic::Status> {
            tokio::time::sleep(self.delay).await;
            if known_version == Some(self.version) {
                return Ok(crate::backend_client::PluginFetch::Unchanged);
            }
            let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            for path in ["skills/review/SKILL.md", "skills/lint/SKILL.md"] {
                let mut header = tar::Header::new_gnu();
                header.set_size(self.version.len() as u64);
                header.set_mode(0o644);
                archive
                    .append_data(&mut header, path, self.version.as_bytes())
                    .unwrap();
            }
            Ok(crate::backend_client::PluginFetch::Archive {
                version: self.version.to_string(),
                data: archive.into_inner().unwrap().finish().unwrap(),
            })
        }

        async fn get_pending_messages(
            &self,
            _task_id: &str,
        ) -> Result<Vec<sandbox_proto::PendingAgentDelivery>, tonic::Status> {
            Ok(Vec::new())
        }

        async fn download_upload(
            &self,
            _task_id: &str,
            _file_id: &str,
        ) -> Result<crate::backend_client::DownloadedUpload, tonic::Status> {
            Err(tonic::Status::not_found("no uploads"))
        }
    }

    /// A refresh the turn stops waiting for still prunes what was not picked,
    /// and a later turn is told what it changed.
    #[tokio::test(start_paused = true)]
    async fn a_refresh_that_outlasts_the_turn_still_finishes_and_is_reported() {
        let root = tempdir().unwrap();
        let mut config = crate::config::test_support::minimal_config();
        config.workspace_dir = root.path().to_string_lossy().into_owned();
        config.plugins = vec![PluginDelivery {
            skill_names: vec!["review".to_string()],
            ..delivery("agentops")
        }];
        let skills = config.plugins_dir().join("agentops/skills");
        write(&skills.join("review/SKILL.md"), "v1");
        let backend = SlowPluginBackend {
            version: "v2",
            delay: REFRESH_TIMEOUT * 3,
        };
        let state = crate::state::test_support::state_with(config, Arc::new(backend));
        let context = state.task_contexts_snapshot().await.remove(0);

        refresh_if_due(&state, &context).await;
        assert_eq!(context.take_system_notes(), None);

        let running = state.skill_refresh.inner.lock().await.running.clone();
        while !running.as_ref().is_some_and(AbortHandle::is_finished) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(
            std::fs::read_to_string(skills.join("review/SKILL.md")).unwrap(),
            "v2"
        );
        assert!(!skills.join("lint").exists());

        refresh_if_due(&state, &context).await;
        let note = context
            .take_system_notes()
            .expect("a note for the finished refresh");
        assert!(note.contains("Updated: `agentops:review`."));
    }

    #[test]
    fn a_repo_skill_the_checkout_changed_is_copied_home_again() {
        let root = tempdir().unwrap();
        let repo = root.path().join("repo");
        let homes = [
            root.path().join("claude/skills"),
            root.path().join("codex/skills"),
        ];
        write(&repo.join(".agents/skills/review/SKILL.md"), "v1");
        write(&repo.join(".agents/skills/gone/SKILL.md"), "v1");
        write(&repo.join(".agents/skills/image/SKILL.md"), "repo");
        write(&homes[0].join("image/SKILL.md"), "image");
        for home in &homes {
            write(&home.join("review/SKILL.md"), "v1");
            write(&home.join("gone/SKILL.md"), "v1");
        }
        let held = copied_repo_skills(&repo, &homes);
        assert_eq!(held.keys().collect::<Vec<_>>(), ["gone", "review"]);

        write(&repo.join(".agents/skills/review/SKILL.md"), "v2");
        write(&repo.join(".agents/skills/new/SKILL.md"), "v1");
        std::fs::remove_dir_all(repo.join(".agents/skills/gone")).unwrap();
        let (held, changes) = sync_repo_skill_copies(&repo, &homes, held);

        assert_eq!(
            changes,
            SkillChanges::from([
                ("gone".to_string(), SkillChange::Removed),
                ("new".to_string(), SkillChange::Added),
                ("review".to_string(), SkillChange::Updated),
            ])
        );
        for home in &homes {
            assert_eq!(
                std::fs::read_to_string(home.join("review/SKILL.md")).unwrap(),
                "v2"
            );
            assert!(home.join("new/SKILL.md").is_file());
            assert!(!home.join("gone").exists());
        }
        assert_eq!(
            std::fs::read_to_string(homes[0].join("image/SKILL.md")).unwrap(),
            "image"
        );

        let (_, again) = sync_repo_skill_copies(&repo, &homes, held);
        assert!(again.is_empty());
    }

    #[test]
    fn an_untold_change_folds_into_the_next() {
        let mut untold = SkillChanges::from([
            ("p:added".to_string(), SkillChange::Added),
            ("p:dropped".to_string(), SkillChange::Added),
            ("p:back".to_string(), SkillChange::Removed),
        ]);

        merge(
            &mut untold,
            &SkillChanges::from([
                ("p:added".to_string(), SkillChange::Updated),
                ("p:dropped".to_string(), SkillChange::Removed),
                ("p:back".to_string(), SkillChange::Added),
            ]),
        );

        assert_eq!(
            untold,
            SkillChanges::from([
                ("p:added".to_string(), SkillChange::Added),
                ("p:back".to_string(), SkillChange::Updated),
            ])
        );
    }

    #[test]
    fn the_note_lists_skills_by_what_happened_to_them() {
        let note = update_note(&SkillChanges::from([
            ("agentops:review".to_string(), SkillChange::Updated),
            ("agentops:lint".to_string(), SkillChange::Updated),
            ("soaplabs:new".to_string(), SkillChange::Added),
        ]));

        assert!(note.starts_with("<skill-update-note>\n"));
        assert!(note.contains("Updated: `agentops:lint`, `agentops:review`."));
        assert!(note.contains("Added: `soaplabs:new`."));
        assert!(!note.contains("Removed"));
        assert!(note.ends_with("</skill-update-note>\n\n"));
    }
}

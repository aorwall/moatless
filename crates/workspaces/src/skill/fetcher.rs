//! Skill directories, read through the source control driver of the host a
//! repository lives on.
//!
//! Two layouts — see [`SkillLayout::Workspace`] and [`SkillLayout::Plugin`].
//!
//! Lists directories via `GET .../contents/{prefix}` and fetches each
//! `SKILL.md` raw (a 404 on the parent means no skills). Symlinked entries —
//! which neither host traverses through directly — are resolved via their
//! contents object's `target` field. The host's driver is the only thing
//! here that knows which host it is addressing.

use std::collections::HashSet;

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::try_join_all;
use moatless_ports::source_control::{
    DirectoryEntry, DirectoryEntryKind, SourceControlDriver, SourceControlError,
};
use moatless_source_control::SourceControlDrivers;
use moatless_types::source_control::SourceControlRepo;
use serde::Deserialize;
use tracing::{debug, warn};

use super::error::SkillError;
use moatless_workspace_types::plugin::{
    PLUGIN_MANIFEST_PATHS, PLUGIN_MARKETPLACE_PATHS, PluginMarketplaceSource, REPO_SKILL_ROOTS,
    marketplace_local_path,
};
use moatless_workspace_types::repository::RepositoryRemote;

/// Raw SKILL.md content plus its enclosing directory name, so callers can parse
/// frontmatter themselves and fall back to the directory name when `name:` is
/// missing.
#[derive(Debug, Clone)]
pub struct FetchedSkillFile {
    pub dir_name: String,
    /// Repo-relative path of the `SKILL.md` itself, resolved through a symlink
    /// so it names the directory holding the file rather than the link. Ends up
    /// on `SkillResponse::path`, whose doc says what a reader does with it.
    pub path: String,
    pub content: String,
}

/// Layout convention used by the target repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillLayout {
    /// Workspace repo: merges `.claude/skills/{name}/SKILL.md` with
    /// `.agents/skills` (`.claude/skills` wins on a name clash).
    Workspace,
    /// Claude Code plugin: resolve the skills directory from
    /// `.claude-plugin/plugin.json` (optional `skills` field), default
    /// `skills/` at the plugin root.
    Plugin,
}

/// Abstraction over the git-host API call so the orchestrating service can be
/// unit-tested with a hand-rolled stub.
#[async_trait]
pub trait SkillFetcher: Send + Sync {
    async fn fetch_skill_files(
        &self,
        remote: &RepositoryRemote,
        layout: SkillLayout,
        token: Option<&str>,
    ) -> Result<Vec<FetchedSkillFile>, SkillError>;

    /// Ask the source what version it is at now, without fetching its content.
    ///
    /// `Ok(None)` means the source cannot be asked cheaply — the caller should
    /// treat that as "changed" and fetch, rather than serving a snapshot it
    /// cannot vouch for.
    async fn fetch_version(
        &self,
        remote: &RepositoryRemote,
        token: Option<&str>,
    ) -> Result<Option<String>, SkillError>;

    /// The whole repository at `version`, as the host's gzip tarball: every
    /// entry sits under one top-level directory the host names.
    ///
    /// Fails past [`MAX_ARCHIVE_BYTES`], and on a 404, which is how GitHub
    /// answers a private repository `token` cannot read.
    async fn fetch_archive(
        &self,
        remote: &RepositoryRemote,
        version: &str,
        token: Option<&str>,
    ) -> Result<Vec<u8>, SkillError>;
}

/// The largest repository archive [`SkillFetcher::fetch_archive`] reads, so a
/// plugin that vendors something huge fails instead of filling backend memory.
pub const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;

/// [`SkillFetcher`] over every host a source control driver reads.
pub struct GitHostSkillFetcher {
    drivers: Arc<SourceControlDrivers>,
}

impl GitHostSkillFetcher {
    pub fn new(drivers: Arc<SourceControlDrivers>) -> Self {
        Self { drivers }
    }
}

/// Subset of plugin manifests we need: only the optional `skills` path. All
/// other fields are ignored.
#[derive(Debug, Deserialize)]
struct PluginManifest {
    #[serde(default)]
    skills: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PluginMarketplace {
    #[serde(default)]
    pub(crate) plugins: Vec<PluginMarketplaceEntry>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PluginMarketplaceEntry {
    pub(crate) source: PluginMarketplaceSource,
}

/// One repository, read through the driver of the host it lives on.
#[derive(Clone)]
struct RepoSource {
    driver: Arc<SourceControlDriver>,
    repo: SourceControlRepo,
    git_url: String,
}

impl RepoSource {
    /// The driver `remote` is read through, or [`SkillError::UnsupportedProvider`]
    /// for a remote no driver serves.
    async fn of(
        drivers: &SourceControlDrivers,
        remote: &RepositoryRemote,
    ) -> Result<Self, SkillError> {
        let unsupported = || SkillError::UnsupportedProvider {
            git_url: remote.url.clone(),
        };
        let repo = remote.host_repo.clone().ok_or_else(unsupported)?;
        let driver = drivers
            .for_repo(&repo)
            .await
            .map_err(|e| skill_error(e, &remote.url))?;
        Ok(Self {
            driver,
            repo,
            git_url: remote.url.clone(),
        })
    }

    fn facet(&self) -> &dyn moatless_ports::source_control::SourceControl {
        self.driver.source_control.as_ref()
    }

    fn error(&self, e: SourceControlError) -> SkillError {
        skill_error(e, &self.git_url)
    }

    /// One directory's entries, or `None` when the directory is absent.
    async fn list_dir(
        &self,
        path: &str,
        token: Option<&str>,
    ) -> Result<Option<Vec<DirectoryEntry>>, SkillError> {
        self.facet()
            .list_directory(&self.repo, path, None, token)
            .await
            .map_err(|e| self.error(e))
    }

    /// Fails with [`Self::unreadable`] when the repository itself answers 404,
    /// so a caller can tell an absent file from an invisible repository.
    async fn ensure_readable(&self, token: Option<&str>) -> Result<(), SkillError> {
        let readable = self
            .facet()
            .repository_readable(&self.repo, token)
            .await
            .map_err(|e| self.error(e))?;
        if readable {
            Ok(())
        } else {
            Err(self.unreadable(token))
        }
    }

    /// The error for a repository that answered 404 as a whole. GitHub answers
    /// a private repository `token` cannot read that way. Taking it for an
    /// empty repository rather than an error stores no skills for a private
    /// plugin synced with an expired token.
    fn unreadable(&self, token: Option<&str>) -> SkillError {
        match token {
            None => SkillError::AuthRequired {
                git_url: self.git_url.clone(),
            },
            Some(_) => SkillError::Fetch {
                git_url: self.git_url.clone(),
                message: format!(
                    "{} has no such repository, or the token cannot read it",
                    self.driver.definition.label
                ),
            },
        }
    }

    /// What a symlinked entry points at — `None` when the entry is absent or
    /// names no target.
    async fn symlink_target(
        &self,
        path: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, SkillError> {
        self.facet()
            .symlink_target(&self.repo, path, token)
            .await
            .map_err(|e| self.error(e))
    }

    /// One file's contents as text, or `None` when it is absent.
    async fn read_file(
        &self,
        path: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, SkillError> {
        self.facet()
            .read_file(&self.repo, path, None, token)
            .await
            .map_err(|e| self.error(e))
    }

    /// The default branch's head commit SHA; a 404 is [`Self::unreadable`].
    ///
    /// `Ok(None)` is [`SkillFetcher::fetch_version`]'s "cannot be asked
    /// cheaply", which is how a driver without
    /// [`moatless_ports::source_control::SourceControl::branch_head`] answers.
    async fn head_sha(&self, token: Option<&str>) -> Result<Option<String>, SkillError> {
        match self.facet().branch_head(&self.repo, None, token).await {
            Ok(sha) => Ok(Some(sha).filter(|sha| !sha.is_empty())),
            Err(SourceControlError::Unsupported { .. }) => Ok(None),
            Err(SourceControlError::Status { status: 404, .. }) => Err(self.unreadable(token)),
            Err(e) => Err(self.error(e)),
        }
    }

    /// The repository at `version` as a gzip tarball, or `None` on a 404.
    async fn tarball(
        &self,
        version: &str,
        token: Option<&str>,
    ) -> Result<Option<Vec<u8>>, SkillError> {
        self.facet()
            .archive(&self.repo, version, token, MAX_ARCHIVE_BYTES)
            .await
            .map_err(|e| self.error(e))
    }
}

/// A facet failure as the [`SkillError`] callers classify: a refused
/// credential is [`SkillError::AuthRequired`], a throttled one
/// [`SkillError::RateLimited`], a host no driver reads is
/// [`SkillError::UnsupportedProvider`].
fn skill_error(e: SourceControlError, git_url: &str) -> SkillError {
    match e {
        SourceControlError::Unauthorized { .. } => SkillError::AuthRequired {
            git_url: git_url.to_string(),
        },
        SourceControlError::RateLimited { retry_at, .. } => SkillError::RateLimited {
            git_url: git_url.to_string(),
            retry_at,
        },
        SourceControlError::Unsupported { .. } => SkillError::UnsupportedProvider {
            git_url: git_url.to_string(),
        },
        other => SkillError::Fetch {
            git_url: git_url.to_string(),
            message: other.to_string(),
        },
    }
}

#[async_trait]
impl SkillFetcher for GitHostSkillFetcher {
    async fn fetch_skill_files(
        &self,
        remote: &RepositoryRemote,
        layout: SkillLayout,
        token: Option<&str>,
    ) -> Result<Vec<FetchedSkillFile>, SkillError> {
        let remote_url = remote.url.as_str();
        let api = RepoSource::of(&self.drivers, remote).await?;

        match layout {
            SkillLayout::Workspace => {
                let mut groups: Vec<Vec<FetchedSkillFile>> = Vec::new();
                for prefix in REPO_SKILL_ROOTS {
                    match self
                        .fetch_skills_at_prefix(&api, prefix, token, remote_url, true)
                        .await
                    {
                        Ok(Some(files)) => groups.push(files),
                        Ok(None) => {
                            debug!(remote_url, prefix, "No skills directory on remote");
                        }
                        Err(err) if can_skip_skill_fetch_error(&err) => {
                            warn!(
                                git_url = %remote_url,
                                skills_prefix = %prefix,
                                error = %err,
                                "Skipping unreadable workspace skills directory"
                            );
                        }
                        Err(err) => return Err(err),
                    }
                }
                Ok(dedup_by_dir_name(groups))
            }
            SkillLayout::Plugin => {
                let prefixes = resolve_plugin_skills_prefixes(&api, token).await?;
                let mut groups: Vec<Vec<FetchedSkillFile>> = Vec::new();
                for prefix in prefixes {
                    if let Some(files) = self
                        .fetch_skills_at_prefix(&api, &prefix, token, remote_url, false)
                        .await?
                    {
                        groups.push(files);
                    } else {
                        warn!(
                            git_url = %remote_url,
                            skills_prefix = %prefix,
                            "Plugin has no skills directory — skipping"
                        );
                    }
                }
                Ok(dedup_by_dir_name(groups))
            }
        }
    }

    /// See [`RepoSource::head_sha`] for which hosts answer this and which return
    /// `Ok(None)`; a remote with no contents surface at all returns `Ok(None)`
    /// too, leaving the fetch to fail where it can name the reason.
    async fn fetch_version(
        &self,
        remote: &RepositoryRemote,
        token: Option<&str>,
    ) -> Result<Option<String>, SkillError> {
        let Ok(api) = RepoSource::of(&self.drivers, remote).await else {
            return Ok(None);
        };
        api.head_sha(token).await
    }

    async fn fetch_archive(
        &self,
        remote: &RepositoryRemote,
        version: &str,
        token: Option<&str>,
    ) -> Result<Vec<u8>, SkillError> {
        let git_url = remote.url.as_str();
        let api = RepoSource::of(&self.drivers, remote).await?;
        api.tarball(version, token)
            .await?
            .ok_or_else(|| SkillError::Fetch {
                git_url: git_url.to_string(),
                message: format!(
                    "{} has no archive at {version}, or it cannot be read without a token",
                    api.driver.definition.label
                ),
            })
    }
}

impl GitHostSkillFetcher {
    /// List one skills root (`skills_prefix`) and fetch every skill's
    /// `SKILL.md`. Returns `Ok(None)` when the root directory itself is absent
    /// (404), so the caller can distinguish "no such root" from "root present
    /// but empty".
    async fn fetch_skills_at_prefix(
        &self,
        api: &RepoSource,
        skills_prefix: &str,
        token: Option<&str>,
        remote_url: &str,
        skip_unreadable_entries: bool,
    ) -> Result<Option<Vec<FetchedSkillFile>>, SkillError> {
        let Some(entries) = api.list_dir(skills_prefix, token).await? else {
            return Ok(None);
        };

        let fetches = entries
            .into_iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    DirectoryEntryKind::Directory | DirectoryEntryKind::Symlink
                )
            })
            .map(|entry| {
                let api = api.clone();
                let remote_url = remote_url.to_string();
                let token = token.map(str::to_string);
                let skills_prefix = skills_prefix.to_string();
                async move {
                    let is_symlink = entry.kind == DirectoryEntryKind::Symlink;
                    let dir_name = entry.name;
                    let dir_path = if is_symlink {
                        match resolve_symlink_dir(&api, &skills_prefix, &dir_name, token.as_deref())
                            .await
                        {
                            Ok(Some(path)) => path,
                            Ok(None) => return Ok(None),
                            Err(err)
                                if should_skip_skill_entry_fetch_error(
                                    &err,
                                    skip_unreadable_entries,
                                ) =>
                            {
                                debug!(
                                    git_url = %remote_url,
                                    dir_name = %dir_name,
                                    error = %err,
                                    "Skipping unreadable symlinked skill directory"
                                );
                                return Ok(None);
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        format!("{skills_prefix}/{dir_name}")
                    };
                    let path = format!("{dir_path}/SKILL.md");
                    let content = match api.read_file(&path, token.as_deref()).await {
                        Ok(content) => content,
                        Err(err)
                            if should_skip_skill_entry_fetch_error(
                                &err,
                                skip_unreadable_entries,
                            ) =>
                        {
                            if is_symlink {
                                debug!(
                                    git_url = %remote_url,
                                    dir_name = %dir_name,
                                    error = %err,
                                    "Skipping unreadable symlinked skill file"
                                );
                            } else {
                                warn!(
                                    git_url = %remote_url,
                                    dir_name = %dir_name,
                                    error = %err,
                                    "Skipping unreadable skill file"
                                );
                            }
                            return Ok(None);
                        }
                        Err(err) => return Err(err),
                    };
                    Ok::<Option<FetchedSkillFile>, SkillError>(content.map(|content| {
                        FetchedSkillFile {
                            dir_name,
                            path,
                            content,
                        }
                    }))
                }
            });

        let results: Vec<Option<FetchedSkillFile>> = try_join_all(fetches).await?;
        Ok(Some(results.into_iter().flatten().collect()))
    }
}

fn can_skip_skill_fetch_error(err: &SkillError) -> bool {
    matches!(err, SkillError::Fetch { .. })
}

fn should_skip_skill_entry_fetch_error(err: &SkillError, skip_unreadable_entries: bool) -> bool {
    skip_unreadable_entries && can_skip_skill_fetch_error(err)
}

/// Merge skill-file groups in priority order, keeping the first occurrence of
/// each `dir_name`. Collapses the symlink duplicates a repo exposes when the
/// same skill appears under both `.claude/skills` and `.agents/skills`.
fn dedup_by_dir_name(groups: Vec<Vec<FetchedSkillFile>>) -> Vec<FetchedSkillFile> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut merged: Vec<FetchedSkillFile> = Vec::new();
    for group in groups {
        for file in group {
            if seen.insert(file.dir_name.clone()) {
                merged.push(file);
            }
        }
    }
    merged
}

/// Resolve a symlinked skill entry to the repo-relative directory it points at.
///
/// Reads the symlink's `target` and resolves it against the symlink's
/// directory; returns `Ok(None)` (entry skipped) if the target is missing,
/// absolute, or escapes the repo root.
async fn resolve_symlink_dir(
    api: &RepoSource,
    skills_prefix: &str,
    name: &str,
    token: Option<&str>,
) -> Result<Option<String>, SkillError> {
    let git_url = api.git_url.as_str();
    let Some(target) = api
        .symlink_target(&format!("{skills_prefix}/{name}"), token)
        .await?
    else {
        return Ok(None);
    };
    let resolved = resolve_relative_path(skills_prefix, &target);
    if resolved.is_none() {
        warn!(
            git_url,
            name, target, "Skipping symlinked skill with unresolvable target"
        );
    }
    Ok(resolved)
}

/// Resolve a symlink `target` against the directory it lives in, normalizing
/// `.` and `..` segments into a clean repo-relative path. Returns `None` for
/// absolute targets or targets that escape the repo root.
fn resolve_relative_path(base_dir: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut stack: Vec<&str> = base_dir
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        return None;
    }
    Some(stack.join("/"))
}

/// Resolve repo-relative skills roots for a plugin.
///
/// Supports single-plugin and marketplace repos; local marketplace entries
/// resolve relative to the repository root, matching both Codex's and Claude
/// Code's marketplace.json conventions.
async fn resolve_plugin_skills_prefixes(
    api: &RepoSource,
    token: Option<&str>,
) -> Result<Vec<String>, SkillError> {
    let git_url = api.git_url.as_str();
    if let Some(prefix) = resolve_plugin_manifest_skills_prefix(api, "", token).await? {
        return Ok(vec![prefix]);
    }

    let Some((marketplace_path, raw)) = fetch_first_marketplace(api, token).await? else {
        api.ensure_readable(token).await?;
        return Ok(vec!["skills".to_string()]);
    };

    let marketplace: PluginMarketplace =
        serde_json::from_str(&raw).map_err(|e| SkillError::Fetch {
            git_url: git_url.to_string(),
            message: format!("invalid {marketplace_path}: {e}"),
        })?;

    let mut prefixes = Vec::new();
    for plugin in marketplace.plugins {
        let Some(path) = marketplace_local_path(&plugin.source, git_url) else {
            continue;
        };
        let plugin_root = normalize_skills_path(&path).map_err(|message| SkillError::Fetch {
            git_url: git_url.to_string(),
            message,
        })?;
        let plugin_root = plugin_root.trim_matches('/').to_string();
        let prefix = resolve_plugin_manifest_skills_prefix(api, &plugin_root, token)
            .await?
            .unwrap_or_else(|| join_repo_paths(&plugin_root, "skills"));
        prefixes.push(prefix);
    }

    if prefixes.is_empty() {
        Ok(vec!["skills".to_string()])
    } else {
        Ok(prefixes)
    }
}

async fn fetch_first_marketplace(
    api: &RepoSource,
    token: Option<&str>,
) -> Result<Option<(&'static str, String)>, SkillError> {
    for marketplace_path in PLUGIN_MARKETPLACE_PATHS {
        if let Some(raw) = api.read_file(marketplace_path, token).await? {
            return Ok(Some((marketplace_path, raw)));
        }
    }
    Ok(None)
}

async fn resolve_plugin_manifest_skills_prefix(
    api: &RepoSource,
    plugin_root: &str,
    token: Option<&str>,
) -> Result<Option<String>, SkillError> {
    let git_url = api.git_url.as_str();
    for manifest_path in PLUGIN_MANIFEST_PATHS {
        let repo_path = join_repo_paths(plugin_root, manifest_path);
        let Some(raw) = api.read_file(&repo_path, token).await? else {
            continue;
        };
        let manifest: PluginManifest =
            serde_json::from_str(&raw).map_err(|e| SkillError::Fetch {
                git_url: git_url.to_string(),
                message: format!("invalid {repo_path}: {e}"),
            })?;
        let raw_path = manifest.skills.as_deref().unwrap_or("skills");
        let skills_path = normalize_skills_path(raw_path).map_err(|message| SkillError::Fetch {
            git_url: git_url.to_string(),
            message,
        })?;
        return Ok(Some(join_repo_paths(plugin_root, &skills_path)));
    }

    Ok(None)
}

/// Normalize a `plugin.json` `skills` value into a repo-relative contents API
/// path segment — strips a leading `./` and trailing `/`, rejects absolute
/// paths or any `..` segment.
pub(crate) fn normalize_skills_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return Err("plugin.json skills path must be repo-relative".to_string());
    }
    let stripped = trimmed
        .strip_prefix("./")
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if stripped.split('/').any(|segment| segment == "..") {
        return Err("plugin.json skills path must not contain '..' segments".to_string());
    }
    Ok(stripped.to_string())
}

fn join_repo_paths(base: &str, child: &str) -> String {
    let base = base
        .trim()
        .strip_prefix("./")
        .unwrap_or(base.trim())
        .trim_matches('/');
    let child = child
        .trim()
        .strip_prefix("./")
        .unwrap_or(child.trim())
        .trim_matches('/');
    match (base.is_empty(), child.is_empty()) {
        (true, true) => String::new(),
        (true, false) => child.to_string(),
        (false, true) => base.to_string(),
        (false, false) => format!("{base}/{child}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moatless_types::source_control::SourceControlProviderKind;

    struct StubFetcher {
        files: Vec<FetchedSkillFile>,
    }

    #[async_trait]
    impl SkillFetcher for StubFetcher {
        async fn fetch_skill_files(
            &self,
            _remote: &RepositoryRemote,
            _layout: SkillLayout,
            _token: Option<&str>,
        ) -> Result<Vec<FetchedSkillFile>, SkillError> {
            Ok(self.files.clone())
        }

        async fn fetch_version(
            &self,
            _remote: &RepositoryRemote,
            _token: Option<&str>,
        ) -> Result<Option<String>, SkillError> {
            Ok(None)
        }

        async fn fetch_archive(
            &self,
            _remote: &RepositoryRemote,
            _version: &str,
            _token: Option<&str>,
        ) -> Result<Vec<u8>, SkillError> {
            unimplemented!()
        }
    }

    #[tokio::test]
    async fn stub_returns_injected_files() {
        let stub = StubFetcher {
            files: vec![FetchedSkillFile {
                dir_name: "alpha".into(),
                path: ".claude/skills/alpha/SKILL.md".into(),
                content: "---\nname: alpha\ndescription: A\n---\n".into(),
            }],
        };
        let files = stub
            .fetch_skill_files(
                &crate::repository::remote::resolve_remote(
                    Some(SourceControlProviderKind::Github),
                    "https://github.com/x/y.git".to_string(),
                ),
                SkillLayout::Workspace,
                None,
            )
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].dir_name, "alpha");
    }

    #[test]
    fn dedup_by_dir_name_merges_claude_and_agents_prefixes() {
        let file = |dir: &str, body: &str| FetchedSkillFile {
            dir_name: dir.into(),
            path: format!(".claude/skills/{dir}/SKILL.md"),
            content: body.into(),
        };
        // `.claude/skills` first (wins on conflict), then `.agents/skills`.
        let claude = vec![file("foo", "claude-foo"), file("shared", "claude-shared")];
        let agents = vec![file("shared", "agents-shared"), file("bar", "agents-bar")];

        let merged = dedup_by_dir_name(vec![claude, agents]);
        let names: Vec<&str> = merged.iter().map(|f| f.dir_name.as_str()).collect();
        assert_eq!(names, vec!["foo", "shared", "bar"]);
        // The `.claude/skills` copy of the shared skill wins.
        let shared = merged.iter().find(|f| f.dir_name == "shared").unwrap();
        assert_eq!(shared.content, "claude-shared");
    }

    #[tokio::test]
    async fn a_host_with_no_contents_surface_is_unsupported() {
        let fetcher = GitHostSkillFetcher::new(crate::fake_github::drivers("http://127.0.0.1:9"));
        let err = fetcher
            .fetch_skill_files(
                &crate::repository::remote::resolve_remote(
                    Some(moatless_types::source_control::SourceControlProviderKind::Gitlab),
                    "https://gitlab.com/foo/bar.git".to_string(),
                ),
                SkillLayout::Workspace,
                None,
            )
            .await
            .unwrap_err();
        match err {
            SkillError::UnsupportedProvider { git_url } => {
                assert_eq!(git_url, "https://gitlab.com/foo/bar.git");
            }
            other => panic!("expected UnsupportedProvider, got {other:?}"),
        }
    }

    #[test]
    fn only_workspace_best_effort_reads_skip_fetch_errors() {
        let malformed_response = SkillError::Fetch {
            git_url: "https://github.com/x/y".to_string(),
            message: "failed to decode GitHub JSON response".to_string(),
        };
        assert!(can_skip_skill_fetch_error(&malformed_response));
        assert!(should_skip_skill_entry_fetch_error(
            &malformed_response,
            true
        ));
        assert!(!should_skip_skill_entry_fetch_error(
            &malformed_response,
            false
        ));

        let auth_required = SkillError::AuthRequired {
            git_url: "https://github.com/x/y".to_string(),
        };
        assert!(!can_skip_skill_fetch_error(&auth_required));
        assert!(!should_skip_skill_entry_fetch_error(&auth_required, true));
    }

    #[test]
    fn normalize_skills_path_strips_prefix_and_trailing_slash() {
        assert_eq!(
            normalize_skills_path("./custom/skills/").unwrap(),
            "custom/skills"
        );
        assert_eq!(
            normalize_skills_path("./plugins/moatless-skills").unwrap(),
            "plugins/moatless-skills"
        );
        assert_eq!(normalize_skills_path("skills").unwrap(), "skills");
        assert_eq!(normalize_skills_path("./skills").unwrap(), "skills");
        assert_eq!(normalize_skills_path("").unwrap(), "");
        assert_eq!(
            normalize_skills_path("  custom/skills  ").unwrap(),
            "custom/skills"
        );

        let err = normalize_skills_path("/abs/path").unwrap_err();
        assert!(err.contains("repo-relative"), "got: {err}");

        let err = normalize_skills_path("../escape").unwrap_err();
        assert!(err.contains("'..'"), "got: {err}");

        let err = normalize_skills_path("custom/../skills").unwrap_err();
        assert!(err.contains("'..'"), "got: {err}");
    }

    #[test]
    fn resolve_relative_path_handles_parent_segments() {
        // The shape used by this repo: .claude/skills/foo -> ../../.agents/skills/foo
        assert_eq!(
            resolve_relative_path(".claude/skills", "../../.agents/skills/code-review"),
            Some(".agents/skills/code-review".to_string())
        );
        // Sibling target within the same directory.
        assert_eq!(
            resolve_relative_path(".claude/skills", "other-skill"),
            Some(".claude/skills/other-skill".to_string())
        );
        // `.` segments and duplicate slashes are normalized away.
        assert_eq!(
            resolve_relative_path(".claude/skills", ".//../skills-lib/./foo"),
            Some(".claude/skills-lib/foo".to_string())
        );
    }

    #[test]
    fn resolve_relative_path_rejects_escapes() {
        // Escapes the repo root.
        assert_eq!(
            resolve_relative_path(".claude/skills", "../../../outside"),
            None
        );
        // Absolute targets are not repo-relative.
        assert_eq!(resolve_relative_path(".claude/skills", "/etc/passwd"), None);
        // Resolving to the repo root itself is not a skill directory.
        assert_eq!(resolve_relative_path(".claude/skills", "../.."), None);
    }

    #[test]
    fn join_repo_paths_handles_empty_segments() {
        assert_eq!(
            join_repo_paths("plugins/moatless-skills", "skills"),
            "plugins/moatless-skills/skills"
        );
        assert_eq!(join_repo_paths("", "skills"), "skills");
        assert_eq!(
            join_repo_paths("plugins/moatless-skills/", "./skills"),
            "plugins/moatless-skills/skills"
        );
    }

    #[test]
    fn plugin_manifest_deserialises_spec_example() {
        // Sample manifest mirroring the shape documented at
        // https://code.claude.com/docs/en/plugins-reference — only the
        // `skills` field is meaningful to us, everything else is ignored.
        let json = r#"{
            "name": "example-plugin",
            "version": "0.1.0",
            "description": "Example plugin",
            "author": {"name": "Anthropic"},
            "skills": "./custom/skills/",
            "commands": "./custom/commands/",
            "agents": "./custom/agents/",
            "hooks": "./hooks/hooks.json"
        }"#;
        let manifest: PluginManifest = serde_json::from_str(json).unwrap();
        assert_eq!(manifest.skills.as_deref(), Some("./custom/skills/"));

        // Manifest without `skills` deserialises to None (default path used).
        let minimal = r#"{"name": "p", "version": "0.1.0"}"#;
        let manifest: PluginManifest = serde_json::from_str(minimal).unwrap();
        assert!(manifest.skills.is_none());
    }

    #[test]
    fn agents_marketplace_deserialises_local_plugin_entry() {
        let json = r#"{
            "name": "moatless",
            "interface": {"displayName": "Moatless"},
            "plugins": [
                {
                    "name": "moatless-skills",
                    "source": {
                        "source": "local",
                        "path": "./plugins/moatless-skills"
                    },
                    "policy": {
                        "installation": "AVAILABLE",
                        "authentication": "ON_INSTALL"
                    },
                    "category": "Development"
                }
            ]
        }"#;
        let marketplace: PluginMarketplace = serde_json::from_str(json).unwrap();
        assert_eq!(marketplace.plugins.len(), 1);
        assert_eq!(
            marketplace_local_path(&marketplace.plugins[0].source, "https://github.com/x/y")
                .as_deref(),
            Some("./plugins/moatless-skills")
        );
    }

    #[test]
    fn claude_marketplace_deserialises_string_local_plugin_entry() {
        let json = r#"{
            "$schema": "https://anthropic.com/claude-code/marketplace.schema.json",
            "name": "local",
            "plugins": [
                {
                    "name": "moatless-skills",
                    "description": "General development workflows",
                    "author": {"name": "Albert Örwall"},
                    "source": "./plugins/moatless-skills",
                    "category": "development"
                }
            ]
        }"#;
        let marketplace: PluginMarketplace = serde_json::from_str(json).unwrap();
        assert_eq!(marketplace.plugins.len(), 1);
        assert_eq!(
            marketplace_local_path(&marketplace.plugins[0].source, "https://github.com/x/y")
                .as_deref(),
            Some("./plugins/moatless-skills")
        );
    }
}

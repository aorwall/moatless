//! Which settled Tasks an open listing may leave out, and how many there are
//! per Workspace.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};

/// How many settled Tasks a trimmed listing always keeps: the newest. T3's
/// server keeps the same number (`NEWEST_SETTLED_KEPT`).
const NEWEST_SETTLED_KEPT: usize = 25;

/// Where a trimmed listing cut the viewer's settled Tasks. A side chat is
/// never one of them: it is listed under its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OlderSettled {
    /// Every older Task settled before this, at the wire's milliseconds.
    pub before: DateTime<Utc>,
    /// The older Tasks by Workspace, whether or not they were left out.
    pub counts: Vec<OlderSettledCount>,
    /// The older Tasks the listing left out.
    pub omitted: Vec<String>,
}

/// How many older settled Tasks run in one Workspace.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OlderSettledCount {
    pub workspace_id: String,
    pub count: i64,
}

/// Which older settled Tasks to read, newest `settled_at` first and then by
/// `task_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OlderSettledQuery {
    /// Only Tasks settled before this, or at it when `after_task_id` says how
    /// far into that instant the last page got.
    pub before: DateTime<Utc>,
    pub after_task_id: Option<String>,
    /// Only Tasks in these Workspaces; every Workspace when `None`.
    pub workspace_ids: Option<Vec<String>>,
    /// Only Tasks whose name contains this, whatever its case.
    pub name_contains: Option<String>,
}

/// One settled Task a listing could leave out.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct SettledTask {
    pub(super) task_id: String,
    pub(super) workspace_id: String,
    pub(super) settled_at: DateTime<Utc>,
    /// The Task that spawned this one, when the viewer may read it.
    pub(super) spawned_by: Option<String>,
    /// Whether the listing needs the row for its own sake: see
    /// `older_settled_dao::settled`.
    pub(super) held: bool,
}

/// Cuts `settled` at its [`NEWEST_SETTLED_KEPT`]th newest Task.
///
/// The spawner of a kept Task is kept too, all the way up: the client nests a
/// child under its parent, and hides it when a hidden tag may be on a parent
/// it cannot see.
pub(super) fn cut(settled: &[SettledTask], now: DateTime<Utc>) -> OlderSettled {
    let mut times: Vec<DateTime<Utc>> = settled.iter().map(|task| task.settled_at).collect();
    times.sort_unstable_by(|a, b| b.cmp(a));
    let before = times
        .get(NEWEST_SETTLED_KEPT - 1)
        .or(times.last())
        .copied()
        .unwrap_or(now);

    let mut counts: BTreeMap<&str, i64> = BTreeMap::new();
    let mut omitted: HashSet<&str> = HashSet::new();
    for task in settled.iter().filter(|task| task.settled_at < before) {
        *counts.entry(&task.workspace_id).or_default() += 1;
        if !task.held {
            omitted.insert(&task.task_id);
        }
    }
    let spawner: std::collections::HashMap<&str, &str> = settled
        .iter()
        .filter_map(|task| Some((task.task_id.as_str(), task.spawned_by.as_deref()?)))
        .collect();
    let mut kept: Vec<&str> = settled
        .iter()
        .map(|task| task.task_id.as_str())
        .filter(|id| !omitted.contains(id))
        .collect();
    while let Some(id) = kept.pop() {
        if let Some(parent) = spawner.get(id)
            && omitted.remove(parent)
        {
            kept.push(parent);
        }
    }

    let mut omitted: Vec<String> = omitted.into_iter().map(str::to_owned).collect();
    omitted.sort_unstable();
    OlderSettled {
        before,
        counts: counts
            .into_iter()
            .map(|(workspace_id, count)| OlderSettledCount {
                workspace_id: workspace_id.to_owned(),
                count,
            })
            .collect(),
        omitted,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;

    fn now() -> DateTime<Utc> {
        "2026-01-01T00:00:00Z".parse().expect("a valid instant")
    }

    /// `settled-{n}`, settled `n` minutes ago.
    fn settled(n: i64) -> SettledTask {
        SettledTask {
            task_id: format!("settled-{n:02}"),
            workspace_id: "ws-1".to_string(),
            settled_at: now() - Duration::minutes(n),
            spawned_by: None,
            held: false,
        }
    }

    #[test]
    fn the_newest_settled_tasks_are_kept_and_the_rest_counted() {
        let mut tasks: Vec<SettledTask> = (0..28).map(settled).collect();
        tasks[27].workspace_id = "ws-2".to_string();
        tasks[26].held = true;

        let cut = cut(&tasks, now());

        assert_eq!(cut.before, now() - Duration::minutes(24));
        assert_eq!(cut.omitted, ["settled-25", "settled-27"]);
        let counts: Vec<(&str, i64)> = cut
            .counts
            .iter()
            .map(|count| (count.workspace_id.as_str(), count.count))
            .collect();
        assert_eq!(counts, [("ws-1", 2), ("ws-2", 1)], "a held Task counts");
    }

    #[test]
    fn a_viewer_with_few_settled_tasks_has_nothing_older() {
        let few: Vec<SettledTask> = (0..25).map(settled).collect();
        assert_eq!(cut(&few, now()).omitted, Vec::<String>::new());
        assert_eq!(cut(&few, now()).counts, []);
        assert_eq!(cut(&[], now()).before, now());
    }

    #[test]
    fn every_ancestor_of_a_kept_child_is_kept() {
        let mut tasks: Vec<SettledTask> = (0..30).map(settled).collect();
        tasks[27].held = true;
        tasks[27].spawned_by = Some("settled-28".to_string());
        tasks[28].spawned_by = Some("settled-29".to_string());

        assert_eq!(cut(&tasks, now()).omitted, ["settled-25", "settled-26"]);
    }
}

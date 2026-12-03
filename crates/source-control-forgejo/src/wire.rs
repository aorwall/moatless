//! Forgejo's REST shapes for [`crate::reviews`], and their conversion to the
//! pull request page's types.

use moatless_types::pull_request_conversation::{
    DiffSide, PullRequestActor, PullRequestCommitEntry, PullRequestListItem, PullRequestListQuery,
    PullRequestReaction, PullRequestRemark, PullRequestRemarkKind, ReviewThread,
    ReviewThreadComment,
};
use serde::Deserialize;

/// T3's reaction names and Forgejo's.
pub(crate) const REACTIONS: [(&str, &str); 8] = [
    ("thumbs-up", "+1"),
    ("thumbs-down", "-1"),
    ("laugh", "laugh"),
    ("hooray", "hooray"),
    ("confused", "confused"),
    ("heart", "heart"),
    ("rocket", "rocket"),
    ("eyes", "eyes"),
];

/// Whether `row` passes what `query` asks that Forgejo could not filter.
pub(crate) fn lists(row: &WirePull, query: &PullRequestListQuery) -> bool {
    let state = row.state_name();
    if matches!(query.state.as_str(), "open" | "closed" | "merged") && state != query.state {
        return false;
    }
    let names: Vec<String> = row
        .labels
        .iter()
        .map(|label| label.name.to_lowercase())
        .collect();
    let has = |name: &String| names.contains(&name.to_lowercase());
    if !query.labels.iter().all(|group| group.iter().any(has)) {
        return false;
    }
    if query.excluded_labels.iter().any(has) {
        return false;
    }
    match query.draft.as_deref() {
        Some("draft") if !row.is_draft() => return false,
        Some("ready" | "not-draft") if row.is_draft() => return false,
        _ => {}
    }
    if let Some(text) = &query.text {
        let text = text.to_lowercase();
        if !row.title.to_lowercase().contains(&text)
            && text.trim_start_matches('#') != row.number.to_string()
        {
            return false;
        }
    }
    let author = row.user.as_ref().map(|user| user.login.as_str());
    match (query.involvement.as_deref(), query.viewer_login.as_deref()) {
        (Some("authored"), Some(viewer)) => author == Some(viewer),
        (Some("reviewing"), Some(viewer)) => {
            author != Some(viewer)
                && row
                    .requested_reviewers
                    .iter()
                    .any(|user| user.login.eq_ignore_ascii_case(viewer))
        }
        _ => true,
    }
}

pub(crate) fn list_item(pull: WirePull) -> PullRequestListItem {
    PullRequestListItem {
        number: pull.number,
        state: pull.state_name().to_string(),
        is_draft: pull.is_draft(),
        author_login: pull.user.as_ref().map(|user| user.login.clone()),
        author_avatar_url: pull.user.as_ref().and_then(|user| user.avatar_url.clone()),
        author_is_bot: false,
        head_ref: pull.head.ref_name.clone(),
        base_ref: pull.base.ref_name.clone(),
        mergeability: if pull.mergeable == Some(true) {
            "mergeable"
        } else {
            "unknown"
        }
        .to_string(),
        additions: pull.additions.unwrap_or_default(),
        deletions: pull.deletions.unwrap_or_default(),
        created_at: pull.created_at.as_deref().map_or_default(iso),
        updated_at: pull.updated_at.as_deref().map_or_default(iso),
        labels: pull
            .labels
            .iter()
            .map(|label| (label.name.clone(), label.color.clone()))
            .collect(),
        review_decision: None,
        checks_state: None,
        requested_reviewers: pull
            .requested_reviewers
            .iter()
            .map(|user| user.login.clone())
            .collect(),
        title: pull.title,
        url: pull.html_url,
    }
}

/// `at` as RFC 3339 in UTC with milliseconds, as T3 compares timestamps;
/// unchanged when it does not parse.
pub(crate) fn iso(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at).map_or_else(
        |_| at.to_string(),
        |at| {
            at.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        },
    )
}

pub(crate) fn actor(user: &WireUser) -> PullRequestActor {
    PullRequestActor {
        login: user.login.clone(),
        name: user.full_name.clone().filter(|name| !name.is_empty()),
        avatar_url: user.avatar_url.clone().filter(|url| !url.is_empty()),
        is_bot: false,
    }
}

pub(crate) fn remark(
    comment: &WireComment,
    kind: PullRequestRemarkKind,
    viewer: &str,
) -> PullRequestRemark {
    let created_at = iso(&comment.created_at);
    let edited_at = comment
        .updated_at
        .as_deref()
        .map(iso)
        .filter(|edited| *edited != created_at);
    PullRequestRemark {
        id: comment.id.to_string(),
        kind,
        author: comment.user.as_ref().map(actor),
        body: comment.body.clone(),
        created_at,
        edited_at,
        url: comment.html_url.clone().filter(|url| !url.is_empty()),
        path: comment.path.clone(),
        review_state: None,
        can_edit: Some(
            !viewer.is_empty()
                && comment
                    .user
                    .as_ref()
                    .is_some_and(|user| user.login == viewer),
        ),
        reactions: Vec::new(),
    }
}

pub(crate) fn review_remark(review: &WireReview) -> PullRequestRemark {
    let state = if review.dismissed {
        "DISMISSED"
    } else {
        match review.state.as_str() {
            "REQUEST_CHANGES" => "CHANGES_REQUESTED",
            "COMMENT" => "COMMENTED",
            other => other,
        }
    };
    PullRequestRemark {
        id: format!("review:{}", review.id),
        kind: PullRequestRemarkKind::Review,
        author: review.user.as_ref().map(actor),
        body: review.body.clone(),
        created_at: review.submitted_at.as_deref().map_or_default(iso),
        edited_at: None,
        url: review.html_url.clone().filter(|url| !url.is_empty()),
        path: None,
        review_state: Some(state.to_string()),
        can_edit: Some(false),
        reactions: Vec::new(),
    }
}

/// The issue comment a review's reactions hang on, named only by its URL's
/// `#issuecomment-{id}` anchor.
pub(crate) fn review_comment_id(review: &WireReview) -> Option<u64> {
    review
        .html_url
        .as_deref()?
        .rsplit_once("#issuecomment-")?
        .1
        .parse()
        .ok()
}

pub(crate) fn review_thread(
    comment: &WireComment,
    reactions: Vec<PullRequestReaction>,
    viewer: &str,
) -> ReviewThread {
    let position = comment.position.unwrap_or_default();
    let original = comment.original_position.unwrap_or_default();
    let old_side = position == 0 && original > 0;
    let line = if old_side { original } else { position };
    let first = remark(comment, PullRequestRemarkKind::ReviewComment, viewer);
    ReviewThread {
        id: comment.id.to_string(),
        path: comment.path.clone().unwrap_or_default(),
        line: (line > 0).then_some(line),
        side: if old_side {
            DiffSide::Left
        } else {
            DiffSide::Right
        },
        is_resolved: comment.resolver.is_some(),
        is_outdated: false,
        comments: vec![ReviewThreadComment {
            id: first.id,
            author: first.author,
            body: first.body,
            created_at: first.created_at,
            edited_at: first.edited_at,
            url: first.url,
            can_edit: first.can_edit,
            reactions,
        }],
        comment_count: 1,
        next_comments_cursor: None,
        can_resolve: Some(false),
    }
}

pub(crate) fn commit_entry(commit: &WireCommit) -> PullRequestCommitEntry {
    PullRequestCommitEntry {
        oid: commit.sha.clone(),
        message_headline: commit
            .commit
            .message
            .lines()
            .next()
            .unwrap_or_default()
            .to_string(),
        committed_date: iso(&commit.commit.committer.date),
        additions: commit.stats.as_ref().map(|stats| stats.additions),
        deletions: commit.stats.as_ref().map(|stats| stats.deletions),
        authors: commit.author.as_ref().map(actor).into_iter().collect(),
    }
}

/// Forgejo's reactions folded per kind, in T3's names and order.
pub(crate) fn reactions(rows: &[WireReaction], viewer: &str) -> Vec<PullRequestReaction> {
    REACTIONS
        .iter()
        .filter_map(|(t3, forgejo)| {
            let matching: Vec<&WireReaction> =
                rows.iter().filter(|row| row.content == *forgejo).collect();
            (!matching.is_empty()).then(|| PullRequestReaction {
                content: (*t3).to_string(),
                count: matching.len() as u64,
                actors: matching
                    .iter()
                    .filter_map(|row| row.user.as_ref())
                    .filter(|user| user.login != viewer)
                    .map(|user| user.login.clone())
                    .collect(),
                viewer_has_reacted: matching
                    .iter()
                    .any(|row| row.user.as_ref().is_some_and(|user| user.login == viewer)),
            })
        })
        .collect()
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct WireUser {
    pub(crate) login: String,
    #[serde(default)]
    pub(crate) full_name: Option<String>,
    #[serde(default)]
    pub(crate) avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireLabel {
    pub(crate) id: i64,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) color: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WirePermissions {
    #[serde(default)]
    pub(crate) push: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireRepository {
    pub(crate) full_name: String,
    #[serde(default)]
    pub(crate) permissions: Option<WirePermissions>,
    #[serde(default)]
    pub(crate) archived: bool,
    #[serde(default)]
    pub(crate) allow_merge_commits: Option<bool>,
    #[serde(default)]
    pub(crate) allow_squash_merge: Option<bool>,
    #[serde(default)]
    pub(crate) allow_rebase: Option<bool>,
    #[serde(default)]
    pub(crate) allow_rebase_update: Option<bool>,
    #[serde(default)]
    pub(crate) default_delete_branch_after_merge: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireBranch {
    #[serde(rename = "ref", default)]
    pub(crate) ref_name: String,
    #[serde(default)]
    pub(crate) sha: String,
    #[serde(default)]
    pub(crate) repo: Option<WireRepository>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WirePull {
    pub(crate) number: u64,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) html_url: String,
    #[serde(default)]
    pub(crate) user: Option<WireUser>,
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) draft: Option<bool>,
    #[serde(default)]
    pub(crate) merged: bool,
    #[serde(default)]
    pub(crate) mergeable: Option<bool>,
    pub(crate) head: WireBranch,
    pub(crate) base: WireBranch,
    #[serde(default)]
    pub(crate) merge_base: Option<String>,
    #[serde(default)]
    pub(crate) created_at: Option<String>,
    #[serde(default)]
    pub(crate) updated_at: Option<String>,
    #[serde(default)]
    pub(crate) closed_at: Option<String>,
    #[serde(default)]
    pub(crate) merged_at: Option<String>,
    #[serde(default)]
    pub(crate) additions: Option<u64>,
    #[serde(default)]
    pub(crate) deletions: Option<u64>,
    #[serde(default)]
    pub(crate) changed_files: Option<u64>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub(crate) labels: Vec<WireLabel>,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub(crate) requested_reviewers: Vec<WireUser>,
}

impl WirePull {
    pub(crate) fn state_name(&self) -> &'static str {
        if self.merged || self.merged_at.is_some() {
            "merged"
        } else if self.state == "closed" {
            "closed"
        } else {
            "open"
        }
    }

    /// Forgejo before `draft` marked a draft by its title alone.
    pub(crate) fn is_draft(&self) -> bool {
        self.draft.unwrap_or_else(|| {
            let title = self.title.to_ascii_uppercase();
            title.starts_with("[WIP]") || title.starts_with("WIP:")
        })
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireComment {
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) user: Option<WireUser>,
    #[serde(default)]
    pub(crate) created_at: String,
    #[serde(default)]
    pub(crate) updated_at: Option<String>,
    #[serde(default)]
    pub(crate) html_url: Option<String>,
    /// The rest are an inline comment's.
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) position: Option<u64>,
    #[serde(default)]
    pub(crate) original_position: Option<u64>,
    #[serde(default)]
    pub(crate) resolver: Option<WireUser>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireReview {
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) user: Option<WireUser>,
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) dismissed: bool,
    #[serde(default)]
    pub(crate) submitted_at: Option<String>,
    #[serde(default)]
    pub(crate) html_url: Option<String>,
    #[serde(default)]
    pub(crate) comments_count: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireCommitDate {
    #[serde(default)]
    pub(crate) date: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireCommitDetail {
    #[serde(default)]
    pub(crate) message: String,
    pub(crate) committer: WireCommitDate,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireParent {
    pub(crate) sha: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireStats {
    pub(crate) additions: u64,
    pub(crate) deletions: u64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireCommit {
    pub(crate) sha: String,
    #[serde(default)]
    pub(crate) author: Option<WireUser>,
    pub(crate) commit: WireCommitDetail,
    #[serde(default, deserialize_with = "null_as_empty")]
    pub(crate) parents: Vec<WireParent>,
    #[serde(default)]
    pub(crate) stats: Option<WireStats>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireReaction {
    pub(crate) content: String,
    #[serde(default)]
    pub(crate) user: Option<WireUser>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireTimelineEvent {
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WireChangedFile {
    pub(crate) filename: String,
    #[serde(default)]
    pub(crate) additions: u64,
    #[serde(default)]
    pub(crate) deletions: u64,
}

/// Forgejo answers an empty list as `null` in places.
pub(crate) fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pull(value: serde_json::Value) -> WirePull {
        serde_json::from_value(value).unwrap()
    }

    fn base_pull() -> serde_json::Value {
        json!({
            "number": 5, "title": "Add thing", "html_url": "https://h/o/r/pulls/5",
            "state": "open", "merged": false, "user": {"login": "ann"},
            "head": {"ref": "feature", "sha": "abc"}, "base": {"ref": "main", "sha": "def"},
            "labels": [{"id": 1, "name": "Bug"}], "requested_reviewers": [{"login": "bob"}],
        })
    }

    #[test]
    fn a_closed_listing_keeps_only_the_merged_when_merged_is_asked() {
        let mut merged = base_pull();
        merged["state"] = json!("closed");
        merged["merged"] = json!(true);
        let mut closed = base_pull();
        closed["state"] = json!("closed");
        let query = PullRequestListQuery {
            state: "merged".into(),
            ..Default::default()
        };
        assert!(lists(&pull(merged), &query));
        assert!(!lists(&pull(closed), &query));
    }

    #[test]
    fn involvement_and_labels_narrow_the_listing() {
        let row = pull(base_pull());
        let reviewing = PullRequestListQuery {
            state: "open".into(),
            involvement: Some("reviewing".into()),
            viewer_login: Some("BOB".into()),
            labels: vec![vec!["bug".into(), "other".into()]],
            ..Default::default()
        };
        assert!(lists(&row, &reviewing));
        let authored = PullRequestListQuery {
            involvement: Some("authored".into()),
            viewer_login: Some("bob".into()),
            ..reviewing.clone()
        };
        assert!(!lists(&row, &authored));
        let excluded = PullRequestListQuery {
            excluded_labels: vec!["BUG".into()],
            ..reviewing
        };
        assert!(!lists(&row, &excluded));
    }

    #[test]
    fn a_wip_title_is_a_draft_where_forgejo_reports_no_draft() {
        let mut wip = base_pull();
        wip["title"] = json!("WIP: not yet");
        assert!(pull(wip).is_draft());
        let mut explicit = base_pull();
        explicit["draft"] = json!(false);
        explicit["title"] = json!("WIP: still");
        assert!(!pull(explicit).is_draft());
    }

    #[test]
    fn reactions_fold_per_kind_in_t3_names() {
        let rows: Vec<WireReaction> = serde_json::from_value(json!([
            {"content": "+1", "user": {"login": "me"}},
            {"content": "+1", "user": {"login": "you"}},
            {"content": "eyes", "user": {"login": "you"}},
        ]))
        .unwrap();
        let folded = reactions(&rows, "me");
        assert_eq!(folded[0].content, "thumbs-up");
        assert_eq!(folded[0].count, 2);
        assert_eq!(folded[0].actors, vec!["you".to_string()]);
        assert!(folded[0].viewer_has_reacted);
        assert_eq!(folded[1].content, "eyes");
        assert!(!folded[1].viewer_has_reacted);
    }

    #[test]
    fn a_review_reacts_through_its_issue_comment_anchor() {
        let review: WireReview = serde_json::from_value(json!({
            "id": 3, "state": "APPROVED",
            "html_url": "https://h/o/r/pulls/5#issuecomment-42",
        }))
        .unwrap();
        assert_eq!(review_comment_id(&review), Some(42));
        assert_eq!(
            review_remark(&review).review_state.as_deref(),
            Some("APPROVED")
        );
    }

    #[test]
    fn an_inline_comment_on_a_removed_line_sits_on_the_left() {
        let comment: WireComment = serde_json::from_value(json!({
            "id": 9, "body": "x", "created_at": "2026-01-01T10:00:00+01:00",
            "path": "a.rs", "position": 0, "original_position": 4,
        }))
        .unwrap();
        let thread = review_thread(&comment, Vec::new(), "me");
        assert_eq!(thread.side, DiffSide::Left);
        assert_eq!(thread.line, Some(4));
        assert_eq!(thread.comments[0].created_at, "2026-01-01T09:00:00.000Z");
    }
}

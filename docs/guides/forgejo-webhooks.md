# Forgejo webhooks and Actions API

What a Forgejo instance sends and serves, recorded against Forgejo 15.0.12
(`codeberg.org/forgejo/forgejo:15`) started by
`scripts/forgejo-test-instance.sh`. The payloads are in
`crates/source-control-forgejo/tests/fixtures/webhooks/`, trimmed of the
repository, user and pull request fields no handler reads.

## Delivery

- `X-Forgejo-Signature` is the hex HMAC-SHA256 of the raw body under the
  hook's secret. `X-Gitea-Signature` carries the same value; there is no
  `sha256=` prefix as on GitHub.
- Every Forgejo header is repeated as `X-Gitea-*` and `X-GitHub-*`.
- `X-Forgejo-Event` is the coarse event and `X-Forgejo-Event-Type` the
  specific one. Route on `X-Forgejo-Event-Type`:

  | Action                     | `X-Forgejo-Event`       | `X-Forgejo-Event-Type`          |
  | -------------------------- | ----------------------- | ------------------------------- |
  | PR opened, edited, closed  | `pull_request`          | `pull_request`                  |
  | Top-level comment on a PR  | `issue_comment`         | `pull_request_comment`          |
  | Review with comments       | `pull_request_comment`  | `pull_request_review_comment`   |
  | Review requesting changes  | `pull_request_rejected` | `pull_request_review_rejected`  |
  | Approving review           | `pull_request_approved` | `pull_request_review_approved`  |

## Review payloads carry no inline comment

`pull_request_review_comment`, `_rejected` and `_approved` share one shape:
`action: "reviewed"`, `number`, `pull_request`, `commit_id`, `sender`,
`requested_reviewer`, and `review: { type, content }`, where `content` is the
review's summary body. There is no review id, comment id, `path` or `line`.

An inline comment is read back through the API after the event:

1. `GET /api/v1/repos/{owner}/{repo}/pulls/{n}/reviews`, newest last; the
   review's `id`, `state`, `commit_id` and `body` (`fixtures/reviews.json`).
2. `GET /api/v1/repos/{owner}/{repo}/pulls/{n}/reviews/{id}/comments`; each
   has `id`, `path`, `position`, `original_position`, `commit_id`,
   `diff_hunk`, `body` and `pull_request_review_id`
   (`fixtures/review_comments.json`).

A request for changes needs a body: Forgejo refuses
`REQUEST_CHANGES` without one ("review event REQUEST_CHANGES requires a
body"). There is no endpoint to reply inside a review thread.

## Events Forgejo does not send

Forgejo 15's hook events are `create`, `delete`, `fork`, `push`, `issues`,
`issue_assign`, `issue_label`, `issue_milestone`, `issue_comment`,
`pull_request` and its `_assign`, `_label`, `_milestone`, `_comment`,
`_review_approved`, `_review_rejected`, `_review_comment`, `_sync` and
`_review_request` variants, `wiki`, `repository`, `release`, `package`,
`schedule`, `workflow_dispatch`, and `action_run_failure`,
`action_run_recover`, `action_run_success`.

There is no `status`, `check_run`, `check_suite`, `workflow_run` or
`workflow_job` event. A run's outcome arrives only as the three
`action_run_*` events (not captured here), or is polled from the Actions API.

## Actions API

`GET /repos/{owner}/{repo}/actions/runs` and
`GET /repos/{owner}/{repo}/actions/runs/{run_id}` first appear in Forgejo
**12.0** (absent from the 10.0 and 11.0 API specs, which have only
`/actions/tasks`). A driver gating its Actions reads on a version gates on
12.0.

## Reproducing

```bash
eval "$(scripts/forgejo-test-instance.sh start)"
# register a hook with a secret against any listener, act on a PR, then read
# the stored delivery (body and headers) even when it failed to deliver:
docker cp moatless-forgejo-test:/data/gitea/gitea.db .
sqlite3 gitea.db 'select payload_content, request_content from hook_task'
scripts/forgejo-test-instance.sh stop
```

Copy `gitea.db-wal` beside the database too, or the latest deliveries are
missing.

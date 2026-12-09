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
  | Push to a PR's branch      | `pull_request`          | `pull_request_sync`             |
  | Push to any branch         | `push`                  | `push`                          |
  | Repository created         | `repository`            | `repository`                    |
  | Actions run failed         | `action_run_failure`    | `action_run_failure`            |
  | Actions run succeeded      | `action_run_success`    | `action_run_success`            |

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
`workflow_job` event. A Forgejo Actions run's outcome arrives as the three
`action_run_*` events; a commit status another CI posts arrives as no event at
all, and is read from `GET /repos/{owner}/{repo}/commits/{ref}/statuses` and
`/commits/{ref}/status` (the combined state).

A hook's `events` take the names above. `pull_request` alone subscribes the
whole pull request group, and `pull_request_comment` also subscribes
`pull_request_review_comment`; `status` and `pull_request_review` are refused.

## Actions run payloads

`action_run_failure`, `_success` and `_recover` share one shape, unlike every
other event: the top-level keys are only `action`, `run` and `prior_status`.
There is no top-level `repository` or `sender`.

- `run.repository` is the repository (`full_name`, `html_url`,
  `default_branch`), and `run.trigger_user.login` the user who caused it.
- `run.workflow_id` is the workflow's file name (`ci.yml`), `run.title` the
  commit or pull request title, and `run.index_in_repo` the number the run's
  page shows. `run.html_url` is `.../actions/runs/{index}`.
- `run.status` is the outcome: `success`, `failure`, or `cancelled`. A
  cancelled run arrives as `action_run_failure`.
- `run.commit_sha` is the commit run, `run.event` (and `trigger_event`) what
  triggered it: `push`, `pull_request`, `pull_request_target`.
- `run.event_payload` is the triggering event's own payload, as a JSON string.
  For a pull request run it holds `pull_request`, so the pull request is known
  without a call. For a push it holds `ref`; the pull requests are read back
  with `GET /repos/{owner}/{repo}/commits/{sha}/pull` (the one merged on a
  default-branch push) or the open pull requests whose head is that branch.
- `prior_status` is the status before the run finished, usually `running` or
  `waiting`.

`action_run_recover` was not observed: neither a failed run followed by a
passing one on the same branch nor a fixed pull request produced one, so a
recovery reads as `action_run_success`. Actions also posts a commit status per
job (context `{workflow} / {job} ({event})`, `target_url`
`.../actions/runs/{index}/jobs/{n}`), which a reader of statuses must not count
twice.

A run that fails before any job starts sends no `action_run_*` event: a
reusable workflow that does not expand, or a workflow that does not parse
("Workflow was not executed due to an error"). Forgejo 15 inserts it already
failed. Only its failed job status shows it, and its run, read with
`GET /repos/{owner}/{repo}/actions/runs?run_number={index}`, reports a
`started` of the Unix epoch. The reconciliation poll reads it from there, so
its notice can arrive up to ten minutes late.

`fixtures/webhooks/` has a failed pull request run, a failed and a passing
push run on `main`, a default-branch `push` and a `repository` creation.

## Actions API

`GET /repos/{owner}/{repo}/actions/runs` and
`GET /repos/{owner}/{repo}/actions/runs/{run_id}` first appear in Forgejo
**12.0** (absent from the 10.0 and 11.0 API specs, which have only
`/actions/tasks`). A driver gating its Actions reads on a version gates on
12.0.

## Reproducing

The script also starts a `forgejo-runner` labelled `host`, so a workflow with
`runs-on: host` and `shell: sh` steps runs in the runner's own container.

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

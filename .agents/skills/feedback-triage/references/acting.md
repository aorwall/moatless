# Acting on decisions and closing clusters

Steps 2 and 3 of the skill. Both are safe to run twice: every action first
checks the cluster entry, and writes the entry back before it moves on.

## Step 2: act on decisions

```bash
<skill>/scripts/decisions.sh runs-read.json > decisions.json
```

The script reads `decisions/` from every page in `triage:runs`, keeps the
newest decision per cluster from a Moatless admin (`role` `admin` in
`moat user list`), and lists everyone else's under `ignored`. An ignored
decision stays on the page and changes nothing.

Skip a decision when its cluster entry already holds the same `key` and
`updatedAt` in `decision` or `laterDecisions`: an earlier run or message
handled it.
A decision for a slug with no entry belongs to a cluster that expired; report
it and skip it.

| Decision | Bucket | What to do | `status` after |
|---|---|---|---|
| `approve` | `fix`, `small` or `later` | Hold it and propose fix-task groups, below | `proposed` |
| `approve` | `close`, label `noise` | Every member `not_relevant` | `closed` |
| `approve` | `close`, other labels | Every member `fixed` | `fixed` |
| `reject` | any | Every member `not_relevant` | `rejected` |
| `defer` | any | Set `deferUntil` to 14 days from today. A report filed after the decision brings the cluster back sooner (`SKILL.md` step 6) | `deferred` |

Once a cluster is `in-progress`, a later decision changes nothing: the fix
task is already running. Append it to the entry's `laterDecisions` list and
leave `decision` alone, since `medianDaysApprovalToMerge` reads its
`actedAt`. Say so on the page and in the reply, and name
`moat tasks cancel <childTaskId>` for a person who wants it stopped.

"Every member" means every id `scripts/members.sh read <slug>` prints that
`scripts/open-ids.sh` lists as open, so an item already closed keeps its own
note. Both print a JSON array, so the intersection is one `jq` call:

```bash
<skill>/scripts/open-ids.sh > open-ids.json   # once per run
<skill>/scripts/members.sh read "$slug" > ids.json
jq --slurpfile open open-ids.json '[.[] | select(. as $id | $open[0] | index($id))]' \
  ids.json > open-members.json
```

### Stage the closes

Close every open member yourself, with the evidence in the note:

```bash
note="feedback-triage $slug, approved by $login on $page_slug: $brief"
#   rejected: status not_relevant, note "feedback-triage $slug, rejected by $login: $note"
jq -r '.[]' open-members.json | while read -r id; do
  moat feedback status "$id" --status fixed --note "$note" || echo "$id" >> refused.txt
done
```

`feedback.handle` grants this (see `SKILL.md` step 1). Only when an item is
refused, stage the ids in `refused.txt` instead, on the newest page in
`triage:runs` (on a scheduled run, the one it publishes), as one
`closes/<slug>` record:

```bash
jq -R . refused.txt | jq -s . > refused.json
jq -n --arg s fixed --arg n "$note" \
  --slurpfile ids refused.json '{status: $s, note: $n, ids: $ids[0]}' > close.json
moat artifact data save "$page" "closes/$slug" "$(jq -c . close.json)" --task "$page_task"
<skill>/scripts/staged.sh set "$slug" < refused.json
```

The page lists every staged id as a `moat feedback status` command with a
Copy button, and a Moatless admin runs them with their own CLI. Store
`closes: {status, note}` on the cluster entry too, and the exact ids with
`scripts/staged.sh`, so a later run can stage them again. The staged ids are
their own set, never the full member set: an item that joins the cluster
later, such as a recurrence, is not closed with the earlier fix.

Every run, before it publishes, takes each cluster entry that carries
`closes`, retries `moat feedback status` with its `closes` status and note on
the ids `staged.sh read` prints that `scripts/open-ids.sh` still lists as
open, restages on the new page the ids still refused, writes that smaller set back with
`staged.sh set`, and drops `closes` from the entry when none are left. A
reopen in step 6 leaves `closes` alone: the earlier fix still closes what it
staged. Name the number of staged items in the reply.

Then store the decision on the cluster entry, so the next run skips it:
`decision: {key, updatedAt, decision, login, note, actedAt}`.

### Propose fix-task groups

An approval creates no task by itself. Store it on the entry as held:
`decision: {key, updatedAt, decision, login, note, actedAt: null, held: true}`,
`status` still `proposed`. The page shows a held cluster as waiting for its
group, and step 8 does not rank it. A later decision on it replaces the held
one as usual; drop the slug from the groups when it does.

Then group every held cluster that has no `childTaskId`, from this run and
earlier ones, into fix tasks. A group shares one `owner`. Put every small
fix for that owner in one group, even across areas: a doc, skill, `LOOP.md`
or workflow-config edit, or a contained change of a few lines. A task per
small fix spends a sandbox, a review and a CI run on each. Give a fix its own
group only when it needs an investigation, a design choice or a change large
enough to review alone, such as the sandbox image. Weigh an approver's `note`:
it can move the fix to another repository.

Write the groups to loop memory and, as `meta/groups`, to the newest page in
`triage:runs` (on a scheduled run, the one it publishes), so the page shows
them with a Confirm button:

```bash
# groups.json: {"proposedAt": "<now>", "page": "<slug>", "taskId": "<page task>",
#   "groups": [{"owner": "…", "slugs": ["…"], "change": "…", "why": "…"}]}
moat memory put triage:groups --scope loop --summary "Proposed fix-task groups" --data "$(jq -c . groups.json)"
moat artifact data save "$page" meta/groups "$(jq -c . groups.json)" --task "$page_task"
```

Name the groups in the reply too, and create nothing.

### Create the fix task

Only a `confirm/` record on that page counts as confirmation, and only from a
Moatless admin. A Slack or task message does not say which Moatless user sent
it, deliberately: a confirmation creates tasks and PRs. Pressing Confirm saves
`{proposedAt, note}` and notifies the agent:

```bash
jq .admins decisions.json > admins.json
moat artifact data list "$page" --task "$page_task" --prefix confirm/ --json \
  | jq --slurpfile a admins.json --arg p "$proposedAt" \
      '[.items[] | select(.submittedBy as $u | $a[0] | index($u)) | select(.data.proposedAt == $p)] | max_by(.updatedAt)'
```

Take the newest admin record for the current `proposedAt`. A non-empty `note`
asks for different groups: propose again with a new `proposedAt`, and create
nothing. Otherwise create exactly one task per group, even when two runs act
at once:

```bash
jq -c --argjson s '["<slug>", "…"]' '[.decisions[] | select(.slug as $x | $s | index($x))]' \
  decisions.json > group.json
<skill>/scripts/create-fix-task.sh group.json   # SCOPE=task outside a Loop
```

Give the call a 10-minute timeout: a `tasks create` refused because the
GitHub token is rate-limited is retried at the time the refusal names, for at
most 8 minutes (`MAX_WAIT`).

The script opens the task in the default Workspace of the one repository
named `owner`: `ws_repo_<id>`, or the Helm entry that replaces it. It takes each
`feedback:<slug>` claim for 15 minutes, rereads the entries, drops a cluster
no longer held for that approval, creates one task, then writes
`childTaskId`, `status: in-progress` and `decision` to each entry and its
`clusters/<slug>` record on the decision's page, and releases. The claims only
cover creation; `childTaskId` is the durable record. Then drop the created
groups, rereading so a concurrent proposal is not overwritten:

```bash
moat memory get triage:groups --scope loop --json > g.json
jq '.items[0].data | .groups |= map(select(.slugs - $done | length > 0))' --argjson done '["<slug>", "…"]' g.json > groups.json
moat memory put triage:groups --scope loop --summary "Proposed fix-task groups" \
  --data "$(jq -c . groups.json)" --if-version "$(jq -r '.items[0].version' g.json)"
moat artifact data save "$page" meta/groups "$(jq -c . groups.json)" --task "$page_task"
```

Exit 1 means the owners differ, the owner names no single repository or it
has no default workspace, or a claim or
`tasks create` failed, and nothing was written: the clusters stay held.
Report it rather than guessing a workspace. When stderr names a rate limit
past the wait, keep the group in `triage:groups` and set `followUp:
"tasks create rate-limited until <time>; confirm again"` on its clusters,
which puts them back on the next page. Exit 2 means the task was created
but recording it failed on the clusters named on stderr: write the printed id
as their `childTaskId` with `status: in-progress` before anything else, or the
next run creates a second task, and report it. Exit 0 with no id while
another run holds a claim on any cluster skips the whole group: confirm it
again once that run ends.

The brief it sends holds each cluster's `title`, `summary`, `brief` and
approver `note`, every sample comment in full, every id `members.sh read`
prints, and these rules:
confirm each cause on `main` first, and leave out one that is gone; open one
PR with a `Feedback-triage: <slug>` line per cluster in its body, which step 3
finds it by; and leave `moat feedback status` alone: the triage Loop closes
the items once the PR merges.

## Step 3: follow up on fix tasks

### Clusters with a `prs` list

Read `prs` on each `in-progress` entry before you search. When it holds PR
urls, those are the whole fix: check each one, and skip the search below for
that cluster.

```bash
# GitHub
moat gh pr view "$url" --json state,mergedAt
# Forgejo: `-R` resolves only GitHub, so view the PR from a checkout of its repository.
# Match on the url, since two hosts can each hold a repository of one name.
rid=$(moat repos list --json | jq -r --arg u "${url%/pulls/*}" '.[] | select(.remote.url == $u) | .id')
[[ -d "prs-$rid" ]] || moat repos clone "$rid" "prs-$rid"
(cd "prs-$rid" && moat pr view "${url##*/}" --json) | jq -r .state   # open, merged or closed
```

| Finding | What to do | `status` after |
|---|---|---|
| All merged | As *A PR merged* below, with every url in the note; `mergedAt` is the newest one, or null when a PR is on Forgejo, which reports none: step 6 then reopens the cluster on a new report, where the time of this run would hide a recurrence | `fixed` |
| Any open | Nothing | `in-progress` |
| None open, and any closed unmerged | Clear `childTaskId` and `prs`, flag `followUp` with the closed urls | `proposed` |
| A PR could not be read | Nothing; report the url and the error | `in-progress` |

### Clusters without one

Search once per owner of the other `in-progress` clusters, from the oldest such
cluster's `decision.actedAt` (no `created:` qualifier when none has one), then
match each cluster's PRs locally:

```bash
moat gh pr list -R "$GITHUB_ORG/$owner" --state all --limit 200 \
  --search "\"Feedback-triage\" in:body created:>=${oldest_acted_at%%T*}" \
  --json number,url,state,createdAt,mergedAt,body > "triage-prs-$owner.json"
# Phrase search splits on hyphens, so a body naming `<slug>-more` matches too; keep exact lines only.
jq --arg l "Feedback-triage: $slug" --arg since "$acted_at" \
  '[.[] | select(.createdAt >= $since)
        | select(.body | split("\n") | map(gsub("^\\s+|\\s+$"; "")) | index($l))]' \
  "triage-prs-$owner.json"
moat tasks status "$childTaskId" --result --json | jq -r .workState
```

`$acted_at` is the cluster's `decision.actedAt`, when its current task was
created. Count only PRs created since then: a reopened cluster keeps the
earlier fix's `Feedback-triage` line, and that merged PR would close it again
at once. A listing of exactly 200 PRs is truncated, newest first: list again
with `created:<` its oldest `createdAt` rather than match a partial set.

| Finding | What to do | `status` after |
|---|---|---|
| A PR merged | Read the task's latest result first, as below. When it names no other PR, stage every member `fixed`, note `Fixed by <PR url> (feedback-triage <slug>)` (§ "Stage the closes"); store `pr` and `mergedAt` | `fixed` |
| A PR is open | Store `pr`, nothing else | `in-progress` |
| A PR closed unmerged, and no open one | Read the task's latest result first, as below. When it names no other PR, clear `childTaskId`, flag `followUp: "PR closed unmerged"` | `proposed` |
| No PR, and `workState` is `done`, `errored` or `closed` | Read its latest result first, as below. When it names no PR, clear `childTaskId`, flag `followUp` with that result | `proposed` |
| No PR, any other `workState` (`working`, `waiting_for_input`, `running_commands`, `waiting_for_children`) | Nothing | `in-progress` |

The search sees only the owner's GitHub repository, so a fix made in another
repository or on Forgejo looks like no PR, or like the closed one it replaced.
A fix can also span several PRs, of which the search finds one. Before you
stage a close or clear `childTaskId`, read `moat tasks status "$childTaskId"
--result`. While `workState` is `working`, `running_commands` or
`waiting_for_children`, more PRs may come: leave the cluster `in-progress`.
When the result names other PRs that carry the fix, store every url of the
fix as `prs`, the one the search found included, leave `childTaskId` set, and
follow the `prs` table above instead.

A `proposed` cluster with `followUp` goes back on the next page, so a person
can approve it again or reject it.

## After acting

Write each changed cluster entry to memory, then save its `clusters/<slug>`
record on the page it was decided on (`--task <taskId>` from the decision), so
that page shows the outcome. Save `meta/people` there too, from the
`people` map, so the page shows logins rather than user ids, and `meta/admins`
from `admins`, so the page never counts a non-admin's decision as unsent.

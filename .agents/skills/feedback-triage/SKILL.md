---
name: feedback-triage
description: "Cluster open Moatless feedback by root cause, name the repository that owns each fix, publish the run's approval Artifact and post it to Slack, then act on a Moatless admin's decisions: propose fix-task groups, create one task per confirmed group, and stage the items' closes for an admin once its PR merges. Use for a feedback-triage Loop run, for a message from a triage page (`<source>artifact</source>`), or when asked to group, triage or cluster the feedback inbox (`moat feedback list`)."
---

# Feedback triage

Each run takes the open feedback from the last 28 days, groups it into
clusters that share one root cause, proposes one fix per cluster in the
repository that owns it, and publishes the clusters on a new approval page. A
person reads the page, saves approve, reject or defer on a cluster, and
presses Notify the agent to have the decisions acted on before the next run.
A Moatless admin's approvals are grouped into proposed fix tasks, one
repository each, with its small fixes together; once an admin confirms the
groups, each becomes one task in the owning repository's workspace. When
that task's PR merges, or an admin rejects a cluster, the run closes its
open items with `moat feedback status`.

An undecided cluster competes for a rank on every run until its last report is
28 days old, deliberately: ranking only the newest reports lets a serious one
drop off undecided in a busy week and a trivial one rank in a quiet week.
Older open feedback is left alone, since a cause that still bites shows up
again. A cluster keeps every item it ever held, so a fix that merges closes
the earlier reports too.

```
1. State      → known clusters and earlier runs from loop memory
2. Decide     → act on admin decisions saved on earlier pages
3. Follow up  → close clusters whose fix PR merged
4. Batch      → open items from the last 28 days, split into known and new
5. Label      → one first label per new item
6. Cluster    → join known clusters, then group the rest by root cause
7. Check      → open or merged work in the owning repository
8. Rank       → at most 10 clusters to fix first
9. Publish    → the page, then its records and staged closes
10. Record    → cluster entries, then the run
11. Slack     → a short summary and the page link to the triage channel
```

**A message from a page** (`<source>artifact</source>`) means someone pressed
Notify the agent: a `notify/` record lists the decisions they sent. Run steps
1 to 3 only, then stop: the next scheduled run publishes the next page. Step 2
reads every decision anyway, so a decision saved but not sent is acted on too.

When a page message names a `confirm/` record, someone pressed Confirm on the
proposed fix-task groups: follow `references/acting.md`, *Create the fix
task*, which checks that an admin saved it.

## 1. Read the state

All state is loop-scoped memory. Pass `--scope loop` on every read and write,
or a read also returns same-named entries from the Workspace.

| Key | `--data` holds |
|---|---|
| `triage:runs` | `{runs: [{date, taskId, pageSlug, processed}]}`, newest last |
| `triage:cluster:<slug>` | One cluster, shaped as below |
| `triage:members:<slug>:<n>` | `{ids: [...]}`, part of the cluster's full member set |
| `triage:staged:<slug>:<n>` | `{ids: [...]}`, part of the ids whose close is staged; `scripts/staged.sh` |
| `triage:groups` | Fix-task groups awaiting confirmation; `references/acting.md` |

```bash
moat memory get triage:runs --scope loop --json > runs-get.json \
  && jq '.items[0].data' runs-get.json > runs-read.json || echo '{}' > runs-read.json
moat memory get triage:groups --scope loop --json > groups-get.json || echo '{}' > groups-get.json
moat memory list --prefix triage:cluster: --scope loop --limit 500 --json | jq -r '.items[].key' > known-keys.txt
mkdir -p known && while read -r k; do
  moat memory get "$k" --scope loop --json | jq '.items[0].data' > "known/${k#triage:cluster:}.json"
done < known-keys.txt
```

A `get` for a key that does not exist fails with `404 Memory entry not found`:
on the first run that means no clusters yet, not an error. Read the clusters
one key at a time: `get 'triage:cluster:*'` stops at 50 entries
(`MAX_PREFIX_GET`) with no error, and weeks of runs make more clusters than
that. `list` stops at 500; a listing of exactly 500 keys is truncated, so stop
and report it rather than cluster against a partial set.

Each cluster is its own entry rather than one entry holding them all: a memory
body or `--data` is at most 16 KiB (`MAX_BODY_BYTES`), which all clusters'
samples together overflow.

A cluster entry's data, which is also the page record `clusters/<slug>`:

```json
{"slug": "sandbox-restart-loses-build-state", "title": "…", "label": "tool-bug",
 "owner": "moatless", "ownerReason": "…", "reportedFrom": ["moatless"],
 "summary": "…", "brief": "…", "existing": [{"label": "#953 merged", "url": "…"}],
 "members": ["<feedbackId>", "…"],
 "samples": [{"feedbackId": "…", "comment": "…"}],
 "count": 3, "firstSeen": "<createdAt>", "lastSeen": "<createdAt>",
 "bucket": "fix", "priority": {"harm": 3, "repeats": false, "impact": 4, "ease": 2,
 "rank": 1, "why": "…", "reasons": {"impact": "…", "ease": "…"}},
 "status": "proposed", "pages": ["feedback-triage-2026-10-26"],
 "decision": {"key": "…", "updatedAt": "…", "decision": "approve", "login": "…",
 "note": "", "actedAt": "…"}, "laterDecisions": [], "childTaskId": "…",
 "pr": "…", "prs": ["<PR url>", "…"], "mergedAt": "…",
 "deferUntil": "<YYYY-MM-DD>", "followUp": "…", "recurred": false}
```

`members` holds this window's items. Every item the cluster ever held, which
is what a close closes, lives outside the entry in `triage:members:<slug>:<n>`
chunks: a cluster of 400 UUIDs passes 16 KiB on its own. Read and grow that
set only with `scripts/members.sh`, never from the entry, since older entries
also hold ids in `allMembers` or an `allMembersKey` entry, which it merges in:

```bash
<skill>/scripts/members.sh read "$slug" > ids.json   # JSON array of every id
jq '.members // []' "clusters/$slug.json" | <skill>/scripts/members.sh add "$slug"
```

`prs` lists every PR of a fix that takes more than one, or that a search of the
owner's GitHub repository cannot find, such as one on Forgejo. Step 3 reads
it instead of searching.

`status` is `proposed`, `in-progress`, `fixed`, `closed`, `rejected` or
`deferred`. Steps 2 and 3 set it; step 6 sets it back to `proposed` when a
closed cause comes back.

The run reads the whole inbox and sets status through the `feedback.handle` lever, not through
an admin role: the Loop's `feedback-triage` policy grants it, and so must the
policies of the Loop's owner, its run-as user and its Workspace, since the
lever is a meet. Do not check `moat whoami`: the run-as bot is not an admin
and needs not be. A `403` from `moat feedback list` means the meet left
`feedback.handle` out: stop and report it, naming the four policies to check
with `moat policy explain <name>`, rather than publishing a partial inbox.

## 2. Act on decisions

Follow `references/acting.md`, step 2. `scripts/decisions.sh` reads every
earlier page's decisions and keeps the newest from a Moatless admin per
cluster; a decision from anyone else changes nothing. Approvals that need a
fix are held and proposed as fix-task groups; no task is created until an
admin confirms them.

## 3. Follow up on fix tasks

Follow `references/acting.md`, step 3: find each `in-progress` cluster's PR by
the `prs` list on its entry or the `Feedback-triage: <slug>` line in its body,
and stage the members' close as `fixed` once every PR of the fix has merged.

## 4. Take the batch

```bash
<skill>/scripts/batch.sh 28 > batch.json
moat feedback list --status open --json --limit 1 | jq .total   # openTotal
```

The batch is every open item created in the last 28 days, oldest first. Runs
overlap, so most items already belong to a known cluster. An empty batch
is a normal result: publish a page that says so and record the run.

Then drop every item whose close is already staged. Such an item stays open
until a person runs its command, so without this step 6 would match it to its
own `fixed`, `closed` or `rejected` cluster and reopen that cluster as
recurred. Read the staged ids with `scripts/staged.sh`, not the full member
set: a member that joined after the close was staged, such as a recurrence,
is not staged and must stay in the batch.

```bash
for f in known/*.json; do
  [[ -e "$f" ]] && jq -e '.closes' "$f" >/dev/null || continue
  <skill>/scripts/staged.sh read "$(basename "$f" .json)"
done | jq -s 'add // [] | unique' > staged.json
jq --slurpfile staged staged.json \
  'map(select(.feedbackId as $id | $staged[0] | index($id) | not))' batch.json > batch.tmp \
  && mv batch.tmp batch.json
```

Then split off the items a known cluster already holds. They keep their
cluster, so steps 5 and 6 read only the comments in `new.json`. Look them up in
the full member sets: an entry's own `members` covers only the window of the
run that wrote it, and settles which cluster holds an item found in two sets.

```bash
mkdir -p sets && sed 's/^triage:cluster://' known-keys.txt \
  | xargs -P 8 -I{} sh -c '<skill>/scripts/members.sh read "$1" > "sets/$1.json"' _ {}
{ jq -c '(input_filename | ltrimstr("sets/") | rtrimstr(".json")) as $s | .[] | {key: ., value: $s}' sets/*.json
  jq -c 'select(. != null) | .slug as $s | (.members // [])[] | {key: ., value: $s}' known/*.json
} | jq -s from_entries > slug-of.json
jq --slurpfile s slug-of.json 'map(select($s[0][.feedbackId] == null))' batch.json > new.json
```

## 5. Give each new item a first label

Read every comment in `new.json` and give it one label:

| Label | The comment reports |
|---|---|
| `tool-bug` | A defect in a tool, CLI, script, build, test setup or the sandbox that code or config must fix |
| `instruction-gap` | A skill, `AGENTS.md`, `CLAUDE.md` or doc that is missing, wrong or stale |
| `feature` | Something nobody built yet, asked for as new behaviour |
| `noise` | Nothing to fix: a one-off, a retraction, or the reporter's own mistake |

The label only seeds step 6, so a wrong one costs little.

## 6. Cluster

1. **Match each new item against the known clusters first.**

   An item with the same root cause as a known cluster reuses its slug,
   whatever its label: a slug is stable for the life of the cluster, and a
   later run finds earlier decisions under it. `members`, `count`, `samples`,
   `reportedFrom`, `firstSeen` and `lastSeen` describe this window only, so
   rewrite them from the batch, on every known cluster that holds an item in
   it, rather than adding to the stored ones. Step 10 adds the window's
   members to the full set, which never loses one: a merged fix closes them
   all. A known cluster with no member in the window stays in memory and off
   the page. One that step 9 lists anyway, for a `followUp` or a held approval,
   gets `members: []` and `count: 0`, so old reports earn it no rank.

   The known cluster's `status` decides what a member in the window does,
   newly matched or already held:

   | `status` | A member |
   |---|---|
   | `proposed` | Joins it as usual |
   | `in-progress` | Joins it; the fix is coming, and step 3 closes it with the rest |
   | `deferred`, `deferUntil` not yet reached, and the item's `createdAt` before `decision.updatedAt` | Joins it, and the cluster stays off the page |
   | `deferred`, `deferUntil` reached or the item's `createdAt` after `decision.updatedAt` | Joins it and reopens it: `status: proposed`, `deferUntil` cleared, `decision` kept |
   | `fixed`, the item's `createdAt` before `mergedAt` | Joins the full set only (`members.sh add`), and the cluster stays `fixed` and off the page: add its id to the staged set (`staged.sh read`, append it, `staged.sh set`), and give the entry `closes: {status: "fixed", note: "Fixed by <pr> (feedback-triage <slug>)"}` when it has none, so the restage in `references/acting.md` § "Stage the closes" closes it as `fixed` with the cluster's note. It predates the fix, so it is no recurrence |
   | `fixed` reported after `mergedAt` or with no `mergedAt`, `closed` or `rejected` | Reopens it: `status: proposed`, `recurred: true`, keep `decision`, `pr` and `mergedAt` so the page shows the earlier outcome |

   A reopen also sets `bucket`, `priority.rank`, `childTaskId` and `prs` to
   null: step 8 skips a cluster left in `close`, `scripts/create-fix-task.sh`
   leaves out any cluster whose `childTaskId` is set, so a stale one is never
   fixed again, and step 3 would close it on the earlier fix's merged `prs`.
2. **Group the rest by owner and label, then merge groups that share a root
   cause.**

   Name the owner from the comment, not from `reportedFrom`; see
   `references/owners.md`. A root cause is the one change that would stop every
   member recurring. Two complaints about one skill that need two unrelated
   edits are two clusters.
3. **Write each new cluster.**

   The slug is lower-case kebab naming the cause, such as
   `sandbox-restart-loses-build-state`, not the symptom or the reporter.
   `summary` says what members hit and what it cost them. `brief` is the change
   a fix task would make, naming the file or command when a comment names it.
   Take up to three `samples` that differ from each other, in full.

A singleton is a fine cluster. Do not stretch a cluster to absorb an item that
only resembles it: a person can merge two clusters on the page, but cannot
easily see that one cluster holds two causes.

Put `noise` items in one cluster per owner, `noise-<owner>`, so the page shows
them and a person can reject them in one decision.

## 7. Check for work already done

Before a cluster goes on the page, look in its owning repository for a PR on
the same cause. List each owner's recent PRs once and match the clusters'
cause words against the titles locally. `GITHUB_ORG` is the owner of the
repository this run cloned:

```bash
GITHUB_ORG=$(basename "$(dirname "$GIT_CLONE_URL")")
moat gh pr list -R "$GITHUB_ORG/<owner>" --state all --limit 300 \
  --json number,title,state,createdAt,mergedAt,url > "prs-<owner>.json"
```

Search (`--search "<two or three cause words>" --limit 5`) only for a cluster
the titles do not settle. Every search spends GitHub's search quota, and a run
that searched once per cluster left the token rate-limited, so creating the
fix tasks that followed failed.

Add each match to `existing` with its state in the label. A PR merged after the
cluster's `lastSeen` likely fixed it: say so in `brief` (*likely fixed by #953;
close the members as fixed*) rather than proposing the same fix again. Then
check the code on `main` to confirm, since a title can claim more than the PR
did.

## 8. Rank what to fix first

Every run ranks every undecided cluster with a member in the window, not only
the ones that got a new item. Each lands in one `bucket`:

| Bucket | Holds |
|---|---|
| `close` | A merged PR already fixed it, or it is `noise`. The `pr` a `recurred` cluster keeps did not fix it. The decision it needs is close or reject, not a fix |
| `fix` | At most ten, all with an `impact` of 2 or more. Fewer is fine |
| `small` | `impact` 1 and `ease` 3. The page lists these per owner, with one button that approves them all |
| `later` | Everything else, still open for a decision |

You set `close`; `scripts/rank.sh` sets the other three from what you score:

- `harm`, 1 to 3, how bad one occurrence is: 3 when it destroys work, ships a
  broken or unverified change, or blocks a Loop; 2 when it costs a recurring
  class of tasks real time; 1 for one-off friction.
- `repeats`, true when even a single report shows the harm will happen again,
  such as a Loop that fails on every run or an incident in prod.
- `ease`, 1 to 3: 3 for a doc, skill or one-line config edit; 2 for a
  contained change in one repository; 1 for infrastructure, several
  repositories, or a design question.

A known cluster keeps its scores until a new report or a merged change alters
the harm or the fix. An entry without `harm` predates it: score it once.

```bash
jq -s . clusters/*.json | <skill>/scripts/rank.sh > ranked.json
jq -c '.[]' ranked.json | while read -r c; do jq . <<<"$c" > "clusters/$(jq -r .slug <<<"$c").json"; done
```

The script computes `impact` as `harm` plus 1 for 2 to 4 members or `repeats`,
or plus 2 for 5 or more members or 3 or more reporting repositories. It ranks
by `impact`; `ease`, then the member count, then the newest `lastSeen` only
break ties, deliberately: added together, a trivial edit outranks a serious
problem that is hard to fix.

Then confirm that the cause of each `fix` cluster is still on `main`: read the
file or run the command its brief names. Move one whose cause is gone to
`close`, and run the script again until every ranked cluster is confirmed.

Write `why` on each ranked cluster as one sentence a person can check, naming
the cost and the fix, such as *Six Codex bump runs unverified; rotate one
credential*. It is for the final reply only: the page already shows the cost
in `summary` and `reasons`, and the fix in `brief`.

Give every scored cluster `reasons`: one sentence per axis naming the evidence
behind it, the harm and the count for `impact`, and the file or system
the fix touches for `ease`. The page shows them under the meter. Write
`brief` for a `fix` cluster as the change itself, naming the file or command:
the page shows it on the card as the suggested change.

The script ranks only `proposed` clusters that are not held. An `in-progress`
cluster keeps its bucket and shows its task on the page instead of a rank; a held one
keeps its bucket and shows that it waits for its group.

The ranking is a proposal. A person can approve any cluster, ranked or not.

## 9. Publish the page

One page per run, under the slug `feedback-triage-<YYYY-MM-DD>` in UTC. It
lists the clusters with a member in the 28-day window, except `deferred` ones
step 6 did not reopen, plus every `proposed` cluster with a
`followUp` or a held approval. Save `meta/groups` from `triage:groups` too,
so the page shows the groups waiting for confirmation.

```bash
cp <skill>/scripts/page.html page.html
moat artifact publish page.html --title "Feedback triage $(date -u +%F)" \
  --slug "feedback-triage-$(date -u +%F)" --data --rules <skill>/scripts/rules.json --private
```

Then write the records, `meta/run`, `meta/people` and `meta/admins` first:

```bash
moat artifact data save "$slug" meta/run "$(jq -c . meta.json)"
moat artifact data save "$slug" meta/people "$(jq -c .people decisions.json)"
moat artifact data save "$slug" meta/admins "$(jq -c .admins decisions.json)"
moat artifact data save "$slug" meta/groups "$(jq -c '.items[0].data // {}' groups-get.json)"
<skill>/scripts/trend.sh 28 > trend.json
moat artifact data save "$slug" meta/trend "$(jq -c . trend.json)"
for f in clusters/*.json; do moat artifact data save "$slug" "clusters/$(basename "$f" .json)" "$(jq -c . "$f")"; done
```

Then restage the open closes on this page, as `references/acting.md` §
"Stage the closes" says.

`meta/run` holds `{runDate, windowDays, processed, newItems, windowFrom,
windowTo, clusters, openTotal, oldestOpen, closedThisWeek, medianDaysToClose,
medianDaysApprovalToMerge, recurred}`:

- `processed` counts `batch.json`, and `newItems` counts `new.json`.
- `closedThisWeek` and `medianDaysToClose` come from
  `moat feedback list --status fixed` and `--status not_relevant` with
  `--since` seven days back, using `statusUpdatedAt − createdAt`.
- `medianDaysApprovalToMerge` comes from the cluster entries that reached
  `fixed` through a PR and hold a `mergedAt`, using `decision.actedAt` and
  that `mergedAt`.
- `recurred` counts the clusters this run reopened with `recurred: true`: a
  fix that merged but did not hold.

`meta/trend` holds the feedback reported per UTC day over 28 days, every
status, which the page draws at its top as bars stacked by still open and closed.

`meta/people` maps user ids to logins, so the page names who decided, and
`meta/admins` lists the admins' ids, so it counts only their decisions as
unsent. The page renders from the records, so a record you correct shows up
without republishing.

- **Publish with `--private`.**

  Feedback carries file paths, task titles and the internals of other
  repositories, and the API filters it by access. A public page would show
  every signed-in user what only its reporters and admins can read.
- **Publish with `--rules`, every time.**

  `scripts/rules.json` lets readers append to `decisions/<slug>/` and change
  only the records they created, and keeps them off `clusters/` and `meta/`.
  A publish without `--rules` drops the rules, and any reader can then
  overwrite a cluster. A `400` naming `unexpected form field "rules"` means
  the backend predates record rules: stop and report that, rather than
  publishing without them. Only `notify/` notifies: a saved decision waits
  until a reader presses Notify the agent (the message entry above) or the
  next scheduled run, so a reader can save several and send them at once.
- **Read who decided from a decision's `submittedBy`.**

  The page appends each reader's first decision under a server-made id and
  updates that record afterwards, so a reader cannot claim the key another
  reader would save under. Two open tabs can still give one reader two
  records for a cluster: `decisions.sh` takes the newest by `updatedAt`.

## 10. Record the run

Write the clusters before the run, so a run listed in `triage:runs` always has
its clusters stored, and each cluster's members before its entry, which then
drops any `allMembers` and `allMembersKey`:

```bash
jq '.members // []' "clusters/$c.json" | <skill>/scripts/members.sh add "$c"
moat memory put "triage:cluster:$c" --scope loop --summary "<count> · <owner> · <title>" \
  --data "$(jq -c 'del(.allMembers, .allMembersKey)' clusters/$c.json)"
jq --arg t "$TASK_ID" --arg slug "$slug" --argjson n "$(jq length batch.json)" \
  '.runs = ((.runs // []) + [{date: (now | strftime("%Y-%m-%d")), taskId: $t, pageSlug: $slug, processed: $n}])[-60:]' \
  runs-read.json > runs.json
moat memory put triage:runs --scope loop --no-expiry --summary "Feedback triage runs and their pages" --data "$(jq -c . runs.json)"
```

Write cluster entries and member chunks without `--no-expiry`. Each write
restarts the 28-day expiry, and `members.sh add` rewrites every chunk, so a
cluster lasts while its cause keeps being reported and expires after four
quiet weeks; with `--no-expiry` they pile up until `list` hits 500 and step 1
stops every run. A cause that returns after that gets a new slug.
Write a `deferred` cluster with a member in the window too, though it is off the
page, or its member set expires and the next run's split reads its items as
new. Write an `in-progress`
cluster every run even when no item joined it, so it cannot expire while its
fix task works.

`triage:runs` keeps the newest 60 runs, which stays well under 16 KiB. A page
lives on the task that published it, so reading its decisions later takes
`moat artifact data list <pageSlug> --task <taskId>`.

## 11. Post to Slack

After a full run, post a short summary and the page link to the triage
channel the deployment names in `FEEDBACK_TRIAGE_SLACK_CHANNEL`. When it is
unset, skip the post and say so in the run's result:

```bash
channel=$FEEDBACK_TRIAGE_SLACK_CHANNEL
url=$(moat artifact list --json | jq -r --arg s "$slug" '.items[] | select(.slug == $s) | .latestUrl')
moat send --to "channel:$channel" --via slack --text "$(cat slack.txt)"
```

`latestUrl` opens the newest version, so the link survives a republish. Keep
the text to five lines a person reads in Slack without opening the page:

```
Feedback triage: 21 new items; 190 open from the last 28 days in 78 clusters, 9 to fix first.
Top 3: <title> (<owner>), <title> (<owner>), <title> (<owner>).
Since the last run: 2 fix tasks created, 1 PR merged, 5 items to close on the page.
Awaiting confirmation: 3 fix-task groups for 5 approved clusters.
Approve or reject on the page, then press Notify the agent: <url>
```

Leave out a line with nothing to say, such as the third on a run with no
decisions. A run started by a page message posts nothing: the person who
pressed Notify the agent is on the page already. A failed send changes no
state; report it in the reply and go on.

End with one reply: what steps 2 and 3 did (tasks created, items staged to close,
decisions ignored and why, fix-task groups awaiting confirmation), the page
link, how many items, new items and clusters, the
ranked clusters with their owners and `why`, and how many clusters to close.

## Done when

- The page is published with `--data --rules … --private`, and every
  cluster on it has a record.
- Each cluster names an owner, and an owner that differs from every
  `reportedFrom` carries an `ownerReason`.
- `rank.sh` set every cluster's `bucket`, and each `fix` cluster has a `why` and
  a cause confirmed on `main`.
- Every cluster on the page, then the run, is in loop memory.
- A full run posted its summary and page link to the triage channel.
- Each admin decision since the last run was acted on once: an approval
  needing a fix is held in a proposed group, a task is created only for a
  group an admin confirmed, at most one per cluster, and every open member
  of a closed cluster was closed with `moat feedback status`, with a note
  that names the cluster and its evidence, or staged in a `closes/<slug>`
  record on the newest page when that was refused.

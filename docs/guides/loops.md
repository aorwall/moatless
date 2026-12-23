# Loops and routing

This guide takes you from "when Y happens, an agent should do X" to an active loop. It also explains how events reach tasks, so you can work out why a loop did or didn't fire.

## What a Loop is

A Loop is a standing definition of recurring agent work. It has three parts:

- a prompt, which tells the agent what to do;
- a firing condition: a Schedule or a Subscription to an adapter's events;
- a run-as identity, the bot user who creates and owns every task the loop opens.

Each firing starts or feeds a task. One-off tasks you create by hand are not part of a loop. The `on` key picks the kind of loop. These kinds are in use today:

| `on` | Fires when | Real example |
| --- | --- | --- |
| `schedule` | A cron time arrives | `e2e-nightly` in the moatless repo runs the API E2E suite at 03:00 UTC |
| `slack` | A message arrives in one of its channels | `alerts-moatless-monitor` in the moatless repo watches the deployment's alert channel |
| `linear` | An issue enters a state, gets a label, or the Moatless agent is mentioned, assigned or delegated to | A loop that starts one task per ticket in a team |
| `pull_request` | A pull request opens or changes | `code-review` in the moatless repo reviews each PR |

```mermaid
flowchart LR
  Git[".moatless/loops/dir/LOOP.md"] -->|sync| Inactive["Loop, inactive"]
  Inactive -->|"Helm loops list: run-as user"| Active["Loop, active"]
  Event["Schedule or adapter event"] --> Active
  Active --> Route{"Routing mode"}
  Route -->|by_subject| Task1["One task per PR, ticket or thread"]
  Route -->|ongoing| Task2["One long-lived task"]
  Task1 --> Bind["Binding"]
  Task2 --> Bind
  Bind -->|follow-up events| Task1
```

## Declaring a loop in git

A repository declares its loops at `.moatless/loops/<dir>/LOOP.md`. The frontmatter is the configuration. The body is the prompt, which the agent receives as its appended system prompt. This is the same layout as a `SKILL.md`.

This is the nightly E2E loop from the moatless repo:

```markdown
---
on: schedule
name: Nightly E2E
workspace: moatless-global
tags:
  - e2e-nightly
closeAfterSettledDays: 1
schedule:
  cron: "0 0 3 * * * *"
  timezone: UTC
  message: "Run the API E2E suite against this cluster and report the result."
---
```

The keys you will use most:

| Key | Meaning |
| --- | --- |
| `on` | Required. `schedule`, `slack`, `linear` or `pull_request` (`github_pr` is still accepted) |
| `name` | Required. What the loop is called in the UI and CLI. It can be reworded freely |
| `schedule` | For `on: schedule`: `cron`, `timezone` (default `UTC`) and the kickoff `message` |
| `workspace` | The [Workspace](workspaces-and-sandboxes.md) tasks run in, by display name. It must be one this repository is placed in. Omit it to use the repository's own Workspace |
| `agentProfile` | The agent profile, default `claude-code` |
| `skills` | Skill names, from `.claude/skills/` or `.agents/skills/`, that every fresh agent session activates |
| `adapterConfig` | Adapter-specific settings. See Triggers below |
| `model` | The model tasks run on. Omit it for the profile's default |
| `memory.preload` | Memory keys, or `prefix*` patterns, summarised in each task's prompt. They read the Loop's scope; `@workspace:<pattern>` or `@repository:<pattern>` reads that shared scope |
| `policy` | The Access policy every task it opens meets: a name under Helm's `accessPolicies.policies`. It only narrows the run-as user's policy, and nothing enforces it yet. A name Helm does not define, or a policy whose `profiles` mixes Sealed and Trusted profiles, is stored with a sync warning, and every task the loop opens is refused. Without one, its tasks meet Helm's `accessPolicies.loopDefault` when that is set, which may mix: each task keeps only its profiles in its Workspace's isolation family |
| `room` | Gives each task its own Task Room, such as a private [Slack code channel](https://slack.com/features/code-channels) |
| `routingMode` | `by_subject` (the default) or `ongoing`. See Routing |
| `allowDirectSend` | For a subscription loop, whether a message sent straight to a task it spawned reaches the agent. Default `false` |

Lifecycle and cost keys are in the last section. See [harnesses](harnesses.md) for what an agent profile selects.

### Sync

The backend checks each repository's default-branch head about every 2 minutes. When the head has moved, it syncs the repository's workspaces and then its loops. A merged `LOOP.md` shows up in `moat loops list` within a few minutes. To sync at once, an admin runs:

```bash
moat repos sync-config <repo-id>
moat loops list
```

The directory name is the key, so renaming a directory gives you a new loop. A `LOOP.md` without a `name` is skipped, and a loop already synced from that directory keeps running unchanged. A loop that can't resolve its workspace or connection is skipped too. `sync-config` returns the reason, and a failed fetch changes nothing. A loop skipped for a reason fixed outside git, such as a new connection, lands at the next push, or when you run `sync-config`.

## Activation and run-as

A `LOOP.md` cannot make a loop run. Synced loops arrive inactive, with no run-as user. The deployment's Helm `loops` list names each loop that runs and the user its tasks run as:

```yaml
loops:
  - repo: https://github.com/acme/ops   # a global repository
    loop: review                        # the .moatless/loops/<dir> name
    runAs: soap-reviewer[bot]           # a bot user's login
```

Only bots run loops. `runAs` must name a bot user, a GitHub App identity declared as `bot: {appKey}` in `auth.users`, because a person named there would lend their own access to work nobody is watching. Give the bot the `role` the loop's work needs. An entry naming a person, or a user that does not exist, is refused and the loop stays inactive.

Git cannot grant itself an identity, because commit access is not approval to run agents as a given user. The `active` and `runAsUserId` keys in frontmatter are ignored, and `sync-config` warns when it sees them. That is why `feedback-triage` and `alerts-moatless-monitor` in the moatless repo carry a comment naming the `loops` entry instead of the values.

The backend reads the list at startup and keeps it in memory; nothing about activation is stored. A loop runs when its repository and directory match an entry, so a newly merged `LOOP.md` runs as soon as it syncs, and every loop the list does not name is inactive with no run-as user. An entry whose repository or user is not found is logged and skipped, and one whose `LOOP.md` has not synced yet is logged. An unset or empty `loops` means no loop runs.

No API or CLI command writes a loop. To change one, edit its `LOOP.md` and the `loops` list. `moat loops run --id <id>` still fires a loop once, for an admin.

## Triggers

### Schedules

`cron` has seven fields: second, minute, hour, day of month, month, day of week and year. The runner evaluates it in UTC, so `timezone` records intent and does not shift the fire time. Stagger loops that depend on each other. The `feedback-triage` loop runs at 07:00 UTC on weekdays, an hour after the Agent CLI Upgrade loop it follows.

### Slack

A Slack loop listens to the channels its `sourceMatcher` names, and it is required. Give one channel id, or a list such as `[C0123456789, C0987654321]` to run one loop, and with `routingMode: ongoing` one task, across several channels. Replies go back to the channel each message came from. A list may not be empty, repeat a channel, or hold `*`; such a loop is skipped with a reason. Only `on: slack` accepts a list. `teamId` is the Slack workspace id. Omit it when only one Slack connection exists. The alert monitor loop sets `allow_bot_messages: true` and `trigger: all_messages` in `adapterConfig`, so it sees every bot post and decides whether to act. See [Moatless fixing itself](../use-cases/moatless-fixing-itself.md) for the full use case.

### Linear

Moatless installs in Linear as an [agent](https://linear.app/agents). People can mention it, assign an issue to it or delegate an issue to it, as they would a teammate. Each of these opens a Linear agent session on the issue, and the session links to the Moatless task. The agent posts its progress there, and a reply in the session reaches the same task.

A Linear loop watches one team. `sourceMatcher` is the team id, and `teamId` is the Linear organization id, which you can omit when only one connection exists. A loop with nothing else set fires when an issue enters one of its `trigger_states`, matched by state name. These keys narrow it:

| Key | Effect |
| --- | --- |
| `project_ids` | Only issues in these projects fire |
| `require_labels` | The issue must carry these labels |
| `exclude_labels` | An issue with one of these labels fires nothing, mentions included |
| `trigger_states` | State names whose entry spawns a task |
| `trigger_labels` | Also fires when an issue is created with, or gains, one of these labels |

Keep one trap in mind. A loop that should react to an `@mention` or an assignment must set `create_on_status_entry: false`. A bare mention moves no state, so with status entry on, nothing fires and Linear leaves the agent session hanging. When another loop already owns some tickets, give the mention loop `exclude_labels` for them, so a mention on such a ticket never starts a second task.

A task bound to an issue closes when the issue reaches a terminal state, unless the loop sets [`closeTaskOnClose: false`](#lifecycle-and-cost). `terminal_states` defaults to `completed` and `canceled`. When several loops watch one team, only the oldest loop's tasks close this way, by that loop's settings. The others stay open until they settle and age out.

### Pull requests

A `pull_request` loop needs a connection for the repository's provider: on GitHub one for the org, on Forgejo the instance connection for the host (see [the Forgejo runbook](../runbooks/forgejo-pull-request-events.md)). `sourceMatcher` defaults to the repository's own `owner/repo`. These keys filter what the loop's tasks hear:

| Key | Effect |
| --- | --- |
| `eventFilter` (top-level key, not in `adapterConfig`) | Only these events reach the loop's tasks. Empty means all |
| `ignored_events` | These events never reach them. It wins over `eventFilter` |
| `ignored_senders` | A login drops everything from that sender. `{login, events}` drops only those events |
| `ignored_title_patterns` | A PR whose title matches one of these regexes never opens a task |

No sender is ignored by default. `ignored_events` also accepts `review_verdict`, an approval or change request with no body. The `code-review` loop ignores `check_run`, `check_suite` and `review_verdict`, silences `github-actions[bot]` comments and reviews while its pushes still count, and skips dependency-bump titles.

The filters apply only to the tasks that loop opened. A task bound some other way, such as one that ran `moat gh pr create`, still gets its CI failures and conflicts.

On Forgejo, `create_on: check_run` opens the task when a Forgejo Actions run of a workflow in `check_run.names` finishes with a conclusion in `check_run.conclusions`. A name is the workflow's file name, such as `ci.yml`, and `app_ids` is not read. Org wildcards and `workspace: auto` stay GitHub-only. A bound task hears a failed run as `check_run`, a passing one as `check_suite` under `notify_on_success`, and a run on the base branch after its merge as `post_merge`, a passing one again only under `notify_on_success`. Each workflow sends its own `post_merge` message, rather than GitHub's one summary of every workflow. A cancelled run is heard by nobody.

When the loop opens a task on a GitHub PR, its run-as user reacts to the PR with 👀. When no task can be opened, it comments on the PR instead. A failed preflight or a missing workspace gives the reason. A delivery that runs out of retries names its delivery id.

## Routing

`routingMode` decides how events map to tasks:

| Mode | Behaviour | Example |
| --- | --- | --- |
| `by_subject` | A fresh task per external subject: a PR, a ticket or a thread | `code-review` |
| `ongoing` | One long-lived task that the loop keeps feeding | `alerts-moatless-monitor` |

A task opened by an event is created and owned by the loop's run-as user. The person whose event opened it is the requester, recorded as the task's reporter. The requester can read and message the task, but doesn't own it.

For Linear mentions, assignments and delegations, the narrowest loop on the team wins. Each constraint a loop satisfies is one point: `project_ids`, and each entry of `require_labels`. The most points wins and the oldest loop takes a tie. An unscoped loop catches the rest. A loop whose `exclude_labels` match is passed over. So a mention loop that requires a label takes the tickets carrying it, and the team's unscoped loop takes the others, with no second task.

A Binding ties a task to a subject, such as a PR or a ticket. Later events on that subject go to the same task, not to a new one. Moatless records each event a task makes through an adapter, such as a comment, a push or a state change. When the resulting inbound event arrives, it is not delivered back to the task that made it. A task never hears its own echo.

## A result as data

`outputSchema` asks every turn the loop starts for a value that fits a [JSON Schema](https://json-schema.org), so a program can read the result:

```yaml
outputSchema:
  type: object
  properties:
    verdict: { enum: [pass, fail] }
    findings: { type: array, items: { type: string } }
  required: [verdict, findings]
  additionalProperties: false
```

The agent is shown the schema and submits the value with `moat tasks submit-output`. Moatless checks it, whichever agent runs the loop. A value that does not fit is refused with the places that are wrong, and the agent can correct it and submit again. Read the stored value with `moat tasks status <task-id> --result --json`, under `output`:

| `output.status` | Meaning |
| --- | --- |
| `pending` | The turn waits or runs |
| `submitted` | `output.value` fits the schema |
| `missing` | The turn ended without a value. `output.refusal` says why the last submission was refused, if there was one |

A turn that ends without its value counts as a failure in the [failure alert](#failure-alerts). A later turn in the same session, such as one a finished background command starts, can still submit it.

A schema may be 32,000 characters and a value 64,000. A schema cannot refer to a file or a URL, its patterns cannot use look-around, and a schedule whose `message` is a slash command cannot have one. Sync skips a loop whose schema is refused and gives the reason.

An event that asks for a result opens its own turn, so it waits for a running turn to end instead of steering into it.

## Lifecycle and cost

A task settles when it has been idle, and closes some days after that. These keys set the pace:

| Key | Meaning |
| --- | --- |
| `settleAfterHours` | Idle hours before a task settles. The loop default is 1 |
| `closeAfterSettledDays` | Days from settling to auto-close. Omit it for the platform default. `inactiveTtlDays` is the old name |
| `closeTaskOnClose` | Whether a task the loop opened closes when its GitHub PR closes or merges, or its Linear issue reaches a terminal state. Default `true` |
| `stopWhenDone` | Stop the sandbox as soon as the agent run finishes, instead of holding the pod for the idle time |
| `agentProperties.promptCacheTtl` | `5m` or `1h`. The hour pays off when a task idles between 5 and 60 minutes between turns |
| `messageBufferSeconds` | How long a burst of events is held so it arrives as one turn. The default is 60 for `pull_request` and off elsewhere. `0` turns it off |

The `feedback-triage` loop sets `closeAfterSettledDays: 7` because its approval page lives on the task. The `code-review` loop sets 1.

Set `closeTaskOnClose: false` on a loop that has work to do after a merge, such as checking a rollout. By default the merge closes the task and removes its sandbox, so the agent never runs again. With `false`, the merge arrives as a `pr_merged` message and wakes the task, unless `eventFilter`, `ignored_events` or an `ignored_senders` entry for whoever merged drops it. A PR closed without a merge sends no message. The task then stays open until `settleAfterHours` and `closeAfterSettledDays` close it. On Forgejo the key has no effect: a loop's task stays open, and no message announces the merge.

Each event delivered to a `by_subject` task resumes its whole agent session, and the whole session is billed again. On a long PR this adds up fast. Cut the cost by dropping events the agent never acts on. The `code-review` loop ignores CI results and body-less verdicts for this reason. Buffering helps too, because a burst of review comments becomes one turn.

For how a task starts child tasks, see [orchestration](orchestration.md).

## Failure alerts

The chart's `LoopTaskFailing` alert fires when a Loop task's agent has failed three turns in a row. A failure is a turn that ends in error, a turn that ends without the result its `outputSchema` asks for, or a reaper re-wake of a task whose message no turn picked up or whose turn a sandbox stop cut off. The last kind covers an agent that cannot start at all. The alert names the loop and the task, and its description gives the last error and the messages no completed turn took. It resolves when the task next completes a turn with no result outstanding, or is closed. A missing result stays outstanding through later turns that were not asked for one, until the task submits it, is asked again or starts a fresh session.

The backend exports each failing task as `moatless_loop_task_failures`, `moatless_loop_task_unhandled_messages` and `moatless_loop_task_last_error_info`, labelled `loop` and `task_id`. The alert ships with the chart's other alerts:

```yaml
monitoring:
  prometheus:
    enabled: true
    alerting:
      enabled: true
      loopTaskFailing:
        failures: 3
        labels:
          channel: agentops  # for an Alertmanager route to match
```

Alertmanager decides where the alert is posted. Route it on the labels above to the channel that should hear it. Give that route a `repeat_interval` longer than a failure streak lasts; otherwise the firing alert is posted again at each interval. With that, a run of failures yields one post when it fires and one when it resolves.

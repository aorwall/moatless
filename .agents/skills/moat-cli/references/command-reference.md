# Verified command workflows

The [command parsers](../../../../crates/cli/src/commands) own flags and defaults.
Use `moat <group> <command> --help` rather than copying an exhaustive catalogue.

## Response shapes

```bash
moat repos list --json | jq '.[] | {id, name}'
moat tasks list --json | jq '.items[] | {taskId, name, status}'
moat tasks get <task-id> --json | jq '{taskId, sandboxId, workspaceId}'
```

## Task lifecycle

Create with `--agent-profile` plus `--repo`, `--workspace`, or `--same-sandbox`.
`--same-sandbox` can take a task ID or use the ambient task; `--checkout-mode
shared|isolated` only applies with it. `--parent` sets a parent explicitly.
`--model` and `--effort` pick the child's model and its first turn's reasoning
effort (`low`/`medium`/`high`/`xhigh`/`max` for Claude; `--effort` needs
`--message`). Effort is per message: `moat send --task <id> --effort <level>`
sets it for the turn that message starts, and a send without it runs on the
agent's default.
The backend sends a `created_by` parent a notice, and wakes it, each time a
child's turn completes or errors. A notice waits for the parent's active turn to
end, and the notices that land during one turn open the next together. The
notice carries no result, so a child still sends its result with `moat send
--task <parent>`, and a parent needs no reply to a notice. `moat send --task <id>
--queue` waits the same way; without `--queue` a message steers into the active
turn.

`moat tasks status <task-id> --result` reports where the work stands — working,
waiting for input, running commands, waiting for children, done — and the latest
result. `moat tasks cancel <task-id>` stops the task's and its descendants'
agents and discards the messages still waiting for them; the tasks stay open,
unlike `close`.

`moat tasks fork <task-id>` supports `--at-turn`, `--message`, and `--same-sandbox`.
Read its help before combining these. Stop/start controls the sandbox, except
that stopping a Member whose sandbox other active Members share stops only its
agent; close controls task lifecycle. Never stop the sandbox that is running the verification
session. A shared sandbox can affect other task members.

`moat rooms open --in channel:<id> [--invite requester] [--private]` gives the
current task its Task Room, a Slack code channel bound to it, as a Loop's `room`
key does. It opens in the background; a task has one room, so a second request
does nothing. Without `--in` it opens from the Slack thread that started the
task, and is refused when there is none.

Another task joins a room by starting a thread in it:
`moat send --via slack --to channel:<room> --text "…"`. Replies in that thread
go to the task that started it, not to the room's task. A thread has one task,
so a send binding a task into a thread another task holds is refused with
`409`.

## Configuration ownership

Repository commands configure git connection fields: name, URL, branch, provider,
kind, description, and scope as supported by each command. A Workspace owns
image, setup commands, scripts, environment, resources, language servers, and
sandbox identity, and is edited only in git: `moat workspaces` lists, shows and
deletes legacy manual rows, and edits nothing.

Every repository has a `default` Workspace. To change it, or to add another,
edit `.moatless/workspaces.json` in the owning repository: an entry with
`"key": "default"` overrides the default and needs neither `name` nor `repos`.
An entry with no `repos` places the owning repository alone; add
`"placeRepository": false` to place none, so its Tasks start with nothing
cloned.
An entry also takes `icon`, `defaultModel`, `defaultEffort`, `linearTeam` (the
Linear team key, such as `SP`, whose issues T3 lists for the Workspace), and
`"skills": {"enable": [...], "disable": [...]}` naming `<plugin>` or
`<plugin>:<skill>`, which replaces the Workspace's activation records on every
sync (deleting the key keeps the last ones, so commit `{}` to clear).
The sandbox `profile` comes only from the deployment's
`workspaceSync.identityGrants` entry for that repository and key; the file
cannot declare it. `nodeSelector` comes from the grant too, and a declared
value the grant does not name is dropped with a sync warning. The sync runs
when a GitHub default branch moves; `moat repos sync-config` runs it at once.

Secrets use the singular `moat secret` group. Automation uses `moat loops`.

A network secret is bound to hosts, and optionally to methods (`--method`)
and path prefixes (`--path`): the sandbox holds a placeholder, and an egress
zone's gateway puts the value in place of it in a request header to a bound
host, method and path. A placeholder sent anywhere else, on `TRACE` or
`OPTIONS`, or on a `/proxy/{service}` route is refused with 403
`network_secret_misuse`; a path-bound secret refuses a path with `..`, `\` or
an encoded separator with 400 `secret_ambiguous_path`.

```bash
moat secret set LINEAR_API_KEY --value - --host api.linear.app   # a person only
moat secret set LINEAR_API_KEY --value - --host api.linear.app --method POST --path /graphql
moat secret request LINEAR_API_KEY -r "<why>" --host api.linear.app
moat secret placeholder LINEAR_API_KEY   # this sandbox's placeholder
```

A sandbox token cannot set `--host`, change a secret that has hosts, or write a
global secret. The backend refuses a GitHub token or Anthropic key under any
key but its own (`GITHUB_TOKEN`, `ANTHROPIC_API_KEY`), and a `--host` on GitHub
or a model API. Send a placeholder only in a header, never in the URL or the
body. As the password of HTTP Basic auth it works too, for example
`curl -u "$CLIENT_ID:$PLACEHOLDER"`. Run `moat secret placeholder` for a key
saved during the current turn.

A Forgejo instance's bot user writes for Tasks, crediting their driver, and
reads its pull request events. An admin sets its token, then names it with a
webhook (`install-hook`) or without one (`set-bot`); see
`docs/runbooks/forgejo-pull-request-events.md`:

```bash
printf '%s' "$TOKEN" | moat user set-token '<bot>' --provider forgejo --host <host>
moat user install-hook '<bot>' --provider forgejo --host <host> --org <org>
moat user set-bot '<bot>' --provider forgejo --host <host>
```

## Diagnostics

```bash
moat tasks diagnose <task-id>
moat tasks status <task-id>
moat events list <task-id> --errors
moat messages list <task-id> --full
moat tasks logs <task-id> --no-follow --tail 500
moat tasks scripts list <task-id>
moat tasks resources <task-id>
```

`moat tasks resources` prints the sandbox's size, its Workspace default and its
resize ceiling. `moat tasks resize <task-id> [--cpu N] [--memory SIZE]
[--storage SIZE] [--docker] [--yes]` changes the size within that ceiling; see
"Resizing your sandbox" in `SKILL.md`.

`moat tasks logs` streams the sandbox container's own logs; Docker mode returns
"not available". Use `--previous` for a prior crashed container instance when
supported by the runtime. Without `--no-follow`, logs keep streaming. A Script's
output is not in `moat tasks logs`: `moat tasks scripts run <name>` starts it or
attaches to it and returns a terminal id, and its output is read in that
terminal in the T3 UI.

`moat tasks workspace-repo <task-id>` prints a block of `export` lines that point
the `restic` CLI at the task's own stored workspace. Platform admins only, and
only where the deployment writes the `restic` format. Read-only inspection:
writing to that repository races the sandbox.

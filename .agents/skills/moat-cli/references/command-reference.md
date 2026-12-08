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
shared|isolated` only applies with it. `--parent` sets a parent explicitly;
inside a sandbox it must name a task on that sandbox, or the create gets `403`.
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
sandbox identity, and is declared only in the deployment's Helm values:
`moat workspaces` lists, shows and pins credentials, and edits nothing. Its
delete returns 409.

Every repository has a default Workspace, `ws_repo_<repository id>`, built from
`workspaceDefaults`. To change one, or to add another, edit `workspaces` in the
values: an entry with `replacesDefault: true` takes over its first repo's
default. An entry with no `repos` places no repository; add
`placeRepository: false` to say so, so its Tasks start with nothing cloned.
An entry also takes `icon`, `defaultModel`, `defaultEffort`, `linearTeam` (the
Linear team key, such as `SP`, whose issues T3 lists for the Workspace),
`profile`, `nodeSelector`, `githubPolicy`, `services` and `egressHosts`. A
change applies after a redeploy. A repository's `.moatless/workspaces.json` is
not read. `moat repos sync-config` syncs Loops only.

Secrets use the singular `moat secret` group. Automation uses `moat loops`.

A task secret is a value a person saves for one task; it never enters the
sandbox's environment. `request` saves to the task by default and `--lifetime`
picks when it is deleted: `once`, `turn` (default, when the turn that first
uses it ends) or `task`; every task secret also goes when the task settles or
closes. `run` passes it to one command and masks it as `***` in its output
(an encoded or partial copy is not caught). In a sandbox, `list` with no
`--scope` shows the task's secrets.

```bash
moat secret request GITHUB_PAT -r "<why>" --lifetime once
moat secret run GITHUB_PAT -- ./publish.sh
moat secret list
```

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
moat secret request LINEAR_API_KEY -r "<why>"   # a task secret: use it with `moat secret run`; a credential the gateway injects is a Helm route secret a person adds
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
reads its pull request events. Helm's `connections` declares the bot, its
token and the organizations whose hooks the backend installs at startup; see
`docs/runbooks/forgejo-pull-request-events.md`.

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

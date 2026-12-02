---
name: moat-cli
description: "Use the moat CLI for authentication, tasks, repositories, workspaces, loops, messages, and sandbox status. Use when creating or operating tasks or checking current command syntax."
---

# Moat CLI

Run `moat --help` and the relevant subcommand's `--help` before composing an
unfamiliar command. The current parser is in [main.rs](../../../crates/cli/src/main.rs)
and [commands](../../../crates/cli/src/commands). If the installed binary differs,
build `cargo build -p moatless-cli --bin moat` and use `target/debug/moat`.

Authenticate with `moat login`; use `moat status` to verify the active host and
identity. `MOATLESS_API_URL` selects the API host, and `MOATLESS_API_KEY` supplies
an API key. Do not print credentials when inspecting configuration.

```bash
moat repos list --json
moat workspaces list --json
moat tasks create --workspace <workspace-id> --agent-profile claude-code \
  --headless false --name "Sandbox smoke"
moat tasks get <task-id> --json
moat tasks status <task-id> --json
moat tasks logs <task-id> --no-follow --tail 500
moat messages list <task-id> --full
```

Task creation provisions the sandbox. Supplying `--message` also delivers the
initial message; without it there is no initial agent turn. Task `status` is
`open`, `closed`, or `error`; agent completion does not close the task. Use
agent state and messages to determine whether a turn completed.

Tasks may share a sandbox. Read `sandboxId` and `workspaceId` from task details
before operating infrastructure or changing configuration. Select `--workspace`
when a task needs a configured workspace; `--repo` may select its bare workspace.
`--agent-profile` is required, and `--headless` defaults to true.

## Running a command that outlives one tool call

`moat cmd run` hands a long command to the sandbox, which owns the process and
stays awake until it finishes. `moat cmd list|status|logs|kill` operate it.
`moat cmd run --help` documents the flags, the working directory default, and
the 4h deadline. What follows is the part `--help` does not state.

**You are woken when the command reaches any terminal state**: exited, timed
out, or killed. The wake is unconditional, and it also covers a command that
died before the sandbox armed its watch. Do not poll for the outcome, and do not
schedule a fallback wakeup.

**Read the outcome back** with `moat cmd status` or `moat cmd logs`. Until you
do, the sandbox still counts the command as owed to you. Killing it counts as
reading it.

**Give `--queue` to commands that must not overlap**, such as builds sharing
a target directory. The sandbox runs queued commands one at a time, in order,
whatever their exit codes; a command without it starts at once. A queued
command's deadline starts when it does. For "only if that one succeeded", use
`moat cmd run "moat cmd wait <id> && <next>"`; `wait` exits with the command's
own code. Never loop on `moat cmd status <id> | grep running`: the status
output ends with the command's log, and `cargo test` prints `running N tests`,
so the loop never exits.

**Only a registered command holds the sandbox open.** A process you fork from a
Bash tool call with `&` is invisible to the idle reaper, which will stop the pod
underneath it. Start anything that must outlive the turn through `moat cmd run`.

**Detach what you do background**, for the rest of a turn:

```bash
setsid nohup CMD >log 2>&1 </dev/null & disown
```

`&` alone leaves the child in this tool call's session and process group, where
anything aimed at the group reaches both. `setsid` gives it its own, the
redirects release the call's stdio, and `disown` drops it from the job table.

**`pkill -f <pattern>` kills the tool call that runs it** whenever the pattern
also matches the call's own command line, which holds your whole command as
text: `pkill -f "sleep 24"` returns exit 144 and the output is lost. Match on
something the wrapper cannot contain, or kill by pid from `pgrep -f <pattern>`,
dropping this shell's own `$$` from the list — `pgrep` excludes itself and not
its caller.

**A pod replacement destroys every running command and its logs.** The sandbox
announces the loss once, on the next turn, and names the commands that died.
Treat that message as the outcome you were waiting for, and start the work
again if it still matters.

## Restarting your own sandbox

`moat tasks restart $TASK_ID --yes` and `moat tasks redeploy $TASK_ID --yes`
replace the pod you are running in, and `moat tasks stop $TASK_ID --yes` stops
it. Without `--yes` all three refuse and print what it costs. The same holds for
any task that shares your sandbox. Use a restart for a wedged pod, and a
redeploy to pick up a new image or a changed repository configuration.

**The command never returns.** The pod dies while the request is in flight, so
this `moat` process and your current turn die with it. Say what you need to say
before you run it.

**You are woken once the pod is back.** The new pod resumes your session and
sends you a `<sandbox-restart-note>` naming the operation you ran. After a stop
nothing brings the pod back until a message or a wakeup arrives, and a note
older than an hour is dropped. Treat that as
the outcome, and continue from there.

**Gitignored build artifacts do not survive.** The workspace is restored from a
snapshot, so re-run install and build steps before you rely on compiled output.

**A restart that cannot leave that note is refused.** The wake is recorded
inside the pod before the request goes out, so a pod too wedged to answer its
own gRPC server stops the restart rather than replacing the pod silently. The
command prints the failure. Ask a person to restart the task from outside when
you see it.

## Resizing your sandbox

When a build runs out of memory or disk, run `moat tasks resources $TASK_ID`.
It prints the current size, the Workspace default and the ceiling, and inside
your sandbox the memory and disk use now. Then raise what ran out:

```bash
moat tasks resize $TASK_ID --memory 16Gi
moat tasks resize $TASK_ID --cpu 6
```

A CPU or memory increase applies in place: your turn and your processes keep
running. `--storage`, `--docker` and a decrease rebuild the sandbox and need
`--yes`, as a restart does. The command also asks for `--yes` when the cluster
cannot apply an increase in place. A value above the ceiling is refused with
the bound and who set it; ask a person to raise it. The new size lasts for the
task. After an in-place increase, `/sys/fs/cgroup/memory.max` is the current
cap; `$SANDBOX_MEMORY_LIMIT` keeps the old value.

## Asking for a cheap Decision

`moat decide pick` sends one multiple-choice question to the backend's Decision
provider: a fraction of a cent and well under a second per item, for routing
or labelling many items into a fixed set.

```bash
moat decide pick "Which repository owns this issue?" \
  --option moatless="Backend, CLI and sandbox" --option t3code="The web UI" \
  --state-file issue.md
jq -c '.[] | {id: .identifier, state: (.title + "\n" + .description)}' issues.json \
  | moat decide pick "Bug or feature?" --options bug,feature --each
```

**Read the band, not the choice alone.** Act on `act`, check `confirm`
yourself, and decide `escalate` without the answer.

**Everything you pass leaves the deployment**: the question, the options and
their descriptions, and the state all go to an external model provider. Never
send secrets, credentials or personal data.

**A 503 means no provider is configured** on this backend. Do the work yourself.
`--each` still prints every row when some fail, then exits non-zero.

## Keeping Memory for later Tasks

`moat memory` stores entries outside the sandbox, keyed `area:topic` within one
scope. Without `--scope`, every command reaches the Task's Loop, else the Task.
`--scope workspace|repository|user|global` picks another, and only a command
naming the same scope reaches it. Writing `workspace` or `repository` memory
needs write access to that Workspace or repository itself, and `global` needs
an admin. Each entry has a
one-line summary that listings show, and a body that only `get` returns.

```bash
moat memory put ci:flaky-e2e --summary "checkout chain flakes on cold runners" \
  --text "Retry once; a second failure is real." --cite task:<id> --tag ci
moat memory list --prefix ci:
moat memory search "flaky checkout"
moat memory get ci:flaky-e2e          # full entry; records the read
moat memory claim triage:SP-12 --ttl 2h && moat memory release triage:SP-12
```

**Pass `--if-version <n>` when you update an entry you read**, so a concurrent
write answers 409 rather than being overwritten.

**A claim is advisory:** it refuses only another claim, so other Tasks can
still append to the entry. Claim before you start work on the item; a claim
on a key with no entry creates one, with the key as its summary.

**An entry expires 28 days after its last put or verify.** `moat memory verify`
renews it once its citations still hold, and `--no-expiry` keeps it.

**A Loop preloads only what its LOOP.md names** under `memory: { preload: [...] }`,
and only from its own `loop` scope.
See [loops](references/loops.md).

## Keeping records over time

`moat records` keeps uniform JSON rows, one per key, in a named collection of
the same scopes as Memory, with the same `--scope` default and write rules. Use
it for data later Tasks or a page compare, such as one row per review run; use
Memory for prose an agent reads.

```bash
moat records save review-runs runs/42/abc1234 '{"outcome":"approved"}' --scope loop
moat records list review-runs --scope loop --prefix runs/42/ --since 2026-10-01T00:00:00Z
moat records collections --scope loop
moat artifact publish trend.html --title "Review trend" --collection loop:review-runs
```

A page published with `--collection` reads it with
`moatless.artifact.collection("review-runs")`, read-only, and only for readers
who reach the scope; `moat artifact publish --help` lists the page API.

Read [command workflows](references/command-reference.md) for response shapes,
workspace ownership, task reuse, and bounded diagnostics. Read
[Loops](references/loops.md) when installing or operating automation.

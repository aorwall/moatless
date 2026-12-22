# Workspaces and sandboxes

A task runs in a sandbox, and the sandbox is set up from a workspace. This guide explains what a workspace declares, how credentials and skills reach the sandbox, how long a sandbox and its files live, and the limits the task runs inside.

```mermaid
flowchart LR
  G["workspaces in the<br/>Helm values"] -->|startup| W[Workspace]
  W --> T[Task]
  S[Secrets and<br/>connected accounts] --> B
  P[Plugins and<br/>repo skills] --> B
  T -->|first start| B[Sandbox pod]
  B -->|idle 15 min| X[Stopped<br/>volume kept]
  X -->|24 h| C[Cold<br/>snapshot only]
  X -->|next message| B
  C -->|next message| B
```

## Workspaces

A Workspace is zero or more repositories plus run configuration. A Task points at a workspace, never at a repository. Every registered repository has a default workspace, `ws_repo_<repository id>`, with that repository alone as primary, built from `workspaceDefaults`.

Workspaces are declared in the deployment's Helm values, under `workspaces` (entries) and `workspaceDefaults`. The backend builds them in memory at startup and when a repository is registered or removed, so a change applies after a redeploy. An entry gets the id `ws_<key>`. `replacesDefault: true` makes it take over its primary repo's default, and the `ws_repo_` id then resolves to it. An entry whose repository is not registered, or whose `owner` has no account, is skipped with a warning. A repository's `.moatless/workspaces.json` is not read.

A key the schema does not know fails the backend's startup. Workspaces cannot be created, updated or deleted through the API or CLI, which have no route for it.

The fields people use most:

| Field | What it sets |
|---|---|
| `key`, `name`, `description` | Identity. `key` stays stable when you rename `name` |
| `repos` | Each entry has `url`, and optionally `branch`, `mountName` and `primary`. The URL must be a registered repository |
| `owner`, `runAs` | `{identity: <sign-in key>}` or `{bot: {appKey: <key>}}`. `owner` makes the workspace private to that user |
| `placeRepository` | `false` on an entry with no `repos` clones nothing |
| `dockerImage` | The sandbox image |
| `codeExecution.setupCommands` | Commands to run when the sandbox is set up |
| `scripts` | Named commands. Each becomes a Run button and can start with the sandbox (`runOnStart`). `runOnSettle` runs one when a person settles the task, before its sandbox stops; `stopOnSettle` ends one then. A script with a `port` gets a preview URL on Kubernetes |
| `envVars` | Plain environment variables. They are not secret, so keep tokens out. The sandbox drops the keys it reserves: `CLAUDE_CODE_*`, the sandbox's own Claude Code defaults such as `DISABLE_TELEMETRY`, and the proxy variables |
| `resources` | CPU, memory and storage. See [Resources](#resources) |
| `dockerAccess` | Gives the sandbox Docker |
| `languageServers` | Language servers for the agent's code tools |
| `defaultModel`, `defaultEffort` | Defaults for new tasks |

A trimmed `workspaces` entry, the workspace admin tasks run in:

```yaml
workspaces:
  - key: admin
    name: moatless-admin
    repos:
      - url: https://github.com/<org>/moatless.git
        primary: true
    dockerAccess: true
    languageServers: [typescript]
    resources:
      requests: { cpu: "1", memory: 1Gi }
      limits: { cpu: "4", memory: 14Gi }
      storage: 60Gi
```

The sandbox `profile` and `nodeSelector` sit on the same entry. `profile` must be an enabled `sandboxProfiles` profile, or the chart render fails. A sandbox profile gives the sandbox its Kubernetes service account and its egress zone. When the entry names no profile, the sandbox gets a role default. The `admin` default goes only to a private sandbox that no loop opened and whose owner and run-as user are both platform admins. Every other sandbox gets `user`. `moat workspaces get` shows the profile. The entry's `githubPolicy` and `egressHosts` set its GitHub capabilities and extra egress hosts.

To start a task in a workspace:

```bash
moat tasks create --workspace <workspace> --agent-profile <harness> --message "..."
```

`--workspace` takes an id (`ws_...`) or a name. It is required unless a parent task or a joined sandbox already settles one. `--repo` is ignored, because the workspace's primary repository is what the task runs against.

## Secrets and credentials

A secret has a scope, and a user-scoped secret overrides a global one with the same key. No secret is in the sandbox's environment. To use one, the agent names it for one command:

```bash
moat secret list --scope user          # names only, never values
moat secret run DB_PASSWORD -- ./migrate.sh
```

`run` takes this task's own secret of that name first, then the user's, then the global one, and masks the value in the command's output. A setup command, a script or a compose project that needs a secret calls `moat secret run` itself.

Some names are refused: GitHub, GitLab and Forgejo tokens and model keys, which the backend holds; a route secret's name in its zone, whose placeholder is already in the environment; and names that control how a process starts or what it loads, such as `PATH`, `BASH_ENV`, `GIT_SSH_COMMAND`, `NODE_OPTIONS` and `HTTPS_PROXY` (`is_process_control_key` in `crates/types/src/process_env.rs`). Saving a secret under a name of the last kind is refused too; set it in the workspace's `envVars`. A sealed zone reads no user or global secret at all.

An agent may write only its own driver's user secrets, and none that picks the server a tool trusts, such as `PIP_INDEX_URL`.

A git-host token comes from the Forgejo instance's bot account where the deployment declares one, else from the run-as identity's own connected account. A workspace pins no credential of its own.

GitHub and Forgejo credentials and model keys never enter the pod. The pod reaches those through a backend proxy that holds the credential, so a token is never in the sandbox's environment.

## Skills and plugins

Plugins are git repositories of agent skills. `plugins.repositories` only registers them (`name`, `gitUrl`, `provider`). The backend works out which plugin skills the run-as identity gets in a workspace from three levels, and the sandbox fetches them into `.plugins/` when it starts.

`workspaceDefaults.skills` is what every workspace starts from, declared ones and `ws_repo_*` alike, by plugin name:

```yaml
workspaceDefaults:
  skills:
    soaplabs: ["general/*", "infra/*"]
```

A name is a skill, `<group>/*` for every skill of one sub-plugin of a marketplace plugin (`plugins/<group>/skills/<name>`), or `"*"` for every skill of the plugin.

A workspace entry's `skills` either replaces a plugin's list or changes it:

```yaml
workspaces:
  - key: factory
    skills:
      soaplabs:
        add: ["factory/*"]
        remove: [linear]
  - key: ops
    skills:
      soaplabs: ["infra/*", grafana]
```

A person's `auth.users` entry changes every workspace's set with the same `add`, `remove` and `frontload`. `frontload` implies `add`, and pastes the skill's body into every fresh session:

```yaml
auth:
  users:
    - identity: "google|123"
      skills:
        soaplabs:
          frontload: [my-preferences]
          remove: ["product/*"]
```

The workspace's `remove` wins over everything. Otherwise the person's `remove` beats their own `add` and `frontload`, and the person beats the workspace's set. A workspace's `frontload` applies to everyone in it.

A repository's own skills, from `.claude/skills` and `.agents/skills`, always load. When a repository skill and a plugin skill share a name, the repository skill wins.

## The sandbox lifecycle

A sandbox is provisioned for a task on demand, with its own `sandbox_id` that is never the task's id. Its lifecycle record outlives the pod. A start builds a pod from the workspace, restores the saved files and runs setup, so a first start takes longer than a restart on a live volume. Cold start is normal, and the code keeps no pool of pre-created pods.

The reaper stops and reclaims sandboxes in stages. Each default below comes from the deployment's configuration, and the Helm chart can change it.

| Stage | Default | Setting |
|---|---|---|
| Idle stop | 15 minutes without activity | `SANDBOX_IDLE_TIMEOUT_MINUTES` |
| Settle | Off. A task settles only when `TASK_SETTLE_AFTER_HOURS` or the task's own value is above 0 | `TASK_SETTLE_AFTER_HOURS` |
| Close | 7 days after a task settled. `0` disables it | `TASK_CLOSE_AFTER_SETTLED_DAYS` |
| Cold reclaim | 24 hours after a stop. `0` disables it | `SANDBOX_COLD_AFTER_HOURS` |
| Delete | 365 days after a task closed: the task, its side chats, its sandbox archive, its transcript and its usage. Feedback and memory rows stay. `0` keeps every task | `TASK_RETENTION_DAYS` (`backend.taskRetentionDays`) |

The idle stop does not fire while the sandbox is busy. A running turn counts as activity, and so does a `moat cmd` command the sandbox is still holding. A task can opt out of the idle stop, or change it, per task:

```bash
moat tasks ttl <task-id> --ttl-minutes 0
```

`--ttl-minutes 0` means never stop. `--close-after-settled-days` sets the close delay the same way. When several tasks share a sandbox, the largest idle time wins, and one task set to 0 keeps the pod up for all of them.

A stopped sandbox keeps its volume, so the next message restarts warm. After the cold-reclaim time, the Deployment and volume are deleted and the S3 snapshot is the only copy. The task stays open, and a later message provisions a fresh volume and restores into it. Only tasks with both a volume and S3 snapshots are eligible.

A restart or a redeploy of a sandbox ends the agent's current turn. When the new pod is up, the agent is woken with a `<sandbox-restart-note>`, so work that was not captured before the restart is gone. For diagnosing a stuck sandbox, use the sandbox-troubleshooting skill.

## What survives

Workspace files live on a per-task volume at `/opt/moatless`, which is on by default. On stop or removal, the sandbox also snapshots the working tree to S3. The snapshot holds what git tracks, what is untracked but not ignored, and the `.git` directory.

Gitignored paths such as `node_modules` and `target/` are not in the snapshot. They survive a stop on the volume, but not a restore after a cold reclaim or a lost volume. Re-run installs and builds, which `setupCommands` can do for you. Treat `/tmp` and anything outside the workspace volume as temporary.


## Long-running work

A tool call cannot hold a process that outlives it. `moat cmd run` hands the command to the sandbox, which owns the process, stays awake until it finishes and wakes the agent when it exits.

```bash
moat cmd run --queue --label build "cargo build --release"
moat cmd status <id>
moat cmd wait <id>
```

The command is killed after 4 hours unless you pass `--timeout <seconds>`. `--queue` starts it only after every earlier queued command of the task has finished, whatever their exit codes. Use it for builds that share a target directory. Without it, the command starts at once.

## Sharing a sandbox

A task can join another task's sandbox instead of getting its own. The tasks become members of one sandbox, peers with none owning the pod. A member joins when the task is created and cannot move later.

```bash
moat tasks create --same-sandbox <task-id> --checkout-mode isolated --agent-profile <harness>
```

Bare `--same-sandbox` means the task you are running in. A sandbox holds exactly one workspace, so `--workspace` and `--repo` conflict with it. `--checkout-mode` is `shared` by default, where members use the same directory and git state. With `isolated`, each member gets its own checkout in the same pod and reuses the warm caches.

The driver is the person whose message started the sandbox's current turn. The sandbox acts for them, and its credentials resolve for the driver, unless the workspace or task pins a run-as identity. A new driver replaces the previous driver's task tokens. See [Orchestration](orchestration.md) for how parent and child tasks use this.

## Resources

A sandbox requests 1 CPU and 2 GiB of memory, with limits of 4 CPU and 16 GiB. These are the chart defaults for `sandboxResources`. A workspace's `resources` overrides them for heavier repositories.

Requests reserve capacity, and the scheduler packs nodes by them, so requests are what cost money. Limits only set where the kernel kills a process. Size a request from median memory use and a limit from peak use times about 1.5. The workspace-resource-tuning skill in the admin plugin walks through the measurements. A change to a workspace reaches only Deployments created after it, so redeploy existing ones to apply it.

### Resizing a sandbox

An agent can change the size of its own sandbox, within a ceiling. The deployment sets the cap with `kubernetes.sandboxResourceCeiling`. A workspace can lower it with `resources.ceiling`, which takes `cpu`, `memory`, `storage` and `docker`. Per field, the lower of the two values holds. A field the cap leaves unset is not resizable, so a deployment with no cap refuses every resize. The workspace's own `resources` are clamped to the cap.

- `moat tasks resources <task>` shows the current size, the workspace default and the ceiling, with who set each bound. Inside the sandbox it also shows memory and disk use now.
- `moat tasks resize <task> --memory 16Gi` raises a limit. The request scales with the limit, so the pod keeps its QoS class.
- A CPU or memory increase applies in place: the pod and its processes keep running. This needs Kubernetes 1.33 or later and the `pods/resize` permission in the chart's role.
- `--storage`, `--docker`, a decrease, or an increase that cannot apply in place rebuilds the pod. A rebuild needs `--yes`, because it ends the current turn. It can place the sandbox on another node, so it also applies a size that the current node cannot fit. When no node has room, the sandbox stays pending until the cluster adds one. Files stay: a PVC keeps them, and an emptyDir comes back from the S3 snapshot.
- `--storage` sizes the `workspace-data` emptyDir only. A sandbox with a PVC refuses it, because the claim is not expanded.

A resize lasts for the task. It survives a stop, a start, a restart and a redeploy. A new task starts at the workspace's sizing. Each resize writes a "Resized" row to the task's timeline.

When a sandbox stops for lack of memory or workspace disk, the restart note names the cause and, when the ceiling allows, the `moat tasks resize` command to run. The backend never resizes a sandbox by itself. A process killed for memory, or a workspace volume at 90% of its limit, sends the agent a note on its next turn without a restart.

A deployment can run sandbox pods on a spot node pool. A spot reclaim mid-turn kills the agent's turn, so loops that run unattended can ask for an on-demand pool with `nodeSelector`, which is an admin-only field. The runbook `docs/runbooks/sandbox-node-pools.md` covers how the pool, its taint and the Helm tolerations fit together. A loop that sets `stopWhenDone` stops its sandbox when the agent finishes, so the node can be released.

Docker is off unless a workspace sets `dockerAccess: true`. The sandbox then gets a Docker-in-Docker sidecar in a user-namespaced pod, so its root has no privilege on the node. A container it runs cannot use `--privileged`, and `-m` and `--cpus` have no effect on it: the sidecar's own limits cap them all. Its storage is `dockerStorage`, with `dockerStorageMode` choosing where it lives.

## Security boundaries

Sandbox network traffic is limited by a Kubernetes NetworkPolicy. A sandbox can reach cluster DNS, the backend and the public internet on port 443, minus the private address ranges. That blocks traffic to other pods and to internal services. An admin can restrict external egress to an allowlist, or give a workspace a sandbox profile with its own egress zone. Ingress is restricted to the backend and the preview proxy.

The backend's git proxy holds the git credential and injects it into requests, so a GitHub token never reaches the pod.

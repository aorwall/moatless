# Claude Code self-hosted requirements

This document maps the requirements in Anthropic's guides for running Claude
Code in your own environment to the Moatless control that meets each one:

- [Deploy self-hosted environments to production](https://code.claude.com/docs/en/self-hosted-environments-deploy)
- [Self-hosted environments quickstart](https://code.claude.com/docs/en/self-hosted-environments-quickstart)
- [Agent SDK: secure deployment](https://code.claude.com/docs/en/agent-sdk/secure-deployment)
- [Agent SDK: hosting](https://code.claude.com/docs/en/agent-sdk/hosting)
- [Sandbox environments](https://code.claude.com/docs/en/sandbox-environments)

Moatless does not use Anthropic's runner. It runs the Claude Code CLI in its
own Kubernetes sandbox pods. Each row names the Moatless control that has the
same purpose. The "Why" column gives Anthropic's reason for the requirement.

A row is **Met** when Moatless can be configured to meet it. The "Setting"
column names what a deployment must set; a dash means the control is always
on. **Cluster:** marks a setting outside the Moatless chart.

A sandbox profile with an `egress` block is an **Egress zone**. Most network
rows need every sandbox profile to be one.

## Summary

| Result | Count |
| --- | --- |
| Met | 48 |
| Met differently, by design | 3 |
| Not relevant to Moatless | 7 |

The rows that Moatless meets differently are marked **By design**.

## Harden the deployment

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| One fresh container for each session, with no filesystem reused across owners. | Sessions run model-directed code for everyone who can dispatch to the environment. A daemonized process outlives its shell command, and only destroying the container ends it. | Each task gets its own pod and its own volume. The run-as user of a Sandbox is fixed when it starts, so a pod never serves a second owner. A pod that restarts or wakes from hibernation restores its workspace from S3, not from a reused disk. | — |
| No long-lived or broad credentials in the image. Mint a token for each session. | Every session can read what the image holds. | The sandbox image holds no keys. The backend holds the model keys and the GitHub App key, and mints a GitHub token for one repository at a time, capped by the person's own role. | — |
| Keep host GitHub credentials away from sessions. | With a credential in reach, the agent can call GitHub directly, outside the managed git path and its limits. | `gh` and `git` go through the backend `/github/` and `/git/` proxies. The backend strips `GITHUB_TOKEN` and `GH_TOKEN` from every pod. The secret store refuses a GitHub token or a model key stored under any other key, and binds no secret to a host. | — |
| Keep the environment secret off the hosts that run sessions. Revoke one session's token after a compromise. | On a fixed fleet the secret is on every host and readable by every session. | The platform keys (`TASK_TOKEN_SECRET`, `SESSION_JWT_SECRET`, `SECRETS_ENCRYPTION_KEY`) stay in the backend. Each Sandbox has a token generation, and a bump revokes all its older tokens. A sandbox user token lives 2 hours and is renewed while the pod runs. | — |
| Default-deny egress at your own network boundary. | `Bash` is pre-approved, so no permission mode limits network use, and the product cannot enforce egress. | A zone pod reaches only the backend, its zone gateway, the zone resolver and the routes its zone declares in `extraEgress`. The gateway checks each host against the zone's allowlist and asks the backend about each connection (`ext_authz`). An admission policy in the chart refuses a NetworkPolicy in the sandbox namespace that adds egress for zone pods, unless it leaves out the `moatless.io/egress-zone` label. | `egress` on every entry in `sandboxProfiles.profiles`, without `observe`. Hosts in `allowedHosts` by name, with no wildcard on a shared host. `egressZones.networkPolicyGuard.enabled: true` (the default). |
| Least-privilege IAM on the host. Sessions get their own credentials. | A session can do whatever the host identity can. | A zone's own gateway can hold the cloud role and sign AWS calls (`awsSigning` routes), so its pods hold no AWS credentials. The zone NetworkPolicy gives no route to the Pod Identity agent unless `extraEgress` adds one. | No IAM role on a sandbox profile's service account. AWS calls, such as the CodeArtifact token, go through `awsSigning` routes. |
| Block the cloud metadata endpoint `169.254.169.254`. | A session that reaches it can take the host's cloud credentials. Subnet policies do not intercept link-local traffic. | The zone NetworkPolicy allows only the backend, the zone gateway, the zone resolver and `extraEgress`, so a zone pod cannot reach `169.254.169.254`. | No `169.254.0.0/16` in `extraEgress`. |
| Each session has its own working directory. The hooks, the wrapper and `~/.claude/` are read-only to the session. | They run with the runner's privileges, so a session that changes them escapes its own session. | **By design.** Each pod has its own volume. The agent runs as the same user, in the same container, as the sandbox server, so it can read the server's tokens and write its own settings file. The agent needs the user token for the `moat` CLI and the model gateway, and the other tokens give it no more. Moatless limits what a token can do instead: a sandbox token cannot reach auth, credential, settings or identity routes, and the user token lives 2 hours. | — |
| Dispatch has no access control for each environment. | Any member of the organization can dispatch to any environment. | Moatless decides what each Sandbox gets for each Workspace. An admin sets the profile, zone, service account and GitHub capabilities on its `workspaces` entry in the deployment's values, and the run-as user decides whose access the Sandbox has. | — |
| Guard against repository settings (`--confine-repo-settings enforce`). | A repository's own settings can widen grants, inject environment variables or turn off the sandbox. | The CLI starts in the workspace directory, above every checkout, so it reads no repository's `.claude/settings.json`, `.claude/settings.local.json`, hooks, commands, agents or `.mcp.json`. That includes a pull request branch that a review task checks out. A Workspace's `envVars` cannot set `CLAUDE_CODE_*`, the sandbox's Claude Code defaults or the proxy keys: the backend drops them with a warning, and the pod spec drops them again. Moatless supplies plugins and skills itself, and supports no custom hooks. | — |

## Network

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| Sessions reach `api.anthropic.com` for inference. | The control plane, streaming and inference go through this host. | Only the backend reaches the model APIs. The agent calls `/llm/{provider}` with its task token, and the backend adds the key. Model keys and base URLs are stripped from every pod. | — |
| Turn off telemetry, error reports, the CLI's own `api.anthropic.com` calls and the Artifact tool. | These are the outbound calls besides inference and git: telemetry and error reports, policy limits, remote settings, event logging and WebFetch's domain preflight. No egress zone allows `api.anthropic.com`. | `CLAUDE_ENV_DEFAULTS` sets `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`, `DISABLE_TELEMETRY`, `DO_NOT_TRACK`, `DISABLE_ERROR_REPORTING`, `DISABLE_AUTOUPDATER` and `CLAUDE_CODE_DISABLE_ARTIFACT`, and turns off marketplace auto-install. A Workspace cannot override them. The sandbox's `settings.json` sets `skipWebFetchPreflight`, since the env var does not stop the preflight. | — |
| Authenticate to the egress proxy, pin `NO_PROXY` and remove `ALL_PROXY`. | So a session cannot route around the proxy. | The zone gateway identifies the caller by its pod IP and asks the backend, so the pod holds no proxy secret. A terminating pod reaches only the workspace bucket for its shutdown flush, and the backend evicts a cached pod when a watch reports it leaving, so a recycled IP never speaks for the previous pod beyond that credential-gated bucket. With `dns: gateway`, every name a zone pod looks up resolves to the gateway, which checks SNI or Host. A tool that ignores `HTTPS_PROXY` still reaches only the gateway, and no zone pod reaches cluster DNS. | `dns: gateway` on every zone. |
| Trust a private CA for git and Node. | A TLS-inspecting proxy re-signs traffic. | Zone pods trust the zone CA through a trust bundle that an init container builds, and a JVM truststore built from it. | — |

## Git

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| Set a git identity and a `Co-authored-by` trailer for the person. | Without an identity, `git commit` fails. The trailer credits the person. | The sandbox sets `user.name` and `user.email` from the task's credentials, and adds the person's trailer to each commit. | — |
| A git proxy with credentials for the session's repositories only, and branch pushes only. | It limits what a session can change. | The `/git/` and `/github/` proxies hold the credentials, and the GitHub proxy policy limits each write. Branch pushes and pull requests are allowed in the repositories of the allowed organizations. The default branch, tags, merge and approve each need a capability in the Workspace's `githubPolicy`, and auto-merge counts as merge. Branch deletes, labels, Actions settings and environment policies are refused. | `githubProxyPolicyMode: enforce` (the default). `githubProxyPolicyOrgs` and `githubProxyPolicyRunAs` widen it. |
| Git runs with no prompts. | A credential prompt hangs repository preparation. | Git uses HTTPS through the proxy with a token, so it never prompts. | — |

## Image and version

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| Build your own image, pin the Claude Code version and turn off auto-update. | Sessions run the runner's own binary. | `CLAUDE_CLI_VERSION` pins the CLI in `docker/Dockerfile.sandbox-base`, and `DISABLE_AUTOUPDATER=1` is set for every session. | — |
| Verify the binary against the release's signed manifest. | That binary runs every session. | The image build installs the native Claude Code binary. It checks the release manifest's signature against Anthropic's key fingerprint, then the binary's SHA-256 against the manifest. CI signs each image it pushes to the prerelease registry with a cosign keyless signature. | Cluster: verify the Moatless CI signature at admission, and pin images by digest. |

## Resources

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| Give each session its own CPU and memory limit. | The kernel OOM-kills inside a container and can end other sessions. | Each sandbox pod has its own CPU and memory request and limit, and an ephemeral-storage limit. | — |
| Set a process limit from a measured peak. | Past the limit, new processes fail with `EAGAIN`, and one session can use up a shared limit. | The kubelet enforces the limit for each pod. Moatless needs no change. | Cluster: `podPidsLimit` in the sandbox nodes' kubelet config, above the `pids.peak` measured after a large build. |

## Operations

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| A health endpoint, and an alert on a stuck runner. | A health check shows only that the process is alive. | The sandbox's heartbeat drives `/livez`, so Kubernetes restarts a sandbox whose turn loop stops. The backend exports `moatless_sandbox_unresponsive_turns`: the turns open for more than 5 minutes whose running sandbox does not answer. | Cluster: an alert on that gauge above 0 for 10 minutes. |
| A shutdown grace that covers the drain. | If the stop timeout runs out, the session's clean-up does not run. | The pod has a termination grace period, and deleting the pod ends every process in it. | — |
| The same base directory everywhere, so a session can resume on another host. | A different path breaks the paths the session recorded. | The workspace path is fixed, and the workspace is restored from S3. | — |
| Push work before release, or it is lost on resume. | Unpushed work is lost when a session resumes on a fresh runner. | Workspace sync to S3 keeps uncommitted work too. | — |
| Release idle sessions, and stop sessions that never go idle. | Idle sessions hold capacity. | Idle Sandboxes hibernate and wake on the next message. | — |
| Remove each session's state when it ends. | Per-session directories persist and hold transcripts. | The task's pod ends when the task closes, and the close can also delete the sandbox storage. Moatless keeps transcripts on purpose: a worker deletes a closed task with its transcript, sandbox and archive after a set number of days. Audit tables are kept. | `kubernetes.sandboxStorage.retainOnClose: false`. `backend.taskRetentionDays` (365 by default). |
| Restrict MCP servers with `allowedMcpServers` and `deniedMcpServers`. | Connector traffic does not pass the network boundary, so only these lists can block it. | The sandbox image's root-owned `/etc/claude-code/managed-mcp.json` lists no server, so the CLI loads no MCP server from any source, and `claude mcp add` fails. The agent cannot change the file. | — |
| A pre-warmed checkout keeps untracked files between sessions. | The runner resets tracked files only. | Tasks share no checkout. | — |

## Quickstart

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| Only an Owner can turn on self-hosted environments. | Sessions run on your own hosts. | Only a change to the deployment's Helm values sets a Workspace's profile, zone, service account or GitHub capability, on its `workspaces` entry. A repository's `.moatless/workspaces.json` is not read. | — |
| The environment secret expires after 365 days and rotates without downtime. | A new secret rolls out before the old one is revoked. | `TASK_TOKEN_SECRET` signs, and `TASK_TOKEN_PREVIOUS_SECRETS` lists older keys that still verify. Sandbox tokens carry the signing key's `kid`, and the backend sends one gRPC signature for each key, so running sandboxes keep working through a rotation. `SESSION_JWT_SECRET` tokens live at most 12 hours, so it needs no previous list. The chart README gives the procedure. | `secrets.taskTokenPreviousSecrets` during a rotation. |
| Write the secret file readable only by its owner, and keep it out of shell history. | So only the runner can read it. | **By design**, as for the working-directory row. The backend reads its keys from a Kubernetes Secret. In a Sandbox, the agent can read the bootstrap token and gRPC key, and the token limits above apply. | — |
| Use a base directory dedicated to the runner. | The runner resets and overwrites what it finds there. | The workspace sits on the pod's own volume, and no other process uses it. | — |
| Keep the host clock synchronized. | Session tokens carry times. | EKS nodes use the Amazon Time Sync Service. | — |
| Restart a runner on exit, with a longer wait when it keeps failing. | A runner exits by design when it has no session or loses contact. | Kubernetes restarts a failed sandbox container with a growing back-off. | — |
| Each developer connects their own GitHub account. | Managed git uses that person's token. | Each person signs in to GitHub with OAuth, and the backend mints tokens capped by that person's role. | — |

## Agent SDK: secure deployment

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| For multi-tenant work or untrusted content, isolate the kernel: gVisor or a VM, not only a container. | Containers share the host kernel, so a kernel vulnerability can let code escape. gVisor handles system calls in user space, so that code must first break gVisor. | Sandbox pods are containers with the `RuntimeDefault` seccomp profile. With a runtime class set, every sandbox pod runs under it, such as gVisor's `runsc` or a VM runtime, so it does not share the node kernel. | `kubernetes.sandboxRuntimeClassName`, naming a `RuntimeClass` whose handler the sandbox nodes have. |
| Give the agent no path to a privileged daemon or socket, such as the Docker socket. | A Unix socket or daemon that the sandbox can reach can lead to a sandbox bypass. | A Workspace with `dockerAccess` gets a `dind` sidecar that is not privileged. The pod runs in its own user namespace (`hostUsers: false`), so root in the sidecar is not root on the node. The sidecar has only `SYS_ADMIN`, `NET_ADMIN` and `SYS_PTRACE` in that namespace, and the `RuntimeDefault` seccomp profile. | — |
| Harden the container: drop all capabilities, no privilege escalation, a seccomp profile, a non-root user, a read-only root filesystem, and memory, CPU and process limits. | Capabilities and setuid binaries can give privilege escalation. A writable root filesystem lets the agent keep changes. Limits stop resource exhaustion. | All capabilities dropped except `NET_BIND_SERVICE`, `allowPrivilegeEscalation: false`, `RuntimeDefault` seccomp, UID 1000, a user namespace for the pod, memory and CPU limits, and the process limit above. The sandbox container and its init containers can run with a read-only root filesystem; the paths the sandbox writes are emptyDir mounts. | `sandboxRunAsNonRoot: true` (the default). `kubernetes.sandboxUserNamespace: true`, on nodes with Linux 6.3, containerd 2.0 and Kubernetes 1.33 or later. `kubernetes.sandboxReadOnlyRoot: true`. |
| The proxy decides on the client-supplied hostname. Where that is not enough, terminate TLS and inspect, to stop domain fronting. | The proxy does not inspect encrypted traffic, so code in the sandbox can use domain fronting to reach hosts outside the allowlist. | A passed-through TLS connection is checked by its SNI. A route on a zone's own gateway terminates TLS for its host, so the gateway checks the decrypted request. Zone pods trust the zone CA. | A zone that allows a host on a shared CDN gives that host a route on the zone's own gateway. |
| If the agent has a credential for an allowed domain, it must not be able to use that domain to send data out. | With a permissive credential for an allowed domain, the agent can use that domain to send data out. | GitHub is the allowed host that comes with a credential. The GitHub proxy policy refuses writes outside the repositories and branches that the Workspace's `githubPolicy` allows, and no GitHub token reaches the pod under another key. | `githubProxyPolicyMode: enforce` (the default). |
| Keep credentials outside the agent's boundary. A proxy injects them into requests. | The agent can make API calls but never sees the credential. | The backend holds the model keys and injects them at `/llm`, and the GitHub credentials at `/git/` and `/github/`. A zone pod gets no user or global secrets. A route secret, which a person declares on a zone route in the Helm values, lets the zone check put an API key into a request header on that route, and optionally only for requests its rules admit (methods, path globs, query and JSON body values), so the agent uses the key but cannot read it. A placeholder sent outside its binding is refused and logged by key. | — |
| In the cloud, run agents in a private subnet with no internet gateway, and let a cloud firewall allow egress only to the proxy. | Egress that only the proxy can make cannot skip the proxy. | A sandbox pod uses only the backend and its zone gateway, and the ports of its own node, which no sandbox NetworkPolicy can close (see `docs/deferred-changes.md` § "Sandbox isolation"). | Cluster: sandbox nodes in private subnets, and security groups for pods that allow only the gateways and the backend. |
| Log all traffic at the proxy for audit. | The proxy's log is the audit record of what the agent reached. | Each zone gateway writes an Envoy access log. The backend logs each `ext_authz` decision and each GitHub policy refusal. | — |
| Mount no sensitive host directories or credential files into the agent. | Files such as `.env`, `~/.git-credentials` and `~/.kube/config` hold keys and tokens. | The sandbox clones the repository itself, and no host directory is mounted into the sandbox container. Under `dockerStorageMode: node`, a host path goes only to the `dind` sidecar. | — |

## Agent SDK: hosting

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| When agents share a container, isolate their settings, memory files and config directories. | Settings and `CLAUDE.md` files can leak one tenant's context into another tenant's session. | Agents do not share a container: each task has its own pod. The CLI runs with `CLAUDE_CODE_DISABLE_AUTO_MEMORY=1` and reads no repository settings. | — |
| Apply egress rules for each tenant, so one tenant cannot send data out through another tenant's policy. | A compromised tenant can send data out through another tenant's outbound policy. | An admin sets each Workspace's zone through its `profile`. The gateway asks the backend about each request, and the backend checks the zone of the calling pod. | `egress` on every sandbox profile. |
| Authenticate people at a gateway in front of the agent. The agent does not validate user tokens. | The agent should receive requests that are already authenticated. | Each person authenticates at the backend, which also checks their role. The sandbox takes work only from the backend, over a connection that the sandbox token authenticates. | — |

## Sandbox environments

| Requirement | Why | How Moatless meets it | Setting |
| --- | --- | --- | --- |
| Run unattended sessions only inside a boundary that also holds MCP servers and hooks, and never as root. | With no prompts, the isolation boundary is what protects the system. | The CLI, its hooks and its plugins run inside the sandbox pod as UID 1000. | `sandboxRunAsNonRoot: true` (the default). |
| Deny writes to paths that load at the next start: `.git/hooks`, `.git/config`, `.mcp.json`, `.claude/commands`, `.claude/agents` and shell startup files. | A session that writes these paths can keep hooks, permission rules or MCP servers for the next start. | Each task starts a new pod with a new clone, so `.git/hooks`, `.git/config` and shell files do not reach the next task. A file the agent pushes to a repository does not load either: the CLI reads no repository settings, commands or agents, and loads no MCP server. | — |
| Remove credentials from the environment of the commands the agent runs. | A command that the agent runs can read every credential in its environment. | **By design**, as for the working-directory row. The agent can read the user token, which lives 2 hours and cannot reach auth, credential, settings or identity routes. Model and GitHub credentials never reach the pod. | — |

## Not relevant to Moatless

- **An IP allowlist as a network control.** Moatless does not use one.
- **Unbuffered event stream through the proxy.** The CLI talks to the backend,
  not to `api.anthropic.com`.
- **Commit signing through a signing service.** Each push goes through the
  `/git/` proxy with a token for one person, so GitHub records who pushed.
  Signing is needed only for a repository that requires signed commits.
- **Git URL rewrites for private networks, `python3` for Claude Tag, `doctor`,
  status messages and the idle hold file.** These are runner features.

# Moatless

Run Claude Code, Codex and other coding agents unattended on your own
Kubernetes cluster. Each task gets its own sandbox with no credentials in it,
started by a person or by a Loop that listens to Slack, Linear, GitHub or a
schedule.

> [!NOTE]
> An experimental internal tool from [Soap Labs](https://soaplabs.com),
> written by agents and not security-audited. No releases, support or stable
> API. We run on it every day: in November 2026 we opened 3,000 pull requests
> from Moatless tasks.

- **Swap the agent mid-task.** A task moves between Claude Code, Codex and
  others between turns, its full session converted into the new CLI's own
  format. When a provider hits a limit, the turn reruns on another.
- **Loops.** Agent work declared in git and fired by a schedule, Slack, Linear
  or a GitHub PR. Each PR, alert or thread keeps one task.
- **Orchestration.** Tasks start child tasks, sleep until they finish, and
  message each other.
- **No credentials in the sandbox.** Model and GitHub calls go through proxies
  that add the key. An egress zone sends all other traffic through a gateway
  with an allowlist.
- **Interactive Artifacts.** Agents publish pages people answer on, and each
  answer comes back to the agent.
- **Self-improvement.** Agents report what slowed them down; a Loop triages it
  and opens the fixes.
- **T3 Code as the UI.** Work with tasks in
  [T3 Code](https://github.com/pingdotgg/t3code), the open-source coding-agent
  client: each thread is a task, with the agent picker, the sandbox, a preview
  tab and the task's Artifacts. Moatless replaces the T3 Code server; the
  client is a fork kept close to upstream by a Loop.

## How it works

```mermaid
flowchart LR
  P[Person: T3 Code · CLI · Slack] --> K[Task]
  E[Schedule · Slack · Linear · GitHub] --> L[Loop] --> K
  K --> S[Sandbox pod] --> O[PR · Artifact · reply]
  O -. feedback .-> L
```

1. **Something starts a task.** A person in the T3 Code UI, the `moat` CLI or
   Slack, or a Loop: a `LOOP.md` file in a repository that names its trigger
   (schedule, Slack channel, Linear, GitHub PR), its skills and the user it
   runs as.
2. **The task gets a sandbox.** A pod with the Workspace's repositories checked
   out, its tools and scripts, and a preview URL for any app it starts. It
   stops after 15 idle minutes and restarts from its saved files on the next
   event.
3. **An agent CLI runs in it.** Claude Code, Codex, Pi, mini-swe-agent or
   Antigravity, unmodified, each turn recorded in one harness-neutral
   trajectory. The task can switch CLI between turns or fall back to another
   when a provider refuses.
4. **The agent works through the backend.** Model, git and GitHub calls go
   through proxies that hold the credentials. It can start child tasks, message
   other tasks, publish Artifacts and keep notes in shared memory.
5. **The result goes back where the work came from.** A pull request, a reply in
   the Slack thread or on the Linear issue, or an Artifact. A person reviews and
   merges. Anything that slowed the agent down becomes feedback.

## How we use it at Soap Labs

In November 2026 we opened 3,000 pull requests from Moatless tasks. About half
were opened by bot accounts rather than a person's. The count has grown every
month: about 1,000 in September and more than 1,500 in October. About 17
sandboxes run at any moment on a working day, peaking above 50. These numbers
count work, not whether it was right; we don't measure success rate or cost per
task here.

- **Pull request review.** A Loop reviews every PR against the repository's own
  rules and approves once nothing holds it. [Use case](docs/use-cases/pr-reviews.md).
- **Tickets to pull requests.** A Loop refines a Linear ticket with product,
  writes the design and implements it across repositories, checked by tests
  and preview environments. People approve the requirement and the design,
  and merge.
- **Alert triage.** A Loop per alert channel investigates each Grafana alert,
  explains it or opens a fix. Moatless's own alerts are handled this way.
  [Use case](docs/use-cases/moatless-fixing-itself.md).
- **Maintenance.** Scheduled Loops upgrade the agent CLIs daily behind an
  end-to-end test, write health and cost reports, and pay down test and lint
  debt.
- **Non-developers.** People outside engineering ask for a change, follow the
  agent in T3 Code and check the result in a preview of the running app.
- **Admin pages on request.** Agents build Artifacts for managing users and
  configuration. [Use case](docs/use-cases/admin-uis-with-artifacts.md).

## What it is not

- **Not an agent.** It runs agent CLIs you already use, with your own sign-in.
- **Not a hosted service.** You run it on your own Kubernetes cluster. Docker
  Compose is for a local trial only.
- **Not multi-tenant.** It assumes everyone with access is trusted; it is not
  hardened against hostile users.
- **Not stable.** No releases, no migration path, and the schema changes.

## Getting started

Fork this repository, open your fork in Claude Code or Codex, and ask it to
install Moatless with the [k8s-install](plugins/moatless-skills/skills/k8s-install/SKILL.md)
skill. The skill takes the agent through the
[Helm chart](k8s/helm/moatless/README.md) on Docker Desktop, k3d, AKS or EKS.
A cloud cluster needs DNS, TLS and Traefik for the app and its preview URLs.

To try it on one machine without Kubernetes, ask for the
[docker-install](plugins/moatless-skills/skills/docker-install/SKILL.md) skill instead.
Docker Compose is a local trial, not a way to run Moatless: it has no web UI,
preview URLs, Artifacts or network isolation, and idle sandboxes keep running.
[What does not work](docker-compose/README.md#what-does-not-work) has the full
list.

## Security

All of Moatless's code is written by agents, and it has not had a security
audit. Agents run code you did not write, with your repositories and every
credential you give a Workspace. Run it in its own cluster or cloud account,
with credentials you can afford to lose, and keep it away from production.

**The sandbox.** Each task runs in its own pod as a non-root user, with Linux
capabilities dropped and the default seccomp profile. The Helm chart can harden
it further: `kubernetes.sandboxRuntimeClassName` runs every sandbox under a
`RuntimeClass` such as gVisor or Kata, so sandboxes don't share the node's
kernel; `kubernetes.sandboxUserNamespace` maps root in the pod to an
unprivileged user on the node; and `kubernetes.sandboxReadOnlyRoot` makes the
root filesystem read-only.

**Credentials.** Sandboxes hold no model API keys or GitHub tokens. Git, `gh`,
Claude Code and Codex traffic goes through the backend, which adds the
credential. The GitHub proxy refuses writes outside the Workspace's
repositories, and refuses approving, merging and pushing to the default branch
unless the Workspace's identity grant allows it.

**Network.** By default a NetworkPolicy lets sandboxes reach HTTPS on the
public internet, but not private address ranges or other pods. For tighter
control, give a Workspace an egress zone: every outbound request goes through a
gateway that checks it against the zone's allowlist and logs it. Secrets for
other APIs then reach the pod only as placeholders, which the gateway replaces
with the real value for the hosts a person bound them to.

**What you can loosen.** Kubernetes access and Docker are off by default. A
Workspace can be given either, and a careless setting there can expose your
whole cluster.

## Documentation

| I want to… | Read |
| --- | --- |
| Run agent work on a schedule, or on Slack, Linear or GitHub events | [Loops and routing](docs/guides/loops.md) |
| Choose an agent, bring my own credentials, switch or fall back | [Harnesses](docs/guides/harnesses.md) |
| Declare repositories, tools and resources for a sandbox | [Workspaces and sandboxes](docs/guides/workspaces-and-sandboxes.md) |
| Split work across tasks that wait for and message each other | [Orchestration](docs/guides/orchestration.md) |
| Publish a report, or a page people answer on | [Artifacts](docs/guides/artifacts.md) |
| Turn agent feedback into fixes, and keep memory between runs | [Self-improvement](docs/guides/self-improvement.md) |
| Understand the UI and how it connects | [The T3 Code UI](docs/guides/t3-code.md) |

## Status and support

Shared in case it is useful. There is no promise of support, a stable API or a
migration path, and pull requests may be ignored. AI policy: the code is
written and reviewed by agents, and a person merges almost every pull request.

The name comes from [moatless-tools](https://github.com/aorwall/moatless-tools),
an earlier research project on agent-based code editing. This is a separate
codebase that runs existing agents rather than its own.

## License

[Apache License, Version 2.0](LICENSE).

## Third-party software and trademarks

The sandbox images install third-party agent CLIs unmodified from their
publishers, among them Claude Code (proprietary, © Anthropic PBC; use is
subject to Anthropic's Legal Agreements, and each user signs in with their own
credentials) and OpenAI Codex (Apache-2.0). The web UI is an unofficial fork of
T3 Code (MIT, © 2026 T3 Tools Inc.). [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
lists each component and its license.

Claude Code is a trademark of Anthropic PBC, Codex of OpenAI, and T3 Code of
T3 Tools, Inc. Moatless is not affiliated with, endorsed by or sponsored by any
of them.

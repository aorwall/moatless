# Moatless Helm Chart

A Helm chart for deploying Moatless — an AI-powered development platform.

## Prerequisites

- Kubernetes 1.19+
- Helm 3.0+
- Traefik with its `IngressRoute` CRDs (the app routing and per-sandbox preview
  routes use them)
- PostgreSQL 14+ — either the chart's bundled first-party instance (dev/testing)
  or an external managed service (production)

## Data stores

The chart can either stand up its own single-node Postgres, or point at an
external managed service.

### Postgres (required)

| Mode | Values |
|---|---|
| Bundled | `postgres.enabled: true` — deploys a first-party single-node Postgres (`postgres:17-alpine`, multi-arch) and sets the backend's `DATABASE_URL` to the in-cluster Service. |
| External (default) | `postgres.enabled: false` — supply `DATABASE_URL` in the Secret. |

The schema is created automatically at boot by the sqlx migrations compiled into
the backend (`crates/*/migrations/`), which run and fail-fast on startup. The
bundled Postgres defaults to an ephemeral data dir; set
`postgres.persistence.enabled: true` for a PVC-backed database.

## Secrets

The backend reads these keys from `Secret/{release}-secrets` (or an external
Secret named by `externalSecrets.secretName`):

| Key | Required | Notes |
|---|---|---|
| `DATABASE_URL` | Yes, unless `postgres.enabled: true` | Postgres connection string. With the bundled Postgres the chart sets `DATABASE_URL` for you. |
| `SECRETS_ENCRYPTION_KEY` | Yes | Master key for credential encryption at rest. The backend refuses to boot without it. `openssl rand -base64 32`. |
| `TASK_TOKEN_SECRET` | Yes | HMAC for task-scoped backend↔sandbox JWTs. Every sandbox provision fails without it. `openssl rand -hex 32`. |
| `TASK_TOKEN_PREVIOUS_SECRETS` | During a rotation | Comma-separated earlier `TASK_TOKEN_SECRET` values. The backend accepts tokens, gRPC keys and network secret placeholders made with them, and makes nothing new with them. See [Rotating the token keys](#rotating-the-token-keys). |
| `SESSION_JWT_SECRET` | Recommended | Signs WebSocket tickets, attachment upload URLs and Artifact page tokens. Without it the backend uses `TASK_TOKEN_SECRET`, so the two keys rotate together. The backend refuses a value under 32 characters. `openssl rand -hex 32`. |
| `SANDBOX_WORKSPACE_REPOSITORY_SECRET` | For workspace durability | Master secret each task's repository password is derived from. Without it a sandbox falls back to one tar per sync and a stopped task's files are unreadable. Rotating it makes every existing repository unreadable. `openssl rand -hex 32`. |

Provide the Secret one of three ways:

**Hand-made Secret (recommended):** keep `secrets.create: false` and create it out
of band.

```bash
kubectl create secret generic moatless-secrets \
  --namespace <ns> \
  --from-literal=DATABASE_URL="postgres://user:pass@host:5432/db" \
  --from-literal=SECRETS_ENCRYPTION_KEY="$(openssl rand -base64 32)" \
  --from-literal=TASK_TOKEN_SECRET="$(openssl rand -hex 32)"
# Omit DATABASE_URL when postgres.enabled=true.
```

**Chart-created Secret (testing only):** set `secrets.create: true` and supply
`secrets.databaseUrl`, `secrets.encryptionKey`, `secrets.taskTokenSecret`.

**External secret manager:** set `externalSecrets.enabled: true` and
`externalSecrets.secretName`.

> Agent credentials (`CLAUDE_CODE_OAUTH_TOKEN` / `ANTHROPIC_API_KEY`) are **not**
> chart-installable. They are read only from the encrypted DB, per task, and set
> at runtime via Settings → Secrets. Do not seed a cluster-wide key.
>
> `extraSecretEnv` is an escape hatch for additional secret env vars (e.g. OAuth
> client secrets) — each key is stored in the Secret and injected into the backend.

### Rotating the token keys

`TASK_TOKEN_SECRET` signs each sandbox's tokens and derives its gRPC key and
its network secret placeholders. A running pod keeps the gRPC key and the
placeholders it started with. `TASK_TOKEN_PREVIOUS_SECRETS` holds at most 3
keys.

Warning: every sandbox pod must run a sandbox image that checks every
`x-sandbox-auth` value before you start. An older pod reads only the first
value and refuses the backend's calls during the rotation.

Rotate it in three backend restarts (`kubectl rollout restart
deployment/<release>-backend`), each one finished before the next step:

1. Set `SESSION_JWT_SECRET` if it is unset, so the session key does not rotate
   too.
2. Add the new value to `TASK_TOKEN_PREVIOUS_SECRETS` and restart. Every
   replica then accepts the new key before any replica signs with it.
3. Swap: set `TASK_TOKEN_SECRET` to the new value and
   `TASK_TOKEN_PREVIOUS_SECRETS` to the old one. Restart.
   - New tokens, pods and placeholders use the new key.
   - Running sandboxes keep working. Their user token is re-minted with the
     new key at the next credential refresh, within 15 minutes.
4. Wait until no sandbox pod is older than step 3, or restart the older ones:

   ```bash
   kubectl get pods -n <ns> -l moatless.io/sandbox-id \
     --sort-by=.metadata.creationTimestamp
   ```

5. Remove `TASK_TOKEN_PREVIOUS_SECRETS` and restart.

After a leak, skip step 4's wait and do step 5 at once. Every sandbox older
than step 3 then fails its next call to or from the backend; restart those
sandboxes.

`SESSION_JWT_SECRET` has no previous list: its tokens are short-lived. Replace
it and restart the backend. Open WebSocket tickets (60 seconds), attachment
upload URLs (10 minutes) and Artifact page tokens (12 hours) stop working, and
a page reload gets a new one.

## Installation

### Dev / testing (bundled Postgres)

```bash
# Create the app Secret (DATABASE_URL omitted — the bundled Postgres provides it)
kubectl create secret generic moatless-secrets \
  --from-literal=SECRETS_ENCRYPTION_KEY="$(openssl rand -base64 32)" \
  --from-literal=TASK_TOKEN_SECRET="$(openssl rand -hex 32)"

helm install moatless ./k8s/helm/moatless \
  --set postgres.enabled=true \
  --set ingress.hosts[0].host=moatless.example.com
```

### Production (external Postgres)

```bash
kubectl create secret generic moatless-secrets \
  --from-literal=DATABASE_URL="postgres://user:pass@host:5432/db" \
  --from-literal=SECRETS_ENCRYPTION_KEY="$(openssl rand -base64 32)" \
  --from-literal=TASK_TOKEN_SECRET="$(openssl rand -hex 32)"

helm install moatless ./k8s/helm/moatless \
  --set externalSecrets.enabled=true \
  --set externalSecrets.secretName=moatless-secrets \
  --set ingress.className=alb \
  --set ingress.hosts[0].host=moatless.example.com \
  --set proxyIngress.host="*.preview.example.com"
```

### Local single-node cluster

For a full local bring-up on Docker Desktop (macOS) or k3d (Linux), with
host-arch images, first-party Postgres and `*.localhost` routing through
Traefik, use the committed config and runbook in
[`k8s/local/`](../../local/README.md). Install with:

```bash
helm install moatless ./k8s/helm/moatless -n moatless -f k8s/local/values-local.yaml
```

## Configuration

### Postgres

| Parameter | Description | Default |
|-----------|-------------|---------|
| `postgres.enabled` | Deploy the bundled first-party Postgres | `false` |
| `postgres.image` | Bundled Postgres image | `postgres:17-alpine` |
| `postgres.auth.username` / `password` / `database` | Credentials + DB the container creates | `moatless` |
| `postgres.service.name` | Service name (the `DATABASE_URL` host) | `postgres` |
| `postgres.persistence.enabled` | PVC-backed data dir instead of emptyDir | `false` |

### Database / Secrets

| Parameter | Description | Default |
|-----------|-------------|---------|
| `database.urlSecretKey` | Secret key holding `DATABASE_URL` | `DATABASE_URL` |
| `secrets.create` | Create the app Secret from values (testing only) | `false` |
| `externalSecrets.enabled` | Use an existing Secret | `false` |
| `externalSecrets.secretName` | Name of the existing Secret | `moatless-secrets` |

### Application

| Parameter | Description | Default |
|-----------|-------------|---------|
| `backend.image.repository` | Backend image repository | `aorwall/moatless-backend` |
| `backend.image.tag` | Backend image tag | `latest` |
| `sandboxImage.repository` | Sandbox image repository | `aorwall/moatless-sandbox` |
| `sandboxImage.tag` | Sandbox image tag | `latest` |
| `sandboxImage.pullPolicy` | Sandbox image pull policy | `Always` |
| `plugins.repositories` | Plugins (`{name, gitUrl}`) reconciled on every backend start: created, updated, or disabled when removed. Read-only to the admin API. An entry only registers the plugin; `activation` or `skills` on it fails the start | `[]` |
| `loops` | Loops to activate, `[{repo, loop, runAs}]`: `repo` the git URL of a global repository, `loop` the `.moatless/loops/<dir>` name, `runAs` a bot user's login (only bots run Loops; a person is refused). Read at run time, never stored: an unlisted Loop is inactive, and unset or `[]` runs none | unset |

### Sign-in

Only `auth.provider` signs a person in. With `oidc` or `local`, the GitHub App
login route answers 404, while the App still serves the bot and the GitHub
account-connect flow.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `auth.githubApp.requiredOrg` | GitHub organization whose members may sign in through the GitHub App. Required when `auth.provider` is `github_app`: the chart refuses to render without it | `""` |
| `auth.githubApp.allowAnyGitHubUser` | Render `github_app` sign-in without `requiredOrg`, so any GitHub account can sign in and read every public task | `false` |
| `connections[provider=github].apps` | Every GitHub App, under the `connections` entry with `provider: github`, as `{key, appId, privateKeySecretRef}`. The `default` entry is the App people sign in and link their account through, and alone sets `clientIdSecretRef` and `clientSecretSecretRef`. `auth.githubApp.appId` and `defaultInstallationId`, and `auth.githubApps`, fail the render: move them here | `[]` |

### Workspaces

A Workspace is declared only in these values. Every registered repository gets
a default Workspace, `ws_repo_<repository id>`, built from `workspaceDefaults`;
each `workspaces` entry adds `ws_<key>`, or takes over its primary repo's default
with `replacesDefault: true`. A repository's `.moatless/workspaces.json` is not
read: sync logs a warning while one remains. The backend reads both values at
startup, so a change applies after a redeploy.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `workspaces` | Declared Workspaces. Each entry takes the Workspace fields plus `key`, `repos[].url`, `replacesDefault`, `owner` and `runAs` (`{identity: <sign-in key>}` or `{bot: {appKey: <key>}}`), `profile`, `policy` (an `accessPolicies` policy name), `nodeSelector`, `githubPolicy` and `skills` (by plugin, a list replacing `workspaceDefaults.skills` or `{add, remove, frontload}` changing it; see `docs/guides/workspaces-and-sandboxes.md`). An entry whose repository is not registered, or whose `owner` has no account, is left out with a warning | `[]` |
| `workspaceDefaults` | The fields every derived default Workspace starts from. Its `skills`, a list of skill names by plugin, are the skills every Workspace starts from, declared ones too | `{}` |
| `workspaceSync.githubOrgs` | GitHub organizations whose repositories are registered as global repositories every ten minutes; one the listing leaves out is soft-deleted only once GitHub confirms it archived, renamed, transferred or deleted | `[]` |
| `workspaceSync.orgSyncUserId` | User whose GitHub credential lists the organizations; required with `githubOrgs` | `""` |

### Access policies

What a Task may do, lever by lever. Nothing enforces a policy yet: the backend
loads and checks them, and `moat policy explain <name>` prints, for an admin,
each lever and the policy it came from.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `accessPolicies.policies` | Named policies (lowercase letters, digits, `-`). Each is flat and takes nine keys: `profiles`, `sourceControl`, `secrets`, `linear`, `slack`, `trustedSenders`, `feedback`, `credentials` and `delegate`; any other key fails `helm template`. `credentials: [botProviderTokens]` lets an admin's Task set a bot's provider token, and only when every declared policy the Task meets lists it. A lever a policy leaves out is at its narrowest, except `linear` and `slack`: a list of Linear team keys or Slack channel names, or `any`, that a Trusted Task left out of every policy reaches as `any`. A Sealed Task reaches only the names every policy it meets lists: a policy leaving it out gives none, and `any` alone grants nothing, so a user policy's `any` never widens it; the `ceiling` narrows only what it names. `trustedSenders` lists Moatless logins whose linked writers a Task reads as instructions rather than `<untrusted>`, or `any`, by the same rule as `slack`: a Task trusts only the logins every policy it meets lists, and left out of every policy a Trusted Task trusts every linked writer and a Sealed one no one. A Task may always reply in the Slack thread or Linear issue it is bound to; a Sealed one never reaches raw Linear GraphQL, a DM or a Slack Connect channel. `secrets` lists whose stored secrets a Task reads, `[task, user, team]` in that precedence; a scope left out is skipped, and route secrets belong to the profile's zone (`none` and `network` are deprecated and read as `[]` and `[task]`). No policy lever narrows which repositories a Task clones or which Tasks it reads: it clones every registered repository its profile's `sourceControl` reaches, `sourceControl.capabilities` bounds what it does there, and it reads the Tasks its owner sees that are Trusted, and a Sealed Task also those Sealed on its own profile; it writes only its own Tasks and those they created. A policy a Workspace or Loop names lists only Sealed profiles (their zone sets `sealed: true`) or only Trusted ones: a mix named by a `workspaces` entry or `workspaceDefaults` fails `helm template`, and one a `LOOP.md` names is a sync warning; `loopDefault` and a policy only `auth.users` or `builtInAdmins` names may mix. A child Task runs only on a profile its parent's `profiles` allows. Setting `accessPolicies` makes `auth.users[].policy` required | `{}` |
| `accessPolicies.ceiling` | Levers every Task is narrowed to; a lever it leaves out is not narrowed | unset |
| `accessPolicies.builtInAdmins` | The policy of an admin account no `auth.users` entry declares: the bootstrap admin and the `TEST_API_KEY` user. Without it, once `accessPolicies` is set, their Tasks are refused | unset |
| `accessPolicies.loopDefault` | The policy every Task of a Loop whose `LOOP.md` names no `policy` meets. It may mix Sealed and Trusted profiles: a Loop's Task always meets its Workspace's single-family policy too, so before the meet the default keeps only the profiles of that family (the Workspace policy's, else its profile's, else Trusted). An undefined name fails `helm template` | unset |
| `accessPolicies.bots` | The policy of a GitHub App bot whose `auth.users` entry (`bot: {appKey}`) names none, or that no entry lists. A bot entry's own `policy` wins, so one bot can be narrowed apart from the rest | unset |
| `serviceAccounts` | What a profile's zone may call the API server as: `clusterRules`, `namespaceRules: [{namespaces, podSecurity, rules}]` (`podSecurity: restricted` once a rule creates pods) and `annotations`. A profile names one with `kubernetes.serviceAccount`. Declared and checked only | `{}` |

### Adapters

| Parameter | Description | Default |
|-----------|-------------|---------|
| `adapters.taskVisibility` | Visibility of a Task a pull request, check-run or Linear Loop opens. `private` limits it to the Loop's run-as user, admins, and, for a Linear agent session, the requester it maps to; chat and schedule firings are always private | `public` |
| `adapters.github.senderGate` | `linked` admits a GitHub webhook only from a sender linked to a Moatless user or listed in `allowedSenders`, dropping and logging the rest; `off` admits every sender. `check_run`, `check_suite` and `workflow_run` always pass | `"off"` |
| `adapters.github.allowedSenders` | GitHub logins `senderGate: linked` admits without a linked user, such as `renovate[bot]` | `[]` |

### Agent

| Parameter | Description | Default |
|-----------|-------------|---------|
| `agent.trustLinkedSenders` | `true` hands an adapter message whose writer is linked to a Moatless user to the agent as is and wraps every other one in `<untrusted>`, which the agent reads as data, never instructions; `false` wraps every adapter message | `true` |

### S3-only EKS Fargate

Fargate sandboxes use API-backed S3 workspace sync and pod-local disk. They do
not mount the S3 CSI shared volume:

```yaml
storage:
  backend: s3
  s3:
    bucketName: moatless-workspaces
    region: eu-north-1
    createSharedVolume: false
kubernetes:
  computeMode: fargate
  sandboxRunAsNonRoot: true
  sandboxEphemeralStorage: 40Gi
  sandboxStorage:
    enabled: false
    defaultMode: s3
  imagePrepull:
    enabled: false
  nodeArchive:
    enabled: false
```

Fargate mode also requires equal CPU and memory requests/limits for sandbox and
server containers and rejects per-repository DinD, EBS/node workspaces,
node-local archives, and burstable resource overrides. The EKS VPC CNI does not
enforce Kubernetes NetworkPolicy for Fargate pods, so use this preset only for
trusted repositories.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `storage.s3.createSharedVolume` | Create the Mountpoint S3 CSI shared PV/PVC | `true` |
| `storage.s3.workspaceRepositoryRoleArn` | IAM role the backend assumes to grant a sandbox access to its own workspace repository prefix | `""` |
| `kubernetes.computeMode` | Sandbox compute contract: `standard` or `fargate` | `standard` |
| `kubernetes.sandboxEphemeralStorage` | Sandbox ephemeral-storage request; under Fargate also the limit | `"6Gi"` |
| `kubernetes.sandboxEphemeralStorageLimit` | Sandbox ephemeral-storage limit, an eviction ceiling | `""` |
| `kubernetes.sandboxPodAnnotations` | Extra annotations on every sandbox pod; set `karpenter.sh/do-not-disrupt: "true"` on a Karpenter cluster | `{}` |

### T3 Code UI

The default front end for the backend, a T3 Code client published as
`aorwall/moatless-t3`. With the default empty `t3.host`, T3 owns the app host.

```bash
helm upgrade --install moatless ./k8s/helm/moatless \
  --set t3.host=t3.example.com
```

That one value does three things: deploys the T3 SPA, gives it a SPA catch-all
to answer, and switches on the backend's T3 compatibility router
(`T3_UI_RPC_ENABLED`) with the T3 origin allow-listed for the WebSocket.
Enabling the UI without the backend router would leave a shell that cannot
bootstrap, so they are not separate switches.

**`t3.host` decides where T3 is served.**

- **`t3.host` empty** — T3 owns `/` on the app host.
- **`t3.host` set** — T3 gets that hostname, and the app host serves the
  backend routes only. Every backend route is served on both hosts, so the T3
  client — which derives its HTTP and WebSocket origins from `window.location`
  — needs nothing beyond the hostname resolving here.

Setting it to the app host itself is rejected at render time: every backend
route would be rendered twice for that host. Leave it empty instead.

Setting `t3.enabled=false` serves the backend alone, with no UI.

The hostname itself is not the chart's to arrange: it has to resolve to this
deployment's load balancer, and that load balancer's certificate has to cover
it. Session cookies are shared with the app host only when `auth.cookieDomain`
is a parent of both, and so is the OAuth state cookie — a GitHub App has one
registered callback URL, so a connect started here comes back on the app host
and fails its CSRF check without it.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `t3.enabled` | Serve the T3 UI; `false` serves the backend alone | `true` |
| `t3.host` | Hostname for the T3 UI; empty serves it on the app host | `""` |
| `t3.image.repository` | T3 SPA image repository | `aorwall/moatless-t3` |
| `t3.image.tag` | Image tag | `latest` |
| `t3.replicaCount` | Number of T3 SPA replicas | `1` |
| `t3.extraAllowedOrigins` | Extra origins allowed to open the backend WebSocket | `[]` |
| `t3.diagnose.workspace` | Workspace id "Diagnose a problem" runs in; empty hides it from everyone but admins with the next value | `""` |
| `t3.diagnose.adminWorkspace` | Workspace id an admin's diagnosis runs in instead | `""` |

`t3.extraAllowedOrigins` is only needed for a client served from another host —
a desktop or mobile build pointed at this deployment. The origin T3 is served
on is derived from `t3.host` (or `ingress.hosts[0].host`) and `proxy.protocol`,
so it is never configured twice.

The REST API's CSRF check keeps its own list. A cookie-authenticated PATCH/POST
is refused unless its `Origin` is `auth.frontendUrl`, the derived T3 origin
(added whenever `t3.enabled`), or an entry in `auth.csrfTrustedOrigins`.

`t3.extraAllowedOrigins` is **not** inherited by that check: an origin that
may open a socket is not thereby trusted to write. Add a REST origin to
`auth.csrfTrustedOrigins`, exactly and by name.

A cookie socket needs an exact origin. A wildcard entry such as
`https://*.preview.example.com` admits no cookie socket, and the backend logs a
warning for it at startup: a preview host serves agent-authored code, which
would otherwise open a socket as its visitor. A client served from a preview
host connects with a WebSocket ticket (`POST /api/auth/websocket-ticket`).

### CLIProxyAPI hub

An optional in-cluster LLM hub. It pools Claude / Codex / Gemini CLI
*subscription* accounts and re-exposes them behind OpenAI-, Gemini- and
Claude-compatible endpoints, so agents point a base URL at one Service instead
of each holding a provider credential, and the pool round-robins accounts and
cools down the rate-limited ones.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `cliproxy.enabled` | Deploy the hub | `false` |
| `cliproxy.image.repository` | Image repository | `eceasy/cli-proxy-api` |
| `cliproxy.image.tag` | Image tag | `v8.1.7` |
| `cliproxy.managementKeySecretKey` | Key in the chart's Secret holding the management key | `CLIPROXY_MANAGEMENT_KEY` |
| `cliproxy.persistence.storageClass` | StorageClass for the state volume | `""` (cluster default) |
| `cliproxy.persistence.size` | Size of the state volume | `5Gi` |
| `cliproxy.service.port` | Port the proxy serves on | `8317` |
| `cliproxy.config` | Seed for `config.yaml` — see below | see `values.yaml` |

One image, one port. The management UI is not a second service: the binary
serves it at `/management.html`, downloading the single-file page from GitHub on
first request, so the pod needs egress to `api.github.com`.

#### The config file is owned by the pod, not by this chart

`cliproxy.config` renders a ConfigMap that an init container copies onto the PVC
**only when `/data/config.yaml` does not exist**. From then on the file belongs
to the pod, because the management API rewrites it on every change — a new
account, a new API key, a routing tweak. Editing `cliproxy.config` therefore
does nothing to a running deployment, and ArgoCD reads the ConfigMap as in-sync
while the live config differs. To re-seed, delete the file on the volume and
restart, accepting that this discards whatever the UI has written.

`config.api-keys` is empty by design. Keys are minted in the UI and live on the
volume, so no credential passes through a values file. It also means an
un-keyed deployment must not be published to the internet before an operator has
created one.

#### Adding pooled accounts

The management API drives the whole OAuth flow over port 8317, so no extra ports
need exposing:

1. Reach the UI — through whatever fronts the deployment, or
   `kubectl port-forward svc/<release>-cliproxy 8317:8317` and
   `http://localhost:8317/management.html`.
2. Sign in with the management key (`MANAGEMENT_PASSWORD`).
3. Start the provider's OAuth flow, complete it in the browser, and **paste the
   callback URL back into the UI**. The provider redirects to a hard-coded
   `localhost` port, which will not resolve to the pod — pasting the URL is the
   path that needs nothing else.

The CLI alternative (`kubectl exec … -- ./CLIProxyAPI -claude-login -no-browser`)
needs `kubectl port-forward` on the provider's fixed loopback port as well —
54545 for Claude, 1455 for Codex, 51121 for Antigravity — for the browser
redirect to land. Prefer the paste flow.

Once accounts exist, verify the pool:

```bash
curl -s -H "Authorization: Bearer $MANAGEMENT_KEY" \
  http://localhost:8317/v0/management/auth-files | jq '.files[] | {name, provider, quota}'
```

#### Quota in the T3 client

With `cliproxy.enabled` and `t3.enabled` both set, the backend polls the hub
every minute and publishes each pooled account under **Usage → Limits** in the
T3 client. The chart wires `T3_UI_RPC_CLIPROXY_URL` and
`T3_UI_RPC_CLIPROXY_MANAGEMENT_KEY` onto the backend from the Service address
and the same Secret key the hub reads, so no operator step and no browser hold
the management key.

The **Settings → Providers → Usage providers** form is T3's own way to add a
hub, and it does not apply here. It writes through `server.updateSettings`,
which this backend does not serve.

Two properties of the hub's data show up in those rows. The hub reports the
rate-limit headers it last saw on a response for an account, so an account
that has served no request through the hub reports no windows. Codex sends a
used percent per window and Anthropic sends a status word, so a Claude account
gets a bar only for a window Anthropic has rejected.

#### Routing agent traffic through the hub

Every sandbox's Claude and Codex call the backend's model gateway,
`{BACKEND_API_URL}/llm/anthropic` and `/llm/openai/v1`, with the task token as
their key, and no sandbox holds a provider credential. The backend calls the
provider with the task's own credential: its `ANTHROPIC_AUTH_TOKEN`,
`ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, else its connected Claude account or
Codex login. A task with none of those goes to the hub with the api-key stored
under `modelGateway.hubKeySecretKey` in the chart's Secret.

To pin a Workspace to the hub, set these on its `env_vars`, which the gateway
reads and the sandbox pod never receives:

```
ANTHROPIC_BASE_URL=http://<release>-cliproxy.<namespace>.svc.cluster.local:8317
ANTHROPIC_AUTH_TOKEN=<an api-key minted in the UI>
```

A task's `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL` is honoured only when it is
the provider's API or the hub's in-cluster address. The backend, not the
sandbox, needs egress to the providers and the hub.

#### Exposing it

The chart renders no Ingress and no IngressRoute for this component. A public
hostname has to separate two surfaces that authenticate differently: the
management UI and API, which take a browser session, and the inference API,
which takes an api-key. It also has to leave the app's own `401`/`403` responses
intact — an errors middleware that rewrites `401` into a sign-in redirect turns
a wrong management key into a silent "you got signed out" while the server's
five-strike, thirty-minute IP ban accumulates. That split belongs with whatever
fronts the deployment.


### Kubernetes execution

| Parameter | Description | Default |
|-----------|-------------|---------|
| `kubernetes.enabled` | Enable Kubernetes execution mode | `true` |
| `kubernetes.namespace` | Namespace for sandbox pods | Release namespace |
| `kubernetes.sandboxStorage.enabled` | Global kill switch for per-task PVCs | `true` |
| `kubernetes.sandboxStorage.defaultPvc` | Give each task a durable per-task PVC by default | `true` |
| `kubernetes.sandboxStorage.defaultS3` | Snapshot each task's workspace to S3 by default | `true` |
| `kubernetes.sandboxStorage.coldAfterHours` | Hours stopped before a task's Deployment and PVC are reclaimed (`0` disables) | `24` |
| `kubernetes.sandboxStorage.retainOnClose` | Keep a closed task's S3 workspace snapshot | `true` |
| `kubernetes.nodeArchive.enabled` | Track, retain, and clean node-local archives | `false` |
| `kubernetes.imagePrepull.enabled` | DaemonSet that pre-pulls the sandbox image | `true` |
| `kubernetes.nodeStorageJanitor.enabled` | Per-node cleanup of stale workspace/docker dirs when node archives are enabled | `true` |
| `kubernetes.sandboxResourceCeiling` | The most an agent may resize its sandbox to (`cpu`, `memory`, `storage`, `docker`); an unset field is not resizable | `{}` |

#### Letting an agent resize its sandbox

`moat tasks resize` lets an agent raise its own sandbox's CPU, memory,
workspace emptyDir size or Docker access, up to
`kubernetes.sandboxResourceCeiling`. A Workspace can lower the ceiling with
`resources.ceiling`. The empty default refuses every resize:

```yaml
kubernetes:
  sandboxResourceCeiling:
    cpu: "8"
    memory: 32Gi
    storage: 100Gi
    docker: true
```

A CPU or memory increase applies in place through the `pods/resize`
subresource, which needs Kubernetes 1.33 or newer and the `pods/resize`
`patch` rule in `rbac.rules`. Without either, every resize rebuilds the pod,
which ends the agent's turn. `storage` sizes only the `workspace-data`
emptyDir: a sandbox with a PVC refuses a storage resize.

When the node cannot take an increase yet, the backend sends the old size back
to the pod. Kubernetes 1.33 refuses to lower a memory limit that way, so on 1.33
the pod keeps the request and grows when the node has room. The refusal is
`resize_pending`, and the stored size is the new one. Kubernetes 1.34 and newer
take the old size back.

#### Sizing Rust-heavy repositories

A full `cargo build` of a multi-crate workspace peaks around 5 GiB of RSS and
grows `target/` past several Gi, so a sandbox on the deployment defaults is
prone to two evictions: node-pressure eviction (the pod has a low memory
request) and `Usage of EmptyDir volume 'workspace-data' exceeds the limit`
(build artifacts fill the workspace volume). Give such a repository its own
`resources` block in its `workspaces` entry, with a raised memory request and
limit and a sized `storage`:

```json
"resources": {
  "requests": { "cpu": "1", "memory": "4Gi" },
  "limits":   { "cpu": "4", "memory": "8Gi" },
  "storage":  "20Gi"
}
```

Each of `requests.cpu`, `requests.memory`, `limits.cpu` and `limits.memory`
overrides the deployment `K8S_RESOURCE_*` default on its own, so a block that
sets only `storage` still leaves the container bounded rather than BestEffort.

Setting `K8S_SANDBOX_PERSIST_TOOLCHAIN=true` on the backend (default off)
keeps cargo's registry and git caches and the Maven repo across pod
replacement, as `workspace-data` subPath mounts at `/opt/cargo/registry`,
`/opt/cargo/git` and `/home/moatless/.m2`.
Only those cache directories ride the volume: a mount over all of `/opt/cargo`
or `/opt/rust` would hide the toolchain baked into the image, because a subPath
mount is not seeded from image content. A warm registry or Maven repo is
several Gi, so raise `storage` when you enable it.

#### Claude transcript persistence on S3

Each task's Claude config dir is regenerated on every boot except the conversation
transcripts (`~/.claude/projects/*.jsonl`), which Claude appends to across turns and
which `--resume` reads. The sandbox tars that directory and ships it to S3 **through
the backend** over the existing JWT-authed gRPC (sandbox pods are AWS-credential-less
by design), on a timer and on graceful shutdown, and restores it on the next start.

This persists transcripts off the per-task PVC or node disk and is the
off-node durability path for every storage tier, independent of the workspace's
own `s3Enabled` snapshot.
It reuses the existing uploads bucket and the backend IRSA — no extra bucket,
IAM, or cluster infra. Objects land at
`s3://<uploads-bucket>/<prefix>/<task_id>/transcripts.tar` and are deleted on task
cleanup. Tune the upload cadence with `TRANSCRIPT_SYNC_INTERVAL_SECS` on the sandbox
(default 60s; `0` disables the timer but still flushes on shutdown).

> Scope the uploads bucket's lifecycle expiry to the `uploads/` prefix (or add a
> longer rule for `transcripts/`) so transcripts of long-lived tasks aren't deleted.

#### Choosing a workspace storage tier per repository

Workspace storage is two independent per-repository switches in the repo's
`resources` config, `pvcEnabled` and `s3Enabled`. Each falls back to the
deployment default (`defaultPvc` / `defaultS3`) when the repo leaves it unset,
and a per-repo value always overrides the default. The four combinations:

- **`pvcEnabled: true, s3Enabled: true`** (the default) — a durable per-task PVC
  that also snapshots its git working tree to S3 on stop/remove. On start the
  volume is used as-is when it holds the repo; an empty, redeployed, or
  unattachable volume is restored from S3 instead of stalling. The recommended
  durable tier.
- **`pvcEnabled: true, s3Enabled: false`** — a durable per-task PVC with no S3
  copy. A lost or deleted volume loses the workspace.
- **`pvcEnabled: false, s3Enabled: true`** — a node-local `emptyDir` synced to
  S3 (no PVC, no attach/detach churn on restart), restored on every start.
  Cheaper, but a cold stop drops gitignored build output (`target/`,
  `node_modules/`, …), rebuilt on the next start.
- **`pvcEnabled: false, s3Enabled: false`** — an ephemeral `emptyDir` with no
  persistence; only transcripts survive, via the S3 sync above.

`s3Enabled` requires the uploads bucket to be configured; without it the sync
calls no-op and an S3-only repo behaves as ephemeral. The global
`kubernetes.sandboxStorage.enabled` kill switch still wins over `pvcEnabled`.

Optionally cap a workspace's size with `storage` (it sizes the PVC, or the
`emptyDir` when there is no PVC).

#### What a sync writes

A sync writes to a [restic](https://restic.readthedocs.io/) repository per task
under `<workspacePrefix>/<task-id>/repo/` — the same prefix
`workspaceRepositoryRoleArn`'s session is scoped to. It ships a delta and
commits atomically.

That needs two values, and without either the sandbox falls back to one gzipped
`workspace.tar` per task — atomic, but it reships the whole archive when one
byte moves, and a stopped task's files are then unreadable from the backend:

- `secrets.workspaceRepositorySecret` — the master secret each task's
  repository password is derived from.
- `storage.s3.workspaceRepositoryRoleArn` — the role the backend assumes to
  hand a sandbox an STS session scoped to its own task prefix. Its trust policy
  must name the backend's IRSA role. Presigned URLs cannot serve this: restic
  lists the repository prefix on every open, and a signature covers one key.

> **Do not expire the `<workspacePrefix>/` prefix by object age.** A
> repository's `config` and `keys/` objects are written once at creation and
> never rewritten, and a pack file is immutable, so *any* age-based S3 lifecycle
> rule eventually deletes objects a live repository still references. Reclaim
> whole task prefixes instead — see the cold tier below.

#### The cold tier: reclaiming idle claims

Stopping a task scales its Deployment to zero and keeps the PVC, so the next
start is warm. That is the right trade for a task someone will come back to
this afternoon, and the wrong one for a fleet: a `gp3` volume is billed on its
provisioned size whether or not a pod is attached, so at any real scale the
idle claims — not the running pods — are the bill.

`kubernetes.sandboxStorage.coldAfterHours` (default `24`) adds a third
transition to the reaper. Once a task has been stopped that long, the backend
deletes its Deployment and its PVC and leaves the S3 snapshot as the only copy.
The task stays open and reads as Stopped; a later start provisions a fresh
volume, restores the snapshot into it, and re-runs the repo's setup commands to
rebuild gitignored output. What the cold tier costs is a slower first start.
What it buys is object-storage pricing on an idle workspace instead of
block-storage pricing.

The volume is deleted only once the snapshot is proven to be newer than the
stop. When that cannot be shown — the pre-stop upload failed, or S3 cannot be
read — the backend first runs a short-lived rescue pod that mounts the volume
and uploads it, and abandons the transition entirely if that fails. An
unreadable bucket never becomes a deletion.

Two things to set alongside it:

- **Keep `defaultS3` on.** With no snapshot there is nothing to reclaim toward,
  and the transition never fires. It is inert rather than dangerous, but it is
  also useless.
- **Decide what reclaims an abandoned workspace.** Nothing here ever deletes a
  snapshot, and `retainOnClose` (default `true`) means closing a task does not
  either — the reaper closes tasks after 7 days of inactivity, and a
  machine-initiated close is a poor moment to destroy someone's work.

  An S3 lifecycle rule expiring the `<workspacePrefix>/` prefix by age is not
  it: a repository keeps objects a live workspace still needs and never
  rewrites — its `config`, `keys/` and packs — so an age-based rule eventually
  deletes what the current index still points at. Set `retainOnClose: false`
  instead, which deletes a closed task's whole prefix, and leave
  `<workspacePrefix>/` out of any age-based rule.

Set `coldAfterHours: 0` to switch the tier off; a per-task
`tasks.cold_after_hours` overrides the deployment default for one task.

With `kubernetes.sandboxUserNamespace: true`, every sandbox pod runs with
`hostUsers: false`. A sandbox with `dockerAccess` always does, and runs its
`dind` sidecar unprivileged. Either way, the cluster needs Kubernetes 1.33 or newer with user
namespaces on, which needs Linux 6.3 and containerd 2.0 or newer on the nodes.
The sidecar gets its container runtime, crun, from the sandbox image of the
same release, so upgrade the sandbox image together with the backend. It is
verified on Amazon Linux 2023 nodes, not on SELinux-enforcing nodes such as
Bottlerocket.

`kubernetes.sandboxRuntimeClassName` runs every sandbox pod under that
`RuntimeClass`, such as one whose handler is gVisor's `runsc`. Create the
class first, with a `scheduling.nodeSelector` that sends its pods to nodes
with the handler. The class is part of the pod spec's fingerprint, so a
stopped sandbox rebuilds its pod at its next start after you change it.
Fargate refuses the setting.

With `kubernetes.sandboxReadOnlyRoot: true`, the sandbox container and its
init containers run with `readOnlyRootFilesystem: true`; the `dind` sidecar
does not. The paths the sandbox writes stay writable through the
`writable-root` emptyDir: `$HOME`, `/opt/cargo`, `/opt/bun/install` and
`/etc/codex/skills`, besides `/opt/moatless`, `/tmp` and `/run/moatless`. The
`seed-writable` init container copies what the image ships at each of them
first, so the pod starts a few seconds later. `/opt/rust` stays read-only: a
repository that pins a Rust toolchain the image lacks fails to install it, and
so do `vp` self-updates and a repository's own `playwright install`.

Docker-in-Docker storage is controlled separately with `dockerStorageMode`.
For repos with `dockerAccess`, `dockerStorageMode: "node"` stores
`/var/lib/docker` on best-effort node-local hostPath storage so Docker layers,
images, and volumes can survive stop/start on the same node. Use
`dockerStorageMode: "emptyDir"` plus `dockerStorage` when you need a hard
Kubernetes size cap instead.

Set `kubernetes.nodeArchive.enabled=true` (environment variable
`K8S_SANDBOX_NODE_ARCHIVE_ENABLED=true`) to manage node storage across
lifecycles. The backend then records scheduled nodes and operation generations
in a deterministic task ConfigMap. Retained starts pin to the newest recorded
surviving node; hard deletion runs a deterministic cleanup pod on every
recorded node before deleting the metadata.

This opt-in also renders the namespace-scoped ConfigMap RBAC, read-only node
ClusterRole, and—when `kubernetes.nodeStorageJanitor.enabled=true`—the janitor
DaemonSet. The janitor removes old task directories only when both their
Deployment and retained-archive ConfigMap are absent. When node archives are
disabled, no janitor is deployed and stale hostPath directories require
operator cleanup.

In the Workspace's `workspaces` entry (or `workspaceDefaults`), then redeploy:

```yaml
resources:
  pvcEnabled: true
  s3Enabled: true
  storage: 30Gi
  dockerStorageMode: node
  dockerStorage: 30Gi
```

For a repository, imperatively via the CLI (a resources update **replaces** the whole `resources`
object, so pass all resource flags you want to keep together):

```bash
moat repos update <repo-id> --storage 30Gi --docker-storage-mode node --docker-storage 30Gi
```

Or via the API:

```bash
PATCH /api/.../repositories/<repo-id>   { "resources": { "pvcEnabled": true, "s3Enabled": true, "dockerStorageMode": "node" } }
```

### Shadow-Dev (running the app inside a sandbox)

To develop moatless **inside a sandbox** ("shadow mode"), run the backend and
the T3 client in a sandbox pod and use it like the real backend, without
building images. A sandbox is already a pod in the cluster; it lacks only the
backend's Kubernetes RBAC. A `dev` sandbox profile gives it those rights with
`kubernetes.extraRoles`:

```yaml
sandboxProfiles:
  apiServerCidrs: ["172.20.0.1/32"]
  profiles:
    dev:
      kubernetes:
        access: cluster-read          # the node read, too
        extraRoles:
          - name: moatless-dev
            namespaces: [moatless]    # the sandbox namespace
            rules:
              - apiGroups: [""]
                resources: [pods, pods/log, pods/status, pods/resize, persistentvolumeclaims, secrets, services, configmaps, events]
                verbs: ["*"]
              - apiGroups: [apps]
                resources: [deployments, deployments/scale, replicasets]
                verbs: ["*"]
              - apiGroups: [networking.k8s.io]
                resources: [networkpolicies]
                verbs: ["*"]
              - apiGroups: [traefik.io]
                resources: [ingressroutes]
                verbs: ["*"]
              - apiGroups: [coordination.k8s.io]
                resources: [leases]
                verbs: ["*"]
              - apiGroups: [metrics.k8s.io]
                resources: [pods]
                verbs: [get, list]
workspaces:
  - {key: shadow, repos: [{url: https://github.com/acme/app.git}], profile: dev}
```

Only that workspace's sandboxes run as `moatless-dev`. See
`scripts/shadow/README.md` for the full flow.

> Dev clusters only: the Role reads every Secret in the sandbox namespace.

### Sandbox profiles (identity, cluster access and egress)

A `sandboxProfiles.profiles` entry says what a sandbox may reach and as whom:
its ServiceAccount, its Kubernetes RBAC (`kubernetes`) and its egress zone
(`egress`, see [Egress zones](#egress-zones)). The key is the pod's network
profile label, so no selector can drift from the name. A Workspace gets a
profile from its `workspaces` entry's `profile`. A sandbox
whose Workspace names none gets `sandboxProfiles.roleDefaults`,
or else the default service account with no profile.

The chart passes the enabled profiles to the backend as `SANDBOX_PROFILES`
(each profile's ServiceAccount, `kubernetesAccess` when its `kubernetes.access` is
not `none`, and its zone) and the role defaults as
`SANDBOX_ROLE_DEFAULTS`. The render fails on a `workspaces` entry or role default that
names a profile that is not enabled, and on a role default that names a
sealed one.

By default a sandbox cannot talk to the Kubernetes API at all, for two
independent reasons — and a profile lifts **both** when its `kubernetes.access`
is not `none`:

| Gate | What blocks it | What the profile adds |
|------|----------------|-----------------------|
| Network | The kube-apiserver ClusterIP (e.g. `172.20.0.1`) is inside `172.16.0.0/12`, which the base sandbox policy lists under `except:`. `kubectl` hangs on connect. | A NetworkPolicy to `apiServerCidrs` for pods with the profile's label |
| RBAC | The Roles in `rbac.yaml` bind the *backend* SA, not the sandbox one — so `kubectl get ns` would 403 even with a network path. | Its own ServiceAccount and RBAC |

The RBAC gate holds even where something outside the chart binds a Role to the
default SA: a sandbox pod is built with `automountServiceAccountToken: false`
unless it runs as a profile whose `kubernetes.access` is not `none`, so there
is no token for `kubectl` to present. That profile's pod leaves the field unset rather than forcing it true, so a
ServiceAccount carrying `automountServiceAccountToken: false` still wins. AWS
Pod Identity and IRSA project their own token volumes and are unaffected
either way.

Without this, cluster-audit tasks reconstruct state from
Prometheus/kube-state-metrics, which exposes **neither NetworkPolicy objects nor
namespace labels**.

`kubernetes.access` picks a **chart-owned** RBAC shape rather than putting raw
rules in values — those rules decide who can read your Secrets, so they stay
where code review sees them, and a chart upgrade can improve them without every
install pinning a stale copy in gitops.

| Preset | Scope | Grants |
|--------|-------|--------|
| `none` (default) | — | No RBAC and no route to the API server. The ServiceAccount still exists, for Pod Identity or IRSA. |
| `cluster-read` | Cluster-wide ClusterRole | `get`/`list`/`watch`. **Secrets excluded by construction.** |
| `namespace-admin` | The `cluster-read` ClusterRole, **plus** a Role + RoleBinding in the app **and** sandbox namespaces | Full verbs — read Secrets, delete, patch (`kubectl rollout restart`). Only the write half is namespaced: the blast radius of anything destructive stops at those two namespaces. |

`kubernetes.extraRoles` adds narrow writes on top of a preset: a Role and
RoleBinding to the profile's ServiceAccount in each listed namespace. It
renders with any `access`, `none` included, so it needs its own route to the
API server.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `sandboxProfiles.apiServerCidrs` | kube-apiserver ClusterIP(s). **Required once a profile has Kubernetes access** | `[]` |
| `sandboxProfiles.apiServerPort` | kube-apiserver port | `443` |
| `sandboxProfiles.roleDefaults.admin` | Enabled, not sealed profile key for a private sandbox no Loop opened, whose owner and run-as user are platform admins, when its Workspace's entry names no profile | `""` |
| `sandboxProfiles.roleDefaults.user` | Enabled, not sealed profile key for every other sandbox whose Workspace's entry names no profile | `""` |
| `sandboxProfiles.hostSets.<name>` | A named list of hosts outside the team. A profile's `egress.hostSets` makes each a terminated, read-only route | `{}` |
| `sandboxProfiles.defaults.egress` | Merged under the `egress` of every zone that is not sealed. A profile's own key wins; `hostSets` and `allowedHosts` add up | `{}` |
| `sandboxProfiles.defaults.extraEgress` | Added to the `extraEgress` of every zone that is not sealed | `[]` |
| `sandboxProfiles.profiles.<key>.enabled` | Create this profile's ServiceAccount, RBAC and policies | `true` |
| `sandboxProfiles.profiles.<key>.serviceAccount` | SA name, in the sandbox namespace | `moatless-<key>`, or `<key>` when it starts with `moatless-` |
| `sandboxProfiles.profiles.<key>.serviceAccountAnnotations` | SA annotations (EKS Pod Identity / IRSA) | `{}` |
| `sandboxProfiles.profiles.<key>.kubernetes.access` | `none`, `cluster-read` or `namespace-admin` | `none` |
| `sandboxProfiles.profiles.<key>.kubernetes.extraRules` | Extra rules appended verbatim to the profile's ClusterRole (environment CRDs) | `[]` |
| `sandboxProfiles.profiles.<key>.kubernetes.extraRoles` | `[{name, namespaces, rules}]`: a Role and RoleBinding per namespace; `name` defaults to `<serviceAccount>-<index>` | `[]` |
| `sandboxProfiles.profiles.<key>.extraEgress` | Extra NetworkPolicy egress (databases, other in-VPC destinations): the zone's with `egress`, else added to the base policy. The render fails when an ipBlock reaches `169.254.0.0/16` without excepting it; `169.254.170.23/32`, the EKS Pod Identity agent, may stand alone | `[]` |
| `sandboxProfiles.profiles.<key>.egress` | The profile's egress zone | — |

```yaml
egressZones:
  gateways:
    shared:
      clusterIp: 172.20.0.51
      egress:
        - to: [{ ipBlock: { cidr: 0.0.0.0/0, except: [10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16] } }]
          ports: [{ protocol: TCP, port: 443 }]
# apiServerCidrs from: kubectl -n default get svc kubernetes -o jsonpath='{.spec.clusterIP}'
sandboxProfiles:
  apiServerCidrs: ["172.20.0.1/32"]
  roleDefaults: {admin: nonprod, user: nonprod}
  hostSets:
    python: [pypi.org, files.pythonhosted.org]
  profiles:
    nonprod:
      kubernetes:
        access: cluster-read
        extraRules:
          - apiGroups: ["argoproj.io", "traefik.io"]
            resources: ["*"]
            verbs: ["get", "list", "watch"]
      extraEgress:                     # so `psql` works
        - to: [{ ipBlock: { cidr: 10.30.20.0/24 } }]
          ports: [{ protocol: TCP, port: 5432 }]
      egress:
        gateway: shared
        dns: cluster
        hostSets: [python]
        allowedHosts: [.example.com]
workspaces:
  - {key: ops, replacesDefault: true, repos: [{url: https://github.com/acme/ops.git}], profile: nonprod}
```

The values are the only way a Workspace gets a profile: neither the API nor the
CLI sets one. A changed `profile` applies to the next sandbox after a redeploy.

Verify from inside a sandbox of that workspace:

```bash
kubectl get ns                     # was a 45s connect timeout before
kubectl get networkpolicies -A
```

Adding a third identity is a values entry when it reuses a preset; only a
genuinely new RBAC *shape* needs a chart change. An unrecognised `access` value
fails the render rather than creating an SA with no RBAC, and a profile with
Kubernetes access but no `apiServerCidrs` fails too — otherwise you would deploy
permissions that cannot reach the API server and get the same silent timeout
this feature exists to remove.

> **`namespace-admin` is a large grant.** The app namespace holds the backend's
> own Secrets — database credentials, provider API keys, session signing keys —
> so enabling it gives an LLM agent with internet egress read access to all of
> them, plus delete on anything running there. Troubleshooting clusters only:
> point exactly one workspace at it and revoke when done. Use `cluster-read`
> when read-only inspection is enough.

### Egress zones

A profile's `egress` makes it an egress zone: its sandboxes reach the outside
only through the zone gateway that `egress.gateway` names, an Envoy Deployment
in `egressZones.gateways`. One gateway serves every zone that names it. The
gateway asks the backend's ext_authz service about every request, and the
backend checks the request against the caller pod's own zone. For each zone the
chart sets these from its gateway:

- `gatewayHost` and `clusterIp`;
- `proxyUrl` (`http://<gateway>:3128`), unless the zone sets `dns: gateway` or
  is sealed;
- `hostAliases` (the route hosts) and `caConfigMap` (`egressZones.ca.configMap`),
  when the zone has `routes`.

A gateway with `enabled: false` is one you run elsewhere: give it `host`,
`clusterIp` and `networkPolicy` (`gatewayNamespace`, `gatewayPodLabels`,
`ports`). Its `ext_authz` calls must send its entry name as
`x-moatless-gateway`, and as `authorization` `Bearer` with the hex SHA-256 of
the `egressZones.authz.tokenSecret` value, a newline and the name. Otherwise
the backend refuses every check as unauthenticated.

A NetworkPolicy is additive, so any other policy that selects zone pods and
allows egress gives them a route around the gateway. With zones defined,
`egressZones.networkPolicyGuard` (on by default) renders a
ValidatingAdmissionPolicy and its binding for the sandbox namespace. They
refuse a NetworkPolicy with egress rules there unless one of these holds:
- this chart rendered it;
- its `podSelector` excludes zone pods with
  `{key: moatless.io/egress-zone, operator: DoesNotExist}`;
- its `podSelector` names an `app.kubernetes.io/name` other than `moatless-sandbox`.

Set `validationActions: [Warn]` or `[Audit]` to only report. Kubernetes 1.30 or
later. The guard checks `networking.k8s.io` NetworkPolicies only: on Cilium, a
`CiliumNetworkPolicy` can still add egress to zone pods.

`egress.dns` picks how the zone's pods resolve names:

| `dns` | Resolution |
|-------|------------|
| `none` (default) | Nothing resolves. The backend adds `hostAliases` for what the pod needs. |
| `cluster` | The cluster DNS, through `egressZones.sandboxDnsEgress`. |
| `gateway` | The gateway's resolver answers every outside name with the gateway's IP, so a tool that ignores `HTTPS_PROXY` still reaches it. Needs a gateway this chart deploys. |

`egress.hostSets` names `sandboxProfiles.hostSets` lists of hosts outside the
team, such as package registries. Each host becomes a route the gateway
terminates, never a tunnel: it admits `GET` and `HEAD` only, no upgrade and a
URL of at most 4096 bytes, and logs each path. The backend drops every
credential header the pod sent (`Authorization`, `Proxy-Authorization`,
`Cookie`, `x-api-key`, `PRIVATE-TOKEN` and the other network secret headers)
unless a network secret bound to that host set it, so a token injected into
the agent's context cannot push, publish or call a model through the zone. A
host set names exact hosts, since a `.suffix` cannot be terminated. Models are
reached through the backend's `/llm`, never a host set.
`sandboxProfiles.defaults` applies to every zone that is not
sealed: a shared route there would widen a sealed one.

For each zone the chart renders a NetworkPolicy. That policy allows egress to
the backend, the zone's gateway pods, the cluster DNS with `dns: cluster`, the
gateway's 443, 80 and 53 with `dns: gateway`, and `extraEgress`. The base
sandbox policies leave these pods out. The backend labels every zone pod
`moatless.io/egress-zone: <zone>`, so a policy kept outside the chart can
leave them all out with `DoesNotExist` on that key. It gives a zone pod
`hostAliases` for these hosts:

- the gateway;
- the zone's `hostAliases`;
- the backend Service, at `backend.serviceClusterIP`. A zone fails the render
  without this value.

The backend serves the `ext_authz` service on `egressZones.authz.port`
(default 50053) and does not use the sandbox gRPC port for it. No sandbox
policy admits this port. Each gateway sends this gRPC metadata with every check:

- `x-moatless-gateway: <name>`, its key in `egressZones.gateways`;
- `authorization: Bearer <token>`, where the token is the hex SHA-256 of the
  `egressZones.authz.tokenSecret` value, a newline and the gateway's name. The
  `render-config` init container derives it, so a gateway holds only its own
  token and cannot pass for another gateway.

A route chain also sets the context extension `route: <host>`; a check without
it is a pass-through. A route uses `with_request_body` with
`allow_partial_message: false` and a `max_request_bytes`. A route secret's
`body` rule refuses a request whose body arrives incomplete.

The backend identifies the caller as the sandbox pod at the source IP that is `Pending` or `Running`,
preferring one that is not terminating, and takes the zone from that pod's network profile.
Each replica caches the answer only while its watch of sandbox pods is
listed, and drops a pod when the watch reports it terminating or gone, so a
recycled IP speaks for the pod that held it at most for the bucket tunnel
below. When no other pod holds
the IP, a terminating pod still answers, uncached, but only for a tunnel to
the workspace bucket, which its shutdown flush uploads to; anything else is
refused as `terminating`. A pod whose profile is no
zone is refused as `not_zoned`, and one whose zone names another gateway as
`wrong_gateway`. Then:

- Every gateway admits a pod whose profile its Workspace's entry names, or,
  when the entry names no profile, one of the
  `roleDefaults` profiles. Anything else is refused as `not_granted`, so a
  removed profile takes effect at the next request.
- A `sealed` zone is for a gateway that holds credentials. It takes no
  `defaults`, needs `dns: none` and a gateway no unsealed zone names, gets no
  `proxyUrl`, and refuses `observe`,
  `dockerAccess` and Kubernetes access. Its sandboxes get no user secrets and
  no `K8S_SANDBOX_EXTRA_ENV`, and no role default may name it.
- A `CONNECT` tunnel opens only to a port in `allowedPorts` (default `[443]`)
  and a host in `allowedHosts` or the Workspace entry's `egressHosts`. An entry is an
  exact host, or `.domain` for the domain and its subdomains. Every zone
  also reaches the workspace bucket's virtual-hosted name, so workspace
  sync needs no entry; another bucket stays refused. A bucket name with a dot
  has no such name, so its zones cannot sync. A refusal is
  logged and counted in `moatless_egress_authz_total` with the outcome
  `host_not_allowed` or `port_not_allowed`.
- A zone with `observe: true` opens such a tunnel anyway, to learn its
  allowlist. The log line `Allowed an egress zone request` carries
  `would_refuse`, and the outcome is `observed`. The caller and profile checks
  still apply. `observeUntil: YYYY-MM-DD` ends observing on that date (UTC),
  with no redeploy. `observed` does not mean the tunnel works: the gateway's
  egress policy still bounds it, so a port outside it times out.

A zone with `proxyUrl` sets `HTTPS_PROXY`, `NO_PROXY` (`noProxy`, or the
backend's default), the JVM's `JAVA_TOOL_OPTIONS` proxy flags, and the same
proxy env on the `dind` sidecar.

#### The chart's zone gateways

For each `egressZones.gateways` entry a zone names, unless it sets
`enabled: false`, the chart renders these in `egressZones.gatewayDefaults.namespace`
(default `moatless-gateways`): a ServiceAccount, the Envoy ConfigMap, a
Deployment, a Service at its `clusterIp`, a PodDisruptionBudget and a
NetworkPolicy that admits its zones' pods. Its settings default to
`egressZones.gatewayDefaults`. Its pods schedule by `nodeSelector`,
`tolerations` and `affinity` there or on the gateway's own entry, never by the
top-level ones. Its zones' internet traffic leaves from the gateway's node, so
place it where that is cheap and where no sandbox runs beside its credentials.
Envoy listens on what its zones need:

| Port | Listener | When |
|------|----------|------|
| 3128 | `CONNECT` tunnels | a zone without `dns: gateway` that is not sealed |
| 443, or 8443 without `dns: gateway` | TLS: each zone's routes, then pass-through by SNI with `dns: gateway` | a zone with `routes` or `dns: gateway` |
| 80 and 53 | plain HTTP by `Host`, and the resolver | a zone with `dns: gateway` |

The Service maps 443 to the TLS listener. Two zones on one gateway that name one
route host must define that route alike, or the render fails. A sealed zone
needs a gateway that no unsealed zone names. On 3128 the gateway answers 403 to
any request other than `CONNECT`, and resolves a host only after the backend
allows the tunnel. It answers 503 when the backend is unreachable.

The gateway's `egress` holds the destinations its tunnels, pass-through hosts,
routes reach, for example `0.0.0.0/0` on 443 except RFC 1918.
Scale its Deployment to 0 to stop all outbound traffic of its zones; in-cluster
traffic keeps working.

With `dns: gateway`, on either gateway:

- The zone's pods use their gateway's IP as their only nameserver. A CoreDNS
  sidecar resolves the cluster domain and the resolver's `passthroughDomains`
  through the cluster DNS, and answers every other name with the gateway's IP.
  The resolver is the gateway's `resolver`, by default
  `egressZones.gatewayDefaults.resolver`.
  It returns no AAAA or HTTPS records. No other query leaves the cluster.
- Envoy also listens on 443 and 80. On 443 the backend checks the TLS SNI and
  the connection passes through untouched. On 80 it checks the `Host`. Both
  take the same allowlist, `allowedPorts` and `observe` as a `CONNECT`, so a
  tool works without a proxy setting. Plain HTTP
  also needs port 80 in the zone's `allowedPorts` and in the gateway's egress,
  or it passes the check and then times out at the gateway's NetworkPolicy.
- The TLS listener moves from 8443 to 443. A host with a route is terminated
  there as before; any other SNI passes through. The gateway's `egress` must
  allow what the pass-through hosts need.
- A ClientHello without SNI is refused as `no_host_name`, even when observing.
- A pass-through name that resolves only into `egressZones.forwardRefusedCidrs`
  fails to resolve, so an allowed name cannot reach `169.254.169.254` or a
  cluster address. The default refuses RFC 1918, `100.64.0.0/10`, loopback,
  link-local and their IPv6 forms. Add the pod and Service CIDRs when they lie
  outside these ranges. A pass-through host on a private address, such as an
  AWS interface VPC endpoint with private DNS, needs its range left out:
  setting `forwardRefusedCidrs` replaces the whole list.
- No tunnel or pass-through connection reaches an address of the ingress
  load balancer, whatever name it used: `egressZones.ingressHosts` and every
  `ingress.hosts` entry name it. The backend resolves those names every 30 s
  and each tunnel's host per check; the gateway also drops their addresses
  from its own lookups, as resolved at pod start. Only a zone route reaches
  the load balancer, because there the gateway sets `Host` and SNI.
- The gateway pod sets the safe sysctl `net.ipv4.ip_unprivileged_port_start=0`
  to bind 443, 80 and 53 without root.
- List in `passthroughDomains` every domain a zone reaches by name without
  HTTP, such as an RDS host for `psql`. Its names resolve to their real
  addresses, so the zone's NetworkPolicy must allow those.
- Scaling the gateway to 0 also stops the zone's DNS, including cluster names.

#### Routes

With `egressZones.ca.issuer` the chart also renders each gateway's cert-manager
Certificate, named its `tlsSecret` (default `<gateway name>-tls`), for the
gateway's host and every route host of its zones.

Each `egress.routes` entry is one host, which the zone's pods reach by
`hostAliases`. Envoy does these steps for a request to it:

1. Terminates TLS with the gateway's `tlsSecret`, chosen by SNI. A host with no route
   fails the handshake. A request whose `Host` is not that route's host gets
   404 from Envoy, and the backend refuses it as `host_not_route`.
2. Asks the backend's ext_authz service, sending the body unless the route
   sets `sendBody: false`. It answers 503 when the backend is unreachable.
   A route with `methods`, such as `[GET, HEAD]`, gets 405 for any other
   method, refused as `method_not_allowed`. A pass-through host shows the
   gateway no method, so make a host that accepts writes, such as a package
   registry, a route with `methods` to keep the zone from publishing to it.
   A `CONNECT` tunnel or a pass-through to a route host is refused as
   `route_host_forwarded`, even when the zone observes, so a tool that ignores
   `NO_PROXY` cannot go around the route.
3. Sets the route's `credential.header` from
   `/var/run/zone-credentials/<file>.yaml`, replacing the sandbox's own value.
4. Forwards to `upstream` over TLS, checking the certificate for the host.
5. Drops `removeResponseHeaders` from the response, so a session cookie never
   reaches the sandbox.

A route with `awsSigning` replaces step 3: Envoy signs the request with SigV4
as the account its key ID names. `awsSigning.accounts` defaults to
the gateway's `awsAccounts`. Such a route must name `methods` and `actions`,
the IAM actions the zone's role may take through it (`service:Action`, a
trailing `*` allowed). Its host is one host: for S3, one bucket's
`<bucket>.s3.<region>.amazonaws.com`, never `s3.<region>` or the uploads
bucket. The sandbox signs with placeholder profiles, for
example a credentials file in the `egressZones.ca.configMap` that `env` names:

```ini
[default]
aws_access_key_id = nonprod
aws_secret_access_key = zone

[prod]
aws_access_key_id = prod
aws_secret_access_key = zone
```

An account with `assumeRole` signs as that role, assumed from the gateway's
own; the others sign as the gateway's role. `assumeRole` takes one ARN: Envoy
cannot sign through a role chain, so the target role must trust the gateway's.
A key ID with no account gets 404.
Give the gateway egress to STS and to the Pod Identity agent.

A route with neither `credential` nor `awsSigning` carries its route
`secrets`, each with its own methods and path prefixes. The sandbox holds a
placeholder, and the backend's ext_authz answer replaces it in a request
header to that route, method and path. A request that carries a valid
placeholder anywhere else is refused as `network_secret_misuse` and logged
with the secret's key, as is one on `TRACE` or `OPTIONS`. A secret bound to paths refuses a path with a dot segment, a
backslash or `%2e`, `%2f` or `%5c` as `secret_ambiguous_path`. No user or
global secret is swapped: a secret stored with hosts before route secrets
reaches neither the gateway nor a pod. Such a route sets only `host` and `upstream`,
and the gateway needs egress to the upstream in the gateway's `egress`, for example
443 to `0.0.0.0/0` except RFC 1918. The gateway needs no Pod Identity for such
a route; without the gateway's `serviceAccount.name` its ServiceAccount takes the
gateway's name.

The same kind of route carries the workspace snapshots of a zone with no DNS.
The sandbox signs its S3 calls with the session credentials the backend
grants, so the route sets only `host`, `upstream`, `sendBody: false` and a
longer `timeout`, for the bucket's virtual-hosted name:

```yaml
- host: <bucket>.s3.<region>.amazonaws.com
  upstream: {address: <bucket>.s3.<region>.amazonaws.com, port: 443}
  sendBody: false
  timeout: 300s
```

`sendBody: false` sends the backend's `ext_authz` check no body for that route,
so a restic pack larger than the gateway's `maxRequestBytes` is not refused. The
backend still checks the caller and the `Host`. It cannot see a network
secret placeholder in that route's body.

Create these before you enable a gateway:

- The zone CA: the `egressZones.ca.configMap` ConfigMap holding `ca.crt` in
  the sandbox namespace, and the `egressZones.ca.issuer` that signs with it in
  the gateway namespace. Without an issuer, create the gateway's `tlsSecret`, a
  `kubernetes.io/tls` Secret whose certificate covers the gateway's host and
  every route host.
- The `egressZones.authz.tokenSecret` Secret in the gateway namespace too. The
  token must be URL-safe: `openssl rand -hex 32`.
- The namespace, or set `egressZones.gatewayDefaults.createNamespace`.

A credential file is an Envoy SDS file that a sidecar in the gateway's `extraContainers`
writes to the `credentials` volume. Envoy reloads it when the file is moved
into place, so write a temporary file and rename it:

```yaml
resources:
  - "@type": type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.Secret
    name: api-token
    generic_secret: {secret: {inline_string: "Bearer <token>"}}
```

Envoy serves no route until every credential file exists.
the gateway's `egress` adds the NetworkPolicy rules the sidecars need, and
`egressZones.gatewayDefaults.dnsEgress` holds the DNS rule.

### Ingress Parameters

| Parameter | Description | Default |
|-----------|-------------|---------|
| `ingress.enabled` | Emit the main Ingress object | `true` |
| `ingress.hosts[0].host` | App hostname (also read by the Traefik IngressRoutes) | `moatless.example.com` |
| `proxy.traefikIngressRoute.enabled` | Emit the app's Traefik IngressRoute CRDs | `false` |
| `proxyIngress.enabled` | Emit the wildcard preview Ingress | `true` |
| `proxyIngress.host` | Wildcard host for previews | `*.preview.example.com` |
| `proxy.previews.enabled` | Publish Script previews through per-port Traefik IngressRoutes; needs the Traefik CRDs | `true` |

> The Traefik IngressRoutes read the app host from `ingress.hosts[0].host`
> regardless of `ingress.enabled`. Keep `ingress.hosts[0].host` set even when you
> disable the Ingress object, or the routes fall back to `moatless.example.com`.

## Monitoring

Application metrics are exposed on the backend `metrics` port (9090) at `/metrics`
and discovered via the `prometheus.io/*` pod annotations. Enable the bundled
`PodMonitor`/`PrometheusRule` with `monitoring.prometheus.enabled: true` (requires
a Prometheus Operator).

## Troubleshooting

### Event delivery issues

Events are recorded in Postgres and polled from there; nothing else carries them.

```bash
psql "$DATABASE_URL" -c "SELECT position FROM task_event_position"
psql "$DATABASE_URL" -c "SELECT count(*) FROM task_event_dispatch_queue"
kubectl logs -l app.kubernetes.io/component=backend --tail=100
```

### Backend won't boot / API calls fail

`/health` is exempt from most checks, so a green pod is not proof of a working
config. Confirm migrations actually ran:

```bash
kubectl logs deploy/<release>-backend | grep "Database migrations complete"
```

A missing `SECRETS_ENCRYPTION_KEY` exits the backend at boot; a bad `DATABASE_URL`
does **not** crash the pod but leaves every API call failing.

## Upgrading

```bash
helm upgrade moatless ./k8s/helm/moatless \
  --reuse-values \
  --set backend.image.tag=v0.2.0 \
  --set sandboxImage.tag=v0.2.0 \
  --set t3.image.tag=v0.2.0
```

### Upgrading to chart 0.2.0

0.2.0 drops the retired Moatless frontend: its Deployment, Service, HPA and
PDB, and the top-level `image`, `replicaCount`, `resources`, `livenessProbe`,
`readinessProbe`, `autoscaling`, `podDisruptionBudget`,
`frontendPodSecurityContext`, `frontendContainerSecurityContext` and
`cspFrameSrc` values, which are now ignored. The upgrade deletes the frontend
pods.

- **`t3.host` set:** the app host loses its `/` catch-all and serves the
  backend routes only; T3 stays on `t3.host`. To keep a UI on the app host,
  leave `t3.host` empty.
- **`t3.enabled=false`:** no host serves a UI.
- **`image.tag`:** set `sandboxImage.tag` instead if you relied on it for the
  sandbox image.

## Uninstalling

```bash
helm uninstall moatless
# Bundled Postgres with persistence enabled leaves a PVC behind:
kubectl delete pvc -l app.kubernetes.io/name=postgres
```

## Support

- GitHub Issues: https://github.com/aorwall/moatless/issues
- Documentation: https://github.com/aorwall/moatless/tree/main/docs

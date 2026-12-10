# Values review

The chart defaults (`k8s/helm/moatless/values.yaml` in a Moatless checkout) and templates
own the schema. `k8s_install.py init` generates the starting file; review it before apply.

| Setting | Check |
|---|---|
| `backend.image.tag`, `sandboxImage.tag` | Use `latest` or pin both to the same Moatless release tag, such as `moat-cli-v0.1.1`. Docker Hub release images support Linux AMD64 and ARM64. |
| `t3.image.repository`, `t3.image.tag` | Use `aorwall/moatless-t3:latest` for Linux AMD64 or ARM64. T3 publishes separately, so verify any alternate tag independently. |
| `t3.enabled`, `t3.host` | Keep T3 enabled with an empty host, so T3 Code serves the app hostname. |
| `ingress` | Installed class, correct hosts, TLS termination, provider annotations. |
| `proxyIngress` | Wildcard host and target Traefik service in the release namespace. |
| `proxy.domain` | Matches the preview DNS suffix. |
| `postgres.enabled` | False requires an external `DATABASE_URL`; true uses the bundled Postgres. |
| `externalSecrets.enabled`, `externalSecrets.secretName` | Reference the prepared app Secret. |
| `kubernetes.sandboxStorage` | Match the compute substrate, StorageClass, and namespace. |
| `auth.users` | Lists everyone who may sign in, as `identity: <provider>\|<subject>` (the deployment's sign-in provider, or `local`) or `bot: {appKey}`. Unless `auth.provider` is local or `auth.local.breakGlassEnabled` is true, one entry is `role: admin`, or the backend refuses to start. |
| `connections` | One entry per external system: `{key, provider, …}`. `key` is the connection id. Each `<name>SecretRef` is `{name, key}`, or `{key}` for the chart's Secret. `github`: `organizations`, `webhookSecretRef`, `apps[]` (`{key, appId, privateKeySecretRef, clientIdSecretRef?, clientSecretSecretRef?}`). `forgejo`: `host`, `organizations` (the backend keeps a hook on each, signed with `webhookSecretRef`, as the bot), `webhookSecretRef`, `oauth {clientId, clientSecretSecretRef}`, `bot {user, tokenSecretRef, passwordSecretRef?}` (the password signs the bot in to read Actions job logs), `caBundle`, `webhookBaseUrl` (the origin the hooks post to, when Forgejo cannot reach `auth.frontendUrl`); declaring one shows Forgejo in the UI. `slack`: `workspace`, `botTokenSecretRef`, `signingSecretSecretRef`. `linear`: `organization`, `webhookSecretRef`, `oauth {callbackUrl, clientIdSecretRef, clientSecretSecretRef}`. `runAs` and `bot.user` are `auth.users` refs; `runAs` is the user an event no Loop matches acts as, and without one such an event has no GitHub credential. `values.schema.json` fails the render on an unknown or missing field, and the chart on an id declared twice or a ref `auth.users` does not declare. The backend refuses to start on a missing secret or one account in two entries. |
| `connections[provider=github].apps` | Declares every GitHub App, on the `connections` entry with `provider: github`, as `{key, appId, privateKeySecretRef: {key, name}}`, plus optional `defaultInstallationId`; a ref without `name` reads the chart's Secret. The key is what `bot: {appKey}` names. `default` is the App people sign in and link their account through, and alone sets `clientIdSecretRef` and `clientSecretSecretRef`; `auth.provider: github_app` needs it. |
| `auth.githubApp` | The GitHub sign-in route only: `enabled`, `callbackUrl`, `requiredOrg`, `patsDisabled`. Its `appId` or `defaultInstallationId` fails the render, pointing at the `default` App in `connections[provider=github].apps`. |
| `workspaceSync.githubOrgs`, `workspaceSync.orgSyncUserId` | Set both or neither; the user must hold a GitHub credential that reads every listed organization's private repositories. |
| `loops` | Which synced `LOOP.md` Loops run and as whom, `[{repo, loop, runAs}]`: `repo` the git URL of a global repository, `loop` the `.moatless/loops/<dir>` name, `runAs` a user login. Unset or `[]` runs no Loop; nothing about activation is stored; an unknown field fails the render. |
| `workspaces`, `workspaceDefaults` | Declared Workspaces and the fields every default Workspace starts from. An entry's `repos[].url` must be a registered repository; its `profile` (an enabled `sandboxProfiles.profiles` key), `nodeSelector`, `owner` and `runAs` are set on the entry. An unknown field fails the backend's start. |
| `sandboxProfiles.roleDefaults` | `admin` and `user` each name an enabled `sandboxProfiles.profiles` key whose zone is not `sealed`, or stay empty. A workspace whose entry names a `profile` keeps it. |
| `sandboxProfiles.profiles.<key>.egress` | `gateway` names an `egressZones.gateways` entry; `dns` is `none`, `cluster` or `gateway`; `sealed: true` for a gateway that holds credentials. The chart derives `hostAliases` from the zone's `routes`. |
| `egressZones.gateways.<name>` | One zone gateway, serving every zone that names it; `clusterIp` is required. `egressZones.gatewayDefaults` holds the shared settings. |
| `egressZones.ca` | `configMap` holds the zone CA; with `issuer`, the chart renders each gateway's Certificate. |

Use [secret keys](secrets.md) for credentials; keep values files free of real keys.
The installer storage-mode option and workspace `ResourceConfig` are different
interfaces. Read the workspace schema for `pvcEnabled`/`s3Enabled` overrides.

Render a provider example without applying it:

```bash
helm template skill-check k8s/helm/moatless \
  --namespace <namespace> -f .agents/skills/k8s-install/examples/values-eks-minimal.yaml
```

Rendering proves template compatibility only. It does not prove DNS, certificates,
controller support, storage provisioning, or credentials.

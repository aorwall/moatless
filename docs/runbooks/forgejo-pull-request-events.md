# Forgejo bot user and pull request events

A Forgejo pull request bound to a Task hears its comments, reviews, inline
comments, CI runs and closing, and a Loop opens Tasks on new pull requests and
failed runs, through a webhook each instance sends to
`/api/v1/adapters/forgejo/{host}/webhook`. Each instance has its own bot
user. The bot's token installs the hooks and reads what a webhook leaves out,
such as a review's inline comments. Tasks never receive that token.

The bot also writes for Tasks, as a GitHub App does on GitHub. A Task's push,
comment, review or merge on the instance goes out as the bot when the Task's
driver can push to the repository, and names the driver: a `Driven by`
line on what it writes, and a `Co-authored-by` trailer with the driver's
noreply address on each commit. A pull request still opens as the driver, so
it is theirs. Where the driver cannot push, the write is refused; with no bot
named, the Task writes with the driver's own token.

What the payloads carry is in [`docs/guides/forgejo-webhooks.md`](../guides/forgejo-webhooks.md).

## 1. Create the bot on the instance

On the Forgejo instance, create a user for Moatless (for example
`moatless-bot`). Make it an owner of each organization whose pull requests
Tasks follow, or a collaborator with write access on each repository. Then
create an access token for it with these scopes:

- `write:repository`, to push, comment, review and merge.
- `write:issue`, to comment and react.
- `write:organization`, for the organization hooks the backend installs.

## 2. Declare the instance

Each instance has one `forgejo` connection in Helm's `connections`. It holds
the OAuth application people connect through, the webhook secret, the bot and
the organizations whose hooks Moatless keeps. The bot is a Moatless bot user
(`moat user list` marks them; an `auth.users` entry `{bot: {appKey: <key>}}`
declares one from a GitHub App), and `bot.tokenSecretRef` is the token from
step 1. The backend resolves the bot's user id at startup and refuses to start
when that user is missing. Generate the webhook secret straight into a
Kubernetes Secret:

```bash
kubectl -n moatless create secret generic forgejo-webhook \
  --from-literal=secret="$(openssl rand -hex 32)"
```

```yaml
connections:
  - key: forgejo-git-example
    provider: forgejo
    host: git.example.com
    organizations: [acme]
    webhookSecretRef: {name: forgejo-webhook, key: secret}
    oauth: {clientId: <client id>, clientSecretSecretRef: {name: forgejo-oauth, key: secret}}
    bot:
      user: {bot: {appKey: moatless}}   # an auth.users ref
      tokenSecretRef: {name: forgejo-bot, key: token}
      passwordSecretRef: {name: forgejo-bot, key: password}   # optional
```

`bot.passwordSecretRef` lets an agent read a failed Actions job's log with
`moat pr checks --log-failed`. Forgejo serves a log only to a signed-in web
session, so the backend signs the bot in with this password. Give the bot a
password, no two-factor authentication, and read access to the repositories
whose logs agents read; leave the instance's internal sign-in enabled. The log
is served only to a caller whose own token reads the repository's Actions.

Its commits are authored as the bot's Forgejo login with the address
`<login>@noreply.<host>`, the host without its port.

## 3. Let Moatless install the organization hooks

At startup each backend checks every organization in `organizations`, as the
bot, so the token needs `write:organization`. It keeps one hook delivering to
`<frontend URL>/api/v1/adapters/forgejo/<host>/webhook?k=<fingerprint>`, where
the fingerprint is derived from the declared secret. The entry's
`webhookBaseUrl` replaces the frontend URL when Forgejo reaches Moatless at
another origin. A hook on that path with another fingerprint or origin, or one
missing any of the events below, is replaced: the new hook is created first,
then the old one deleted. An unreachable instance is logged as
`Failed to check the Forgejo organization hook` and does not stop startup.

The hook subscribes exactly these events (the API names):

```json
["push", "repository", "pull_request", "pull_request_sync",
 "pull_request_comment", "pull_request_review_approved",
 "pull_request_review_rejected", "pull_request_review_comment",
 "action_run_failure", "action_run_success", "action_run_recover"]
```

Do not add the `action_run_*` events to an existing hook with
`PATCH /api/v1/orgs/{org}/hooks/{id}`: Forgejo 15 answers `200` and silently
drops them, while `POST` keeps them. Moatless recreates a hook for this
reason; restart the backend to have it do so.

What each event drives:

| Event | Drives |
| ----- | ------ |
| `pull_request*` | Tasks bound to the pull request, and Loops with a `pull_request` trigger |
| `action_run_*` | Failed-CI notices, `create_on: check_run` Loops, post-merge CI (needs Forgejo 12 or later) |
| `push` | The default-branch watch, which syncs `.moatless/` within a minute of a merge rather than on the poll |
| `repository` | The organization sync, for an organization in `GITHUB_ORG_SYNC_ORGS` as `forgejo:<host>/<org>` |

## 4. Check it

In Forgejo, open the hook's settings and choose **Test delivery**. A `200`
means Moatless verified the signature and admitted the delivery. The hook's
delivery log shows each answer:

| Status | Cause | Fix |
| ------ | ----- | --- |
| `401` or `403` | The signature does not match. | The hook's secret is not the connection's. Delete the hook and restart the backend. |
| `404` | No `forgejo` connection is declared for the host in the URL. | Declare it as in step 2. |
| `400` | The payload names a different host than the URL. | The instance's `ROOT_URL` must match the host Moatless knows it by. |

## Rotating the secret or replacing the bot

To rotate the secret, update the `forgejo-webhook` Secret and restart the
backend: the new fingerprint no longer matches the hooks' URLs, so each is
recreated with the new secret. To replace the bot, name the new user under the
entry's `bot.user` and its token under `bot.tokenSecretRef`, then restart.
`moat user set-token` refuses a Forgejo token for the declared bot.

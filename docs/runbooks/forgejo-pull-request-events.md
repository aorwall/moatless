# Forgejo bot user and pull request events

A Forgejo pull request bound to a Task hears its comments, reviews, inline
comments, CI runs and closing, and a Loop opens Tasks on new pull requests and
failed runs, through a webhook each instance sends to
`/api/v1/adapters/forgejo/{host}/webhook`. Each instance has its own bot
user. The bot's token installs the hook and reads what a webhook leaves out,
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
- `write:organization`, only when you install an organization hook.

## 2. Give a Moatless bot user the token

The instance's bot is a Moatless bot user (`moat user list` marks them;
an `auth.users` entry `{bot: {appKey: <key>}}` declares one from a GitHub App). It acts on Forgejo
with the token you set:

```bash
printf '%s' "$TOKEN" | moat user set-token 'moatless-bot[bot]' --provider forgejo --host git.example.com
```

Then name it the instance's bot. `install-hook` (step 3) does this too; run
`set-bot` when the hook is made by hand or not wanted:

```bash
moat user set-bot 'moatless-bot[bot]' --provider forgejo --host git.example.com
```

Its commits are authored as the bot's Forgejo login with the address
`<login>@noreply.<host>`, the host without its port.

## 3. Declare the connection and add the organization hook

Each instance has one `forgejo` connection, keyed by its host. It is declared
in Helm's `connections`, which holds the webhook secret and names the bot; the
backend resolves the bot's user id at startup and refuses to start when that
user is missing. Generate the secret straight into a Kubernetes Secret:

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
    bot:
      user: {bot: {appKey: moatless}}   # an auth.users ref
      tokenSecretRef: {name: forgejo-bot, key: token}
```

Then, in Forgejo, add a webhook on each organization whose repositories
Moatless follows (**Settings → Webhooks → Add webhook → Forgejo**):

- **Target URL:** `https://moatless.example.com/api/v1/adapters/forgejo/git.example.com/webhook`,
  or an internal address the instance reaches the backend at.
- **Content type:** `application/json`.
- **Secret:** the value in the `forgejo-webhook` Secret.
- **Trigger on:** custom events, exactly these (the API names, as
  `PATCH /api/v1/orgs/{org}/hooks/{id}` takes them in `events`):

  ```json
  ["push", "repository", "pull_request", "pull_request_sync",
   "pull_request_comment", "pull_request_review_approved",
   "pull_request_review_rejected", "pull_request_review_comment",
   "action_run_failure", "action_run_success", "action_run_recover"]
  ```

  `pull_request` on its own subscribes the whole pull request group on
  Forgejo 15, and `pull_request_comment` adds `pull_request_review_comment`;
  the list names them anyway, so it reads the same on every version.

  Do not add the `action_run_*` events to an existing hook with
  `PATCH /api/v1/orgs/{org}/hooks/{id}`: Forgejo 15 answers `200` and
  silently drops `action_run_failure`, `action_run_success` and
  `action_run_recover`, while `POST` keeps them. Delete the hook and create it
  again, or run `install-hook`, which does that.

What each event drives:

| Event | Drives |
| ----- | ------ |
| `pull_request*` | Tasks bound to the pull request, and Loops with a `pull_request` trigger |
| `action_run_*` | Failed-CI notices, `create_on: check_run` Loops, post-merge CI (needs Forgejo 12 or later) |
| `push` | The default-branch watch, which syncs `.moatless/` within a minute of a merge rather than on the poll |
| `repository` | The organization sync, for an organization in `GITHUB_ORG_SYNC_ORGS` as `forgejo:<host>/<org>` |

### Or let Moatless install it

`moat user install-hook` does the same through the bot's token, which then
needs `write:organization`:

```bash
moat user install-hook 'moatless-bot[bot]' --provider forgejo --host git.example.com --org acme
```

Or install one per repository with `--repo acme/service`. The host must be
declared first; the hook carries the declared secret, and the command installs
it with the events above. Running it again keeps a hook that
already delivers to the same URL with every one of them, and deletes and
recreates one that lacks any. Pass `--base-url` when the instance reaches
the backend somewhere other than the frontend URL:

```bash
moat user install-hook 'moatless-bot[bot]' --provider forgejo --host git.example.com --org acme --base-url http://moatless-backend.moatless:8080
```

## 4. Check it

In Forgejo, open the hook's settings and choose **Test delivery**. A `200`
means Moatless verified the signature and admitted the delivery. The hook's
delivery log shows each answer:

| Status | Cause | Fix |
| ------ | ----- | --- |
| `401` or `403` | The signature does not match. | The hook's secret is not the connection's. Set it again, or delete the hook and run step 3 again. |
| `404` | No `forgejo` connection is declared for the host in the URL. | Declare it as in step 3. |
| `400` | The payload names a different host than the URL. | The instance's `ROOT_URL` must match the host Moatless knows it by. |

## Rotating the secret or replacing the bot

To rotate the secret, update the `forgejo-webhook` Secret, restart the backend,
and set the same secret on each hook, or delete each hook and run
`install-hook` again. To replace the bot, run step 2 with the new user and
name it under the entry's `bot.user`: the existing hook keeps delivering.

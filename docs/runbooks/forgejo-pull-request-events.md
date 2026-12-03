# Forgejo pull request events: bot user and webhook

A Forgejo pull request bound to a Task hears its comments, reviews and
inline comments, and its closing, through a webhook each instance sends to
`/api/v1/adapters/forgejo/{host}/webhook`. Each instance has its own bot
user. The bot's token installs the hook and reads what a webhook leaves out,
such as a review's inline comments. Tasks never receive that token.

What the payloads carry is in [`docs/guides/forgejo-webhooks.md`](../guides/forgejo-webhooks.md).

## 1. Create the bot on the instance

On the Forgejo instance, create a user for Moatless (for example
`moatless-bot`). Make it an owner of each organization whose pull requests
Tasks follow, or a collaborator with write access on each repository. Then
create an access token for it with these scopes:

- `write:repository`, to comment and review.
- `write:issue`, to comment and react.
- `write:organization`, only when you install an organization hook.

## 2. Give a Moatless bot user the token

The instance's bot is a Moatless bot user (`moat user list` marks them; `moat
bot create --app-key <key>` makes one from a GitHub App). It acts on Forgejo
with the token you set:

```bash
printf '%s' "$TOKEN" | moat user set-token 'moatless-bot[bot]' --provider forgejo --host git.example.com
```

## 3. Install the webhook

Install one hook per organization:

```bash
moat user install-hook 'moatless-bot[bot]' --provider forgejo --host git.example.com --org acme
```

Or install one per repository with `--repo acme/service`.

The command does three things:

- It makes the bot the instance's bot, kept on the instance's `forgejo`
  connection as `transport_config.bot_user_id`.
- It generates the connection's webhook secret the first time.
- It installs the hook signed with that secret.

Running it again keeps a hook that already delivers to the same URL.

The instance must reach the backend. By default the hook URL is built from
the frontend URL. When the instance reaches the backend somewhere else, such
as an internal service address, pass `--base-url`:

```bash
moat user install-hook 'moatless-bot[bot]' --provider forgejo --host git.example.com --org acme --base-url http://moatless-backend.moatless:8080
```

## 4. Check it

In Forgejo, open the hook's settings and choose **Test delivery**. A `200`
means Moatless verified the signature and admitted the delivery. The hook's
delivery log shows each answer:

| Status | Cause | Fix |
| ------ | ----- | --- |
| `401` or `403` | The signature does not match. | The hook was made by hand or before the secret changed. Delete it and run step 3 again. |
| `404` | No `forgejo` connection exists for the host in the URL. | Run step 3 for that host. |
| `400` | The payload names a different host than the URL. | The instance's `ROOT_URL` must match the host Moatless knows it by. |

## Rotating the secret or replacing the bot

To rotate the secret, delete the hook in Forgejo, clear the connection's
`webhook_secret`, and run step 3 again. To replace the bot, run steps 2 and 3
with the new user: the connection then names it, and the existing hook keeps
delivering.

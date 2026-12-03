# Users

Who may sign in, their role and status, and their ids at Slack, Linear and
GitHub are the deployment's `auth.users` list in its Helm values. No API or CLI
command changes any of them; a change is a PR to the deployment's values, then
a redeploy.

| Change | Where |
|---|---|
| Read the directory | `moat user list --include-disabled --json` |
| A user's provider ids | `moat user get-provider-ids <login>` |
| Add a person, a bot, or an Adapter id | An `auth.users` entry |
| Role (`admin` or `user`), deactivate | `role` or `status: disabled` on the entry |
| Reset a local password | `PUT /api/v1/users/{login}/password`, local sign-in only |

An entry looks like this:

```yaml
auth:
  users:
    - identity: "github|12345"   # or <oidc.providerId>|<sub>, auth0|<sub>, local|local:<email>
      role: admin
      email: ada@example.com     # creates the account before the first sign-in
      providerIds: {slack: U012AB, linear: 7c1e…}
    - bot: {appKey: dev-bot}
```

A person `auth.users` does not list cannot sign in, and an account removed
from it is refused on its next request, within `AUTH_CACHE_TTL_SECS`.

Refuse a change that leaves no active admin. With local sign-in and
break-glass both off, the backend refuses to start rather than run without
one.

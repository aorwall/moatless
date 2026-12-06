# GitHub organization webhook

One GitHub organization delivers its pull request, CI and push events to
Moatless through one organization webhook. The connection those events route
through is declared in Helm's `connections`; nothing creates it at runtime.

## 1. Store a webhook secret

Generate the secret straight into a Kubernetes Secret, so it never lands in a
file or a shell history:

```bash
kubectl -n moatless create secret generic github-webhook \
  --from-literal=secret="$(openssl rand -hex 32)"
```

## 2. Declare the connection

Add a `github` entry to the release's values. `key` is the connection id Loops
and bindings name; never change it once events have been recorded, and list an
id it replaces under `previousIds` (rewritten once at startup).

```yaml
connections:
  - key: github
    provider: github
    organizations: [<org>]
    webhookSecretRef:
      name: github-webhook
      key: secret
```

`webhookSecretRef` is the only place the backend reads the hook secret from;
the database holds no copy. Deploy. The backend refuses to start when the
Secret is missing, or when an organization appears in two entries. Confirm the
connection is there:

```bash
moat adapters connections list --adapter github
```

## 3. Register the organization webhook

GitHub needs the same secret. Read it into the request without printing it:

```bash
ORG=<org>
gh api -X POST /orgs/$ORG/hooks \
  -f name=web \
  -f active=true \
  -F 'events[]=pull_request' \
  -F 'events[]=issue_comment' \
  -F 'events[]=pull_request_review' \
  -F 'events[]=pull_request_review_comment' \
  -F 'events[]=check_run' \
  -F 'events[]=check_suite' \
  -F 'events[]=workflow_run' \
  -F 'events[]=push' \
  -F 'events[]=repository' \
  -f config[url]=https://moatless.example/api/v1/adapters/github/webhook \
  -f config[content_type]=json \
  -f config[secret]="$(kubectl -n moatless get secret github-webhook -o jsonpath='{.data.secret}' | base64 -d)" \
  -f config[insecure_ssl]=0
```

`workflow_run` carries post-merge CI results to a merged PR's tasks. `push`
lets the default-branch Loop sync skip polling this organization's
repositories, and `repository` registers a new one at once; without them the
backend polls. An existing hook takes the same list with
`gh api -X PATCH /orgs/$ORG/hooks/<id>`, which replaces it.

## 4. Smoke test

```bash
moat loops list                                # a github Loop names the connection's key
moat bindings list --task <recent-task-id>     # the task is bound to its PR
```

Comment on a pull request in `$ORG` and confirm the agent receives it. GitHub's
**Recent Deliveries** page for the hook shows a `200` for each event.

## Rotating the secret

Update the Secret, restart the backend, then `PATCH` the hook's
`config[secret]` the same way. Deliveries signed with the old secret between
the two steps are refused; GitHub's **Redeliver** sends them again.

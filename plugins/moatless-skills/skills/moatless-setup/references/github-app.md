# GitHub access with a GitHub App

Use this path for a shared or production installation. Create a repository-access App separate from the OIDC application used for human login; do not reuse OIDC client settings, credentials, callbacks, or authorization state.

## Create and install the App

1. In GitHub, open [New GitHub App](https://github.com/settings/apps/new) and create a dedicated App for Moatless repository access.
2. Request the minimum repository permissions needed by the installation:
   - **Contents: Read and write**;
   - **Pull requests: Read and write**;
   - **Workflows: Read and write** only when agents must modify files under `.github/workflows`.

   Contents is required for HTTP Git access. GitHub's [permissions guidance](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/choosing-permissions-for-a-github-app) describes the relationship between Contents and Git access and the additional Workflows permission.
3. Disable **Request user authorization (OAuth)** and disable webhooks for this repository-access workflow. Inbound GitHub PR webhooks are configured by the integrations workflow, not by this setup skill.
4. Generate a private key from the App settings and keep the downloaded PEM in a protected local file. Do not put the PEM in chat, a shell argument, logs, screenshots, a deployment value, or a commit.
5. Install the App on the intended personal account or organization. Prefer **Only select repositories** and select the real repository used for verification. GitHub's [installation guidance](https://docs.github.com/en/apps/using-github-apps/installing-a-github-app-from-a-third-party) explains that the installation owner chooses the repository set. Grant access to all repositories only when the user explicitly requests that scope.

## Declare it in Moatless

Declare the App in the deployment's configuration: an App in Helm's `connections[provider=github].apps`, `{key: <app-key>, appId: <github-app-id>, privateKeySecretRef: {key: <secret key>}}`, with the PEM in the chart's Secret, or on Docker Compose an App in a github entry's `apps` in `DECLARED_CONNECTIONS_JSON`, naming the env var that holds the PEM (`privateKeyEnv`). The key `default` is the App people sign in and link their account through, and only it carries `clientIdSecretRef` and `clientSecretSecretRef` (`clientIdEnv`, `clientSecretEnv`). Moatless stores no GitHub App, so there is nothing to register through the API; deploy the change and restart the backend.

Moatless finds the App's installations from GitHub at runtime, so there is nothing to bind. Check which accounts an App is installed on in the App's GitHub settings, under **Install App**.

Declaring a Moatless bot user, an `auth.users` entry `{bot: {appKey: <app-key>}}`, is optional. It can provide an attribution identity, but it is not part of repository-access completion and must not block this workflow.

## Verify one global repository

Use a real repository included in the App's installation. List existing connections and choose a GitHub repository with `scope: "global"`:

```bash
moat repos list --json
```

If there is no suitable connection, create one with the real GitHub remote and global scope:

```bash
moat repos create \
  --name <repository-name> \
  --git-url https://github.com/<owner>/<repository>.git \
  --provider github \
  --scope global
```

Verify the persisted remote with the installation's credentials:

```bash
moat api POST /api/v1/repositories/<repository-id>/verify-access
moat repos get <repository-id> --json
moat api GET /api/v1/auth/me
```

Require `accessStatus: "ok"` for the global repository and `status: "satisfied"` for the `github_token` setup requirement in `/api/v1/auth/me`. A declared App without an installation, an installation without repository access, or a successful API status without `accessStatus: "ok"` is incomplete.

Keep the App permissions and installation repository set narrow. Do not add Workflows permission unless it is needed, and do not select all repositories unless the user explicitly requests it. Leave webhook setup to the integrations workflow.

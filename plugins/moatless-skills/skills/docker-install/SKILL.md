---
name: docker-install
description: "Install Moatless on Docker Compose for a local trial with this skill's `docker_install.py`. Use for first-time Docker Compose setup, preflight, initialization, credentials, and installation verification."
---

# Docker installation

Docker Compose is for trying Moatless on one machine. For a shared or lasting
installation use the `k8s-install` skill. Tell the person what is missing
before you install:

- The stack serves no web UI. People work through the `moat` CLI.
- Nothing stops an idle sandbox, or settles or closes a task. Stop a sandbox
  with `moat tasks stop <id>`.
- A Codex ChatGPT login is not refreshed, so it has to be connected again when it expires.
- A Script has no preview URL.
- There is no file store: Artifacts and file uploads do not work.
- Sandboxes have no egress zone or NetworkPolicy.
- The Compose file passes only some of the backend's settings on. Declared
  Workspaces, Loops, users and sandbox profiles are not among them.

Set `S` to the `scripts` directory beside this `SKILL.md`. The installer,
[docker_install.py](scripts/docker_install.py), needs Python 3.9+ and nothing
beyond the standard library, and is the authority for flags and readiness
checks; `--help` lists them. Run from a Moatless checkout it uses the
checkout's `docker-compose/`; elsewhere it seeds `~/.moatless/compose/` from
[assets/compose](assets/compose).

1. Run `python3 $S/docker_install.py preflight --json`. Resolve failed checks using their hints;
   confirm Compose, ports, disk, and image architecture for this host.
2. Run `python3 $S/docker_install.py init --json`. Inspect `keys_generated`. Init seeds the Compose assets and generates missing system
   keys, `SESSION_JWT_SECRET`, `POSTGRES_PASSWORD` and, for local sign-in,
   `ADMIN_PASSWORD` included; it preserves every value that is not a shipped
   placeholder. Relay anything in `warnings`: a published `ADMIN_PASSWORD` is
   kept, because the account's password must be changed in Moatless first.
   `--overwrite` replaces the Compose assets, never `.env` values:
   use it to upgrade `~/.moatless/compose/`.
3. Use `python3 $S/docker_install.py env list --json` to inspect masked credential status.
   Keep secret values out of chat and logs. Do not replace an existing
   `SECRETS_ENCRYPTION_KEY` to repair an agent login.
4. Run `python3 $S/docker_install.py install --pull --wait`, then
   `python3 $S/docker_install.py status --json`. Diagnose failed services with
   `python3 $S/docker_install.py logs --service <name>` and the service name
   returned by status. Use configured URLs and ports; defaults are in
   [the Compose environment example](assets/compose/compose.env.example).
5. Authenticate: `MOATLESS_API_URL=http://localhost:8080 moat login`, then
   `moat status`. The person signs in with `ADMIN_EMAIL` and `ADMIN_PASSWORD`
   from `.env`; have them read the password there rather than printing it. Use the configured `BACKEND_PORT` if it differs. App API routes
   require authentication even on localhost.
6. Have the person store a model key, which no agent runs without. It is read
   from their Secrets, never from `.env`:
   `MOATLESS_API_URL=http://localhost:8080 moat secret set CLAUDE_CODE_OAUTH_TOKEN --value -`
   reads the token `claude setup-token` prints from stdin. `ANTHROPIC_API_KEY`,
   `OPENAI_API_KEY` and `CODEX_AUTH_JSON` are stored the same way.
7. In a Moatless checkout, follow the `e2e-testing` skill's manual smoke
   verification (`.agents/skills/e2e-testing/references/manual-smoke.md`).
   For a Script smoke, use a workspace that declares a Script, and verify
   the command's output. Docker publishes no Script ports, so report
   preview HTTP as unavailable. Report services and agent output separately.

Use [troubleshooting](references/troubleshooting.md) when a step fails.
For a running installation use `$docker-testing`, a Moatless checkout's skill.
Installer readiness alone does not prove agent credentials or preview behavior.

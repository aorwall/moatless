---
name: docker-install
description: "Install Moatless locally on Docker Compose with this skill's `docker_install.py`. Use for first-time Docker Compose setup, preflight, initialization, credentials, and installation verification."
---

# Docker installation

Set `S` to the `scripts` directory beside this `SKILL.md`. The installer,
[docker_install.py](scripts/docker_install.py), needs Python 3.9+ and nothing
beyond the standard library, and is the authority for flags and readiness
checks; `--help` lists them. Run from a Moatless checkout it uses the
checkout's `docker-compose/`; elsewhere it seeds `~/.moatless/compose/` from
[assets/compose](assets/compose).

1. Run `python3 $S/docker_install.py preflight --json`. Resolve failed checks using their hints;
   confirm Compose, ports, disk, and image architecture for this host.
2. Run `python3 $S/docker_install.py init --non-interactive --json`. Inspect `keys_missing` and
   `keys_generated`. Init seeds the Compose assets and generates missing system
   keys, `SESSION_JWT_SECRET`, `POSTGRES_PASSWORD` and, for local sign-in,
   `ADMIN_PASSWORD` included; it preserves every value that is not a shipped
   placeholder. Relay anything in `warnings`: a published `ADMIN_PASSWORD` is
   kept, because the account's password must be changed in Moatless first.
   `--overwrite` replaces the Compose assets, never `.env` values:
   use it to upgrade `~/.moatless/compose/`.
3. Use `python3 $S/docker_install.py env list --json` to inspect masked credential status. The
   installer requires `CLAUDE_CODE_OAUTH_TOKEN`; obtain it with `claude setup-token`
   and enter it locally at the masked prompt of
   `python3 $S/docker_install.py env set CLAUDE_CODE_OAUTH_TOKEN`.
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
6. In a Moatless checkout, follow the `e2e-testing` skill's manual smoke
   verification (`.agents/skills/e2e-testing/references/manual-smoke.md`).
   For a Script smoke, use a workspace that declares a Script, and verify
   the command's output. Docker publishes no Script ports, so report
   preview HTTP as unavailable. Report services and agent output separately.

Use [troubleshooting](references/troubleshooting.md) when a step fails.
For a running installation use `$docker-testing`, a Moatless checkout's skill.
Installer readiness alone does not prove agent credentials or preview behavior.

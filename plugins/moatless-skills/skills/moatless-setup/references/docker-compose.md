# Docker Compose setup

Use this workflow for a laptop, evaluation, development, or single-host installation. Run it from a Moatless checkout, whose `docker-compose/` directory it uses, or from anywhere else, where `docker_install.py` seeds `~/.moatless/compose/` from the `docker-install` skill's `assets/compose/`.

## Prepare

1. Check the host:

   ```bash
   python3 <docker-install-dir>/scripts/docker_install.py preflight --json
   ```

   Continue only when every required check reports `ok: true`. Repair failures using each check's `hint`; do not bypass Docker, Compose, disk, port, or architecture failures.

2. Seed the Compose assets and generated secrets:

   ```bash
   python3 <docker-install-dir>/scripts/docker_install.py init --non-interactive --json
   python3 <docker-install-dir>/scripts/docker_install.py env list --json
   ```

   Confirm `TASK_TOKEN_SECRET`, `SECRETS_ENCRYPTION_KEY`, `SESSION_JWT_SECRET` and `POSTGRES_PASSWORD` are set. If `CLAUDE_CODE_OAUTH_TOKEN` is missing, have the user run `python3 <docker-install-dir>/scripts/docker_install.py env set CLAUDE_CODE_OAUTH_TOKEN` in their own terminal, which prompts without echo. Do not ask for the value in chat or print `.env`.

3. Record `BACKEND_PORT` from the non-secret environment listing. Default to `8080` only when it is unset.

## Ready for login

Preparation is complete when preflight passes, the Compose bundle exists, generated secrets are set, and the backend port is known. Return to `SKILL.md`, configure one login mode, then resume below.

## Install and verify

1. Create or recreate the services from the configured env file:

   ```bash
   python3 <docker-install-dir>/scripts/docker_install.py install --pull --wait
   python3 <docker-install-dir>/scripts/docker_install.py status --json
   ```

   Use `docker_install.py install` after every auth env change; `docker restart` retains the old container environment.

2. Require `all_healthy: true`. If a service is unhealthy, inspect only that service with:

   ```bash
   python3 <docker-install-dir>/scripts/docker_install.py logs --service <name> --follow
   ```

   Repair the reported cause and re-run install and status. Preserve the Postgres volume.

3. Verify the backend serves the configured auth mode:

   ```bash
   curl -fsS http://localhost:<backend-port>/api/v1/auth/mode
   ```

   The stack serves no browser UI, so do the real sign-in the main workflow requires with `MOATLESS_API_URL=http://localhost:<backend-port> moat login`.

The deployment checkpoint is complete when Compose reports healthy and the backend serves the configured auth mode.

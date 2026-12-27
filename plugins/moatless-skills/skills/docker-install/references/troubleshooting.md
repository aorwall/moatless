# Docker installation failures

| Symptom | Check and repair |
|---|---|
| Port occupied | Read `docker_install.py preflight --json`; configure the appropriate port with `docker_install.py env set`, then rerun install. |
| Image cannot execute | Inspect the configured image architecture. Build the sandbox locally on Apple Silicon using a Moatless checkout's `docker/build-sandbox.sh` and its supported `--only` options. |
| Pull denied or manifest missing | Check registry access, `APP_VERSION`, and `SANDBOX_IMAGE`; use matching published application tags. The published sandbox is `aorwall/moatless-sandbox`, with a `moatless-sandbox-js` alias. |
| Backend rejects encryption key | Recover the original valid key for an existing database. A new key cannot decrypt stored secrets. Let init generate a key only for a fresh installation. |
| Backend refuses `SESSION_JWT_SECRET` | It is the shipped placeholder or under 32 characters. Rerun `docker_install.py init`, which replaces a placeholder, or `env unset SESSION_JWT_SECRET` first for a short one, then `install`. |
| Backend cannot authenticate to Postgres | The volume holds an older password than `.env`. Rerun `docker_install.py install`, which sets the role's password to `POSTGRES_PASSWORD`. |
| Agent reports not logged in | Check that the user's Secrets hold the selected agent's key (`moat secret list`) and that it has not expired. A key in `.env` is not read. Store it again with `moat secret set`; inspect sandbox logs. This message does not diagnose a system encryption-key failure. |
| Changed environment is absent | Run `docker_install.py install` to recreate containers. Restarting an existing container preserves its original environment. |
| Postgres or migration failure | Read backend and Postgres logs and the status endpoint details. Check connectivity and migration error before changing data. |
| Preview unavailable | Expected under Docker: `DockerSandboxAdapter` does not publish a Script's `port`, so a Script with a `port` has no preview URL. |

Use `docker_install.py env list --json` for masked inspection. Preserve system encryption
keys and data volumes during repairs. Purging an installation is a data-removal
operation, not a generic health fix.

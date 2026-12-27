#!/usr/bin/env bash
# run.sh — Run the E2E suite against a throwaway backend inside this sandbox.
#
# The backend runs from this checkout with SANDBOX_PROVIDER=local, so every
# task's sandbox is a child process here rather than a pod. Its data lives in a
# fresh schema on the deployment's own Postgres, the way soap previews share one
# database; the role cannot create databases.
#
# `--standalone` needs no cluster: it starts a throwaway Postgres and routes
# every model call through the CLIProxyAPI hub in MODEL_GATEWAY_HUB_URL/_KEY.
#
# Usage:
#   scripts/local-e2e/run.sh [--skip-build] [--keep] [--standalone] [-- <playwright args>]
#   scripts/local-e2e/run.sh sweep [--older-than-hours N] [--dry-run]
set -euo pipefail

cd "$(dirname "$0")/../.."
REPO_ROOT="$(pwd)"
RUNTIME_DIR="${RUNTIME_DIR:-/run/moatless}"
BASE_ENV="${LOCAL_E2E_BASE_ENV:-${RUNTIME_DIR}/shadow/backend.env}"
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
# Where `moatless-backend`, `sandbox` and `moat` are; CI builds `--profile ci`.
BIN_DIR="${LOCAL_E2E_BIN_DIR:-${TARGET_DIR}/debug}"
export PATH="$BIN_DIR:$PATH"
# Only names this script mints: `e2e_<epoch seconds>_<random>`.
SCHEMA_PATTERN='^e2e_[0-9]+_[a-z0-9]+$'

log() { echo "[local-e2e] $*" >&2; }
# shellcheck source=scripts/lib/postgres-bin.sh
. scripts/lib/postgres-bin.sh

# DATABASE_URL from the base env, without leaking the rest of it into this shell.
base_database_url() {
  if [ ! -f "$BASE_ENV" ]; then
    log "Syncing the deployment's backend env into ${BASE_ENV}"
    scripts/shadow/sync-env.sh "$BASE_ENV"
  fi
  # shellcheck disable=SC1090
  # Drop any inherited `options=`: it outranks PGOPTIONS and would pin psql to
  # another schema.
  (set -a; source "$BASE_ENV"; printf '%s' "${DATABASE_URL:?DATABASE_URL missing from $BASE_ENV}") |
    sed -E 's/([?&])options=[^&]*(&|$)/\1/; s/[?&]$//'
}

# Start a throwaway Postgres and write the base env the CI job writes. Its data
# lives under SANDBOX_ROOT rather than RUN_DIR: `/run/moatless` is a 1 MiB tmpfs
# in a pod, and initdb fails there with ENOSPC. Postgres refuses root, so CI
# keeps its service container.
start_standalone() {
  : "${MODEL_GATEWAY_HUB_URL:?--standalone needs MODEL_GATEWAY_HUB_URL, the CLIProxyAPI hub}"
  : "${MODEL_GATEWAY_HUB_KEY:?--standalone needs MODEL_GATEWAY_HUB_KEY, an inference key the hub minted}"
  local bin port
  bin="$(pg_bin_dir)"
  port="$(free_port)"
  PG_DATA="${SANDBOX_ROOT}/pg"
  PG_CTL="${bin}/pg_ctl"
  log "Starting Postgres on 127.0.0.1:${port} (log: ${SANDBOX_ROOT}/postgres.log)"
  "${bin}/initdb" -D "$PG_DATA" -U moatless --auth=trust -E UTF8 --no-sync > "${SANDBOX_ROOT}/initdb.log"
  "$PG_CTL" -D "$PG_DATA" -l "${SANDBOX_ROOT}/postgres.log" -w \
    -o "-h 127.0.0.1 -p ${port} -k ${PG_DATA} -c fsync=off" start > /dev/null
  BASE_ENV="${RUN_DIR}/backend.env"
  (
    umask 077
    echo "DATABASE_URL=postgresql://moatless@127.0.0.1:${port}/postgres"
    echo "MODEL_GATEWAY_HUB_URL=${MODEL_GATEWAY_HUB_URL%/}"
    echo "MODEL_GATEWAY_HUB_KEY=${MODEL_GATEWAY_HUB_KEY}"
    python3 -c 'import base64, os; print("SECRETS_ENCRYPTION_KEY=" + base64.b64encode(os.urandom(32)).decode())'
    python3 -c 'import secrets; print("TASK_TOKEN_SECRET=" + secrets.token_hex(32))'
  ) > "$BASE_ENV"
  # The hub key on both provider keys, as in CI. A pod's own Claude or Codex
  # login, or base URLs naming the deployed gateway, would bypass the hub.
  local hub="${MODEL_GATEWAY_HUB_URL%/}"
  unset CLAUDE_CODE_OAUTH_TOKEN CODEX_AUTH_JSON ANTHROPIC_AUTH_TOKEN
  export ANTHROPIC_BASE_URL="$hub" ANTHROPIC_API_KEY="$MODEL_GATEWAY_HUB_KEY"
  export OPENAI_BASE_URL="${hub}/v1" OPENAI_API_KEY="$MODEL_GATEWAY_HUB_KEY"
  export PI_E2E_HUB=1 MINI_SWE_E2E_HUB=1
  # Antigravity runs only where its CLI is installed for the local sandboxes.
  if command -v agy >/dev/null; then export ANTIGRAVITY_E2E_HUB=1; fi
}

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'
}

# Pids whose environment names the run's sandbox root: the backend
# (`LOCAL_SANDBOX_ROOT`), each sandbox (`HOME`, `TMPDIR`), and every agent and
# command they started, whatever session or group those moved to.
run_pids() {
  local root="$1" proc
  if [ ! -d /proc ]; then
    python3 - "$root" <<'PYCODE'
import os, re, subprocess, sys
root = re.escape(sys.argv[1])
rows = subprocess.check_output(['ps', 'eww', '-axo', 'pid=,command='], text=True)
for row in rows.splitlines():
    pid, _, command = row.strip().partition(' ')
    if pid.isdigit() and int(pid) not in (os.getpid(), os.getppid()) and re.search(r'\b(?:LOCAL_SANDBOX_ROOT|HOME|TMPDIR)=' + root + r'(?:/|\s|$)', command):
        print(pid)
PYCODE
    return
  fi
  for proc in /proc/[0-9]*; do
    [ "${proc#/proc/}" != "$$" ] || continue
    # An `if`, so a last non-match cannot fail the caller's `$(...)` under `set -e`.
    if grep -qzE "=${root}(/|$)" "${proc}/environ" 2>/dev/null; then
      echo "${proc#/proc/}"
    fi
  done
}

# SIGTERM the run's processes, then SIGKILL what is left after 10s.
stop_run() {
  local root="$1" pids
  pids="$(run_pids "$root")"
  [ -n "$pids" ] || return 0
  # shellcheck disable=SC2086
  kill -TERM $pids 2>/dev/null || true
  for _ in $(seq 1 10); do
    [ -n "$(run_pids "$root")" ] || return 0
    sleep 1
  done
  # shellcheck disable=SC2086
  kill -KILL $(run_pids "$root") 2>/dev/null || true
}

sweep() {
  local older_than_hours=3 dry_run=0
  while [ $# -gt 0 ]; do
    case "$1" in
      --older-than-hours) older_than_hours="$2"; shift 2 ;;
      --dry-run) dry_run=1; shift ;;
      *) log "unknown sweep option: $1"; exit 2 ;;
    esac
  done
  local db cutoff schema epoch
  db="$(base_database_url)"
  cutoff=$(( $(date +%s) - older_than_hours * 3600 ))
  for schema in $(psql "$db" -Atc "SELECT nspname FROM pg_namespace WHERE nspname LIKE 'e2e\_%'"); do
    [[ "$schema" =~ $SCHEMA_PATTERN ]] || continue
    epoch="${schema#e2e_}"; epoch="${epoch%%_*}"
    [ "$epoch" -lt "$cutoff" ] || continue
    if [ "$dry_run" = 1 ]; then
      log "would stop /tmp/le-${schema#e2e_}'s processes and drop ${schema}"
    else
      log "stopping /tmp/le-${schema#e2e_}'s processes and dropping ${schema}"
      stop_run "/tmp/le-${schema#e2e_}"
      psql "$db" -qc "DROP SCHEMA \"${schema}\" CASCADE"
    fi
  done
  local dir
  for dir in /tmp/le-[0-9]*_* "${RUNTIME_DIR}"/local-e2e/e2e_[0-9]*_*; do
    [ -d "$dir" ] || continue
    epoch="${dir##*/}"; epoch="${epoch#le-}"; epoch="${epoch#e2e_}"; epoch="${epoch%%_*}"
    [[ "$epoch" =~ ^[0-9]+$ ]] && [ "$epoch" -lt "$cutoff" ] || continue
    if [ "$dry_run" = 1 ]; then
      log "would remove ${dir}"
    else
      log "removing ${dir}"
      case "$dir" in /tmp/le-*) stop_run "$dir" ;; esac
      rm -rf "$dir"
    fi
  done
}

if [ "${1:-}" = "sweep" ]; then
  shift
  sweep "$@"
  exit 0
fi

SKIP_BUILD=0
KEEP=0
STANDALONE=0
while [ $# -gt 0 ]; do
  case "$1" in
    --skip-build) SKIP_BUILD=1; shift ;;
    --keep) KEEP=1; shift ;;
    --standalone) STANDALONE=1; shift ;;
    --) shift; break ;;
    *) log "unknown option: $1"; exit 2 ;;
  esac
done

DB_URL=""
PG_CTL=""
SCHEMA="e2e_$(date +%s)_$(head -c 4 /dev/urandom | od -An -tx1 | tr -d ' \n')"
# Short: the sandbox's credential socket under it must fit a 108-byte path.
SANDBOX_ROOT="/tmp/le-${SCHEMA#e2e_}"
RUN_DIR="${RUNTIME_DIR}/local-e2e/${SCHEMA}"
# Names the base env does not set: the subshell below sources it.
HTTP_PORT="$(free_port)"
RPC_PORT="$(free_port)"
PROM_PORT="$(free_port)"
AUTHZ_PORT="$(free_port)"
BASE_URL="http://127.0.0.1:${HTTP_PORT}"
RUN_ADMIN_EMAIL="admin@localhost"
RUN_ADMIN_PASSWORD="$(head -c 18 /dev/urandom | base64 | tr -d '/+=')"
BACKEND_PID=""

cleanup() {
  local status=$?
  if [ -n "$BACKEND_PID" ]; then
    stop_run "$SANDBOX_ROOT"
    # Reaped here, or bash reports the kill as if the backend had crashed.
    wait "$BACKEND_PID" 2>/dev/null || true
  fi
  if [ -n "$PG_CTL" ]; then
    # Usually already down: its `PGDATA` names SANDBOX_ROOT, so `stop_run`
    # signals it. Its data goes with SANDBOX_ROOT, so no schema is dropped.
    if "$PG_CTL" -D "$PG_DATA" status > /dev/null 2>&1; then
      "$PG_CTL" -D "$PG_DATA" -m fast stop > /dev/null || log "could not stop Postgres in ${PG_DATA}"
    fi
  elif [ "$KEEP" = 0 ] && [ -n "$DB_URL" ]; then
    psql "$DB_URL" -qc "DROP SCHEMA IF EXISTS \"${SCHEMA}\" CASCADE" || log "could not drop ${SCHEMA}; run: $0 sweep"
  fi
  if [ "$KEEP" = 1 ]; then
    log "Kept schema ${SCHEMA}, ${SANDBOX_ROOT} and ${RUN_DIR}"
  else
    rm -rf "$SANDBOX_ROOT" "$RUN_DIR"
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

mkdir -p "$SANDBOX_ROOT" "$RUN_DIR"
chmod 700 "$RUN_DIR"

if [ "$STANDALONE" = 1 ]; then
  start_standalone
fi
DB_URL="$(base_database_url)"

if [ "$(uname -s)" = Darwin ] && ! command -v setsid >/dev/null; then
  mkdir -p "$RUN_DIR/bin"
  cat > "$RUN_DIR/bin/setsid" <<'PYCODE'
#!/usr/bin/env python3
import os, sys
os.setsid()
os.execvp(sys.argv[1], sys.argv[1:])
PYCODE
  chmod 700 "$RUN_DIR/bin/setsid"
  export PATH="$RUN_DIR/bin:$PATH"
fi

if [ "$SKIP_BUILD" = 0 ]; then
  log "Building backend, sandbox and CLI"
  cargo build -p moatless-backend -p moatless-sandbox -p moatless-cli
fi

log "Creating schema ${SCHEMA}"
psql "$DB_URL" -qc "CREATE SCHEMA \"${SCHEMA}\""

# `search_path` in the URL scopes every pooled connection to the schema.
case "$DB_URL" in *\?*) SEP='&' ;; *) SEP='?' ;; esac
RUN_DB_URL="${DB_URL}${SEP}options=-c%20search_path%3D${SCHEMA}"

log "Starting backend on ${BASE_URL} (log: ${RUN_DIR}/backend.log)"
(
  set -a
  # shellcheck disable=SC1090
  source "$BASE_ENV"
  DATABASE_URL="$RUN_DB_URL"
  RUN_MIGRATIONS=true
  # The shadow env disables this; this run's dispatch queue is its own schema's,
  # and without it no agent turn ever completes.
  EVENT_HANDLER_ENABLED=true
  DATABASE_MAX_CONNECTIONS=5
  PORT="$HTTP_PORT"
  GRPC_PORT="$RPC_PORT"
  METRICS_PORT="$PROM_PORT"
  FRONTEND_URL="$BASE_URL"
  COOKIE_DOMAIN=
  SANDBOX_PROVIDER=local
  # 7 days, as in Docker Compose: a sleeping host cannot refresh the token.
  SANDBOX_USER_TOKEN_TTL_SECS=604800
  LOCAL_SANDBOX_ROOT="$SANDBOX_ROOT"
  LOCAL_SANDBOX_BIN="${BIN_DIR}/sandbox"
  AUTH_PROVIDER=local
  # Claude Code refuses to skip permissions under root (CI's container) without it.
  IS_SANDBOX=1
  ADMIN_USERNAME=admin
  ADMIN_EMAIL="$RUN_ADMIN_EMAIL"
  ADMIN_PASSWORD="$RUN_ADMIN_PASSWORD"
  # The second people the suites sign in as; see tests/shared/declared-users.json.
  DECLARED_USERS_JSON="$(cat "${REPO_ROOT}/tests/shared/declared-users.json")"
  E2E_USER_PASSWORD=integration-test-password
  # The connections trigger fixtures hang off; their secrets are placeholders.
  DECLARED_CONNECTIONS_JSON="$(cat "${REPO_ROOT}/tests/shared/declared-connections.json")"
  E2E_SLACK_BOT_TOKEN=e2e-placeholder
  E2E_SLACK_SIGNING_SECRET=e2e-placeholder
  PLUGIN_REPOSITORIES_JSON="$(cat "${REPO_ROOT}/tests/shared/declared-plugins.json")"
  # Every Workspace gets the plugin the plugins chain asks the agent about.
  WORKSPACE_DEFAULTS_JSON='{"skills":{"adspirer-mcp-plugin":["*"]}}'
  # The sealed Workspace the sealed-lockdown chain probes from. A local sandbox
  # never reaches the zone's gateway, so its addresses only have to parse.
  SANDBOX_PROFILES='{"e2e-sealed":{"serviceAccount":"moatless-e2e-sealed","zone":{"gateway":"e2e","gatewayHost":"e2e-gateway","clusterIp":"127.0.0.1","sealed":true}}}'
  SANDBOX_ROLE_DEFAULTS=
  K8S_BACKEND_SERVICE_IP=127.0.0.1
  EGRESS_AUTHZ_TOKEN=e2e-placeholder
  EGRESS_AUTHZ_PORT="$AUTHZ_PORT"
  DECLARED_WORKSPACES_JSON='[{"key":"e2e-sealed","name":"Sealed probe","profile":"e2e-sealed"}]'
  set +a
  exec "${BIN_DIR}/moatless-backend"
) > "${RUN_DIR}/backend.log" 2>&1 &
BACKEND_PID=$!

for _ in $(seq 1 180); do
  if curl -fsS "${BASE_URL}/health" > /dev/null 2>&1; then break; fi
  if ! kill -0 "$BACKEND_PID" 2>/dev/null; then
    tail -20 "${RUN_DIR}/backend.log" >&2
    log "Backend exited before it was healthy"
    exit 1
  fi
  sleep 1
done
curl -fsS "${BASE_URL}/health" > /dev/null || {
  tail -30 "${RUN_DIR}/backend.log" >&2
  log "Backend not healthy after 180s"
  exit 1
}

# The git proxy clones the fixture repository only with the user's own connection.
CLONE_TOKEN="${GITHUB_PAT:-${E2E_CLONE_TOKEN:-}}"
if [ -n "$CLONE_TOKEN" ]; then
  log "Seeding the test administrator's GitHub connection"
  CLONE_TOKEN="$CLONE_TOKEN" python3 - <<'PYCODE' | PGOPTIONS="-c search_path=${SCHEMA}" psql "$DB_URL" -q -v ON_ERROR_STOP=1
import os
print(r'\set VERBOSITY terse')
pat = os.environ['CLONE_TOKEN'].replace("'", "''")
print("INSERT INTO provider_tokens (user_id, owner_user_id, provider, auth_method, access_token, token_type, scope) SELECT id, id, 'github', 'manual', '" + pat + "', 'Bearer', 'user' FROM users WHERE email = 'admin@localhost';")
PYCODE
fi

# An API-key auth.json satisfies the Codex connection check without an OAuth
# refresh token. Its placeholder JWTs never expire, so the backend never tries
# to refresh them.
if [ -n "${OPENAI_API_KEY:-}" ]; then
  log "Seeding a global Codex connection (API-key mode)"
  CODEX_BLOB="$(python3 - <<'EOF'
import base64, datetime, json, os
def jwt(claims):
    part = lambda value: base64.urlsafe_b64encode(json.dumps(value).encode()).decode().rstrip("=")
    return f"{part({'alg': 'none', 'typ': 'JWT'})}.{part(claims)}.e2e"
never = 4102444800
print(json.dumps({
    "auth_mode": "apikey",
    "OPENAI_API_KEY": os.environ["OPENAI_API_KEY"],
    "tokens": {
        "id_token": jwt({"exp": never, "email": "admin@localhost"}),
        "access_token": jwt({"exp": never}),
        "refresh_token": "e2e-none",
        "account_id": None,
    },
    "last_refresh": datetime.datetime.now(datetime.timezone.utc).isoformat(),
}))
EOF
)"
  PGOPTIONS="-c search_path=${SCHEMA}" psql "$DB_URL" -q -v ON_ERROR_STOP=1 -v blob="$CODEX_BLOB" <<'SQL'
INSERT INTO provider_tokens (provider, auth_method, access_token, token_type, connected_at, updated_at, scope)
VALUES ('codex', 'manual', :'blob', 'Bearer', NOW(), NOW(), 'global');
SQL
  unset CODEX_BLOB
fi

if [ -n "${LOCAL_E2E_SEED_SQL:-}" ]; then
  log "Seeding the isolated schema from ${LOCAL_E2E_SEED_SQL}"
  PGOPTIONS="-c search_path=${SCHEMA}" psql "$DB_URL" -q -v ON_ERROR_STOP=1 -f "$LOCAL_E2E_SEED_SQL"
fi

# Publishing needs a bucket, and a page's token needs a signing key.
ARTIFACT_PAGES="$(
  set -a
  # shellcheck disable=SC1090
  source "$BASE_ENV"
  if [ -n "${S3_BUCKET_NAME:-}" ] && [ -n "${SESSION_JWT_SECRET:-${TASK_TOKEN_SECRET:-}}" ]; then
    echo 1
  fi
)"

log "Running the suite (profile local)"
# A sandbox's own login outranks MOATLESS_API_KEY in the CLI, so it goes.
env -u IS_SANDBOX -u TASK_ID -u SANDBOX_ID \
  USER_AUTH_TOKEN= \
  HOME="$RUN_DIR" \
  E2E_PROFILE=local \
  E2E_LOCAL_SANDBOX_ROOT="$SANDBOX_ROOT" \
  E2E_BACKEND_LOG="${RUN_DIR}/backend.log" \
  E2E_ARTIFACT_PAGES="$ARTIFACT_PAGES" \
  MOATLESS_API_URL="$BASE_URL" \
  FRONTEND_URL="$BASE_URL" \
  ADMIN_USERNAME="$RUN_ADMIN_EMAIL" \
  ADMIN_PASSWORD="$RUN_ADMIN_PASSWORD" \
  MOAT_BIN="${MOAT_BIN:-${BIN_DIR}/moat}" \
  bunx playwright test --config tests/api/playwright.config.ts "$@"

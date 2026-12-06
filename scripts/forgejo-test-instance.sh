#!/usr/bin/env bash
# Start a Forgejo over HTTPS for the Forgejo driver and git proxy tests, and
# seed it. Prints the variables the tests read as `export` lines, which CI
# appends to $GITHUB_ENV.
#
#   eval "$(scripts/forgejo-test-instance.sh start)"
#   scripts/forgejo-test-instance.sh stop
#
# The TLS certificate is signed by a throwaway CA, whose PEM is
# FORGEJO_E2E_CA: the tests trust it through the per-host CA bundle. A
# forgejo-runner labelled `host` runs workflows in its own container, so a
# test can produce real Actions runs and their `action_run_*` webhooks.
set -euo pipefail

IMAGE="${FORGEJO_IMAGE:-codeberg.org/forgejo/forgejo:15}"
NAME="${FORGEJO_CONTAINER:-moatless-forgejo-test}"
RUNNER_IMAGE="${FORGEJO_RUNNER_IMAGE:-data.forgejo.org/forgejo/runner:11}"
RUNNER="$NAME-runner"
PORT="${FORGEJO_PORT:-3443}"
DIR="${FORGEJO_DIR:-${RUNNER_TEMP:-/tmp}/moatless-forgejo-test}"
HOST="localhost:${PORT}"
ADMIN=moatless-admin
PASSWORD=moatless-admin-password
ORG=moatless-e2e
REPO=skills
BRANCHES=60

log() { echo "$*" >&2; }

stop() {
  docker rm -f "$RUNNER" >/dev/null 2>&1 || true
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  rm -rf "$DIR"
}

certificates() {
  mkdir -p "$DIR/certs"
  cd "$DIR/certs"
  openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=moatless-test-ca" \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign" \
    -keyout ca.key -out ca.pem 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" -keyout key.pem -out server.csr 2>/dev/null
  printf 'subjectAltName=DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' >ext.cnf
  openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 \
    -extfile ext.cnf -out cert.pem 2>/dev/null
  chmod 644 ./*.pem
  cd - >/dev/null
}

api() {
  local method=$1 path=$2
  shift 2
  curl -sf --cacert "$DIR/certs/ca.pem" -X "$method" "https://$HOST/api/v1/$path" \
    -H "Authorization: token $TOKEN" -H 'Content-Type: application/json' "$@"
}

put_file() {
  local path=$1 content=$2 branch=${3:-main}
  api POST "repos/$ORG/$REPO/contents/$path" \
    -d "{\"branch\":\"$branch\",\"content\":\"$(printf '%s' "$content" | base64 -w0)\",\"message\":\"add $path\"}" >/dev/null
}

# Create user $1, a collaborator with permission $2 on the seeded repository,
# and print a token of theirs.
user_with_token() {
  local user=$1 permission=$2 password=$1-password
  api POST admin/users -d "{\"username\":\"$user\",\"email\":\"$user@example.com\",\"password\":\"$password\",\"must_change_password\":false}" >/dev/null
  api PUT "repos/$ORG/$REPO/collaborators/$user" -d "{\"permission\":\"$permission\"}" >/dev/null
  curl -sf --cacert "$DIR/certs/ca.pem" -u "$user:$password" -H 'Content-Type: application/json' \
    -X POST "https://$HOST/api/v1/users/$user/tokens" \
    -d '{"name":"e2e","scopes":["all"]}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["sha1"])'
}

# A second token for an existing user, carrying only `$2`'s scopes.
scoped_token() {
  local user=$1 scopes=$2 password=$1-password
  curl -sf --cacert "$DIR/certs/ca.pem" -u "$user:$password" -H 'Content-Type: application/json' \
    -X POST "https://$HOST/api/v1/users/$user/tokens" \
    -d "{\"name\":\"e2e-scoped\",\"scopes\":$scopes}" | python3 -c 'import json,sys;print(json.load(sys.stdin)["sha1"])'
}

start() {
  stop
  certificates
  # Copied in rather than mounted: a remote Docker daemon sees none of our paths.
  # `host-gateway` lets the instance deliver webhooks to a test on this host.
  docker create --name "$NAME" -p "$PORT:3000" --add-host=host.docker.internal:host-gateway \
    -e FORGEJO__database__DB_TYPE=sqlite3 \
    -e FORGEJO__security__INSTALL_LOCK=true \
    -e FORGEJO__server__PROTOCOL=https \
    -e FORGEJO__server__CERT_FILE=/cert.pem \
    -e FORGEJO__server__KEY_FILE=/key.pem \
    -e FORGEJO__server__DOMAIN=localhost \
    -e FORGEJO__server__ROOT_URL="https://$HOST/" \
    -e FORGEJO__webhook__ALLOWED_HOST_LIST='*' \
    -e FORGEJO__webhook__SKIP_TLS_VERIFY=true \
    -e FORGEJO__actions__ENABLED=true \
    "$IMAGE" >/dev/null
  docker cp "$DIR/certs/cert.pem" "$NAME:/cert.pem"
  docker cp "$DIR/certs/key.pem" "$NAME:/key.pem"
  docker start "$NAME" >/dev/null
  for _ in $(seq 1 60); do
    curl -sf --cacert "$DIR/certs/ca.pem" "https://$HOST/api/v1/version" >/dev/null && break
    sleep 1
  done
  docker exec -u git "$NAME" forgejo admin user create --admin --username "$ADMIN" \
    --password "$PASSWORD" --email admin@example.com --must-change-password=false >/dev/null
  TOKEN=$(curl -sf --cacert "$DIR/certs/ca.pem" -u "$ADMIN:$PASSWORD" -H 'Content-Type: application/json' \
    -X POST "https://$HOST/api/v1/users/$ADMIN/tokens" \
    -d '{"name":"e2e","scopes":["all"]}' | python3 -c 'import json,sys;print(json.load(sys.stdin)["sha1"])')

  api POST orgs -d "{\"username\":\"$ORG\"}" >/dev/null
  api POST "orgs/$ORG/repos" -d "{\"name\":\"$REPO\",\"private\":true,\"auto_init\":true,\"default_branch\":\"main\"}" >/dev/null
  put_file ".claude/skills/review/SKILL.md" $'---\nname: review\ndescription: Review a change\n---\nRead the diff.\n'
  put_file ".moatless/workspaces.yaml" $'workspaces: []\n'
  # A symlinked skill, as `.agents/skills` mirrors `.claude/skills` in many
  # repos; the contents API writes no symlinks, so it is pushed.
  local work="$DIR/work"
  git -c http.sslCAInfo="$DIR/certs/ca.pem" clone -q "https://$ADMIN:$TOKEN@$HOST/$ORG/$REPO.git" "$work"
  mkdir -p "$work/.agents/skills"
  ln -s ../../.claude/skills/review "$work/.agents/skills/review"
  git -C "$work" add -A
  git -C "$work" -c user.name=e2e -c user.email=e2e@example.com commit -qm 'link a skill'
  git -C "$work" -c http.sslCAInfo="$DIR/certs/ca.pem" push -q origin main
  rm -rf "$work"
  for i in $(seq 1 "$BRANCHES"); do
    api POST "repos/$ORG/$REPO/branches" -d "{\"new_branch_name\":\"feature-$i\",\"old_branch_name\":\"main\"}" >/dev/null
  done
  # Shares the instance's network, so it reaches it at its own localhost:3000.
  local runner_token
  runner_token=$(docker exec -u git "$NAME" forgejo actions generate-runner-token)
  docker create --name "$RUNNER" --network "container:$NAME" -u 0 -e SSL_CERT_FILE=/ca.pem \
    --entrypoint sh "$RUNNER_IMAGE" -c "cd /tmp && forgejo-runner register --no-interactive \
      --instance https://localhost:3000 --token $runner_token --name e2e --labels host:host \
      && forgejo-runner daemon" >/dev/null
  docker cp "$DIR/certs/ca.pem" "$RUNNER:/ca.pem"
  docker start "$RUNNER" >/dev/null
  # An instance bot that writes, and a reader whose own token cannot push.
  BOT_TOKEN=$(user_with_token moatless-bot write)
  READER_TOKEN=$(user_with_token moatless-reader read)
  REPOSITORY_TOKEN=$(scoped_token moatless-reader '["read:repository"]')
  # The pull request tests open one from feature-1, which needs a change.
  put_file "notes/pull-request.md" $'A change to open a pull request from.\n' feature-1

  echo "export FORGEJO_E2E_HOST=$HOST"
  echo "export FORGEJO_E2E_TOKEN=$TOKEN"
  echo "export FORGEJO_TOKEN=$TOKEN"
  echo "export FORGEJO_E2E_CA=$DIR/certs/ca.pem"
  echo "export FORGEJO_E2E_REPO=$ORG/$REPO"
  echo "export FORGEJO_E2E_BRANCHES=$((BRANCHES + 1))"
  echo "export FORGEJO_E2E_REMOTE=https://$HOST/$ORG/$REPO.git"
  echo "export FORGEJO_E2E_BOT_TOKEN=$BOT_TOKEN"
  echo "export FORGEJO_E2E_READER_TOKEN=$READER_TOKEN"
  echo "export FORGEJO_E2E_REPOSITORY_TOKEN=$REPOSITORY_TOKEN"
}

case "${1:-}" in
start) start ;;
stop) stop ;;
*)
  log "usage: $0 start|stop"
  exit 2
  ;;
esac

#!/usr/bin/env bash
# Renders the chart with each fixture in fixtures/ and checks the result.
# A fixture's header comments say what to check:
#   # expect: <text>   the render contains <text>
#   # reject: <text>   the render does not contain <text>
#   # env: <NAME>=<value>   a container's env sets <NAME> to <value>
#   # fail: <text>     the render fails with <text> in its error
# Every zone gateway's envoy.yaml in a passing render goes through
# `envoy --mode validate`: the local `envoy`, else the chart's image in Docker,
# with the gateway's tls-sds.yaml and a throwaway certificate beside it.
# ENVOY_VALIDATE=skip skips that step.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
chart=$(dirname "$here")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
failures=0

for tool in helm yq; do
  command -v "$tool" >/dev/null || { echo "render.sh needs $tool on PATH" >&2; exit 2; }
done
if [ "${ENVOY_VALIDATE:-}" != skip ]; then
  if ! command -v envoy >/dev/null && ! command -v docker >/dev/null; then
    echo "render.sh needs envoy or docker on PATH, or ENVOY_VALIDATE=skip" >&2
    exit 2
  fi
  command -v openssl >/dev/null || { echo "render.sh needs openssl on PATH" >&2; exit 2; }
fi

fail() {
  echo "FAIL $1: $2" >&2
  failures=$((failures + 1))
}

directives() {
  sed -n "s/^# $2: //p" "$1"
}

# Every container's literal env as NAME=value lines.
container_env() {
  yq -r 'select(.kind == "Deployment") | .spec.template.spec.containers[].env[]? | select(has("value")) | .name + "=" + .value' "$1"
}

# A gateway pod's files, under `$1`: /etc/envoy holds the rendered ConfigMap's
# files, /etc/envoy-tls the certificate tls-sds.yaml names, and
# /var/run/zone-credentials a placeholder secret for each credential route.
stage_gateway() {
  local root=$1 render=$2 map=$3 key file
  mkdir -p "$root/etc/envoy" "$root/etc/envoy-tls" "$root/var/run/zone-credentials"
  for key in envoy.yaml tls-sds.yaml; do
    yq -r "select(.kind == \"ConfigMap\" and .metadata.name == \"$map\") | .data[\"$key\"] // \"\"" "$render" |
      sed -e 's/@@EGRESS_AUTHZ_TOKEN@@/token/' -e 's/@@INGRESS_ADDRESS@@/203.0.113.10/g' >"$root/etc/envoy/$key"
  done
  if [ ! -e "$work/tls.crt" ]; then
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=zone-gateway \
      -keyout "$work/tls.key" -out "$work/tls.crt" 2>/dev/null
  fi
  cp "$work/tls.crt" "$work/tls.key" "$root/etc/envoy-tls/"
  # A credential route's SDS secret is named after its file.
  for file in $(grep -o '/var/run/zone-credentials/[A-Za-z0-9_.-]*\.yaml' "$root/etc/envoy/envoy.yaml" | sort -u); do
    file=$(basename "$file" .yaml)
    cat >"$root/var/run/zone-credentials/$file.yaml" <<SECRET
resources:
  - "@type": type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.Secret
    name: $file
    generic_secret: {secret: {inline_string: placeholder}}
SECRET
  done
}

# Moves the staged files' absolute paths under `$2`, where Envoy finds them.
relocate() {
  sed -i.bak -e "s#/etc/envoy-tls#$2/etc/envoy-tls#g" -e "s#/etc/envoy/#$2/etc/envoy/#g" \
    -e "s#/var/run/zone-credentials#$2/var/run/zone-credentials#g" "$1"/etc/envoy/*.yaml
  rm "$1"/etc/envoy/*.bak
}

validate_envoy() {
  local name=$1 render=$2 maps map image output
  maps=$(yq -r 'select(.kind == "ConfigMap" and .data["envoy.yaml"] != null) | .metadata.name' "$render")
  if [ -z "$maps" ] || [ "${ENVOY_VALIDATE:-}" = skip ]; then return 0; fi
  if ! command -v envoy >/dev/null; then
    image=$(grep -o 'envoyproxy/envoy:[^"'"'"' ]*' "$render" | head -1) || true
    if [ -z "$image" ]; then
      fail "$name" "no envoyproxy/envoy image in the render to validate with"
      return 0
    fi
    if ! output=$(docker pull -q "$image" 2>&1); then
      fail "$name" "docker pull $image: $output"
      return 0
    fi
  fi
  for map in $maps; do
    local root="$work/$name/$map"
    stage_gateway "$root" "$render" "$map"
    if command -v envoy >/dev/null; then
      relocate "$root" "$root"
      output=$(envoy --mode validate -c "$root/etc/envoy/envoy.yaml" 2>&1) || fail "$name" "$map: $output"
    else
      # Streamed, not bind-mounted: a runner's Docker daemon may run in
      # another container, which cannot see this runner's files.
      relocate "$root" /tmp/gateway
      output=$(tar -C "$root" -cf - . | docker run -i --rm --entrypoint sh "$image" -c \
        'mkdir -p /tmp/gateway && tar -xf - -C /tmp/gateway && exec envoy --mode validate -c /tmp/gateway/etc/envoy/envoy.yaml' 2>&1) ||
        fail "$name" "$map: $output"
    fi
  done
}

# Every gateway connection manager logs the TCP peer and forwards no header
# carrying it: see `moatless.zoneGatewayClientAddress`.
check_client_address() {
  local name=$1 render=$2 loose
  loose=$(yq -r 'select(.kind == "ConfigMap" and .data["envoy.yaml"] != null) | .data["envoy.yaml"]' "$render" |
    yq -r '.. | select(type == "!!map" and has("@type") and (.["@type"] | test("HttpConnectionManager$")))
      | select(.use_remote_address != true or .skip_xff_append != true
        or ((.route_config.request_headers_to_remove // []) | contains(["x-envoy-external-address"]) | not))
      | .stat_prefix')
  [ -z "$loose" ] || fail "$name" "connection managers without the client address settings: $loose"
}

for fixture in "$here"/fixtures/*.yaml; do
  name=$(basename "$fixture" .yaml)
  render="$work/$name.yaml"
  expected_error=$(directives "$fixture" fail)
  if helm template test "$chart" -f "$fixture" >"$render" 2>"$work/$name.err"; then
    if [ -n "$expected_error" ]; then
      fail "$name" "rendered, but should fail with: $expected_error"
      continue
    fi
  else
    if [ -z "$expected_error" ]; then
      fail "$name" "$(cat "$work/$name.err")"
    elif ! grep -qF -- "$expected_error" "$work/$name.err"; then
      fail "$name" "failed without '$expected_error': $(cat "$work/$name.err")"
    fi
    continue
  fi
  while IFS= read -r text; do
    [ -n "$text" ] && ! grep -qF -- "$text" "$render" && fail "$name" "no '$text' in the render"
  done < <(directives "$fixture" expect)
  while IFS= read -r text; do
    [ -n "$text" ] && grep -qF -- "$text" "$render" && fail "$name" "'$text' in the render"
  done < <(directives "$fixture" reject)
  while IFS= read -r pair; do
    [ -n "$pair" ] && ! grep -qxF -- "$pair" <(container_env "$render") && fail "$name" "no env '$pair' in the render"
  done < <(directives "$fixture" env)
  check_client_address "$name" "$render"
  validate_envoy "$name" "$render"
done

if [ "$failures" -gt 0 ]; then
  echo "$failures chart render check(s) failed" >&2
  exit 1
fi
echo "Every chart render check passed"

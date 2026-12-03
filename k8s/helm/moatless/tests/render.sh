#!/usr/bin/env bash
# Renders the chart with each fixture in fixtures/ and checks the result.
# A fixture's header comments say what to check:
#   # expect: <text>   the render contains <text>
#   # reject: <text>   the render does not contain <text>
#   # fail: <text>     the render fails with <text> in its error
# Every zone gateway's envoy.yaml in a passing render goes through
# `envoy --mode validate`: the local `envoy`, else the chart's image in Docker.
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
if [ "${ENVOY_VALIDATE:-}" != skip ] && ! command -v envoy >/dev/null && ! command -v docker >/dev/null; then
  echo "render.sh needs envoy or docker on PATH, or ENVOY_VALIDATE=skip" >&2
  exit 2
fi

fail() {
  echo "FAIL $1: $2" >&2
  failures=$((failures + 1))
}

directives() {
  sed -n "s/^# $2: //p" "$1"
}

validate_envoy() {
  local name=$1 render=$2 dir="$work/$1-envoy"
  mkdir -p "$dir"
  yq -r 'select(.kind == "ConfigMap" and .data["envoy.yaml"] != null) | .metadata.name' "$render" |
    while read -r map; do
      yq -r "select(.kind == \"ConfigMap\" and .metadata.name == \"$map\") | .data[\"envoy.yaml\"]" "$render" |
        sed 's/@@EGRESS_AUTHZ_TOKEN@@/token/' >"$dir/$map.yaml"
    done
  # A render without a gateway has no config, and no Envoy image to find.
  compgen -G "$dir/*.yaml" >/dev/null || return 0
  if [ "${ENVOY_VALIDATE:-}" = skip ]; then return 0; fi
  local image
  image=$(grep -o 'envoyproxy/envoy:[^"'"'"' ]*' "$render" | head -1) || true
  for config in "$dir"/*.yaml; do
    [ -e "$config" ] || continue
    local output
    if command -v envoy >/dev/null; then
      output=$(envoy --mode validate -c "$config" 2>&1) || fail "$name" "$(basename "$config"): $output"
    else
      output=$(docker run --rm -v "$dir:/cfg:ro" "$image" \
        envoy --mode validate -c "/cfg/$(basename "$config")" 2>&1) ||
        fail "$name" "$(basename "$config"): $output"
    fi
  done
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
  validate_envoy "$name" "$render"
done

if [ "$failures" -gt 0 ]; then
  echo "$failures chart render check(s) failed" >&2
  exit 1
fi
echo "Every chart render check passed"

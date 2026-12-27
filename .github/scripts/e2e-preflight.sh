#!/usr/bin/env bash
# e2e-preflight.sh — fail in seconds, naming what is missing, before the E2E job
# compiles for half an hour.
#
# Reads CLIPROXY_URL, CLIPROXY_API_KEY and E2E_GITHUB_PAT_SET ("true" when the
# secret has a value). Writes `codex` to $GITHUB_OUTPUT: whether the hub serves
# the suite's Codex model. Model ids are those of tests/shared/models.ts.
set -euo pipefail

CLAUDE_ID=claude-haiku-5-5
CODEX_ID=gpt-6-luna
missing=0
out() { echo "$1" >> "${GITHUB_OUTPUT:-/dev/stdout}"; }

if [ -z "${CLIPROXY_URL:-}" ]; then
  echo "::error::Repository variable CLIPROXY_URL is not set: the model hub's public URL"
  missing=1
fi
if [ -z "${CLIPROXY_API_KEY:-}" ]; then
  echo "::error::Repository secret CLIPROXY_API_KEY is not set: an inference key from the model hub"
  missing=1
fi
[ "$missing" = 0 ] || exit 1

if ! models="$(curl -fsS --max-time 30 --retry 2 -H "Authorization: Bearer ${CLIPROXY_API_KEY}" "${CLIPROXY_URL%/}/v1/models" | jq -er '.data[].id')"; then
  echo "::error::The model hub did not list its models"
  exit 1
fi
serves() { grep -qF -- "$1" <<< "$models"; }

if ! serves "$CLAUDE_ID"; then
  echo "::error::The model hub does not serve ${CLAUDE_ID}, so no Claude chain can run"
  exit 1
fi
if serves "$CODEX_ID"; then
  out codex=true
else
  out codex=false
  echo "::warning::The model hub does not serve ${CODEX_ID}: the Codex chains skip until it has a Codex account"
fi
if [ "${E2E_GITHUB_PAT_SET:-}" != true ]; then
  echo "::warning::Repository secret E2E_GITHUB_PAT is not set: the chains that create GitHub repositories skip"
fi

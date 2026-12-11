#!/usr/bin/env bash
# Keyless-signs each image reference given, skipping one this workflow at this
# ref already signed: a signature belongs to the digest, so a rerun or an
# unchanged image needs no new Rekor entry. A signature from another ref (a
# branch dispatch) does not count, because verification trusts only `main`'s.
# Signing goes through soap-platform-ci's `cosign-retry`, which outlasts a
# Rekor or Fulcio blip that cosign's own sub-second retries do not.
set -euo pipefail

identity="${GITHUB_SERVER_URL:?}/${GITHUB_WORKFLOW_REF:?}"
for ref in "$@"; do
  if cosign verify --certificate-identity "$identity" \
       --certificate-oidc-issuer https://token.actions.githubusercontent.com \
       "$ref" >/dev/null 2>&1; then
    echo "::notice title=Already signed::${ref} is signed by ${identity}; skipping."
    continue
  fi
  cosign-retry sign --yes "$ref"
done

#!/usr/bin/env bash
# e2e-nightly-issue.sh <success|failure> <summary> — keep one open issue while
# the nightly E2E run fails, and close it on the next green run.
#
# Needs GH_TOKEN with `issues: write`, GH_REPO and RUN_URL.
set -euo pipefail

TITLE='Nightly E2E run is failing'
result="$1"
summary="$2"
number="$(gh issue list --state open --author 'app/github-actions' --limit 200 --json number,title \
  --jq "[.[] | select(.title == \"${TITLE}\")][0].number // empty")"

if [ "$result" = success ]; then
  [ -z "$number" ] || gh issue close "$number" --comment "Green again: ${RUN_URL}"
  exit 0
fi

body="$(printf '%s\n\nRun: %s\n' "$summary" "$RUN_URL")"
if [ -n "$number" ]; then
  gh issue comment "$number" --body "$body"
else
  gh issue create --title "$TITLE" --body "$body"
fi

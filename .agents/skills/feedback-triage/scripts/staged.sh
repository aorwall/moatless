#!/usr/bin/env bash
# Read or replace the ids whose close is staged for a cluster: exactly the ids
# of its `closes/<slug>` page record, no more.
#
#   staged.sh read <slug>          # prints the ids as one JSON array
#   staged.sh set <slug> < ids.json  # replaces them with a JSON array, prints the count
#
# Kept apart from the full member set (`members.sh`): a member that joins
# after the close was staged, such as a recurrence, is never in this set, so
# it is neither hidden from the batch nor closed with the earlier fix. The ids
# live in `triage:staged:<slug>:<n>` entries of at most `CHUNK` ids each, as
# members do, since hundreds of ids pass the 16 KiB `MAX_BODY_BYTES`. `set []`
# deletes every chunk.
set -euo pipefail

scope="${SCOPE:-loop}"
chunk="${CHUNK:-250}"
cmd="${1:?usage: staged.sh read|set <slug>}"
slug="${2:?usage: staged.sh read|set <slug>}"
prefix="triage:staged:$slug:"
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

moat memory list --prefix "$prefix" --scope "$scope" --limit 500 --json \
  | jq -r '.items[].key' >"$dir/keys.txt"

case "$cmd" in
  read)
    echo '[]' >"$dir/ids-none.json"
    i=0
    while read -r k; do
      moat memory get "$k" --scope "$scope" --json | jq '.items[0].data.ids // []' >"$dir/ids-$i.json"
      i=$((i + 1))
    done <"$dir/keys.txt"
    jq -s 'add | unique' "$dir"/ids-*.json
    ;;
  set)
    jq 'if type == "array" then unique else error("ids must be a JSON array") end' >"$dir/all.json"
    total=$(jq length "$dir/all.json")
    : >"$dir/written.txt"
    for ((n = 0; n * chunk < total; n++)); do
      body=$(jq -c --argjson n "$n" --argjson c "$chunk" '{ids: .[$n * $c:($n + 1) * $c]}' "$dir/all.json")
      if (($(printf %s "$body" | wc -c) > 16384)); then
        echo "staged.sh: chunk $n of $slug passes 16 KiB; lower CHUNK" >&2
        exit 1
      fi
      moat memory put "$prefix$n" --scope "$scope" \
        --summary "Staged closes of $slug, part $n" --data "$body" >/dev/null
      echo "$prefix$n" >>"$dir/written.txt"
    done
    # Drop chunks the smaller set no longer fills.
    grep -vxF -f "$dir/written.txt" "$dir/keys.txt" >"$dir/stale.txt" || true
    while read -r k; do
      moat memory delete "$k" --scope "$scope" >/dev/null
    done <"$dir/stale.txt"
    echo "$total"
    ;;
  *) echo "staged.sh: unknown command $cmd" >&2; exit 1 ;;
esac

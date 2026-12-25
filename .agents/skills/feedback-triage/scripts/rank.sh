#!/usr/bin/env bash
# Set `bucket`, `priority.impact` and `priority.rank` on a JSON array of clusters:
#
#   rank.sh < clusters.json > ranked.json
#
# Only a `proposed` cluster with a member, no held approval and a `bucket` other
# than `close` is ranked. Exit 1 names each one without a `priority.harm` and
# `priority.ease` of 1 to 3. A rerun on its own output gives the same result.
set -euo pipefail

jq '
  def ranked: .status == "proposed" and .decision.held != true and .bucket != "close"
    and (.members // [] | length) > 0;
  def axis: type == "number" and . >= 1 and . <= 3;
  def bonus: (.members | length) as $n | (.reportedFrom // [] | length) as $repos
    | [(if $n >= 5 or $repos >= 3 then 2 elif $n >= 2 then 1 else 0 end),
       (if .priority.repeats then 1 else 0 end)] | max;

  [.[] | select(ranked) | select((.priority.harm | axis | not) or (.priority.ease | axis | not)) | .slug] as $bad
  | if ($bad | length) > 0
    then error("rank.sh: set priority.harm and priority.ease, 1 to 3, on: \($bad | join(", "))") else . end
  | map(if ranked then .priority.impact = .priority.harm + bonus
          | .bucket = (if .priority.impact >= 2 then "later" elif .priority.ease == 3 then "small" else "later" end)
        else .bucket = (.bucket // "later") end
        | if .priority then .priority |= (.rank = null | del(.score)) else . end)
  | ([.[] | select(ranked and .priority.impact >= 2)]
     | sort_by(.lastSeen) | reverse
     | sort_by([-.priority.impact, -.priority.ease, -(.members | length)])
     | .[:10] | to_entries | map({key: .value.slug, value: (.key + 1)}) | from_entries) as $rank
  | map(if $rank[.slug] then .bucket = "fix" | .priority.rank = $rank[.slug] else . end)
'

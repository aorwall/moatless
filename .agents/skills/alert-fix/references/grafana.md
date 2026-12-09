# Querying Grafana for Moatless

Grafana serves Prometheus and Loki over its HTTP API. Use the datasource uids
and namespace from the Loop's deployment values, and filter every query on that
namespace: the same datasources can carry other products and environments.

```bash
: "${GRAFANA_URL:?GRAFANA_URL is not set in this sandbox; say so in the alert thread}" \
  "${GRAFANA_TOKEN:?GRAFANA_TOKEN is not set in this sandbox; say so in the alert thread}"
G=$GRAFANA_URL
AUTH=(-H "Authorization: Bearer $GRAFANA_TOKEN")
NS=<namespace> PROM=<prometheus-uid> LOKI=<loki-uid>
```

`GRAFANA_URL` is the deployment's Grafana host, reached through the zone's
Grafana route. `GRAFANA_TOKEN` is a placeholder the zone gateway swaps for the
real token on the paths the zone allows; send it as shown and never print it.
Those paths are the per-UID query paths of `prometheus`, `loki` and `tempo`,
settings, search, dashboards, the datasource list and `/api/datasources/uid`,
and `POST /api/ds/query` when every query's `datasource.uid` is one of those
three. The gateway answers 403 to anything else, including a `ds/query` with a
query that has only a `datasourceId` or is an `__expr__` expression: fix the
body rather than drop the datasource. Prod datasources are reachable only from
a prod observability task.

If `GRAFANA_URL` or `GRAFANA_TOKEN` is unset, this task's zone has no Grafana
route. Investigate with `kubectl -n "$NS"` only, and say in the reply that
metrics were not available. A 401 means Grafana refused the token itself, such
as an expired one: say so in the reply.

## Prometheus

```bash
# Instant value
curl -s -G "${AUTH[@]}" "$G/api/datasources/proxy/uid/$PROM/api/v1/query" \
  --data-urlencode "query=max by (pod) (moatless_database_pool_connections{namespace=\"$NS\",state=\"in_use\"})" \
  | jq -r '.data.result[] | "\(.metric.pod)  \(.value[1])"'

# Range: the last hour at 1-minute steps
curl -s -G "${AUTH[@]}" "$G/api/datasources/proxy/uid/$PROM/api/v1/query_range" \
  --data-urlencode "query=max by (pod) (container_memory_working_set_bytes{namespace=\"$NS\",container=\"backend\"}) / 1048576" \
  --data-urlencode "start=$(( $(date +%s) - 3600 ))" --data-urlencode "end=$(date +%s)" \
  --data-urlencode step=60 \
  | jq -r '.data.result[] | .metric.pod + ": " + ([.values[][1] | tonumber | floor | tostring] | join(" "))'
```

## Loki

```bash
curl -s -G "${AUTH[@]}" "$G/api/datasources/proxy/uid/$LOKI/loki/api/v1/query_range" \
  --data-urlencode "query={namespace=\"$NS\", service_name=\"moatless\", log_level=\"ERROR\"}" \
  --data-urlencode "start=$(( $(date +%s) - 3600 ))000000000" --data-urlencode "end=$(date +%s)000000000" \
  --data-urlencode limit=50 --data-urlencode direction=backward \
  | jq -r '.data.result[].values[][1]' | cut -c1-400
```

- Pass `direction=backward`, or a query that hits `limit` returns the oldest lines.
- Count before reading: `sum by (target) (count_over_time({...}[1h]))` against
  `/loki/api/v1/query` shows which logger is loud.
- A query wider than about 2 days can return HTTP 400; split it.

## Alert state

The zone does not allow Grafana's alert-rules API. Take the alert's state from
the envelope, and confirm it by querying the metric the rule watches.

Loki keeps about 7 days and Prometheus about 31. An empty result outside that
window says nothing.

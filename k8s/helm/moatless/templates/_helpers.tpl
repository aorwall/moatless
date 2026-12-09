{{/*
Expand the name of the chart.
*/}}
{{- define "moatless.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "moatless.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "moatless.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "moatless.labels" -}}
helm.sh/chart: {{ include "moatless.chart" . }}
{{ include "moatless.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels
*/}}
{{- define "moatless.selectorLabels" -}}
app.kubernetes.io/name: {{ include "moatless.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
A component's own service account: it reads no Kubernetes API and assumes no
AWS role, so it must not share the backend's. Call with (list $ "t3").
*/}}
{{- define "moatless.componentServiceAccountName" -}}
{{- $ := index . 0 -}}
{{- if $.Values.serviceAccount.create -}}
{{ include "moatless.fullname" $ }}-{{ index . 1 }}
{{- else -}}
default
{{- end -}}
{{- end }}

{{/*
Create the name of the service account to use
*/}}
{{- define "moatless.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "moatless.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
Hostname the T3 UI is served on: t3.host when set, the app host otherwise.
Empty when T3 is not deployed.

Setting t3.host TO the app host is rejected: `moatless.backendHosts` would list
that host twice, and every backend rule would be rendered twice for it. Leave
t3.host empty to serve T3 on the app host.
*/}}
{{- define "moatless.t3Host" -}}
{{- if .Values.t3.enabled -}}
{{- $appHost := (index .Values.ingress.hosts 0).host -}}
{{- if (and .Values.t3.host (eq .Values.t3.host $appHost)) -}}
{{- fail (printf "t3.host is set to %q, which is already the app host (ingress.hosts[0].host). Leave t3.host empty to serve the T3 UI on the app host." .Values.t3.host) -}}
{{- end -}}
{{- .Values.t3.host | default $appHost -}}
{{- end -}}
{{- end }}

{{/*
Every hostname the backend has to answer its own routes on. The app host
always, plus the T3 host when that is a separate one — a T3 client served from
its own origin calls /api, /ws, /.well-known/t3 and /oauth/token relative to
that origin, so the edge has to route them there too.
*/}}
{{- define "moatless.backendHosts" -}}
{{- $hosts := list (index .Values.ingress.hosts 0).host -}}
{{- if (and .Values.t3.enabled .Values.t3.host) -}}
{{- $hosts = append $hosts .Values.t3.host -}}
{{- end -}}
{{- toJson $hosts -}}
{{- end }}

{{/*
Browser origin the T3 UI runs on, e.g. https://t3.example.com.

This is the Origin header the backend sees on its WebSocket upgrade, so it is
what T3_UI_RPC_ALLOWED_ORIGINS has to contain. Derived rather than configured:
a second place to write the host is a second place for it to be wrong, and a
mismatch fails at the socket upgrade — after the page has loaded and looked
fine.
*/}}
{{- define "moatless.t3Origin" -}}
{{- printf "%s://%s" (.Values.proxy.protocol | default "https") (include "moatless.t3Host" .) -}}
{{- end }}

{{/*
Get the secrets name
*/}}
{{- define "moatless.secretsName" -}}
{{- if .Values.externalSecrets.enabled }}
{{- .Values.externalSecrets.secretName }}
{{- else }}
{{- include "moatless.fullname" . }}-secrets
{{- end }}
{{- end }}

{{/*
Get the sandbox image
Priority: kubernetes.sandboxImage (object or string) > sandboxImage section
Supports both:
  --set kubernetes.sandboxImage.repository=... --set kubernetes.sandboxImage.tag=...
  --set kubernetes.sandboxImage=full/image:tag
*/}}
{{- define "moatless.sandboxImage" -}}
{{- if .Values.kubernetes.sandboxImage.repository }}
{{- /* Object format: kubernetes.sandboxImage.repository + tag */}}
{{- $tag := default (default .Chart.AppVersion .Values.sandboxImage.tag) .Values.kubernetes.sandboxImage.tag }}
{{- printf "%s:%s" .Values.kubernetes.sandboxImage.repository $tag }}
{{- else if and .Values.kubernetes.sandboxImage (kindIs "string" .Values.kubernetes.sandboxImage) }}
{{- /* String format: kubernetes.sandboxImage is a full image string */}}
{{- .Values.kubernetes.sandboxImage }}
{{- else if .Values.sandboxImage.repository }}
{{- printf "%s:%s" .Values.sandboxImage.repository (default .Chart.AppVersion .Values.sandboxImage.tag) }}
{{- else }}
{{- fail "No sandbox image: set sandboxImage.repository or kubernetes.sandboxImage." }}
{{- end }}
{{- end }}

{{/*
Get the Kubernetes namespace for sandbox pods
*/}}
{{- define "moatless.sandboxNamespace" -}}
{{- if .Values.kubernetes.namespace }}
{{- .Values.kubernetes.namespace }}
{{- else }}
{{- .Release.Namespace }}
{{- end }}
{{- end }}

{{/*
Get the DATABASE_URL for the bundled first-party Postgres (postgres.enabled=true).
Resolves to postgres://{user}:{pass}@{service}:5432/{db} against the in-cluster Service.
*/}}
{{- define "moatless.databaseUrl" -}}
{{- printf "postgres://%s:%s@%s:5432/%s" .Values.postgres.auth.username .Values.postgres.auth.password .Values.postgres.service.name .Values.postgres.auth.database -}}
{{- end }}

{{/*
No-op stub — preserved so existing `include "moatless.validateIngressMode"`
callers still render. The earlier guard rejected `ingress.enabled=true` AND
`proxy.traefikIngressRoute.enabled=true` together, but the two modes target
different concerns: `ingress` (typically ALB) for the main app host, and the
Traefik IngressRoute CRD for cluster-internal routing of preview/sandbox
traffic. They coexist without conflict in production.
*/}}
{{- define "moatless.validateIngressMode" -}}
{{- end -}}

{{/*
GitHub App sign-in admits every GitHub account that completes it unless
`auth.githubApp.requiredOrg` narrows it to one org.
*/}}
{{- define "moatless.validateGitHubAppSignIn" -}}
{{- $provider := .Values.auth.provider | default "" | lower | replace "-" "_" }}
{{- if and (eq $provider "github_app") (not .Values.auth.githubApp.requiredOrg) (not .Values.auth.githubApp.allowAnyGitHubUser) }}
{{- fail "auth.provider is github_app but auth.githubApp.requiredOrg is empty, so any GitHub account could sign in and read every public task. Set auth.githubApp.requiredOrg to your GitHub organization, or set auth.githubApp.allowAnyGitHubUser=true to accept that." }}
{{- end }}
{{- end -}}

{{/*
Sandbox external egress CIDR allowlists per category.
Used by sandbox-networkpolicy.yaml when networkPolicy.sandbox.broadEgress=false.

NOTE: FQDN-based egress is not expressible in stock Kubernetes NetworkPolicy.
The CIDR lists below are best-effort snapshots of published IP ranges for each
provider. They will drift over time and may produce false-positive DROPs when
upstream CIDRs change. For host-based egress filtering use an egress zone
(sandboxProfiles.profiles.<name>.egress).

To customize, override networkPolicy.sandbox.extraAllowedCidrs in values.yaml.
*/}}
{{- define "moatless.sandboxEgressCidrs" -}}
cidrs:
  anthropic:
    # api.anthropic.com is served via Cloudflare. Narrower than 0.0.0.0/0 but
    # still covers all Cloudflare-fronted services. Replace with your gateway
    # IP if you use a private network egress (e.g. AWS PrivateLink).
    - 104.16.0.0/13
    - 104.24.0.0/14
    - 172.64.0.0/13
    - 162.159.0.0/16
  github:
    # GitHub meta (api.github.com, github.com, codeload.github.com)
    # Source: https://api.github.com/meta — api + web + git ranges.
    - 140.82.112.0/20
    - 143.55.64.0/20
    - 192.30.252.0/22
    - 185.199.108.0/22
    - 20.200.245.247/32
    - 20.205.243.166/32
    - 20.233.83.145/32
  npm:
    # registry.npmjs.org is served via Cloudflare.
    - 104.16.0.0/13
    - 104.24.0.0/14
    - 172.64.0.0/13
    - 162.159.0.0/16
  pypi:
    # pypi.org + files.pythonhosted.org served via Fastly.
    - 151.101.0.0/16
    - 199.232.0.0/16
  cratesIo:
    # crates.io + static.crates.io (CloudFront) and index.crates.io (Fastly).
    - 151.101.0.0/16
    - 13.32.0.0/15
    - 13.224.0.0/14
    - 52.84.0.0/15
    - 54.192.0.0/16
    - 54.230.0.0/16
  goModules:
    # proxy.golang.org + sum.golang.org (Google frontend).
    - 142.250.0.0/15
    - 172.217.0.0/16
    - 216.58.192.0/19
    - 74.125.0.0/16
  ubuntuApt:
    # archive.ubuntu.com + security.ubuntu.com — Canonical's global CDN mirrors.
    # These change more frequently than the others; prefer an egress zone
    # when enabling this category in regulated environments.
    - 91.189.88.0/21
    - 185.125.190.0/24
  playwrightCdn:
    # playwright.azureedge.net (Azure Front Door) — only needed when sandboxes
    # run `npx playwright install` at runtime. Browsers are typically baked
    # into the sandbox image at build time, in which case you can leave this off.
    - 13.107.246.0/24
    - 13.107.213.0/24
    - 150.171.8.0/24
{{- end -}}

{{/*
Rule set for the `cluster-read` sandbox-access preset.

Chart-owned rather than values-owned on purpose: this is the list that decides
what an opted-in sandbox can see, so it belongs where code review looks. Keeping
it here also means a chart upgrade can widen it (a new apiGroup, a new
subresource) without every install having pinned its own stale copy in gitops.

get/list/watch only, and `secrets` is deliberately absent — a sandbox runs an
LLM agent with internet egress, so cluster-wide Secret read would be a
credential-exfiltration path. Use the `namespace-admin` preset when Secret
access is genuinely required; it is scoped to two namespaces instead.
*/}}
{{- define "moatless.clusterReadRules" -}}
- apiGroups: [""]
  resources:
    - namespaces
    - nodes
    - pods
    - pods/log
    - services
    - endpoints
    - configmaps
    - serviceaccounts
    - persistentvolumes
    - persistentvolumeclaims
    - replicationcontrollers
    - limitranges
    - resourcequotas
    - events
  verbs: ["get", "list", "watch"]
- apiGroups:
    - apps
    - batch
    - autoscaling
    - networking.k8s.io      # NetworkPolicy, Ingress
    - policy                 # PodDisruptionBudget
    - storage.k8s.io
    - discovery.k8s.io
    - coordination.k8s.io
    - node.k8s.io
    - scheduling.k8s.io
    - rbac.authorization.k8s.io
    - admissionregistration.k8s.io
    - apiextensions.k8s.io   # CustomResourceDefinition
    - apiregistration.k8s.io
    - metrics.k8s.io
  resources: ["*"]
  verbs: ["get", "list", "watch"]
# Non-resource endpoints — `kubectl version`, `/healthz`, discovery.
- nonResourceURLs: ["/healthz", "/livez", "/readyz", "/version", "/metrics", "/openapi/*"]
  verbs: ["get"]
{{- end -}}

{{/*
Validate one sandbox-access profile and return its `access` preset.
Usage: {{ include "moatless.accessPreset" (dict "name" $name "profile" $p) }}
*/}}
{{- define "moatless.accessPreset" -}}
{{- $known := list "none" "cluster-read" "namespace-admin" -}}
{{- if not (has .profile.access $known) -}}
{{- fail (printf "sandboxProfiles.profiles.%s.kubernetes.access=%q is not a known preset — use one of %v. An unrecognised value would create a ServiceAccount with no RBAC at all, which fails at kubectl time rather than at deploy time." .name (.profile.access | toString) $known) -}}
{{- end -}}
{{- .profile.access -}}
{{- end -}}

{{/*
Fails on a values key this chart no longer reads, naming its replacement.
*/}}
{{- define "moatless.refuseRemovedProfileKeys" -}}
{{- if or (hasKey .Values "sandboxAccess") (hasKey (.Values.egressZones | default dict) "zones") -}}
{{- fail "sandboxAccess and egressZones.zones are now sandboxProfiles.profiles: one entry per profile, with `kubernetes` for its RBAC and `egress` for its zone (see the chart README)" -}}
{{- end -}}
{{- $ez := .Values.egressZones | default dict -}}
{{- if hasKey $ez "sharedGateway" -}}
{{- fail "egressZones.sharedGateway is now egressZones.gateways.shared, and a profile names it with egress.gateway: shared (see the chart README)" -}}
{{- end -}}
{{- range $key := list "namespace" "createNamespace" "image" "resources" "dnsEgress" -}}
{{- if hasKey ($ez.gateways | default dict) $key -}}
{{- fail (printf "egressZones.gateways.%s is now egressZones.gatewayDefaults.%s: egressZones.gateways holds one entry per named gateway" $key $key) -}}
{{- end -}}
{{- end -}}
{{- if hasKey .Values "shadowDev" -}}
{{- fail "shadowDev is now a sandboxProfiles profile: give it kubernetes.extraRoles (see the `dev` profile in the chart README)" -}}
{{- end -}}
{{- $k := .Values.kubernetes | default dict -}}
{{- if hasKey $k "extraNetworkProfiles" -}}
{{- fail "kubernetes.extraNetworkProfiles is removed: a sandbox's network profile is a sandboxProfiles profile" -}}
{{- end -}}
{{- if hasKey $k "allowedSandboxServiceAccounts" -}}
{{- fail "kubernetes.allowedSandboxServiceAccounts is removed: a sandbox runs as a sandboxProfiles profile's serviceAccount or as kubernetes.sandboxServiceAccount" -}}
{{- end -}}
{{- $np := (.Values.networkPolicy | default dict).sandbox | default dict -}}
{{- if hasKey $np "profileEgress" -}}
{{- fail "networkPolicy.sandbox.profileEgress is now sandboxProfiles.profiles.<name>.extraEgress" -}}
{{- end -}}
{{- if hasKey $np "cilium" -}}
{{- fail "networkPolicy.sandbox.cilium is removed: an egress zone (sandboxProfiles.profiles.<name>.egress) allows hosts by name" -}}
{{- end -}}
{{- if hasKey $np "excludedProfiles" -}}
{{- fail "networkPolicy.sandbox.excludedProfiles is removed: the base sandbox policy leaves out exactly the sandboxProfiles profiles with egress" -}}
{{- end -}}
{{- $defaults := (.Values.sandboxProfiles | default dict).defaults | default dict -}}
{{- if hasKey ($defaults.egress | default dict) "extraEgress" -}}
{{- fail "sandboxProfiles.defaults.egress.extraEgress is now sandboxProfiles.defaults.extraEgress" -}}
{{- end -}}
{{- end -}}

{{/*
An IPv4 CIDR's first and last address as integers, in JSON; `{}` for IPv6.
*/}}
{{- define "moatless.ipv4Range" -}}
{{- $parts := splitList "/" . -}}
{{- $octets := splitList "." (index $parts 0) -}}
{{- if eq (len $octets) 4 -}}
{{- $ip := 0 -}}
{{- range $octets }}{{ $ip = add (mul $ip 256) (int .) }}{{ end -}}
{{- $size := 1 -}}
{{- range until (sub 32 (ternary (index $parts 1 | int) 32 (eq (len $parts) 2)) | int) }}{{ $size = mul $size 2 }}{{ end -}}
{{- $start := sub $ip (mod $ip $size) -}}
{{- toJson (dict "start" $start "end" (sub (add $start $size) 1)) -}}
{{- else -}}
{}
{{- end -}}
{{- end -}}

{{/*
Fails when an egress rule's ipBlock reaches 169.254.0.0/16, where the
instance metadata service hands out the node's credentials, without
excepting it. The EKS Pod Identity agent, 169.254.170.23/32, is allowed on
its own. Takes a dict: rules, where.
*/}}
{{- define "moatless.refuseLinkLocalEgress" -}}
{{- $where := .where -}}
{{- $link := include "moatless.ipv4Range" "169.254.0.0/16" | fromJson -}}
{{- range .rules }}
{{- range .to | default list }}
{{- with .ipBlock }}
{{- $block := include "moatless.ipv4Range" .cidr | fromJson }}
{{- if and $block (ne .cidr "169.254.170.23/32") (le $block.start $link.end) (ge $block.end $link.start) }}
{{- $excepted := false }}
{{- range .except | default list }}
{{- $e := include "moatless.ipv4Range" . | fromJson }}
{{- if and $e (le $e.start $link.start) (ge $e.end $link.end) }}{{ $excepted = true }}{{ end }}
{{- end }}
{{- if not $excepted }}
{{- fail (printf "%s has an ipBlock %s that reaches 169.254.0.0/16, the instance metadata range: add it to except. Allow 169.254.170.23/32, the EKS Pod Identity agent, in its own ipBlock" $where .cidr) }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}
{{- end -}}

{{/*
Fills `.Values.sandboxAccess` and `.Values.egressZones.zones`, which the
templates read, from `sandboxProfiles`. Every template and helper that reads
either calls this first; it runs once per render. It sets values in place
rather than returning JSON: `fromJson` turns integers into floats, which
`toYaml` prints as `1.048576e+06`.
*/}}
{{- define "moatless.normalizeProfiles" -}}
{{- if not (hasKey .Values "_profilesNormalized") -}}
{{- $_ := set .Values "_profilesNormalized" true -}}
{{- include "moatless.refuseRemovedProfileKeys" . -}}
{{- $sp := .Values.sandboxProfiles | default dict -}}
{{- $hostSets := $sp.hostSets | default dict -}}
{{- $defaults := $sp.defaults | default dict -}}
{{- $defEgress := $defaults.egress | default dict -}}
{{- $gwDefaults := .Values.egressZones.gatewayDefaults | default dict -}}
{{- $gwNs := $gwDefaults.namespace | default .Release.Namespace -}}
{{- $gatewayValues := .Values.egressZones.gateways | default dict -}}
{{- $gateways := dict -}}
{{- $caConfigMap := (.Values.egressZones.ca | default dict).configMap | default "moatless-zone-ca" -}}
{{- $removedZoneKeys := dict "privileged" "is now egress.sealed" "steerDns" "is now egress.dns: gateway" "hostAliases" "is derived from egress.routes" "clusterIp" "is now egressZones.gateways.<name>.clusterIp" "caConfigMap" "is now egressZones.ca.configMap" "sharedGateway" "is now gateway: <name>" "gatewayHost" "is now egressZones.gateways.<name>.host" "networkPolicy" "is now egressZones.gateways.<name>.networkPolicy" -}}
{{- $access := dict -}}
{{- $zones := dict -}}
{{- include "moatless.refuseLinkLocalEgress" (dict "rules" ($defaults.extraEgress | default list) "where" "sandboxProfiles.defaults.extraEgress") -}}
{{- $cidrs := list -}}
{{- range ((.Values.networkPolicy | default dict).sandbox | default dict).extraAllowedCidrs | default list }}{{ $cidrs = append $cidrs (dict "ipBlock" (dict "cidr" .)) }}{{ end -}}
{{- include "moatless.refuseLinkLocalEgress" (dict "rules" (list (dict "to" $cidrs)) "where" "networkPolicy.sandbox.extraAllowedCidrs") -}}
{{- range $name, $p := $sp.profiles | default dict }}
{{- include "moatless.refuseLinkLocalEgress" (dict "rules" ($p.extraEgress | default list) "where" (printf "sandboxProfiles.profiles.%s.extraEgress" $name)) }}
{{- $k := $p.kubernetes | default dict }}
{{- $sa := $p.serviceAccount | default (ternary $name (printf "moatless-%s" $name) (hasPrefix "moatless-" $name)) }}
{{- $entry := dict "enabled" (ternary $p.enabled true (hasKey $p "enabled")) "access" ($k.access | default "none") "serviceAccount" $sa "serviceAccountAnnotations" ($p.serviceAccountAnnotations | default dict) "extraRules" ($k.extraRules | default list) "extraRoles" ($k.extraRoles | default list) "extraEgress" ($p.extraEgress | default list) }}
{{- if hasKey $p "docker" }}
{{- /* Unquoted, YAML reads `off` as false, which `with` would drop. */}}
{{- if not (and (kindIs "string" $p.docker) (has $p.docker (list "off" "allowed"))) }}
{{- fail (printf "sandboxProfiles.profiles.%s.docker=%s is not the string \"off\" or \"allowed\"" $name (toJson $p.docker)) }}
{{- end }}
{{- $_ := set $entry "docker" $p.docker }}
{{- end }}
{{- with $p.nodeSelectors }}{{ $_ := set $entry "nodeSelectors" . }}{{ end }}
{{- /* `hasKey`, not `with`: an empty list reaches no proxy, which leaving it out does not mean. */}}
{{- if hasKey $p "sourceControl" }}
{{- range $p.sourceControl }}
{{- if not (has . (list "git" "pullRequests")) }}
{{- fail (printf "sandboxProfiles.profiles.%s.sourceControl lists %q: a profile lists only git and pullRequests, never a raw provider API" $name (toString .)) }}
{{- end }}
{{- end }}
{{- $_ := set $entry "sourceControl" ($p.sourceControl | default list) }}
{{- end }}
{{- with $k.serviceAccount }}
{{- if not (hasKey ($.Values.serviceAccounts | default dict) .) }}
{{- fail (printf "sandboxProfiles.profiles.%s.kubernetes.serviceAccount names %q, which serviceAccounts does not define" $name .) }}
{{- end }}
{{- $_ := set $entry "kubernetesServiceAccount" . }}
{{- end }}
{{- if hasKey $p "egress" }}
{{- /* Dropping the zone instead would leave its name valid, and its pods on the base policy's open internet. */}}
{{- if not $entry.enabled }}
{{- fail (printf "sandboxProfiles.profiles.%s sets enabled: false and egress: remove egress to retire its zone" $name) }}
{{- end }}
{{- $own := $p.egress | default dict }}
{{- if hasKey $own "extraEgress" }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.extraEgress is now sandboxProfiles.profiles.%s.extraEgress" $name $name) }}
{{- end }}
{{- range $key, $msg := $removedZoneKeys }}
{{- if hasKey $own $key }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.%s %s" $name $key $msg) }}
{{- end }}
{{- end }}
{{- if kindIs "bool" $own.dns }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.dns is cluster, gateway or none" $name) }}
{{- end }}
{{- $sealed := not (empty $own.sealed) }}
{{- /* A sealed zone takes no defaults: a shared route would widen it. */}}
{{- $base := ternary (dict) $defEgress $sealed }}
{{- $e := mergeOverwrite (deepCopy $base) (deepCopy $own) }}
{{- $sets := concat ($base.hostSets | default list) ($own.hostSets | default list) | uniq }}
{{- /* A host set's hosts are outside the team: each becomes a terminated
route that reads only, and the backend drops the credentials the pod sent. */}}
{{- $outside := list }}
{{- range $sets }}
{{- if not (hasKey $hostSets .) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress names hostSet %q, which sandboxProfiles.hostSets does not define" $name .) }}
{{- end }}
{{- $set := . }}
{{- range index $hostSets . }}
{{- if not (regexMatch "^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$" (toString .)) }}
{{- fail (printf "sandboxProfiles.hostSets.%s entry %q is not one lowercase host: each host becomes a terminated route, which a .suffix cannot be" $set (toString .)) }}
{{- end }}
{{- $outside = append $outside . }}
{{- end }}
{{- end }}
{{- $hosts := concat ($base.allowedHosts | default list) ($own.allowedHosts | default list) | uniq }}
{{- if $hosts }}{{ $_ := set $e "allowedHosts" $hosts }}{{ end }}
{{- $extra := concat (ternary (list) ($defaults.extraEgress | default list) $sealed) ($p.extraEgress | default list) }}
{{- if $extra }}{{ $_ := set $e "extraEgress" $extra }}{{ end }}
{{- $_ := set $entry "extraEgress" (list) }}
{{- $_ := unset $e "hostSets" }}
{{- $dns := $e.dns | default "none" }}
{{- if not (has $dns (list "cluster" "gateway" "none")) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.dns=%q is not cluster, gateway or none" $name $dns) }}
{{- end }}
{{- $_ := set $e "dns" $dns }}
{{- if and (hasKey $e "allowAnyHost") (not (kindIs "bool" $e.allowAnyHost)) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.allowAnyHost is true or false" $name) }}
{{- end }}
{{- if and $sealed $own.allowAnyHost }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress is sealed, so it refuses allowAnyHost: a sealed zone reaches only its routes" $name) }}
{{- end }}
{{- if and $sealed (ne $dns "none") }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress is sealed, so its dns must be none: a lookup is a channel out around the gateway" $name) }}
{{- end }}
{{- if kindIs "map" $e.gateway }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.gateway is now a gateway name: move its settings to egressZones.gateways.<name>, and its routes and services to sandboxProfiles.profiles.%s.egress" $name $name) }}
{{- end }}
{{- $gwName := required (printf "sandboxProfiles.profiles.%s.egress.gateway is required: the egressZones.gateways entry that serves the zone" $name) $e.gateway | toString }}
{{- if not (hasKey $gatewayValues $gwName) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress.gateway names %q, which egressZones.gateways does not define" $name $gwName) }}
{{- end }}
{{- $g := index $gateways $gwName | default dict }}
{{- if not $g }}
{{- if not (regexMatch "^[a-z0-9]([a-z0-9-]*[a-z0-9])?$" $gwName) }}
{{- fail (printf "egressZones.gateways.%s: a gateway name is lowercase letters, digits and dashes, since its token is derived from it" $gwName) }}
{{- end }}
{{- $g = deepCopy (index $gatewayValues $gwName | default dict) }}
{{- $_ := set $g "gatewayName" $gwName }}
{{- $_ := set $g "enabled" (ternary $g.enabled true (hasKey $g "enabled")) }}
{{- $_ := set $g "name" ($g.name | default (printf "%s-gateway" $gwName) | trunc 63 | trimSuffix "-") }}
{{- $_ := set $g "host" ($g.host | default (printf "%s.%s.svc.cluster.local" $g.name $gwNs)) }}
{{- $_ := set $g "clusterIp" (required (printf "egressZones.gateways.%s.clusterIp is required: zone pods alias the gateway to it" $gwName) $g.clusterIp) }}
{{- if not $g.tlsSecret }}{{ $_ := set $g "tlsSecret" (printf "%s-tls" $g.name) }}{{ end }}
{{- $_ := set $g "zones" list }}
{{- $_ := set $g "routes" list }}
{{- $_ := set $g "services" list }}
{{- end }}
{{- $zoneRoutes := $e.routes | default list }}
{{- range $outside | uniq }}
{{- $host := . }}
{{- range $zoneRoutes }}{{ if eq .host $host }}{{ fail (printf "sandboxProfiles.profiles.%s.egress names %s as a route and in a hostSet: a host set's host is already a read-only route" $name $host) }}{{ end }}{{ end }}
{{- $zoneRoutes = append $zoneRoutes (dict "host" $host "upstream" (dict "address" $host "port" 443) "methods" (list "GET" "HEAD") "outside" true "sendBody" false "timeout" "300s") }}
{{- end }}
{{- $services := $e.services | default list }}
{{- $_ := unset $e "routes" }}
{{- $_ := unset $e "services" }}
{{- $_ := set $e "gateway" $gwName }}
{{- $_ := set $e "gatewayHost" $g.host }}
{{- $_ := set $e "clusterIp" $g.clusterIp }}
{{- if $services }}{{ $_ := set $e "relayUpstream" (printf "http://%s:8080" $g.host) }}{{ end }}
{{- range $services }}
{{- $s := . }}
{{- range $g.services }}
{{- if and (eq .name $s.name) (ne (toJson .) (toJson $s)) }}
{{- fail (printf "egressZones.gateways.%s serves service %q for two zones with different settings: give one of them another name" $gwName $s.name) }}
{{- end }}
{{- end }}
{{- $_ := set $g "services" (append $g.services $s | uniq) }}
{{- end }}
{{- $aliases := list }}
{{- $signing := list }}
{{- $routeSecrets := list }}
{{- range $zoneRoutes }}
{{- $r := deepCopy . }}
{{- $aliases = append $aliases $r.host }}
{{- /* A route's secrets are the zone's, not the gateway's: two zones may forward one host with different keys. */}}
{{- range $r.secrets | default list }}
{{- $key := required (printf "sandboxProfiles.profiles.%s.egress route %s: a secrets entry needs key, the placeholder's env var name" $name $r.host) .key | toString }}
{{- if not (regexMatch "^[A-Z_][A-Z0-9_]*$" $key) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s: secret key %q is not an env var name (upper-case letters, digits and _)" $name $r.host $key) }}
{{- end }}
{{- $ref := required (printf "sandboxProfiles.profiles.%s.egress route %s secret %s needs secretRef: the Kubernetes Secret name and data key that hold its value" $name $r.host $key) .secretRef }}
{{- if not (regexMatch "^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$" (toString $ref.name)) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s secret %s: secretRef.name %q is not a Kubernetes Secret name" $name $r.host $key (toString $ref.name)) }}
{{- end }}
{{- range $routeSecrets }}
{{- if and (eq .key $key) (eq .host $r.host) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s declares secret %s twice: one entry holds its rules" $name $r.host $key) }}
{{- end }}
{{- if and (eq .key $key) (ne (toJson .secretRef) (toJson $ref)) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress: route secret %s names two secretRefs; a zone's key holds one value" $name $key) }}
{{- end }}
{{- end }}
{{- if or (hasKey . "methods") (hasKey . "paths") }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s secret %s names methods or paths: a secret takes rules, a list of {methods, path, body?, query?}" $name $r.host $key) }}
{{- end }}
{{- range .rules | default list }}
{{- if or (hasKey . "serviceAccounts") (hasKey . "users") (hasKey . "zones") }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s secret %s: rule %s names serviceAccounts, users or zones; the route's zone is its only caller" $name $r.host $key (toString .path)) }}
{{- end }}
{{- if and .body (kindIs "bool" $r.sendBody) (not $r.sendBody) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s secret %s: rule %s has a body rule, which needs the route's sendBody on" $name $r.host $key (toString .path)) }}
{{- end }}
{{- end }}
{{- $one := dict "host" $r.host "key" $key "secretRef" (dict "name" $ref.name "key" $ref.key) }}
{{- with .rules }}{{ $_ := set $one "rules" . }}{{ end }}
{{- $routeSecrets = append $routeSecrets $one }}
{{- end }}
{{- $_ := unset $r "secrets" }}
{{- $up := $r.upstream | default dict }}
{{- if hasKey $up "tls" }}
{{- if not (kindIs "bool" $up.tls) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s: upstream.tls is true or false" $name $r.host) }}
{{- end }}
{{- if not $up.tls }}
{{- /* The gateway sends the route's network secrets to this upstream, in clear when plain. */}}
{{- if not (regexMatch "^[a-z0-9]([a-z0-9-]*[a-z0-9])?\\.[a-z0-9]([a-z0-9-]*[a-z0-9])?\\.svc(\\.cluster\\.local)?$" (toString $up.address)) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s: upstream.tls: false needs an in-cluster Service address, <service>.<namespace>.svc[.cluster.local], not %q: a plain upstream elsewhere would carry its network secrets in clear" $name $r.host (toString $up.address)) }}
{{- end }}
{{- if or $up.sni $r.awsSigning }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s: upstream.tls: false takes no upstream.sni or awsSigning" $name $r.host) }}
{{- end }}
{{- end }}
{{- end }}
{{- range $r.methods | default list }}
{{- if not (regexMatch "^[A-Z]+$" (toString .)) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s: methods entry %q is not an upper-case HTTP method" $name $r.host (toString .)) }}
{{- end }}
{{- end }}
{{- if and $r.actions (not $r.awsSigning) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s names actions but no awsSigning: actions are the IAM actions a signing route allows" $name $r.host) }}
{{- end }}
{{- if $r.awsSigning }}
{{- if not $r.methods }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s signs AWS requests but names no methods" $name $r.host) }}
{{- end }}
{{- if not $r.actions }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress route %s signs AWS requests but names no actions: the IAM actions the zone's role may take through it" $name $r.host) }}
{{- end }}
{{- $signing = append $signing (dict "host" $r.host "service" $r.awsSigning.service "region" $r.awsSigning.region "methods" $r.methods "actions" $r.actions) }}
{{- end }}
{{- if and $r.awsSigning (not $r.awsSigning.accounts) }}
{{- $_ := set $r.awsSigning "accounts" (required (printf "sandboxProfiles.profiles.%s.egress route %s signs AWS requests but names no awsSigning.accounts and egressZones.gateways.%s no awsAccounts" $name $r.host $gwName) $g.awsAccounts) }}
{{- end }}
{{- $same := false }}
{{- range $g.routes }}
{{- if eq .host $r.host }}
{{- if ne (toJson .) (toJson $r) }}
{{- fail (printf "egressZones.gateways.%s: two zones name route host %s with different settings; one gateway forwards a host one way" $gwName $r.host) }}
{{- end }}
{{- $same = true }}
{{- end }}
{{- end }}
{{- if not $same }}{{ $_ := set $g "routes" (append $g.routes $r) }}{{ end }}
{{- end }}
{{- if $signing }}{{ $_ := set $e "signingRoutes" $signing }}{{ end }}
{{- if $routeSecrets }}{{ $_ := set $e "routeSecrets" $routeSecrets }}{{ end }}
{{- if $aliases }}
{{- $_ := set $e "hostAliases" ($aliases | uniq) }}
{{- $_ := set $e "caConfigMap" $caConfigMap }}
{{- end }}
{{- /* With dns: gateway every name resolves to the gateway, so no tool needs HTTPS_PROXY. A sealed zone tunnels nowhere. */}}
{{- $connect := and (ne $dns "gateway") (not $sealed) }}
{{- if $connect }}{{ $_ := set $e "proxyUrl" (printf "http://%s:3128" $g.host) }}{{ end }}
{{- if and (eq $dns "gateway") (not $g.enabled) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress sets dns: gateway, which needs a gateway this chart deploys" $name) }}
{{- end }}
{{- range $other := $g.zones }}
{{- if ne $sealed (index $zones $other).sealed }}
{{- fail (printf "egressZones.gateways.%s serves the sealed and the unsealed zones %s and %s: give a sealed zone a gateway of its own" $gwName $name $other) }}
{{- end }}
{{- end }}
{{- $_ := set $e "sealed" $sealed }}
{{- $_ := set $g "zones" (append $g.zones $name) }}
{{- if eq $dns "gateway" }}{{ $_ := set $g "steer" true }}{{ end }}
{{- if $connect }}{{ $_ := set $g "connect" true }}{{ end }}
{{- $_ := set $gateways $gwName $g }}
{{- if and $sealed (ne $entry.access "none") }}
{{- fail (printf "sandboxProfiles.profiles.%s has a sealed zone and kubernetes.access %q: its policy to the API server would be a route around the gateway" $name $entry.access) }}
{{- end }}
{{- $_ := set $zones $name $e }}
{{- end }}
{{- $_ := set $access $name $entry }}
{{- end }}
{{- $_ := set .Values "sandboxAccess" (dict "apiServerCidrs" ($sp.apiServerCidrs | default list) "apiServerPort" ($sp.apiServerPort | default 443) "roleDefaults" ($sp.roleDefaults | default dict) "profiles" $access) -}}
{{- $_ := set .Values.egressZones "zones" $zones -}}
{{- $_ := set .Values.egressZones "servedGateways" $gateways -}}
{{- end -}}
{{- end -}}

{{/*
The Secrets the backend mounts under /etc/moatless/secret-refs (the backend's
`SECRET_REF_DIR`), as a sorted JSON list of names: every route secret's and
service proxy credential's `secretRef.name`. The mount path is the contract.
*/}}
{{- define "moatless.secretRefNames" -}}
{{- include "moatless.normalizeProfiles" . -}}
{{- $names := list }}
{{- range $zone := .Values.egressZones.zones | default dict }}
{{- range $zone.routeSecrets | default list }}{{ $names = append $names .secretRef.name }}{{ end }}
{{- end }}
{{- range $name, $service := .Values.serviceProxies | default dict }}
{{- with ($service.credential | default dict).secretRef }}
{{- if not (regexMatch "^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$" (toString .name)) }}
{{- fail (printf "serviceProxies.%s.credential.secretRef.name %q is not a Kubernetes Secret name" $name (toString .name)) }}
{{- end }}
{{- $names = append $names .name }}
{{- end }}
{{- end }}
{{- $names | uniq | sortAlpha | toJson -}}
{{- end -}}

{{/*
DECLARED_WORKSPACES_JSON: `workspaces` as written. Fails on an entry whose
`profile` is not an enabled profile; the backend checks every other field.
*/}}
{{- define "moatless.declaredWorkspacesJson" -}}
{{- include "moatless.normalizeProfiles" . -}}
{{- range $i, $w := .Values.workspaces }}
{{- with $w.profile }}
{{- $p := index $.Values.sandboxAccess.profiles . | default dict }}
{{- if not $p.enabled }}
{{- fail (printf "workspaces[%d] names profile %q, which is not an enabled sandboxProfiles profile" $i .) }}
{{- end }}
{{- end }}
{{- end -}}
{{- .Values.workspaces | default list | toJson -}}
{{- end -}}

{{/*
SANDBOX_PROFILES: each enabled profile's ServiceAccount, whether it has
Kubernetes access (only then its pods mount its token), and, with `egress`, its
zone without the chart-only `extraEgress`. Every
other zone key goes to the backend. Empty when no profile is enabled. Fails on
a zone without backend.serviceClusterIP, since its pods could not reach the
backend.
*/}}
{{- define "moatless.sandboxProfilesJson" -}}
{{- include "moatless.normalizeProfiles" . -}}
{{- $out := dict -}}
{{- range $name, $p := .Values.sandboxAccess.profiles }}
{{- if $p.enabled }}
{{- $entry := dict "serviceAccount" $p.serviceAccount }}
{{- if ne $p.access "none" }}
{{- $_ := set $entry "kubernetesAccess" true }}
{{- end }}
{{- range $key := list "docker" "nodeSelectors" "kubernetesServiceAccount" "sourceControl" }}
{{- if hasKey $p $key }}{{ $_ := set $entry $key (index $p $key) }}{{ end }}
{{- end }}
{{- with index $.Values.egressZones.zones $name }}
{{- $_ := set $entry "zone" (omit . "extraEgress") }}
{{- end }}
{{- $_ := set $out $name $entry }}
{{- end }}
{{- end -}}
{{- if and .Values.egressZones.zones (not .Values.backend.serviceClusterIP) -}}
{{- fail "a sandboxProfiles profile with `egress` needs backend.serviceClusterIP: a zone pod without DNS reaches the backend only by that address" -}}
{{- end -}}
{{- if $out }}{{ $out | toJson }}{{ end -}}
{{- end -}}

{{/*
SANDBOX_ROLE_DEFAULTS from sandboxProfiles.roleDefaults, or empty when no role
names a profile. Fails on a profile that is not enabled, since the backend
would mount a ServiceAccount that does not exist, and on a sealed one, which
only a `workspaces` entry may give.
*/}}
{{- define "moatless.sandboxRoleDefaultsJson" -}}
{{- include "moatless.normalizeProfiles" . -}}
{{- $out := dict -}}
{{- $defaults := .Values.sandboxAccess.roleDefaults | default dict -}}
{{- range $role := list "admin" "user" }}
{{- with index $defaults $role }}
{{- $profile := index $.Values.sandboxAccess.profiles . | default dict }}
{{- if not $profile.enabled }}
{{- fail (printf "sandboxProfiles.roleDefaults.%s names %q, which is not an enabled sandboxProfiles profile" $role .) }}
{{- end }}
{{- $zone := index $.Values.egressZones.zones . | default dict }}
{{- if $zone.sealed }}
{{- fail (printf "sandboxProfiles.roleDefaults.%s names %q, whose zone is sealed: only a workspaces entry may give a sealed profile" $role .) }}
{{- end }}
{{- $_ := set $out $role . }}
{{- end }}
{{- end -}}
{{- if $out }}{{ $out | toJson }}{{ end -}}
{{- end -}}

{{/*
Ingress rules for a sandbox pod: backend (gRPC + health), Traefik preview, and
extraIngress. Shared by the base and the sealed-egress policies, rendered at
the `ingress:` list indent.
*/}}
{{- define "moatless.sandboxIngressRules" -}}
# Backend → sandbox gRPC (control plane) and sandbox HTTP health
- from:
    - namespaceSelector:
        matchLabels:
          kubernetes.io/metadata.name: {{ .Release.Namespace }}
      podSelector:
        matchLabels:
          app.kubernetes.io/name: {{ include "moatless.name" . }}
          app.kubernetes.io/component: backend
  ports:
    - protocol: TCP
      port: {{ .Values.kubernetes.sandboxGrpcPort }}
    - protocol: TCP
      port: 8001
{{- with .Values.networkPolicy.sandbox.ingressFromTraefik }}
# Traefik → sandbox dev servers (preview proxy routes to user dev servers)
- from:
    - namespaceSelector:
        matchLabels:
          kubernetes.io/metadata.name: {{ .namespace }}
      {{- if .podLabels }}
      podSelector:
        matchLabels:
          {{- toYaml .podLabels | nindent 10 }}
      {{- end }}
  ports:
    {{- range .ports }}
    - protocol: TCP
      port: {{ . }}
    {{- end }}
{{- end }}
{{- with .Values.networkPolicy.sandbox.extraIngress }}
{{ toYaml . }}
{{- end }}
{{- end }}

{{/*
Network profiles the base sandbox policies leave out, as a YAML list under
`profiles`: every egress zone.
*/}}
{{- define "moatless.sandboxExcludedProfiles" -}}
{{- include "moatless.normalizeProfiles" . -}}
{{- $names := list -}}
{{- range $name, $_ := .Values.egressZones.zones }}{{ $names = append $names $name }}{{ end -}}
{{- dict "profiles" $names | toYaml -}}
{{- end -}}

{{/*
A zone gateway's Envoy config, for every zone that names the gateway. It has
these listeners, each only when one of its zones needs it:
- `forward` on 3128: `CONNECT` tunnels, for a zone without `dns: gateway`.
- `zone` on 443 with `steer`, else 8443: one TLS-terminating chain per route,
  chosen by SNI, then pass-through for every other SNI with `steer`.
- `relay` on 8080: the zones' `services`.
- `plain` on 80 with `steer`: plain HTTP forwarded by Host.
ext_authz runs first everywhere, so the backend never sees an injected
credential or signature, and it names the caller's zone from its pod. A route
with `awsSigning` picks its signing role from the placeholder key ID in the
sandbox's own signature. `@@EGRESS_AUTHZ_TOKEN@@` is replaced at pod start.
Takes a dict: gatewayName, gateway, routes, services, steer, connect,
authzHost, authzPort, idleTimeout, forwardRefusedCidrs.
*/}}
{{- define "moatless.zoneGatewayEnvoy" -}}
{{- $gw := .gateway -}}
{{- $authzFilter := dict "maxRequestBytes" ($gw.maxRequestBytes | default 1048576 | int) "gatewayName" .gatewayName -}}
{{- $dnsCache := include "moatless.zoneDnsCache" (dict "family" ($gw.dnsLookupFamily | default "V4_ONLY") "refused" .forwardRefusedCidrs) | fromJson -}}
{{- $passThrough := dict "gatewayName" .gatewayName "idleTimeout" .idleTimeout "dnsCache" $dnsCache "plainPort" 80 -}}
# File-based SDS needs a node identity.
node: {id: {{ printf "zone-%s" .gatewayName | quote }}, cluster: {{ printf "zone-%s" .gatewayName | quote }}}
{{- if .steer }}
{{ include "moatless.zoneInternalListenerBootstrap" . }}
{{- end }}
admin:
  address:
    socket_address: {address: 0.0.0.0, port_value: 9901}
static_resources:
  listeners:
    {{- if .connect }}
    - name: forward
      address:
        socket_address: {address: 0.0.0.0, port_value: 3128}
      filter_chains:
        - filters:
            - name: envoy.filters.network.http_connection_manager
              typed_config:
                "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
                stat_prefix: forward
                upgrade_configs: [{upgrade_type: CONNECT}]
                stream_idle_timeout: {{ .idleTimeout }}
                {{- include "moatless.zoneGatewayClientAddress" . | nindent 16 }}
                {{- include "moatless.zoneGatewayAccessLog" . | nindent 16 }}
                route_config:
                  request_headers_to_remove: [x-envoy-external-address]
                  virtual_hosts:
                    - name: forward
                      domains: ["*"]
                      routes:
                        - match: {connect_matcher: {}}
                          route:
                            cluster: zone_forward
                            # A tunnel lives as long as its client keeps it.
                            timeout: 0s
                            idle_timeout: {{ .idleTimeout }}
                            upgrade_configs: [{upgrade_type: CONNECT, connect_config: {}}]
                        - match: {prefix: "/"}
                          direct_response: {status: 403}
                          typed_per_filter_config:
                            envoy.filters.http.ext_authz:
                              "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
                              disabled: true
                http_filters:
                  {{- /* A tunnel has no body to wait for. */}}
                  {{- include "moatless.zoneGatewayAuthz" (dict "gatewayName" .gatewayName) | nindent 18 }}
                  - name: envoy.filters.http.dynamic_forward_proxy
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.dynamic_forward_proxy.v3.FilterConfig
                      dns_cache_config: {{ toJson $dnsCache }}
                  - name: envoy.filters.http.router
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
    {{- end }}
    {{- if or .routes .steer }}
    - name: zone
      address:
        socket_address: {address: 0.0.0.0, port_value: {{ ternary 443 8443 (not (empty .steer)) }}}
      listener_filters:
        - name: envoy.filters.listener.tls_inspector
          typed_config:
            "@type": type.googleapis.com/envoy.extensions.filters.listener.tls_inspector.v3.TlsInspector
      {{- if .steer }}
      # Every SNI no route terminates passes through, checked first.
      default_filter_chain:
        filters:
          {{- include "moatless.zonePassThroughFilters" $passThrough | nindent 10 }}
      {{- end }}
      filter_chains:
        {{- if not .routes }} []{{ end }}
        {{- range $i, $route := .routes }}
        - filter_chain_match:
            server_names: [{{ $route.host | quote }}]
          transport_socket:
            name: envoy.transport_sockets.tls
            typed_config:
              "@type": type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.DownstreamTlsContext
              common_tls_context:
                # Through SDS, so a renewed certificate loads without a restart.
                tls_certificate_sds_secret_configs:
                  - name: zone-tls
                    sds_config:
                      path_config_source:
                        path: /etc/envoy/tls-sds.yaml
          filters:
            - name: envoy.filters.network.http_connection_manager
              typed_config:
                "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
                stat_prefix: route_{{ $i }}
                {{- include "moatless.zoneGatewayClientAddress" . | nindent 16 }}
                {{- include "moatless.zoneGatewayAccessLog" . | nindent 16 }}
                route_config:
                  request_headers_to_remove: [x-envoy-external-address]
                  virtual_hosts:
                    - name: route_{{ $i }}
                      # A Host other than the SNI's route gets 404: a network
                      # secret swaps by Host, so it would go to this upstream.
                      domains: [{{ $route.host | quote }}, {{ printf "%s:443" $route.host | quote }}]
                      {{- with $route.removeResponseHeaders }}
                      response_headers_to_remove: {{ toJson . }}
                      {{- end }}
                      routes:
                        {{- if $route.awsSigning }}
                        {{- range $route.awsSigning.accounts }}
                        - match:
                            prefix: "/"
                            headers:
                              - name: authorization
                                string_match: {contains: {{ printf "Credential=%s/" .keyId | quote }}}
                          route: {cluster: route_{{ $i }}, timeout: {{ $route.timeout | default "60s" }}}
                          typed_per_filter_config:
                            {{- include "moatless.zoneGatewayAuthzPerRoute" (dict "route" $route.host "methods" $route.methods "sendBody" $route.sendBody "outside" $route.outside) | nindent 28 }}
                            envoy.filters.http.aws_request_signing:
                              "@type": type.googleapis.com/envoy.extensions.filters.http.aws_request_signing.v3.AwsRequestSigningPerRoute
                              stat_prefix: {{ printf "account_%s" .keyId | quote }}
                              aws_request_signing:
                                {{- include "moatless.zoneGatewayAwsSigning" (dict "signing" $route.awsSigning "account" .) | nindent 32 }}
                        {{- end }}
                        {{- else }}
                        - match: {prefix: "/"}
                          route: {cluster: route_{{ $i }}, timeout: {{ $route.timeout | default "60s" }}}
                          typed_per_filter_config:
                            {{- include "moatless.zoneGatewayAuthzPerRoute" (dict "route" $route.host "methods" $route.methods "sendBody" $route.sendBody "outside" $route.outside) | nindent 28 }}
                        {{- end }}
                http_filters:
                  {{- include "moatless.zoneGatewayAuthz" $authzFilter | nindent 18 }}
                  {{- with $route.credential }}
                  - name: envoy.filters.http.credential_injector
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.credential_injector.v3.CredentialInjector
                      overwrite: true
                      credential:
                        name: envoy.http.injected_credentials.generic
                        typed_config:
                          "@type": type.googleapis.com/envoy.extensions.http.injected_credentials.generic.v3.Generic
                          header: {{ .header | quote }}
                          credential:
                            name: {{ .file | quote }}
                            sds_config:
                              path_config_source:
                                path: /var/run/zone-credentials/{{ .file }}.yaml
                                watched_directory: {path: /var/run/zone-credentials}
                  {{- end }}
                  {{- if $route.awsSigning }}
                  # Every request matches an account route, whose config replaces this one.
                  - name: envoy.filters.http.aws_request_signing
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.aws_request_signing.v3.AwsRequestSigning
                      {{- include "moatless.zoneGatewayAwsSigning" (dict "signing" $route.awsSigning "account" dict) | nindent 22 }}
                  {{- end }}
                  - name: envoy.filters.http.router
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
        {{- end }}
    {{- end }}
    {{- with .services }}
    - name: relay
      address:
        socket_address: {address: 0.0.0.0, port_value: 8080}
      filter_chains:
        - filters:
            - name: envoy.filters.network.http_connection_manager
              typed_config:
                "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
                stat_prefix: relay
                {{- include "moatless.zoneGatewayClientAddress" . | nindent 16 }}
                {{- include "moatless.zoneGatewayAccessLog" . | nindent 16 }}
                route_config:
                  request_headers_to_remove: [x-envoy-external-address]
                  virtual_hosts:
                    - name: relay
                      domains: ["*"]
                      routes:
                        {{- range . }}
                        - match: {path_separated_prefix: {{ printf "/proxy/%s" .name | quote }}}
                          route:
                            cluster: {{ printf "service_%s" .name | quote }}
                            host_rewrite_literal: {{ .upstream.host | quote }}
                            regex_rewrite:
                              pattern: {regex: {{ printf "^/proxy/%s/?" .name | quote }}}
                              substitution: /
                            timeout: {{ .timeout | default "60s" }}
                          typed_per_filter_config:
                            {{- include "moatless.zoneGatewayAuthzPerRoute" (dict "relay" true) | nindent 28 }}
                        {{- end }}
                http_filters:
                  {{- include "moatless.zoneGatewayAuthz" $authzFilter | nindent 18 }}
                  - name: envoy.filters.http.router
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
    {{- end }}
    {{- if .steer }}
    {{- include "moatless.zonePassThroughListeners" $passThrough | nindent 4 }}
    {{- end }}
  clusters:
    {{- if .steer }}
    {{- include "moatless.zoneTlsCheckedCluster" . | nindent 4 }}
    {{- end }}
    {{- if or .steer .connect }}
    {{- include "moatless.zoneForwardCluster" $dnsCache | nindent 4 }}
    {{- end }}
    - name: moatless_authz
      type: STRICT_DNS
      connect_timeout: 2s
      typed_extension_protocol_options:
        envoy.extensions.upstreams.http.v3.HttpProtocolOptions:
          "@type": type.googleapis.com/envoy.extensions.upstreams.http.v3.HttpProtocolOptions
          explicit_http_config: {http2_protocol_options: {}}
      load_assignment:
        cluster_name: moatless_authz
        endpoints:
          - lb_endpoints:
              - endpoint:
                  address:
                    socket_address: {address: {{ .authzHost | quote }}, port_value: {{ .authzPort }}}
    {{- range $i, $route := .routes }}
    {{- include "moatless.zoneGatewayCluster" (dict "name" (printf "route_%d" $i) "address" $route.upstream.address "port" $route.upstream.port "sni" ($route.upstream.sni | default $route.host) "plain" (eq (toString $route.upstream.tls) "false") "dnsLookupFamily" $gw.dnsLookupFamily) | nindent 4 }}
    {{- end }}
    {{- range .services }}
    {{- include "moatless.zoneGatewayCluster" (dict "name" (printf "service_%s" .name) "address" (.upstream.address | default .upstream.host) "port" (.upstream.port | default 443) "sni" .upstream.host "dnsLookupFamily" $gw.dnsLookupFamily) | nindent 4 }}
    {{- end }}
{{- end -}}

{{/*
The SDS file for the gateway's certificate. A Secret volume swaps its files
by renaming `..data`, which `watched_directory` sees.
*/}}
{{- define "moatless.zoneGatewayTlsSds" -}}
resources:
  - "@type": type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.Secret
    name: zone-tls
    tls_certificate:
      certificate_chain: {filename: /etc/envoy-tls/tls.crt}
      private_key: {filename: /etc/envoy-tls/tls.key}
      watched_directory: {path: /etc/envoy-tls}
{{- end -}}

{{/*
The downstream address of every zone gateway connection manager: the TCP peer,
rather than the last `X-Forwarded-For` entry, which a sandbox writes itself.
`skip_xff_append` and removing `x-envoy-external-address` keep the pod's
address from reaching the upstream.
*/}}
{{- define "moatless.zoneGatewayClientAddress" -}}
use_remote_address: true
skip_xff_append: true
{{- end -}}

{{/*
No request header but the authority: any pod with `pods/log` reads this log,
and a header carrying a swapped network secret would print its value.
*/}}
{{- define "moatless.zoneGatewayAccessLog" -}}
access_log:
  - name: envoy.access_loggers.stdout
    typed_config:
      "@type": type.googleapis.com/envoy.extensions.access_loggers.stream.v3.StdoutAccessLog
      log_format:
        text_format_source:
          inline_string: "[%START_TIME%] \"%REQ(:METHOD)% %REQ(X-ENVOY-ORIGINAL-PATH?:PATH)% %PROTOCOL%\" %RESPONSE_CODE% %RESPONSE_FLAGS% %BYTES_RECEIVED% %BYTES_SENT% %DURATION% %DOWNSTREAM_REMOTE_ADDRESS_WITHOUT_PORT% \"%REQ(:AUTHORITY)%\" \"%UPSTREAM_HOST%\"\n"
{{- end -}}

{{- define "moatless.zoneGatewayAuthzPerRoute" -}}
envoy.filters.http.ext_authz:
  "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
  check_settings:
    context_extensions:
      {{- if .route }}
      route: {{ .route | quote }}
      {{- if .outside }}
      outside: "true"
      {{- end }}
      {{- with .methods }}
      methods: {{ join "," . | quote }}
      {{- end }}
      {{- else }}
      relay: "true"
      {{- end }}
    {{- if and (kindIs "bool" .sendBody) (not .sendBody) }}
    disable_request_body_buffering: true
    {{- end }}
{{- end -}}

{{/*
The ext_authz filter. Takes a dict: gatewayName, and maxRequestBytes, which
sends the body when set.
*/}}
{{- define "moatless.zoneGatewayAuthz" -}}
- name: envoy.filters.http.ext_authz
  typed_config:
    "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthz
    transport_api_version: V3
    failure_mode_allow: false
    status_on_error: {code: ServiceUnavailable}
    {{- with .maxRequestBytes }}
    with_request_body:
      max_request_bytes: {{ . }}
      allow_partial_message: false
      pack_as_bytes: true
    {{- end }}
    grpc_service:
      envoy_grpc: {cluster_name: moatless_authz}
      timeout: 2s
      initial_metadata:
        {{- include "moatless.zoneGatewayAuthzMetadata" . | nindent 8 }}
{{- end -}}

{{/*
The gRPC metadata every ext_authz call sends: the gateway's own token, which
`render-config` derives, and its name as `x-moatless-gateway` (the backend's
`GATEWAY_METADATA`). Takes a dict: gatewayName.
*/}}
{{- define "moatless.zoneGatewayAuthzMetadata" -}}
- {key: authorization, value: "Bearer @@EGRESS_AUTHZ_TOKEN@@"}
- {key: x-moatless-gateway, value: {{ required "zoneGatewayAuthzMetadata needs gatewayName" .gatewayName | quote }}}
{{- end -}}


{{/*
The filters of a pass-through TLS chain: ext_authz checks the SNI, then the
connection goes on to `tls_checked`. Takes a dict: idleTimeout, gatewayName.
*/}}
{{- define "moatless.zonePassThroughFilters" -}}
- name: envoy.filters.network.ext_authz
  typed_config:
    "@type": type.googleapis.com/envoy.extensions.filters.network.ext_authz.v3.ExtAuthz
    stat_prefix: tls_authz
    transport_api_version: V3
    failure_mode_allow: false
    include_tls_session: true
    send_tls_alert_on_denial: true
    grpc_service:
      envoy_grpc: {cluster_name: moatless_authz}
      timeout: 2s
      initial_metadata:
        {{- include "moatless.zoneGatewayAuthzMetadata" . | nindent 8 }}
- name: envoy.filters.network.tcp_proxy
  typed_config:
    "@type": type.googleapis.com/envoy.extensions.filters.network.tcp_proxy.v3.TcpProxy
    stat_prefix: tls_handoff
    cluster: tls_checked
    idle_timeout: {{ .idleTimeout }}
    upstream_connect_mode: ON_DOWNSTREAM_DATA
    max_early_data_bytes: 65536
{{- end -}}

{{/*
The listeners behind a pass-through chain: `tls_checked`, which forwards a
checked TLS connection by its SNI, and `plain`, which forwards HTTP by Host.
Takes a dict: plainPort, dnsCache, idleTimeout, gatewayName.
*/}}
{{- define "moatless.zonePassThroughListeners" -}}
{{- /* Deliberately its own listener: `sni_dynamic_forward_proxy` resolves the
SNI when a connection opens, before any check, so in the checking chain every
refused name would still reach public DNS. */ -}}
- name: tls_checked
  internal_listener: {}
  listener_filters:
    - name: envoy.filters.listener.tls_inspector
      typed_config:
        "@type": type.googleapis.com/envoy.extensions.filters.listener.tls_inspector.v3.TlsInspector
  filter_chains:
    - filters:
        - name: envoy.filters.network.sni_dynamic_forward_proxy
          typed_config:
            "@type": type.googleapis.com/envoy.extensions.filters.network.sni_dynamic_forward_proxy.v3.FilterConfig
            port_value: 443
            dns_cache_config: {{ toJson .dnsCache }}
        - name: envoy.filters.network.tcp_proxy
          typed_config:
            "@type": type.googleapis.com/envoy.extensions.filters.network.tcp_proxy.v3.TcpProxy
            stat_prefix: tls_forward
            cluster: zone_forward
            idle_timeout: {{ .idleTimeout }}
- name: plain
  address:
    socket_address: {address: 0.0.0.0, port_value: {{ .plainPort }}}
  filter_chains:
    - filters:
        - name: envoy.filters.network.http_connection_manager
          typed_config:
            "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
            stat_prefix: plain
            stream_idle_timeout: {{ .idleTimeout }}
            {{- include "moatless.zoneGatewayClientAddress" . | nindent 12 }}
            {{- include "moatless.zoneGatewayAccessLog" . | nindent 12 }}
            route_config:
              request_headers_to_remove: [x-envoy-external-address]
              virtual_hosts:
                - name: plain
                  domains: ["*"]
                  routes:
                    - match: {prefix: "/"}
                      route:
                        cluster: zone_forward
                        # A download lasts as long as it keeps moving.
                        timeout: 0s
                        idle_timeout: {{ .idleTimeout }}
            http_filters:
              {{- include "moatless.zoneGatewayAuthz" (dict "gatewayName" .gatewayName) | nindent 14 }}
              - name: envoy.filters.http.dynamic_forward_proxy
                typed_config:
                  "@type": type.googleapis.com/envoy.extensions.filters.http.dynamic_forward_proxy.v3.FilterConfig
                  dns_cache_config: {{ toJson .dnsCache }}
              - name: envoy.filters.http.router
                typed_config:
                  "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
{{- end -}}

{{- define "moatless.zoneTlsCheckedCluster" -}}
- name: tls_checked
  load_assignment:
    cluster_name: tls_checked
    endpoints:
      - lb_endpoints:
          - endpoint:
              address:
                envoy_internal_address: {server_listener_name: tls_checked}
{{- end -}}

{{/*
The ingress load balancer's DNS names, comma-separated: `egressZones.ingressHosts`
and, with `ingress.enabled`, every `ingress.hosts` entry. No forwarded
connection reaches their addresses.
*/}}
{{- define "moatless.ingressHosts" -}}
{{- $hosts := .Values.egressZones.ingressHosts | default list -}}
{{- range $hosts }}{{ if not (regexMatch "^[a-zA-Z0-9.-]+$" (toString .)) }}{{ fail (printf "egressZones.ingressHosts entry %q is not a DNS name" (toString .)) }}{{ end }}{{ end -}}
{{- /* A wildcard cannot be resolved; any other name on the load balancer
returns the same addresses. */ -}}
{{- if .Values.ingress.enabled }}{{ range .Values.ingress.hosts | default list }}{{ if regexMatch "^[a-zA-Z0-9.-]+$" (toString .host) }}{{ $hosts = append $hosts .host }}{{ end }}{{ end }}{{ end -}}
{{- $hosts | uniq | join "," -}}
{{- end -}}

{{/*
The `zone_forward` DNS cache config, as JSON. Every filter and cluster that
names the cache must carry the same config, or Envoy refuses it. A name that
resolves only into `refused` or the ingress load balancer's addresses fails
to resolve, so a check that allowed the name cannot reach a private or
metadata address, or the deployment's own API. Takes a dict: family, refused.
*/}}
{{- define "moatless.zoneDnsCache" -}}
{{- $ranges := list -}}
{{- range .refused -}}
{{- $parts := splitList "/" . -}}
{{- if ne (len $parts) 2 }}{{ fail (printf "egressZones.forwardRefusedCidrs entry %q is not a CIDR" .) }}{{ end -}}
{{- $ranges = append $ranges (dict "address_prefix" (index $parts 0) "prefix_len" (index $parts 1 | int)) -}}
{{- end -}}
{{- /* `render-config` replaces this entry with the ingress load balancer's
addresses at pod start. */ -}}
{{- $ranges = append $ranges (dict "address_prefix" "@@INGRESS_ADDRESS@@" "prefix_len" 32) -}}
{{- $cache := dict "name" "zone_forward" "dns_lookup_family" .family "resolved_address_filter" (dict "ranges" $ranges) -}}
{{- toJson $cache -}}
{{- end -}}

{{/*
The cluster that forwards to whatever host a check allowed. Takes the DNS
cache config.
*/}}
{{- define "moatless.zoneForwardCluster" -}}
- name: zone_forward
  connect_timeout: 5s
  lb_policy: CLUSTER_PROVIDED
  cluster_type:
    name: envoy.clusters.dynamic_forward_proxy
    typed_config:
      "@type": type.googleapis.com/envoy.extensions.clusters.dynamic_forward_proxy.v3.ClusterConfig
      dns_cache_config: {{ toJson . }}
{{- end -}}

{{- define "moatless.zoneInternalListenerBootstrap" -}}
bootstrap_extensions:
  - name: envoy.bootstrap.internal_listener
    typed_config:
      "@type": type.googleapis.com/envoy.extensions.bootstrap.internal_listener.v3.InternalListener
{{- end -}}

{{/*
SigV4 settings for one account: the gateway's own Pod Identity role, or that
role assuming `assumeRole`. Takes a dict: signing, account.
*/}}
{{- define "moatless.zoneGatewayAwsSigning" -}}
{{- $role := .account.assumeRole }}
{{- if and $role (not (kindIs "string" $role)) }}
{{- /* Envoy 1.40 never fetches the inner credentials of a nested
assume_role provider: the outer AssumeRole goes out unsigned and STS answers
MissingAuthenticationToken. Trust the gateway role on the target instead. */}}
{{- fail (printf "awsSigning account %s: assumeRole must be one role ARN; Envoy cannot sign through a role chain" .account.keyId) }}
{{- end }}
service_name: {{ required "awsSigning.service is required" .signing.service | quote }}
region: {{ required "awsSigning.region is required" .signing.region | quote }}
use_unsigned_payload: false
{{- /* The connection manager adds x-envoy-* headers before this filter, and a
route's request_headers_to_remove strips x-envoy-external-address after it. A
signed header that never reaches AWS fails every call with SignatureDoesNotMatch.
Envoy appends these matchers to its defaults (x-forwarded-for,
x-forwarded-proto, x-amzn-trace-id). */}}
match_excluded_headers:
  - prefix: x-envoy-
credential_provider:
  custom_credential_provider_chain: true
  {{- if $role }}
  assume_role_credential_provider:
    role_arn: {{ $role | quote }}
    role_session_name: {{ printf "zone-%s" .account.keyId | quote }}
    credential_provider:
      custom_credential_provider_chain: true
      container_credential_provider: {}
  {{- else }}
  container_credential_provider: {}
  {{- end }}
{{- end -}}

{{- define "moatless.zoneGatewayCluster" -}}
- name: {{ .name }}
  type: STRICT_DNS
  # Defaults to IPv4: without a family Envoy prefers the AAAA records of
  # dual-stack hosts such as api.linear.app, which fails with 503 UF where the
  # nodes have no IPv6 egress. Set `dnsLookupFamily` on the zone gateway to change it.
  dns_lookup_family: {{ .dnsLookupFamily | default "V4_ONLY" }}
  connect_timeout: 5s
  load_assignment:
    cluster_name: {{ .name }}
    endpoints:
      - lb_endpoints:
          - endpoint:
              address:
                socket_address: {address: {{ .address | quote }}, port_value: {{ .port }}}
  {{- if not .plain }}
  transport_socket:
    name: envoy.transport_sockets.tls
    typed_config:
      "@type": type.googleapis.com/envoy.extensions.transport_sockets.tls.v3.UpstreamTlsContext
      sni: {{ .sni | quote }}
      common_tls_context:
        validation_context:
          trusted_ca: {filename: /etc/ssl/certs/ca-certificates.crt}
          match_typed_subject_alt_names:
            - san_type: DNS
              matcher: {exact: {{ .sni | quote }}}
  {{- end }}
{{- end -}}

{{/*
A zone gateway's CoreDNS config for `dns: gateway` zones: the cluster
domain, reverse lookups and `passthroughDomains` go to the cluster DNS, and
every other name is answered with the gateway's IP and never leaves the
cluster. No AAAA or HTTPS records, so a client neither bypasses the IPv4
gateway nor hides its SNI behind ECH. Takes a dict: clusterIp, passthrough.
*/}}
{{- define "moatless.zoneResolverCorefile" -}}
{{- range concat (list "cluster.local" "in-addr.arpa" "ip6.arpa") .passthrough }}
{{ trimPrefix "." . }}:53 {
    errors
    cache 30
    forward . /etc/resolv.conf
}
{{- end }}
.:53 {
    errors
    ready :8181
    template IN A {
        answer "{{ "{{ .Name }}" }} 30 IN A {{ .clusterIp }}"
    }
    template ANY ANY {
        rcode NOERROR
    }
}
{{- end -}}

{{/*
The CoreDNS sidecar that answers a `dns: gateway` zone's lookups from the
`Corefile` key of the volume `envoy-template`. Takes the resolver values.
*/}}
{{- define "moatless.zoneResolverContainer" -}}
- name: resolver
  image: "{{ .image.repository }}:{{ .image.tag }}"
  imagePullPolicy: {{ .image.pullPolicy }}
  args: [-conf, /etc/coredns/Corefile]
  ports:
    - {name: dns, containerPort: 53, protocol: UDP}
    - {name: dns-tcp, containerPort: 53, protocol: TCP}
    - {name: resolver-ready, containerPort: 8181, protocol: TCP}
  readinessProbe:
    httpGet: {path: /ready, port: resolver-ready}
    periodSeconds: 5
  livenessProbe:
    httpGet: {path: /ready, port: resolver-ready}
    initialDelaySeconds: 10
    periodSeconds: 20
  securityContext:
    allowPrivilegeEscalation: false
    readOnlyRootFilesystem: true
    capabilities:
      drop: [ALL]
      # The image's /coredns carries file capability
      # cap_net_bind_service; without it in the bounding set, exec
      # fails with "operation not permitted".
      add: [NET_BIND_SERVICE]
  resources:
    {{- toYaml .resources | nindent 4 }}
  volumeMounts:
    - {name: envoy-template, mountPath: /etc/coredns, readOnly: true}
{{- end -}}


{{/*
ACCESS_POLICIES_JSON: `accessPolicies` as written, or empty when unset. The
backend checks every lever, profile and service name, and refuses each name
this fails on too: a Workspace's or `loopDefault`'s policy that is neither
declared nor `compatibility:`, a Workspace's that mixes Sealed and Trusted
profiles (`loopDefault`'s may: each Task keeps only its Workspace's), and once `accessPolicies` is set, a user, `builtInAdmins` or
`bots` without a declared policy, or no account to take one.
*/}}
{{- define "moatless.accessPoliciesJson" -}}
{{- $policies := (.Values.accessPolicies | default dict).policies | default dict -}}
{{- $named := list -}}
{{- range $i, $w := .Values.workspaces -}}
{{- with $w.policy }}{{ $named = append $named (list (printf "workspaces[%d]" $i) .) }}{{ end -}}
{{- end -}}
{{- with (.Values.workspaceDefaults | default dict).policy }}{{ $named = append $named (list "workspaceDefaults" .) }}{{ end -}}
{{- with (.Values.accessPolicies | default dict).loopDefault }}{{ $named = append $named (list "accessPolicies.loopDefault" . true) }}{{ end -}}
{{- $profiles := (.Values.sandboxProfiles | default dict).profiles | default dict -}}
{{- range $entry := $named -}}
{{- if not (or (hasPrefix "compatibility:" (index . 1)) (hasKey $policies (index . 1))) -}}
{{- fail (printf "%s names policy %q, which accessPolicies.policies does not define" (index . 0) (index . 1)) -}}
{{- end -}}
{{- if not (gt (len $entry) 2) -}}
{{- with index $policies (index $entry 1) -}}
{{- $listed := .profiles | default list -}}
{{- $any := kindIs "string" $listed -}}
{{- $sealed := list -}}
{{- $trusted := list -}}
{{- range $name := ternary (keys $profiles | sortAlpha) $listed $any -}}
{{- if ((index $profiles $name | default dict).egress | default dict).sealed -}}
{{- $sealed = append $sealed $name -}}
{{- else -}}
{{- $trusted = append $trusted $name -}}
{{- end -}}
{{- end -}}
{{- if and $sealed $any -}}
{{- fail (printf "%s names policy %q, which allows any profile, Sealed ones (%s) included: a policy a Workspace or Loop names lists only Sealed or only Trusted profiles" (index $entry 0) (index $entry 1) (join ", " $sealed)) -}}
{{- end -}}
{{- if and $sealed $trusted -}}
{{- fail (printf "%s names policy %q, which lists Sealed profiles (%s) beside Trusted ones (%s): a policy a Workspace or Loop names lists only Sealed or only Trusted profiles" (index $entry 0) (index $entry 1) (join ", " $sealed) (join ", " $trusted)) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- with .Values.accessPolicies -}}
{{- if not $policies -}}
{{- fail "accessPolicies declares no policy under accessPolicies.policies" -}}
{{- end -}}
{{- with .builtInAdmins -}}
{{- if not (hasKey $policies .) -}}
{{- fail (printf "accessPolicies.builtInAdmins names policy %q, which accessPolicies.policies does not define" .) -}}
{{- end -}}
{{- end -}}
{{- with .bots -}}
{{- if not (hasKey $policies .) -}}
{{- fail (printf "accessPolicies.bots names policy %q, which accessPolicies.policies does not define" .) -}}
{{- end -}}
{{- end -}}
{{- $bots := .bots -}}
{{- if not (or $.Values.auth.users .builtInAdmins) -}}
{{- fail "accessPolicies is set but neither auth.users nor accessPolicies.builtInAdmins names a policy, so no account could open a Task" -}}
{{- end -}}
{{- range $i, $user := $.Values.auth.users -}}
{{- if not (or $user.policy (and $user.bot $bots)) -}}
{{- fail (printf "auth.users[%d] names no policy: every user needs one once accessPolicies is set, a bot one unless accessPolicies.bots is set" $i) -}}
{{- end -}}
{{- if and $user.policy (not (hasKey $policies $user.policy)) -}}
{{- fail (printf "auth.users[%d] names policy %q, which accessPolicies.policies does not define" $i $user.policy) -}}
{{- end -}}
{{- end -}}
{{- toJson . -}}
{{- end -}}
{{- end -}}

{{/*
auth.users as DECLARED_USERS_JSON: a `passwordSecretRef` becomes the name of
the env var backend-deployment.yaml fills from that Secret.
*/}}
{{- define "moatless.declaredUsersJson" -}}
{{- $users := list -}}
{{- range $i, $user := .Values.auth.users -}}
{{- $entry := omit $user "passwordSecretRef" -}}
{{- if $user.passwordSecretRef -}}
{{- $_ := set $entry "passwordEnv" (printf "DECLARED_USER_PASSWORD_%d" $i) -}}
{{- end -}}
{{- $users = append $users $entry -}}
{{- end -}}
{{- toJson $users -}}
{{- end -}}

{{/*
Fails the render on what values.schema.json cannot express: an id two entries
share, or a user ref `auth.users` does not declare. The backend refuses both at
startup.
*/}}
{{- define "moatless.validateConnections" -}}
{{- $users := list -}}
{{- range .Values.auth.users -}}
{{- $users = append $users (include "moatless.signInKey" .) -}}
{{- end -}}
{{- $ids := list -}}
{{- range $c, $connection := .Values.connections -}}
{{- if has $connection.key $ids -}}
{{- fail (printf "connections[%d]: id %q is declared twice" $c $connection.key) -}}
{{- end -}}
{{- $ids = append $ids $connection.key -}}
{{- $refs := dict "runAs" $connection.runAs -}}
{{- if $connection.bot -}}
{{- $_ := set $refs "bot.user" $connection.bot.user -}}
{{- end -}}
{{- range $field, $ref := $refs -}}
{{- if and $ref (not (has (include "moatless.signInKey" $ref) $users)) -}}
{{- fail (printf "connections[%d].%s names %q, which auth.users does not declare" $c $field (include "moatless.signInKey" $ref)) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* A user entry's or ref's sign-in key, as DeclaredUser::sign_in_key. */}}
{{- define "moatless.signInKey" -}}
{{- if .identity -}}{{ .identity }}{{- else if .bot -}}github_app|bot:{{ .bot.appKey }}{{- end -}}
{{- end -}}

{{/*
Whether the `provider: github` entry of `connections` declares the `default`
App with a client, which sign-in and account linking use.
*/}}
{{- define "moatless.hasLoginGitHubApp" -}}
{{- range .Values.connections -}}
{{- if eq .provider "github" -}}
{{- range .apps -}}
{{- if and (eq .key "default") .clientIdSecretRef -}}true{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
connections as DECLARED_CONNECTIONS_JSON, returned as JSON {connections, refs}.
At any depth a `<name>SecretRef` becomes `<name>Env`, naming the env var
backend-deployment.yaml fills from that ref.
*/}}
{{- define "moatless.declaredConnections" -}}
{{- $st := dict "refs" (list) "out" nil -}}
{{- $out := list -}}
{{- range .Values.connections -}}
{{- $_ := include "moatless.connectionNode" (dict "node" . "st" $st) -}}
{{- $out = append $out $st.out -}}
{{- end -}}
{{- toJson (dict "connections" $out "refs" $st.refs) -}}
{{- end -}}

{{/* One node of moatless.declaredConnections; the result lands in .st.out. */}}
{{- define "moatless.connectionNode" -}}
{{- $st := .st -}}
{{- if kindIs "map" .node -}}
{{- $m := dict -}}
{{- range $k, $v := .node -}}
{{- if hasSuffix "SecretRef" $k -}}
{{- $env := printf "DECLARED_CONNECTION_SECRET_%d" (len $st.refs) -}}
{{- $_ := set $st "refs" (append $st.refs (dict "env" $env "name" ($v.name | default "") "key" $v.key)) -}}
{{- $_ := set $m (printf "%sEnv" (trimSuffix "SecretRef" $k)) $env -}}
{{- else if has $k (list "appId" "defaultInstallationId") -}}
{{- $_ := set $m $k (int64 $v) -}}
{{- else -}}
{{- $_ := include "moatless.connectionNode" (dict "node" $v "st" $st) -}}
{{- $_ := set $m $k $st.out -}}
{{- end -}}
{{- end -}}
{{- $_ := set $st "out" $m -}}
{{- else if kindIs "slice" .node -}}
{{- $l := list -}}
{{- range .node -}}
{{- $_ := include "moatless.connectionNode" (dict "node" . "st" $st) -}}
{{- $l = append $l $st.out -}}
{{- end -}}
{{- $_ := set $st "out" $l -}}
{{- else -}}
{{- $_ := set $st "out" .node -}}
{{- end -}}
{{- end -}}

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
{{- $gwNs := (.Values.egressZones.gateways | default dict).namespace | default .Release.Namespace -}}
{{- $caConfigMap := (.Values.egressZones.ca | default dict).configMap | default "moatless-zone-ca" -}}
{{- $removedZoneKeys := dict "privileged" "is now egress.sealed" "steerDns" "is now egress.dns: gateway" "hostAliases" "is derived from egress.gateway.routes" "clusterIp" "is now egress.gateway.clusterIp, or egressZones.sharedGateway.clusterIp with gateway: shared" "caConfigMap" "is now egressZones.ca.configMap" -}}
{{- $access := dict -}}
{{- $zones := dict -}}
{{- range $name, $p := $sp.profiles | default dict }}
{{- $k := $p.kubernetes | default dict }}
{{- $sa := $p.serviceAccount | default (ternary $name (printf "moatless-%s" $name) (hasPrefix "moatless-" $name)) }}
{{- $entry := dict "enabled" (ternary $p.enabled true (hasKey $p "enabled")) "access" ($k.access | default "none") "serviceAccount" $sa "serviceAccountAnnotations" ($p.serviceAccountAnnotations | default dict) "extraRules" ($k.extraRules | default list) "extraRoles" ($k.extraRoles | default list) "extraEgress" ($p.extraEgress | default list) }}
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
{{- $hosts := list }}
{{- range $sets }}
{{- if not (hasKey $hostSets .) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress names hostSet %q, which sandboxProfiles.hostSets does not define" $name .) }}
{{- end }}
{{- $hosts = concat $hosts (index $hostSets .) }}
{{- end }}
{{- $hosts = concat $hosts ($base.allowedHosts | default list) ($own.allowedHosts | default list) | uniq }}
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
{{- if and $sealed (ne $dns "none") }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress is sealed, so its dns must be none: a lookup is a channel out around the gateway" $name) }}
{{- end }}
{{- $gw := $e.gateway }}
{{- if eq (toString $gw) "shared" }}
{{- if $sealed }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress is sealed, so it cannot use gateway: shared, whose gateway holds no credentials of its own" $name) }}
{{- end }}
{{- $shared := $.Values.egressZones.sharedGateway | default dict }}
{{- $fqdn := include "moatless.sharedZoneGatewayFqdn" $ }}
{{- $_ := unset $e "gateway" }}
{{- $_ := set $e "sharedGateway" true }}
{{- $_ := set $e "gatewayHost" $fqdn }}
{{- $_ := set $e "clusterIp" (required "egressZones.sharedGateway.clusterIp is required by a profile with gateway: shared" $shared.clusterIp) }}
{{- /* With dns: gateway every name resolves to the gateway, so no tool needs HTTPS_PROXY. */}}
{{- if ne $dns "gateway" }}{{ $_ := set $e "proxyUrl" (printf "http://%s:3128" $fqdn) }}{{ end }}
{{- else if kindIs "map" $gw }}
{{- $_ := set $gw "enabled" (ternary $gw.enabled true (hasKey $gw "enabled")) }}
{{- $gwName := $gw.name | default (printf "%s-gateway" $name) | trunc 63 | trimSuffix "-" }}
{{- $host := $e.gatewayHost | default (printf "%s.%s.svc.cluster.local" $gwName $gwNs) }}
{{- $_ := set $e "gatewayHost" $host }}
{{- $_ := set $e "clusterIp" (required (printf "sandboxProfiles.profiles.%s.egress.gateway.clusterIp is required: zone pods alias the gateway to it" $name) $gw.clusterIp) }}
{{- if not $gw.tlsSecret }}{{ $_ := set $gw "tlsSecret" (printf "%s-tls" $gwName) }}{{ end }}
{{- if and $gw.services (not $e.relayUpstream) }}{{ $_ := set $e "relayUpstream" (printf "http://%s:8080" $host) }}{{ end }}
{{- $aliases := list }}
{{- range $gw.routes | default list }}
{{- $aliases = append $aliases .host }}
{{- if and .awsSigning (not .awsSigning.accounts) }}
{{- $_ := set .awsSigning "accounts" (required (printf "sandboxProfiles.profiles.%s.egress.gateway route %s signs AWS requests but names no awsSigning.accounts and the gateway no awsAccounts" $name .host) $gw.awsAccounts) }}
{{- end }}
{{- end }}
{{- if $aliases }}
{{- $_ := set $e "hostAliases" ($aliases | uniq) }}
{{- $_ := set $e "caConfigMap" $caConfigMap }}
{{- end }}
{{- else }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress needs gateway: shared or a gateway map (enabled: false for a gateway outside this chart)" $name) }}
{{- end }}
{{- if and (eq $dns "gateway") (not (or $e.sharedGateway $gw.enabled)) }}
{{- fail (printf "sandboxProfiles.profiles.%s.egress sets dns: gateway, which needs gateway: shared or a gateway this chart deploys" $name) }}
{{- end }}
{{- if and $sealed (ne $entry.access "none") }}
{{- fail (printf "sandboxProfiles.profiles.%s has a sealed zone and kubernetes.access %q: its policy to the API server would be a route around the gateway" $name $entry.access) }}
{{- end }}
{{- $_ := set $zones $name $e }}
{{- end }}
{{- $_ := set $access $name $entry }}
{{- end }}
{{- $_ := set .Values "sandboxAccess" (dict "apiServerCidrs" ($sp.apiServerCidrs | default list) "apiServerPort" ($sp.apiServerPort | default 443) "roleDefaults" ($sp.roleDefaults | default dict) "profiles" $access) -}}
{{- $_ := set .Values.egressZones "zones" $zones -}}
{{- end -}}
{{- end -}}

{{/*
WORKSPACE_IDENTITY_GRANTS: workspaceSync.identityGrants as written. Fails on a
grant whose `profile` is not an enabled profile.
*/}}
{{- define "moatless.identityGrantsJson" -}}
{{- include "moatless.normalizeProfiles" . -}}
{{- range $i, $g := .Values.workspaceSync.identityGrants }}
{{- with $g.profile }}
{{- $p := index $.Values.sandboxAccess.profiles . | default dict }}
{{- if not $p.enabled }}
{{- fail (printf "workspaceSync.identityGrants[%d] names profile %q, which is not an enabled sandboxProfiles profile" $i .) }}
{{- end }}
{{- end }}
{{- end -}}
{{- .Values.workspaceSync.identityGrants | default list | toJson -}}
{{- end -}}

{{/*
SANDBOX_PROFILES: each enabled profile's ServiceAccount and, with `egress`, its
zone without the chart-only `networkPolicy`, `gateway` and `extraEgress`. Every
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
{{- with index $.Values.egressZones.zones $name }}
{{- $_ := set $entry "zone" (omit . "networkPolicy" "gateway" "extraEgress") }}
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
only a grant may give.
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
{{- fail (printf "sandboxProfiles.roleDefaults.%s names %q, whose zone is sealed: only an identity grant may give a sealed profile" $role .) }}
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
A zone gateway's Deployment and Service name. Takes (list profile zone).
*/}}
{{- define "moatless.zoneGatewayName" -}}
{{- $profile := index . 0 -}}
{{- $gw := (index . 1).gateway | default dict -}}
{{- $gw.name | default (printf "%s-gateway" $profile) | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
A zone gateway's Envoy config. One filter chain per route host, chosen by SNI,
and a plain-HTTP relay listener for `services`. In each, ext_authz runs first,
so the backend never sees an injected credential or signature. A route with
`awsSigning` picks its signing role from the placeholder key ID in the
sandbox's own signature. `@@EGRESS_AUTHZ_TOKEN@@` is replaced at pod start.
With `steer`, the TLS listener moves to 443, every SNI without a route
passes through after a check, and plain HTTP on 80 is forwarded by Host; each
check names the zone in `x-moatless-forward-zone`.
Takes a dict: profile, gateway, routes, authzHost, authzPort, steer,
idleTimeout.
*/}}
{{- define "moatless.zoneGatewayEnvoy" -}}
{{- $gw := .gateway -}}
{{- $authzFilter := dict "maxRequestBytes" ($gw.maxRequestBytes | default 1048576 | int) -}}
{{- $dnsCache := dict "name" "zone_forward" "dns_lookup_family" ($gw.dnsLookupFamily | default "V4_ONLY") -}}
{{- $passThrough := dict "forwardZone" .profile "idleTimeout" .idleTimeout "dnsCache" $dnsCache "plainPort" 80 -}}
# File-based SDS needs a node identity.
node: {id: {{ printf "zone-%s" .profile | quote }}, cluster: {{ printf "zone-%s" .profile | quote }}}
{{- if .steer }}
{{ include "moatless.zoneInternalListenerBootstrap" . }}
{{- end }}
admin:
  address:
    socket_address: {address: 0.0.0.0, port_value: 9901}
static_resources:
  listeners:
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
                {{- include "moatless.zoneGatewayAccessLog" . | nindent 16 }}
                route_config:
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
                            {{- include "moatless.zoneGatewayAuthzPerRoute" (dict "profile" $.profile "route" $route.host "sendBody" $route.sendBody) | nindent 28 }}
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
                            {{- include "moatless.zoneGatewayAuthzPerRoute" (dict "profile" $.profile "route" $route.host "sendBody" $route.sendBody) | nindent 28 }}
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
    {{- with $gw.services }}
    - name: relay
      address:
        socket_address: {address: 0.0.0.0, port_value: 8080}
      filter_chains:
        - filters:
            - name: envoy.filters.network.http_connection_manager
              typed_config:
                "@type": type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager
                stat_prefix: relay
                {{- include "moatless.zoneGatewayAccessLog" . | nindent 16 }}
                route_config:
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
                            {{- include "moatless.zoneGatewayAuthzPerRoute" (dict "profile" $.profile) | nindent 28 }}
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
    {{- include "moatless.zoneGatewayCluster" (dict "name" (printf "route_%d" $i) "address" $route.upstream.address "port" $route.upstream.port "sni" ($route.upstream.sni | default $route.host) "dnsLookupFamily" $gw.dnsLookupFamily) | nindent 4 }}
    {{- end }}
    {{- range $gw.services }}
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

{{- define "moatless.zoneGatewayAccessLog" -}}
access_log:
  - name: envoy.access_loggers.stdout
    typed_config:
      "@type": type.googleapis.com/envoy.extensions.access_loggers.stream.v3.StdoutAccessLog
{{- end -}}

{{- define "moatless.zoneGatewayAuthzPerRoute" -}}
envoy.filters.http.ext_authz:
  "@type": type.googleapis.com/envoy.extensions.filters.http.ext_authz.v3.ExtAuthzPerRoute
  check_settings:
    context_extensions:
      zone: {{ .profile | quote }}
      {{- with .route }}
      route: {{ . | quote }}
      {{- end }}
    {{- if and (kindIs "bool" .sendBody) (not .sendBody) }}
    disable_request_body_buffering: true
    {{- end }}
{{- end -}}

{{/*
The ext_authz filter. Takes a dict: maxRequestBytes, which sends the body
when set, and forwardZone, which a zone gateway's pass-through listener sets
to its zone. A CONNECT tunnel has no body to wait for, so the shared gateway
leaves it out.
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
The gRPC metadata every ext_authz call sends: the gateway's bearer, and the
zone of a pass-through listener as `x-moatless-forward-zone` (the backend's
`FORWARD_ZONE_METADATA`). Takes a dict: forwardZone.
*/}}
{{- define "moatless.zoneGatewayAuthzMetadata" -}}
- {key: authorization, value: "Bearer @@EGRESS_AUTHZ_TOKEN@@"}
{{- with .forwardZone }}
- {key: x-moatless-forward-zone, value: {{ . | quote }}}
{{- end }}
{{- end -}}

{{/*
The shared zone gateway's Service FQDN, which every `sharedGateway` zone's
`gatewayHost` names.
*/}}
{{- define "moatless.sharedZoneGatewayFqdn" -}}
{{- $shared := .Values.egressZones.sharedGateway -}}
{{- printf "%s.%s.svc.cluster.local" $shared.name (.Values.egressZones.gateways.namespace | default .Release.Namespace) -}}
{{- end -}}

{{/*
The shared zone gateway's Envoy config: a credential-free CONNECT proxy on
3128. ext_authz runs before the forward proxy resolves the host, so a refused
host is never looked up. Any other request gets 403 without a check. With
`steer`, it also forwards TLS by SNI on 443 and plain HTTP by Host on 80.
`@@EGRESS_AUTHZ_TOKEN@@` is replaced at pod start.
Takes a dict: authzHost, authzPort, dnsLookupFamily, idleTimeout, steer.
*/}}
{{- define "moatless.zoneSharedGatewayEnvoy" -}}
{{- $dnsCache := dict "name" "zone_forward" "dns_lookup_family" .dnsLookupFamily -}}
node: {id: zone-shared, cluster: zone-shared}
{{- if .steer }}
{{ include "moatless.zoneInternalListenerBootstrap" . }}
{{- end }}
admin:
  address:
    socket_address: {address: 0.0.0.0, port_value: 9901}
static_resources:
  listeners:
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
                {{- include "moatless.zoneGatewayAccessLog" . | nindent 16 }}
                route_config:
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
                  {{- include "moatless.zoneGatewayAuthz" (dict) | nindent 18 }}
                  - name: envoy.filters.http.dynamic_forward_proxy
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.dynamic_forward_proxy.v3.FilterConfig
                      dns_cache_config: {{ toJson $dnsCache }}
                  - name: envoy.filters.http.router
                    typed_config:
                      "@type": type.googleapis.com/envoy.extensions.filters.http.router.v3.Router
    {{- if .steer }}
    {{- /* Deliberately two listeners: `sni_dynamic_forward_proxy` resolves the
    SNI when a connection opens, before any check, so in one chain every
    refused name would still reach public DNS. `tls` checks and waits for the
    ClientHello; only then does `tls_checked` see the connection. */}}
    - name: tls
      address:
        socket_address: {address: 0.0.0.0, port_value: 443}
      listener_filters:
        - name: envoy.filters.listener.tls_inspector
          typed_config:
            "@type": type.googleapis.com/envoy.extensions.filters.listener.tls_inspector.v3.TlsInspector
      filter_chains:
        - filters:
            {{- include "moatless.zonePassThroughFilters" . | nindent 12 }}
    {{- include "moatless.zonePassThroughListeners" (merge (dict "plainPort" 80 "dnsCache" $dnsCache) .) | nindent 4 }}
    {{- end }}
  clusters:
    {{- if .steer }}
    {{- include "moatless.zoneTlsCheckedCluster" . | nindent 4 }}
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
    {{- include "moatless.zoneForwardCluster" $dnsCache | nindent 4 }}
{{- end -}}

{{/*
The filters of a pass-through TLS chain: ext_authz checks the SNI, then the
connection goes on to `tls_checked`. Takes a dict: idleTimeout, forwardZone.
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
Takes a dict: plainPort, dnsCache, idleTimeout, forwardZone.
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
            {{- include "moatless.zoneGatewayAccessLog" . | nindent 12 }}
            route_config:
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
              {{- include "moatless.zoneGatewayAuthz" (dict "forwardZone" .forwardZone) | nindent 14 }}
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

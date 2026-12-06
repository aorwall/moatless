#!/usr/bin/env python3
"""Install and operate Moatless on Kubernetes with kubectl and Helm.

`--context` pins every kubectl and Helm call to that context without changing
the user's current one; without it the current context is used.
"""

from __future__ import annotations

import argparse
import base64
import json
import re
import sys
from pathlib import Path
from typing import Any

sys.dont_write_bytecode = True
from setup_common import (  # noqa: E402
    SetupError,
    confirm,
    emit,
    have_binary,
    hex_32,
    is_tty,
    main_guard,
    print_table,
    prompt,
    prompt_secret,
    read_env_pairs,
    run,
    run_streaming,
    select,
)

DEFAULT_RELEASE = "moatless"
DEFAULT_NAMESPACE = "moatless"
SECRET_NAME = "moatless-secrets"
PULL_SECRET_NAME = "ghcr-secret"
DEFAULT_CHART_PATH = "k8s/helm/moatless"
DEFAULT_VALUES_FILE = "values.local.yaml"
PROVIDERS = ("aks", "eks", "generic")
SELF = "k8s_install.py"
INSTALL_HINT = {
    "kubectl": "https://kubernetes.io/docs/tasks/tools/",
    "helm": "https://helm.sh/docs/intro/install/",
}


class Kube:
    """kubectl and Helm pinned to an optional context."""

    def __init__(self, context: str | None):
        self.context = context

    def kubectl_args(self, args: list[str]) -> list[str]:
        return ["kubectl", *(["--context", self.context] if self.context else []), *args]

    def helm_args(self, args: list[str]) -> list[str]:
        return ["helm", *(["--kube-context", self.context] if self.context else []), *args]

    def kubectl(self, args: list[str], stdin: str | None = None):
        return run(self.kubectl_args(args), stdin)

    def kubectl_json(self, args: list[str]) -> Any | None:
        """Parsed output, or None when the resource does not exist."""
        out = self.kubectl(args)
        if not out.ok:
            if any(s in out.stderr for s in ("NotFound", "not found", "No resources found")):
                return None
            raise SetupError(f"kubectl {' '.join(args)} failed: {out.stderr.strip()}")
        if not out.stdout.strip():
            return None
        try:
            return json.loads(out.stdout)
        except ValueError as error:
            raise SetupError(f"Invalid JSON from kubectl: {error}") from error

    def items(self, args: list[str]) -> list[dict]:
        value = self.kubectl_json(args)
        return value.get("items", []) if isinstance(value, dict) else []

    def helm(self, args: list[str]):
        return run(self.helm_args(args))

    def helm_streaming(self, args: list[str]) -> None:
        run_streaming(self.helm_args(args), "helm")


def require_binary(name: str) -> None:
    if not have_binary(name):
        raise SetupError(f"`{name}` not found on PATH. Install it and re-run: {INSTALL_HINT[name]}")


def current_context() -> str | None:
    out = run(["kubectl", "config", "current-context"])
    return out.stdout.strip() or None if out.ok else None


def dig(value: Any, *path: Any) -> Any:
    for key in path:
        if isinstance(value, dict):
            value = value.get(key)
        elif isinstance(value, list) and isinstance(key, int) and key < len(value):
            value = value[key]
        else:
            return None
    return value


def detect_provider(nodes: list[dict]) -> str | None:
    for node in nodes:
        provider_id = dig(node, "spec", "providerID") or ""
        labels = dig(node, "metadata", "labels") or {}
        if provider_id.startswith("azure://") or "kubernetes.azure.com/cluster" in labels:
            return "aks"
        if provider_id.startswith("aws://") or "eks.amazonaws.com/nodegroup" in labels:
            return "eks"
    return None


# --- YAML ---------------------------------------------------------------------

_PLAIN_KEY = re.compile(r"^[A-Za-z_][A-Za-z0-9_.\-/]*$")


def _scalar(value: Any) -> str:
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    return json.dumps(value)


def _key(key: str) -> str:
    return key if _PLAIN_KEY.match(key) else json.dumps(key)


def to_yaml(value: Any, indent: int = 0) -> str:
    """Block YAML for JSON-shaped data; strings are JSON-quoted, which YAML reads as-is."""
    pad = " " * indent
    lines = []
    if isinstance(value, dict):
        for k, v in value.items():
            if isinstance(v, (dict, list)) and v:
                lines.append(f"{pad}{_key(k)}:")
                lines.append(to_yaml(v, indent + 2))
            else:
                empty = "{}" if isinstance(v, dict) else "[]" if isinstance(v, list) else _scalar(v)
                lines.append(f"{pad}{_key(k)}: {empty}")
    elif isinstance(value, list):
        for item in value:
            if isinstance(item, (dict, list)) and item:
                nested = to_yaml(item, indent + 2)
                lines.append(f"{pad}- {nested.lstrip()}")
            else:
                empty = "{}" if isinstance(item, dict) else "[]" if isinstance(item, list) else _scalar(item)
                lines.append(f"{pad}- {empty}")
    else:
        lines.append(f"{pad}{_scalar(value)}")
    return "\n".join(lines)


def auth_provider_from_values(text: str) -> str:
    """`auth.provider` from a values file, without a YAML library.

    Reads JSON, else scans for the top-level `auth:` block and its first
    `provider:` key, which is how `init` and the setup references write it.
    """
    try:
        parsed = json.loads(text)
        return str(dig(parsed, "auth", "provider") or "")
    except ValueError:
        pass
    in_auth = False
    auth_indent = None
    for line in text.splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip())
        if indent == 0:
            in_auth = line.split("#", 1)[0].strip() == "auth:"
            auth_indent = None
            continue
        if not in_auth:
            continue
        if auth_indent is None:
            auth_indent = indent
        if indent != auth_indent:
            continue
        key, sep, rest = line.strip().partition(":")
        if sep and key.strip("\"'") == "provider":
            return rest.split("#", 1)[0].strip().strip("\"'")
    return ""


# --- preflight ----------------------------------------------------------------


def cmd_preflight(args) -> int:
    namespace = args.namespace or DEFAULT_NAMESPACE
    checks: list[dict] = []

    def check(name, ok, detail, hint=None, blocking=True):
        checks.append({"name": name, "ok": ok, "blocking": blocking, "detail": detail, "hint": hint if not ok else None})

    require_binary("kubectl")
    check("kubectl installed", True, "ok")
    require_binary("helm")
    check("helm installed", True, "ok")

    kube = Kube(args.context)
    context = args.context or current_context()
    check(
        "target kubectl context",
        context is not None,
        context or "<none>",
        "Pass `--context <name>` or select a current kubectl context.",
    )

    nodes_json = kube.kubectl_json(["get", "nodes", "-o", "json"])
    nodes = nodes_json.get("items", []) if isinstance(nodes_json, dict) else []
    cluster_type = detect_provider(nodes) or "generic"
    check(
        "cluster reachable",
        nodes_json is not None,
        f"{len(nodes)} node(s), detected {cluster_type}" if nodes_json is not None else "could not list nodes",
        "Check that `kubectl cluster-info` succeeds.",
    )

    namespace_exists = kube.kubectl_json(["get", "namespace", namespace, "-o", "json"]) is not None
    check(
        f"namespace '{namespace}' exists",
        namespace_exists,
        f"{namespace} ready" if namespace_exists else f"{namespace} not found",
        f"Create it: `kubectl create namespace {namespace}` (or Helm will create it with --create-namespace)",
    )

    ingress_controllers = [dig(i, "metadata", "name") for i in kube.items(["get", "ingressclass", "-o", "json"])]
    ingress_controllers = [n for n in ingress_controllers if n]
    check(
        "ingress controller present",
        bool(ingress_controllers),
        ", ".join(ingress_controllers) or "none detected",
        {
            "aks": "Enable AKS web app routing or install nginx: https://learn.microsoft.com/azure/aks/app-routing",
            "eks": "Install the AWS Load Balancer Controller: https://docs.aws.amazon.com/eks/latest/userguide/alb-ingress.html",
        }.get(cluster_type, "Install an ingress controller (nginx, Traefik, or cloud-provider LB)."),
    )

    storage_classes, default_storage_class = [], None
    for item in kube.items(["get", "storageclass", "-o", "json"]):
        name = dig(item, "metadata", "name")
        if not name:
            continue
        storage_classes.append(name)
        annotations = dig(item, "metadata", "annotations") or {}
        flag = annotations.get("storageclass.kubernetes.io/is-default-class") or annotations.get(
            "storageclass.beta.kubernetes.io/is-default-class"
        )
        if flag == "true" and default_storage_class is None:
            default_storage_class = name
    storage_required = args.storage_mode not in ("s3", "ephemeral")
    check(
        "default StorageClass present",
        not storage_required or default_storage_class is not None,
        (default_storage_class or "none")
        if storage_required
        else f"not required for {args.storage_mode} workspace storage",
        "Mark a StorageClass default or set `kubernetes.sandboxStorage.storageClass` in values.local.yaml.",
        blocking=storage_required,
    )

    def has_crd(name: str) -> bool:
        return kube.kubectl(["get", "crd", name, "--no-headers"]).ok

    crds = {
        "traefik_ingressroute": has_crd("ingressroutes.traefik.io"),
        "cert_manager": has_crd("clusterissuers.cert-manager.io"),
        "prometheus_operator": has_crd("podmonitors.monitoring.coreos.com"),
    }
    check(
        "Traefik IngressRoute CRD",
        crds["traefik_ingressroute"],
        "installed" if crds["traefik_ingressroute"] else "missing",
        "Install Traefik for per-sandbox preview routing: `helm repo add traefik "
        "https://traefik.github.io/charts && helm install traefik traefik/traefik`",
    )
    check(
        "cert-manager CRDs (optional)",
        crds["cert_manager"],
        "installed" if crds["cert_manager"] else "missing",
        "Skip if TLS terminates at your load balancer, else install cert-manager: "
        "https://cert-manager.io/docs/installation/",
        blocking=False,
    )
    if args.compute_mode == "fargate":
        check(
            "sandbox NetworkPolicy enforcement",
            False,
            "EKS VPC CNI does not enforce Kubernetes NetworkPolicy on Fargate pods",
            "Use this preset only for trusted repositories; use managed nodes for untrusted code isolation.",
            blocking=False,
        )

    report = {
        "ready": all(c["ok"] or not c["blocking"] for c in checks),
        "context": context,
        "cluster_type": cluster_type,
        "namespace": namespace,
        "namespace_exists": namespace_exists,
        "ingress_controllers": ingress_controllers,
        "storage_classes": storage_classes,
        "default_storage_class": default_storage_class,
        "crds": crds,
        "checks": checks,
    }

    def human():
        print("Preflight report\n================")
        print(f"Context:          {context or '<none>'}")
        print(f"Cluster type:     {cluster_type}")
        print(f"Ready:            {str(report['ready']).lower()}")
        print(f"Target namespace: {namespace} ({'exists' if namespace_exists else 'missing'})\n")
        print_table(
            ["STATUS", "CHECK", "DETAIL"],
            [["ok" if c["ok"] else "fail" if c["blocking"] else "warn", c["name"], c["detail"]] for c in checks],
        )
        hints = [c for c in checks if c["hint"]]
        if hints:
            print("\nHints:")
            for c in hints:
                print(f"  - {c['name']}: {c['hint']}")

    emit(args.json, report, human)
    return 0


# --- init ---------------------------------------------------------------------

HANDOFF_FIELDS = {
    "schemaVersion": int,
    "provider": str,
    "computeMode": str,
    "context": str,
    "appNamespace": str,
    "sandboxNamespace": str,
    "region": str,
    "appDomain": str,
    "previewDomain": str,
    "certificateArn": str,
    "workspaceBucket": str,
    "backendRoleArn": str,
    "databaseSecretArn": str,
    "databaseEndpoint": str,
    "databaseName": str,
    "databasePort": int,
    "cacheEndpoint": str,
    "provisioningMethod": str,
    "imageTag": str,
}


def parse_handoff(raw: str) -> dict:
    """Validate the `infrastructure-handoff.json` that `provision-moatless-kubernetes` writes."""
    try:
        handoff = json.loads(raw)
    except ValueError as error:
        raise SetupError(f"Invalid infrastructure handoff: {error}") from error
    if not isinstance(handoff, dict):
        raise SetupError("Invalid infrastructure handoff: expected a JSON object")
    unknown = sorted(set(handoff) - set(HANDOFF_FIELDS))
    missing = sorted(set(HANDOFF_FIELDS) - set(handoff))
    if unknown or missing:
        raise SetupError(f"Invalid infrastructure handoff: unknown fields {unknown}, missing fields {missing}")
    for name, kind in HANDOFF_FIELDS.items():
        if not isinstance(handoff[name], kind) or isinstance(handoff[name], bool):
            raise SetupError(f"Invalid infrastructure handoff: '{name}' must be a {kind.__name__}")
    if (
        handoff["schemaVersion"] != 1
        or handoff["provider"] != "aws"
        or handoff["computeMode"] != "fargate"
        or handoff["provisioningMethod"] not in ("terraform", "cli")
    ):
        raise SetupError(
            "Unsupported infrastructure handoff; expected schemaVersion=1, provider=aws, "
            "computeMode=fargate, and provisioningMethod=terraform|cli"
        )
    for name, kind in HANDOFF_FIELDS.items():
        if kind is str and not handoff[name].strip():
            raise SetupError(f"Infrastructure handoff field '{name}' must not be empty")
    if not 0 < handoff["databasePort"] < 65536:
        raise SetupError("Infrastructure handoff field 'databasePort' must be between 1 and 65535")
    return handoff


def validate_handoff_override(name: str, explicit: str | None, expected: str) -> None:
    if explicit is not None and explicit != expected:
        raise SetupError(f"Infrastructure handoff {name} cannot be overridden; expected '{expected}'")


def parse_auth(value: str) -> str:
    """Normalise to `local`, `github_app` or `auth0`; there is no separate no-auth mode."""
    normalized = value.strip().lower()
    if normalized in ("", "local", "password", "none", "off", "disabled"):
        return "local"
    if normalized in ("github_app", "github-app", "gh-app"):
        return "github_app"
    if normalized == "auth0":
        return "auth0"
    raise SetupError(f"Unknown auth provider '{normalized}'. Expected one of: local, github_app, auth0.")


def resolve_github_org(explicit: str | None) -> str:
    """The chart refuses `github_app` sign-in without an org; fail here rather than at install."""
    org = (explicit if explicit is not None else prompt("GitHub organization whose members may sign in", allow_empty=True)).strip()
    if not org:
        raise SetupError("GitHub App sign-in needs --github-org: without it any GitHub account could sign in")
    return org


def equal_resources(cpu: str, memory: str) -> dict:
    return {"limits": {"cpu": cpu, "memory": memory}, "requests": {"cpu": cpu, "memory": memory}}


ALB_ANNOTATIONS = {
    "alb.ingress.kubernetes.io/scheme": "internet-facing",
    "alb.ingress.kubernetes.io/target-type": "ip",
    "alb.ingress.kubernetes.io/listen-ports": '[{"HTTP":80},{"HTTPS":443}]',
    "alb.ingress.kubernetes.io/ssl-redirect": "443",
}


def build_values(
    *,
    provider: str,
    namespace: str,
    sandbox_namespace: str,
    domain: str,
    proxy_domain: str,
    tag: str,
    auth: str,
    github_org: str | None = None,
    github_app_id: int | None = None,
    handoff: dict | None = None,
) -> dict:
    ingress_class, ingress_annotations = {
        "aks": ("webapprouting.kubernetes.azure.com", {}),
        "eks": ("alb", dict(ALB_ANNOTATIONS)),
    }.get(provider, ("nginx", {}))

    connections: list = []
    auth_block: dict = {"provider": auth, "frontendUrl": f"https://{domain}"}
    if auth == "github_app":
        auth_block["githubApp"] = {
            "enabled": True,
            "callbackUrl": f"https://{domain}/api/v1/auth/github-app/callback",
            "requiredOrg": github_org,
        }
        connections = [
            {
                "key": "github",
                "provider": "github",
                "apps": [
                    {
                        "key": "default",
                        "appId": github_app_id,
                        "privateKeySecretRef": {"key": "GITHUB_APP_PRIVATE_KEY"},
                        "clientIdSecretRef": {"key": "GITHUB_APP_CLIENT_ID"},
                        "clientSecretSecretRef": {"key": "GITHUB_APP_CLIENT_SECRET"},
                    }
                ],
            }
        ]
    elif auth == "auth0":
        auth_block["auth0"] = {"enabled": True, "callbackUrl": f"https://{domain}/api/auth/auth0/callback"}

    values: dict = {
        "sandboxImage": {"tag": tag, "pullPolicy": "Always"},
        "backend": {"image": {"tag": tag}},
        "t3": {"enabled": True, "host": "", "image": {"tag": tag}},
        "ingress": {
            "enabled": True,
            "className": ingress_class,
            "annotations": ingress_annotations,
            "hosts": [{"host": domain, "paths": [{"path": "/", "pathType": "Prefix"}]}],
            "tls": [],
        },
        "proxyIngress": {
            "enabled": True,
            "className": ingress_class,
            "host": f"*.{proxy_domain}",
            "tls": {"secretName": "proxy-wildcard-tls", "hosts": [f"*.{proxy_domain}"]},
        },
        "proxy": {
            "domain": proxy_domain,
            "protocol": "https",
            "traefikIngressRoute": {"enabled": True},
            # Unconditional: `/verify` authenticates in every mode, so gating
            # this would leave preview routes open under local auth.
            "traefikMiddleware": {"enabled": True},
        },
        "auth": auth_block,
        "connections": connections,
        "database": {"urlSecretKey": "DATABASE_URL"},
        "kubernetes": {"enabled": True, "namespace": sandbox_namespace, "createNamespace": False},
        "secrets": {"create": False},
        "externalSecrets": {"enabled": True, "secretName": SECRET_NAME},
    }

    if handoff is not None:
        annotations = {
            **ALB_ANNOTATIONS,
            "alb.ingress.kubernetes.io/certificate-arn": handoff["certificateArn"],
            "alb.ingress.kubernetes.io/group.name": f"{namespace}-moatless",
            "alb.ingress.kubernetes.io/healthcheck-path": "/",
        }
        proxy_annotations = {
            **annotations,
            "alb.ingress.kubernetes.io/healthcheck-path": "/ping",
            "alb.ingress.kubernetes.io/healthcheck-port": "8080",
        }
        values["t3"] = {
            "enabled": True,
            "host": "",
            "image": {"tag": tag},
            "replicaCount": 1,
            "resources": equal_resources("200m", "128Mi"),
        }
        values["backend"]["replicas"] = 1
        values["backend"]["resources"] = equal_resources("2", "1.5Gi")
        values["ingress"]["annotations"] = annotations
        values["proxyIngress"]["annotations"] = proxy_annotations
        values["proxyIngress"]["tls"] = None
        values["proxy"]["traefikEntryPoint"] = "web"
        values["serviceAccount"] = {
            "create": True,
            "name": "moatless-backend",
            "annotations": {"eks.amazonaws.com/role-arn": handoff["backendRoleArn"]},
        }
        values["storage"] = {
            "backend": "s3",
            "s3": {
                "bucketName": handoff["workspaceBucket"],
                "region": handoff["region"],
                "keyPrefix": "uploads",
                "createSharedVolume": False,
            },
            "sandboxMountPath": "/opt/moatless/workspace/uploads",
        }
        values["kubernetes"] = {
            "enabled": True,
            "computeMode": "fargate",
            "namespace": sandbox_namespace,
            "createNamespace": False,
            "sandboxRunAsNonRoot": True,
            "sandboxEphemeralStorage": "40Gi",
            "podStartupTimeout": 900,
            "sandboxResources": equal_resources("4", "16Gi"),
            "serverResources": equal_resources("1000m", "1536Mi"),
            "sandboxStorage": {"enabled": False, "size": "3Gi", "storageClass": "", "defaultMode": "s3"},
            "imagePrepull": {"enabled": False},
            "nodeArchive": {"enabled": False},
        }
        values["networkPolicy"] = {"sandbox": {"enabled": False}}
    return values


def cmd_init(args) -> int:
    output = args.output or DEFAULT_VALUES_FILE
    if Path(output).exists() and not args.force:
        raise SetupError(f"{output} already exists. Pass --force to overwrite.")

    handoff = parse_handoff(Path(args.infrastructure_handoff).read_text()) if args.infrastructure_handoff else None
    if handoff is not None:
        if args.provider not in (None, "eks"):
            raise SetupError("Infrastructure handoff provider cannot be overridden")
        validate_handoff_override("namespace", args.namespace, handoff["appNamespace"])
        validate_handoff_override("sandbox namespace", args.sandbox_namespace, handoff["sandboxNamespace"])
        validate_handoff_override("domain", args.domain, handoff["appDomain"])
        validate_handoff_override("proxy domain", args.proxy_domain, handoff["previewDomain"])
        validate_handoff_override("image tag", args.tag, handoff["imageTag"])
        validate_handoff_override("context", args.context, handoff["context"])
        selected = args.context or current_context() or ""
        if selected != handoff["context"]:
            raise SetupError(
                f"Infrastructure handoff expects kubectl context '{handoff['context']}'; pass "
                f"`--context {handoff['context']}` or select it as the current context"
            )

    provider = args.provider or ("eks" if handoff else None)
    if provider is None:
        try:
            provider = detect_provider(Kube(args.context).items(["get", "nodes", "-o", "json"]))
        except SetupError:
            provider = None
        if provider:
            print(f"Detected provider: {provider}", file=sys.stderr)
        else:
            provider = select("Target provider", PROVIDERS, "generic")

    def value(explicit, label, default, handoff_key):
        if explicit is not None:
            return explicit
        return prompt(label, handoff[handoff_key] if handoff else default)

    namespace = value(args.namespace, "Application namespace", DEFAULT_NAMESPACE, "appNamespace")
    sandbox_namespace = value(args.sandbox_namespace, "Sandbox namespace", namespace, "sandboxNamespace")
    domain = value(args.domain, "Main domain (e.g. moatless.example.com)", "moatless.example.com", "appDomain")
    proxy_domain = value(
        args.proxy_domain, "Wildcard preview domain (e.g. preview.example.com)", "preview.example.com", "previewDomain"
    )
    tag = value(args.tag, "Image tag", "latest", "imageTag")
    auth = parse_auth(args.auth if args.auth is not None else select("Auth provider", ("local", "github_app", "auth0"), "local"))
    github_org = github_app_id = None
    if auth == "github_app":
        github_org = resolve_github_org(args.github_org)
        github_app_id = args.github_app_id
        if github_app_id is None:
            raw = prompt("GitHub App id (from the App's settings page)")
            if not raw.isdigit():
                raise SetupError(f"GitHub App id must be a number, got '{raw}'")
            github_app_id = int(raw)

    values = build_values(
        provider=provider,
        namespace=namespace,
        sandbox_namespace=sandbox_namespace,
        domain=domain,
        proxy_domain=proxy_domain,
        tag=tag,
        auth=auth,
        github_org=github_org,
        github_app_id=github_app_id,
        handoff=handoff,
    )
    text = f"# Generated by `{SELF} init`.\n{to_yaml(values)}\n"
    Path(output).write_text(text)

    report = {
        "output": output,
        "provider": provider,
        "namespace": namespace,
        "sandboxNamespace": sandbox_namespace,
        "domain": domain,
        "proxyDomain": proxy_domain,
        "tag": tag,
        "auth": auth,
    }

    def human():
        print(f"Wrote {output} ({len(text)} bytes).\n")
        print("Next steps:")
        print(f"  1. `{SELF} secrets bootstrap`   — collect API keys and DB URL")
        print(f"  2. `{SELF} install`             — helm upgrade --install")
        print(f"  3. `{SELF} status`              — verify the rollout")

    emit(args.json, report, human)
    return 0


# --- secrets ------------------------------------------------------------------


def spec(key: str, required: bool, hint: str, secret: bool = True) -> dict:
    return {"key": key, "required": required, "hint": hint, "secret": secret}


CORE_KEYS = [
    spec("DATABASE_URL", True, "PostgreSQL URL, e.g. postgres://user:pass@host:5432/moatless"),
    spec("SECRETS_ENCRYPTION_KEY", True, "Master key for credential encryption — openssl rand -base64 32"),
    spec("TASK_TOKEN_SECRET", True, "HMAC for task-scoped JWTs — generated when unset"),
    spec("GITHUB_TOKEN", False, "GitHub PAT used for repo clones (read:user, repo)"),
    spec(
        "SANDBOX_WORKSPACE_REPOSITORY_SECRET",
        False,
        "Derives each task's workspace-repository password — openssl rand -hex 32. "
        "Rotating it makes every existing repository unreadable",
    ),
]
AUTH_KEYS = {
    "github_app": [
        spec("GITHUB_APP_CLIENT_ID", True, "GitHub App Client ID", secret=False),
        spec("GITHUB_APP_CLIENT_SECRET", True, "GitHub App Client Secret"),
        spec(
            "GITHUB_APP_PRIVATE_KEY", True, "GitHub App private key PEM, which the github connection's `default` App names"
        ),
    ],
    "auth0": [
        spec("AUTH0_DOMAIN", True, "your-tenant.auth0.com", secret=False),
        spec("AUTH0_CLIENT_ID", True, "Auth0 Application Client ID", secret=False),
        spec("AUTH0_CLIENT_SECRET", True, "Auth0 Application Client Secret"),
    ],
    "oidc": [
        spec("OIDC_CLIENT_ID", True, "OpenID Connect client ID", secret=False),
        spec("OIDC_CLIENT_SECRET", True, "OpenID Connect client secret"),
    ],
}
ENV_KEY = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")


def keys_for_auth(auth_provider: str) -> list[dict]:
    return CORE_KEYS + AUTH_KEYS.get(auth_provider, [])


def generated_value(key: str) -> str | None:
    """A fresh value for a key the installer generates rather than prompts for.

    Deliberately not `SECRETS_ENCRYPTION_KEY`: a new one against an existing
    database leaves every stored credential unreadable, rather than only
    invalidating tokens as a new `TASK_TOKEN_SECRET` does.
    """
    return hex_32() if key == "TASK_TOKEN_SECRET" else None


def read_env_file(path: Path) -> dict[str, str]:
    return {k: v for k, v in read_env_pairs(path) if ENV_KEY.match(k)}


def discover_env(specs: list[dict]) -> dict[str, str]:
    found: dict[str, str] = {}
    for candidate in (".env.local", ".env", "backend/.env"):
        path = Path(candidate)
        if not path.exists():
            continue
        parsed = read_env_file(path)
        relevant = [s["key"] for s in specs if s["key"] in parsed]
        if not relevant:
            continue
        if is_tty() and not confirm(
            f"Found {len(relevant)} moatless key(s) in {candidate}: {', '.join(relevant)}. Use them?", default=True
        ):
            continue
        for key in relevant:
            found.setdefault(key, parsed[key])
    return found


def load_cluster_secret(kube: Kube, namespace: str, name: str) -> dict[str, str]:
    """The Secret's decoded data, or `{}` when it does not exist.

    Do not turn a read failure into `{}`: the `kubectl apply` that follows
    would drop every key the failed read missed, `SECRETS_ENCRYPTION_KEY` too.
    """
    value = kube.kubectl_json(["-n", namespace, "get", "secret", name, "-o", "json"])
    data = (value or {}).get("data") or {}
    out = {}
    for key, encoded in data.items():
        try:
            out[key] = base64.b64decode(encoded or "").decode()
        except (ValueError, UnicodeDecodeError) as error:
            raise SetupError(f"Undecodable value for {key}: {error}") from error
    return out


def render_secret_manifest(namespace: str, name: str, data: dict[str, str]) -> str:
    lines = ["apiVersion: v1", "kind: Secret", "type: Opaque", "metadata:", f"  name: {name}", f"  namespace: {namespace}", "data:"]
    lines += [f"  {k}: {base64.b64encode(v.encode()).decode()}" for k, v in sorted(data.items())]
    return "\n".join(lines) + "\n"


def apply_manifest(kube: Kube, manifest: str) -> None:
    out = kube.kubectl(["apply", "-f", "-"], stdin=manifest)
    if not out.ok:
        raise SetupError(f"kubectl apply failed (exit {out.status}): {out.stderr.strip()}")


def prompt_spec(s: dict) -> str:
    label = f"{s['key']} ({s['hint']})"
    if s["secret"]:
        return prompt_secret(label, allow_empty=not s["required"])
    return prompt(label, allow_empty=not s["required"])


def cmd_secrets_bootstrap(args) -> int:
    kube = Kube(args.context)
    values_path = Path(args.values)
    if values_path.is_file():
        auth_provider = auth_provider_from_values(values_path.read_text())
    else:
        auth_provider = ""
        print(
            f"Note: {args.values} not found — prompting for core keys only. Run `{SELF} init` first for auth-specific prompts.",
            file=sys.stderr,
        )
    specs = keys_for_auth(auth_provider)
    existing = load_cluster_secret(kube, args.namespace, SECRET_NAME)
    if args.no_env_file:
        env_values: dict[str, str] = {}
    elif args.env_file:
        env_values = read_env_file(Path(args.env_file))
    else:
        env_values = discover_env(specs)

    changed: dict[str, str] = {}
    sources: dict[str, str] = {}
    for s in specs:
        key = s["key"]
        if not args.overwrite and existing.get(key):
            sources[key] = "cluster"
            continue
        if env_values.get(key):
            changed[key], sources[key] = env_values[key], "env-file"
            continue
        generated = generated_value(key)
        if generated is not None:
            changed[key], sources[key] = generated, "generated"
            continue
        if not is_tty():
            if s["required"]:
                raise SetupError(
                    f"{key} not set in cluster or env file, and stdin is not a terminal. "
                    "Pass --env-file or run interactively."
                )
            continue
        if not s["required"] and not confirm(f"Set optional {key}? ({s['hint']})"):
            continue
        entered = prompt_spec(s)
        if entered:
            changed[key], sources[key] = entered, "prompt"

    combined = {**existing, **changed}
    manifest = render_secret_manifest(args.namespace, SECRET_NAME, combined)
    if args.dry_run:
        print(manifest)
        return 0
    apply_manifest(kube, manifest)

    report = {
        "applied": True,
        "context": kube.context,
        "namespace": args.namespace,
        "secret": SECRET_NAME,
        "keys": sorted(combined),
        "changedKeys": sorted(changed),
        "sources": sources,
    }

    def human():
        print(f"\nApplied Secret/{SECRET_NAME} to namespace {args.namespace}.")
        print_table(
            ["KEY", "SOURCE"],
            [[s["key"], sources.get(s["key"], "existing" if s["key"] in combined else "missing")] for s in specs],
        )

    emit(args.json, report, human)
    return 0


def cmd_secrets_list(args) -> int:
    kube = Kube(args.context)
    existing = load_cluster_secret(kube, args.namespace, SECRET_NAME)
    if args.json:
        emit(True, {"context": kube.context, "keys": sorted(existing)}, None)
    elif not existing:
        print(f"Secret/{SECRET_NAME} is empty or does not exist.")
    else:
        print_table(["KEY", "LENGTH"], [[k, str(len(v))] for k, v in sorted(existing.items())])
    return 0


def cmd_secrets_set(args) -> int:
    if not is_tty():
        raise SetupError(f"`secrets set` prompts for {args.key}; run it in a terminal")
    kube = Kube(args.context)
    value = prompt_secret(args.key)
    existing = load_cluster_secret(kube, args.namespace, SECRET_NAME)
    existing[args.key] = value
    apply_manifest(kube, render_secret_manifest(args.namespace, SECRET_NAME, existing))
    emit(args.json, {"context": kube.context, "updated": args.key}, lambda: print(f"Updated {args.key} in Secret/{SECRET_NAME}."))
    return 0


def cmd_secrets_pull_token(args) -> int:
    kube = Kube(args.context)
    username = args.username or prompt("GitHub username")
    token = prompt_secret("GitHub PAT (needs read:packages)")
    auth = base64.b64encode(f"{username}:{token}".encode()).decode()
    dockercfg = json.dumps({"auths": {"ghcr.io": {"username": username, "password": token, "auth": auth}}})
    manifest = "\n".join(
        [
            "apiVersion: v1",
            "kind: Secret",
            "type: kubernetes.io/dockerconfigjson",
            "metadata:",
            f"  name: {PULL_SECRET_NAME}",
            f"  namespace: {args.namespace}",
            "data:",
            f"  .dockerconfigjson: {base64.b64encode(dockercfg.encode()).decode()}",
            "",
        ]
    )
    apply_manifest(kube, manifest)

    def human():
        print(f"Applied Secret/{PULL_SECRET_NAME} (dockerconfigjson) to {args.namespace}.")
        print(f"Add `imagePullSecrets: [{{name: {PULL_SECRET_NAME}}}]` to values.local.yaml if not already set.")

    emit(args.json, {"applied": True, "context": kube.context, "secret": PULL_SECRET_NAME}, human)
    return 0


# --- install, upgrade, status, uninstall --------------------------------------


def status_hint(kube: Kube, namespace: str, release: str) -> str:
    if kube.context:
        return f"`{SELF} status --context {kube.context} --namespace {namespace} --release {release}`"
    return f"`{SELF} status`"


def cmd_install(args) -> int:
    require_binary("helm")
    require_binary("kubectl")
    if not Path(args.chart).exists():
        raise SetupError(f"Chart path '{args.chart}' does not exist. Run from the repo root or pass --chart.")
    if not Path(args.values).exists():
        raise SetupError(f"Values file '{args.values}' does not exist. Run `{SELF} init` first.")
    kube = Kube(args.context)

    if not args.skip_deps:
        print(f"-> helm dependency update {args.chart}", file=sys.stderr)
        out = run(["helm", "dependency", "update", args.chart])
        if not out.ok:
            raise SetupError(f"helm dependency update failed: {out.stderr.strip()}")

    cmd = [
        "upgrade", "--install", args.release, args.chart,
        "--namespace", args.namespace, "--create-namespace",
        "--values", args.values,
    ]  # fmt: skip
    if args.dry_run:
        cmd.append("--dry-run")
    if args.wait:
        cmd += ["--wait", "--timeout", "10m"]

    if args.json:
        out = kube.helm(cmd)
        emit(
            True,
            {
                "success": out.ok,
                "context": kube.context,
                "release": args.release,
                "namespace": args.namespace,
                "dryRun": args.dry_run,
                "stdout": out.stdout,
                "stderr": out.stderr,
            },
            None,
        )
        if not out.ok:
            raise SetupError("helm upgrade --install failed")
    else:
        print(f"-> helm {' '.join(cmd)}")
        kube.helm_streaming(cmd)
        print(f"\nDone. Run {status_hint(kube, args.namespace, args.release)} to verify the rollout.")
    return 0


def cmd_upgrade(args) -> int:
    require_binary("helm")
    kube = Kube(args.context)
    cmd = [
        "upgrade", args.release, "--namespace", args.namespace, "--reuse-values",
        "--set", f"sandboxImage.tag={args.tag}",
        "--set", f"backend.image.tag={args.tag}",
        "--set", f"t3.image.tag={args.tag}",
    ]  # fmt: skip
    if args.json:
        out = kube.helm(cmd)
        emit(
            True,
            {
                "success": out.ok,
                "context": kube.context,
                "release": args.release,
                "namespace": args.namespace,
                "tag": args.tag,
                "stdout": out.stdout,
                "stderr": out.stderr,
            },
            None,
        )
        if not out.ok:
            raise SetupError(out.stderr.strip())
    else:
        print(f"-> helm {' '.join(cmd)}")
        kube.helm_streaming(cmd)
        print(f"\nRolled out {args.tag}. Run {status_hint(kube, args.namespace, args.release)} to verify.")
    return 0


def installation_is_healthy(release_status: str | None, deployments: list[dict], pending_pods: list[str]) -> bool:
    return (
        release_status == "deployed"
        and bool(deployments)
        and all(d["healthy"] for d in deployments)
        and not pending_pods
    )


def cmd_status(args) -> int:
    kube = Kube(args.context)
    revision = release_status = None
    out = kube.helm(["status", args.release, "-n", args.namespace, "-o", "json"])
    if out.ok:
        try:
            parsed = json.loads(out.stdout)
            version = parsed.get("version")
            revision = str(version) if isinstance(version, int) else None
            release_status = dig(parsed, "info", "status")
        except ValueError:
            pass

    selector = ["-l", f"app.kubernetes.io/instance={args.release}", "-o", "json"]
    deployments = []
    for item in kube.items(["-n", args.namespace, "get", "deployment", *selector]):
        desired = dig(item, "spec", "replicas") or 0
        ready = dig(item, "status", "readyReplicas") or 0
        deployments.append(
            {
                "name": dig(item, "metadata", "name") or "",
                "ready": ready,
                "desired": desired,
                "up_to_date": dig(item, "status", "updatedReplicas") or 0,
                "available": dig(item, "status", "availableReplicas") or 0,
                "healthy": ready == desired and desired > 0,
            }
        )
    ingresses = []
    for item in kube.items(["-n", args.namespace, "get", "ingress", *selector]):
        lb = dig(item, "status", "loadBalancer", "ingress", 0) or {}
        ingresses.append(
            {
                "name": dig(item, "metadata", "name") or "",
                "hosts": [r["host"] for r in dig(item, "spec", "rules") or [] if isinstance(r.get("host"), str)],
                "address": lb.get("hostname") or lb.get("ip"),
            }
        )
    pending_pods = []
    for item in kube.items(["-n", args.namespace, "get", "pods", *selector]):
        phase = dig(item, "status", "phase") or ""
        if phase not in ("Running", "Succeeded"):
            pending_pods.append(f"{dig(item, 'metadata', 'name') or ''} ({phase})")

    report = {
        "context": kube.context,
        "namespace": args.namespace,
        "release": args.release,
        "release_revision": revision,
        "release_status": release_status,
        "deployments": deployments,
        "ingresses": ingresses,
        "pending_pods": pending_pods,
        "all_healthy": installation_is_healthy(release_status, deployments, pending_pods),
    }

    def human():
        print(f"Release:   {args.release} (revision {revision or '?'}, status {release_status or 'missing'})")
        print(f"Context:   {kube.context or '<current>'}")
        print(f"Namespace: {args.namespace}\n")
        if not deployments:
            print(f"No deployments found for release {args.release}.")
        else:
            print_table(
                ["STATUS", "DEPLOYMENT", "READY", "UP-TO-DATE", "AVAILABLE"],
                [
                    ["ok" if d["healthy"] else "fail", d["name"], f"{d['ready']}/{d['desired']}", str(d["up_to_date"]), str(d["available"])]
                    for d in deployments
                ],
            )
        if ingresses:
            print()
            print_table(
                ["INGRESS", "HOSTS", "ADDRESS"],
                [[i["name"], ", ".join(i["hosts"]), i["address"] or "<pending>"] for i in ingresses],
            )
        if pending_pods:
            print("\nNon-Running pods:")
            for p in pending_pods:
                print(f"  - {p}")
        print("\nAll checks green." if report["all_healthy"] else "\nSome checks failed. Run with --json for the full report.")

    emit(args.json, report, human)
    if not report["all_healthy"]:
        raise SetupError(
            f"Installation is not fully healthy. Inspect namespace '{args.namespace}' in context "
            f"'{kube.context or '<current>'}' for details."
        )
    return 0


def cmd_uninstall(args) -> int:
    require_binary("helm")
    require_binary("kubectl")
    kube = Kube(args.context)
    if is_tty() and not args.json:
        purge = " (and purge Secret + PVCs)" if args.purge else ""
        question = (
            f"Uninstall release '{args.release}' from namespace '{args.namespace}' in context "
            f"'{kube.context or '<current>'}'{purge}?"
        )
        if not confirm(question):
            raise SetupError("Aborted.")

    out = kube.helm(["uninstall", args.release, "--namespace", args.namespace])
    if not out.ok:
        raise SetupError(f"helm uninstall failed: {out.stderr.strip()}")
    pvcs = [n for n in (dig(i, "metadata", "name") for i in kube.items(["-n", args.namespace, "get", "pvc", "-o", "json"])) if n]
    purged = []
    if args.purge:
        kube.kubectl(["-n", args.namespace, "delete", "secret", SECRET_NAME, "--ignore-not-found"])
        purged.append(f"secret/{SECRET_NAME}")
        for pvc in pvcs:
            kube.kubectl(["-n", args.namespace, "delete", "pvc", pvc, "--ignore-not-found"])
            purged.append(f"pvc/{pvc}")

    def human():
        print(f"Uninstalled release {args.release} from namespace {args.namespace}.")
        if args.purge:
            print(f"Purged: {', '.join(purged)}")
        elif pvcs:
            print("\nOrphaned PVCs remain (pass --purge next time to delete):")
            for p in pvcs:
                print(f"  - {p}")

    emit(
        args.json,
        {
            "uninstalled": args.release,
            "context": kube.context,
            "namespace": args.namespace,
            "purged": purged,
            "orphanedPvcs": [] if args.purge else pvcs,
        },
        human,
    )
    return 0


# --- CLI ----------------------------------------------------------------------


def parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--context", help="Kubernetes context to target without changing the current context")
    common.add_argument("--json", action="store_true", help="Print a JSON report")
    scoped = argparse.ArgumentParser(add_help=False, parents=[common])
    scoped.add_argument("-n", "--namespace", default=DEFAULT_NAMESPACE)
    released = argparse.ArgumentParser(add_help=False, parents=[scoped])
    released.add_argument("--release", default=DEFAULT_RELEASE, help="Helm release name")

    root = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = root.add_subparsers(dest="command", required=True)

    p = sub.add_parser("preflight", parents=[common], help="Report cluster readiness (read-only)")
    p.add_argument("-n", "--namespace")
    p.add_argument("--compute-mode", choices=("standard", "fargate"), default="standard")
    p.add_argument("--storage-mode", choices=("ebs", "ephemeral", "s3", "node"), default="ebs")
    p.set_defaults(func=cmd_preflight)

    p = sub.add_parser("init", parents=[common], help="Generate values.local.yaml")
    p.add_argument("--provider", choices=PROVIDERS, help="Provider preset (auto-detected if omitted)")
    p.add_argument("--infrastructure-handoff", help="Handoff emitted by provision-moatless-kubernetes")
    p.add_argument("-o", "--output", help=f"Output file (default {DEFAULT_VALUES_FILE})")
    p.add_argument("--domain", help="Main application domain")
    p.add_argument("--proxy-domain", help="Wildcard preview domain")
    p.add_argument("-n", "--namespace", help="Namespace to install into")
    p.add_argument("--sandbox-namespace", help="Namespace for sandbox pods")
    p.add_argument("--tag", help="Image tag for backend, sandbox and T3")
    p.add_argument("--auth", help="local, github_app or auth0")
    p.add_argument("--github-org", help="Organization whose members may sign in under github_app")
    p.add_argument("--github-app-id", type=int, help="Numeric id of the GitHub App people sign in through")
    p.add_argument("--force", action="store_true", help="Overwrite an existing output file")
    p.set_defaults(func=cmd_init)

    secrets = sub.add_parser("secrets", help=f"Manage Secret/{SECRET_NAME}")
    secrets_sub = secrets.add_subparsers(dest="secrets_command", required=True)
    p = secrets_sub.add_parser("bootstrap", parents=[scoped], help="Collect app secrets and apply them")
    p.add_argument("--values", default=DEFAULT_VALUES_FILE, help="Values file whose auth.provider scopes the keys")
    p.add_argument("--env-file", help="Read keys from this file instead of discovering .env files")
    p.add_argument("--no-env-file", action="store_true", help="Skip .env discovery")
    p.add_argument("--overwrite", action="store_true", help="Replace keys that already exist in the cluster")
    p.add_argument("--dry-run", action="store_true", help="Print the Secret manifest instead of applying it")
    p.set_defaults(func=cmd_secrets_bootstrap)
    secrets_sub.add_parser("list", parents=[scoped], help="List keys (values hidden)").set_defaults(func=cmd_secrets_list)
    p = secrets_sub.add_parser("set", parents=[scoped], help="Set one key from a masked prompt")
    p.add_argument("key")
    p.set_defaults(func=cmd_secrets_set)
    p = secrets_sub.add_parser("pull-token", parents=[scoped], help=f"Create the {PULL_SECRET_NAME} GHCR pull Secret")
    p.add_argument("--username", help="GitHub username (prompts if omitted); the token is always prompted")
    p.set_defaults(func=cmd_secrets_pull_token)

    p = sub.add_parser("install", parents=[released], help="helm upgrade --install")
    p.add_argument("--chart", default=DEFAULT_CHART_PATH, help="Path to the Helm chart")
    p.add_argument("-f", "--values", default=DEFAULT_VALUES_FILE)
    p.add_argument("--dry-run", action="store_true", help="Render only")
    p.add_argument("--skip-deps", action="store_true", help="Skip helm dependency update")
    p.add_argument("--wait", action="store_true", help="Wait up to 10m for the rollout")
    p.set_defaults(func=cmd_install)

    p = sub.add_parser("upgrade", parents=[released], help="Roll an existing release to a new image tag")
    p.add_argument("--tag", required=True)
    p.set_defaults(func=cmd_upgrade)

    sub.add_parser("status", parents=[released], help="Report release health; exits 1 when unhealthy").set_defaults(
        func=cmd_status
    )

    p = sub.add_parser("uninstall", parents=[released], help="helm uninstall; keeps PVCs unless --purge")
    p.add_argument("--purge", action="store_true", help=f"Also delete Secret/{SECRET_NAME} and the namespace's PVCs")
    p.set_defaults(func=cmd_uninstall)
    return root


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    main_guard(main)

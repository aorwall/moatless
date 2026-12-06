---
name: k8s-install
description: "Install Moatless on Kubernetes with the moatless-setup plugin's `k8s_install.py`. Use for a fresh Helm installation, a local cluster (Docker Desktop on macOS, k3d on Linux), AKS or EKS prerequisites, values generation, secrets, and deployment verification."
---

# Kubernetes installation

Use an explicit context and namespace throughout. For a cluster on your own
machine, follow [local cluster](references/provider-local.md). Otherwise read
[prerequisites](references/prerequisites.md), then the applicable
[AKS](references/provider-aks.md) or [EKS](references/provider-eks.md) reference.
Run every command from the repository root with
`S=.agents/skills/moatless-setup/scripts`;
[k8s_install.py](../moatless-setup/scripts/k8s_install.py)
owns flags and defaults, and `--help` lists them.

1. Run `python3 $S/k8s_install.py preflight --context <context> --namespace <namespace> --json`.
   Resolve failed checks using [preflight checks](references/preflight-checks.md).
   For Fargate, pass the matching `--compute-mode` and `--storage-mode` and use
   the infrastructure handoff; do not apply an EC2 storage recipe.
2. Generate a values file:

   ```bash
   python3 $S/k8s_install.py init --context <context> --provider <aks|eks|generic> \
     --namespace <namespace> --sandbox-namespace <sandbox-namespace> \
     --domain <app-domain> --proxy-domain <preview-domain> \
     --tag latest --auth <local|github_app|auth0> --output values.local.yaml
   ```

   Supply the requested values for automation; omitted choices may prompt.
   `--auth github_app` also needs `--github-org <org>`, the only GitHub
   organization whose members may sign in, and `--github-app-id <id>`, which
   becomes the `default` App in `connections[provider=github].apps`. An existing output file requires
   `--force` to overwrite. For provisioned
   Fargate infrastructure, use `--infrastructure-handoff <file>` and omit
   `--tag` to inherit the handoff's image tag. Retain its context, namespace,
   and compute/storage constraints.
3. Review [values](references/values-schema.md), including every image tag,
   storage, data stores, auth URLs, and both ingress paths. Render locally before
   applying. `--tag` sets the backend, sandbox, and T3 tags together. To pin a
   Moatless release, set the backend and sandbox tags in the values file and
   select a T3 image separately. Verify the images support the node
   architecture. The provider examples require real domains, TLS, and
   infrastructure.
4. Bootstrap [secrets](references/secrets.md) from a local file or masked CLI
   prompts, then inspect key names:

   ```bash
   python3 $S/k8s_install.py secrets bootstrap --context <context> --namespace <namespace> \
     --values values.local.yaml --env-file .env.local
   python3 $S/k8s_install.py secrets list --context <context> --namespace <namespace> --json
   ```

5. Install and verify:

   ```bash
   python3 $S/k8s_install.py install --context <context> --namespace <namespace> \
     --values values.local.yaml --wait
   python3 $S/k8s_install.py status --context <context> --namespace <namespace> --json
   ```

   Verify application login and [manual smoke behavior](../e2e-testing/references/manual-smoke.md).
   Installation secrets do not include a mandatory fleet-wide Anthropic key;
   users provide agent credentials at runtime.

For rollout failures use [troubleshooting](references/troubleshooting.md).
For ongoing operations use [sandbox-troubleshooting](../sandbox-troubleshooting/SKILL.md).

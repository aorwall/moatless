# Docker Build Guide

## Sandbox Image

Tasks run in one sandbox image. `docker/build-sandbox.sh` builds it and pushes
it under two tags that name the same image:

| Tag | Note |
|-----|------|
| `<org>/moatless-sandbox:<tag>` | The name to use |
| `<org>/moatless-sandbox-js:<tag>` | Alias for configurations that still name it |

`<org>` is `REGISTRY_ORG`, default `aorwall` (the published images). Export
`REGISTRY_ORG=<your-org>` to build and push under your own Docker Hub
organization.

The image is `moatless-sandbox-base` (`docker/Dockerfile.sandbox-base`) plus the
entrypoint scripts and the `sandbox` and `moat` binaries
(`docker/Dockerfile.sandbox`). The base holds the tooling: Node.js, npm, Bun,
pnpm, yarn, TypeScript/tsx, Vite+, Playwright with Chromium, the Claude Code and
Codex CLIs, Task, the Rust toolchain and git. Its header comment is the current
list.

## Building

```bash
# Build multi-arch and push both tags (the default)
./docker/build-sandbox.sh

# Build single-arch for the local Docker daemon, no push
./docker/build-sandbox.sh --local

# Build for K8s (linux/amd64) with a custom tag and push
./docker/build-sandbox.sh --platform linux/amd64 --tag v1.0.0 --push
```

## Build Options

| Option | Description |
|--------|-------------|
| `--tag TAG` | Image tag (default: `latest`) |
| `--platform ARCH` | Target platform (e.g., `linux/amd64`) |
| `--local` | Single-arch build for this host, no push |
| `--push` | Push after building |
| `--only TARGET` | Build only `sandbox-base` or `sandbox` |
| `--skip-base` | Reuse an existing `sandbox-base` |
| `--no-cache` | Build without Docker cache |
| `--help` | Show every option |

## Choosing the Image

The backend reads `SANDBOX_IMAGE` for Kubernetes sandboxes and
`DOCKER_SANDBOX_IMAGE` for Docker sandboxes; both default to
`aorwall/moatless-sandbox:latest`.

## Cross-Platform Builds

For K8s clusters (typically linux/amd64), always specify the platform:

```bash
./docker/build-sandbox.sh --platform linux/amd64 --push
```

This uses `docker buildx` for cross-platform builds.

## Publishing from CI

Pushing a `v*` tag cuts a release. CI then builds every backend and sandbox
image on native AMD64 and ARM64 runners. Once both builds for an image succeed,
it publishes the tag, a `:sha-<short>` tag and, unless the tag is a pre-release
(`v1.2.0-rc.1`), `:latest` to Docker Hub under `REGISTRY_ORG`, along with the
Helm chart at the tag's version. A push to `main` publishes nothing to Docker
Hub; see the prerelease registry below.

| Setting | Kind | Value |
|---|---|---|
| `DOCKERHUB_USERNAME`, `DOCKERHUB_TOKEN` | secrets of the `dockerhub` environment | a Docker Hub token with write access to `REGISTRY_ORG` |
| `REGISTRY_ORG` | variable, optional | the Docker Hub namespace; `aorwall` when unset |
| `CI_RUNNER`, `CI_RUNNER_LARGE` | variables, optional | runner labels for the CI jobs; `ubuntu-latest` when unset |
| `CI_DOCKER_RUNNER`, `CI_DOCKER_RUNNER_LARGE` | variables, optional | runner labels for the CI jobs that need a Docker daemon: image builds, job containers and service containers; `ubuntu-latest` when unset |
| `CI_RUNNER_ARM64` | variable, optional | native Linux ARM64 runner label; `ubuntu-24.04-arm` when unset |
| `RELEASE_DISPATCH_REPOSITORY`, `RELEASE_DISPATCH_TARGET` | variables, optional | the repository, under this one's owner, that a versioned `main` backend is announced to, and the `target` field of that dispatch; nothing is announced when unset |
| `SANDBOX_DISPATCH_REPOSITORY` | variable, optional | the repository, under this one's owner, sent an `internal-release` dispatch when `main` moves `moatless-sandbox:latest` in `PRERELEASE_REGISTRY`; nothing is sent when unset |

When the `PRERELEASE_REGISTRY` variable is set, `publish-prerelease` and
`publish-prerelease-backend` push AMD64 images there through the OIDC role in
`PRERELEASE_ROLE_ARN` (ECR only), tagged `sha-<short>` and:

- on a push to `main`, `latest`, for each image the push changed. The backend
  waits for the Rust tests. A deployment can follow `main` from this
  registry. When `moatless-sandbox:latest` moved and the
  `SANDBOX_DISPATCH_REPOSITORY` variable is set, `release-prerelease-sandbox`
  sends that repository an `internal-release` dispatch carrying the new
  digest, so an image built FROM the sandbox can rebuild on it.
- on a `workflow_dispatch`, `branch-<ref>` (`latest` from `main`), for every
  image. Dispatch once from `main` to seed `latest` in an empty registry.

A backend built by a push to `main`, after the Rust tests pass, is also
tagged with its version: `MAJOR.MINOR` from the `[workspace.package]` version
in `Cargo.toml`, and the commit count as the patch. A dispatch skips the tests,
so it gets no version. To move `MAJOR.MINOR`, change the `Cargo.toml` version.
A change to `k8s/helm/moatless` also builds a backend, so it gets a version.

`publish-prerelease-chart` then publishes the Helm chart at that version, as
both `version` and `appVersion`, to the platform ECR
`helm-charts/moatless`. It calls soap-platform-ci's `publish-helm-ecr.yml`,
whose `GHA-HelmPush-moatless` role is the only one that may push there, and
which runs only on `main`. The repository is immutable: a version already
there is skipped.

When `RELEASE_DISPATCH_REPOSITORY` is set, `release-prerelease-backend` then
tags that commit `prerelease/<version>` and sends that repository an
`image-release` dispatch carrying `RELEASE_DISPATCH_TARGET` and the version, so
a deployment can roll the backend and the chart out at that version. It waits
for the chart, and mints its token in the `gitops-app` environment.

A `workflow_dispatch` publishes nothing to Docker Hub.

Restrict the `dockerhub` environment to the `v*` tag pattern. A job that names a runner label
no runner serves stays queued for 24 hours and is then cancelled, with no error.

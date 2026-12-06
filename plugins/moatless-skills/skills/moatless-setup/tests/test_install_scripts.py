from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).parents[1] / "scripts"
sys.path.insert(0, str(SCRIPTS))
sys.dont_write_bytecode = True


def load(name: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS / f"{name}.py")
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


docker = load("docker_install")
k8s = load("k8s_install")
import setup_common as common  # noqa: E402  (the instance the scripts import)
REPO_COMPOSE = Path(__file__).resolve().parents[5] / "docker-compose"

HANDOFF = {
    "schemaVersion": 1,
    "provider": "aws",
    "computeMode": "fargate",
    "context": "moatless-dev-eu-north-1",
    "appNamespace": "moatless",
    "sandboxNamespace": "moatless-sandboxes",
    "region": "eu-north-1",
    "appDomain": "moatless.example.com",
    "previewDomain": "preview.example.com",
    "certificateArn": "arn:aws:acm:eu-north-1:123456789012:certificate/test",
    "workspaceBucket": "moatless-dev-workspaces-123456789012",
    "backendRoleArn": "arn:aws:iam::123456789012:role/moatless-backend",
    "databaseSecretArn": "arn:aws:secretsmanager:eu-north-1:123456789012:secret:test",
    "databaseEndpoint": "db.example.amazonaws.com",
    "databaseName": "moatless",
    "databasePort": 5432,
    "cacheEndpoint": "cache.example.amazonaws.com",
    "provisioningMethod": "terraform",
    "imageTag": "latest",
}


def run_quiet(func, argv):
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        status = func(argv)
    return status, out.getvalue()


class DockerAssets(unittest.TestCase):
    def test_seed_writes_every_install_asset_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "work"
            copied = docker.seed_assets(work, None, False)
            self.assertEqual(sorted(copied), sorted(docker.INSTALL_ASSETS))
            for name, asset in docker.INSTALL_ASSETS.items():
                self.assertEqual((work / name).read_text(), (docker.ASSETS_DIR / asset).read_text())
            self.assertEqual(docker.seed_assets(work, None, False), [])

    def test_seed_override_reads_the_bundle(self):
        with tempfile.TemporaryDirectory() as tmp:
            bundle, work = Path(tmp) / "bundle", Path(tmp) / "work"
            bundle.mkdir()
            for name in docker.INSTALL_ASSETS:
                (bundle / name).write_text(f"custom {name}\n")
            docker.seed_assets(work, bundle, False)
            for name in docker.INSTALL_ASSETS:
                self.assertEqual((work / name).read_text(), f"custom {name}\n")

    def test_seed_rejects_a_non_directory_override(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaisesRegex(common.SetupError, "not a directory"):
                docker.seed_assets(Path(tmp) / "work", Path(tmp) / "nope", False)

    @unittest.skipUnless(REPO_COMPOSE.is_dir(), "runs in a Moatless checkout")
    def test_checkout_compose_files_link_to_the_skill_assets(self):
        repo_compose = REPO_COMPOSE
        for name, asset in docker.INSTALL_ASSETS.items():
            self.assertEqual((repo_compose / name).resolve(), (docker.ASSETS_DIR / asset).resolve())

    def test_init_repairs_a_stale_dir_without_clobbering_user_edits(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "compose"
            work.mkdir()
            user_bytes = 'services:\n  backend:\n    ports: ["9999:8080"]  # user edit\n'
            (work / docker.COMPOSE_FILE).write_text(user_bytes)
            (work / docker.ENV_EXAMPLE_FILE).mkdir()

            status, out = run_quiet(docker.main, ["init", "--compose-dir", str(work), "--non-interactive", "--json"])

            self.assertEqual(status, 0)
            self.assertTrue((work / docker.ENV_EXAMPLE_FILE).is_file())
            self.assertEqual((work / docker.COMPOSE_FILE).read_text(), user_bytes)
            report = json.loads(out)
            self.assertEqual(report["keys_missing"], ["CLAUDE_CODE_OAUTH_TOKEN"])
            self.assertEqual(sorted(report["keys_generated"]), ["SECRETS_ENCRYPTION_KEY", "TASK_TOKEN_SECRET"])


class DockerEnv(unittest.TestCase):
    def test_init_keeps_existing_values_and_generates_placeholders(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / ".env").write_text("TASK_TOKEN_SECRET=keep-me\n")
            run_quiet(docker.main, ["init", "--compose-dir", tmp, "--non-interactive", "--json"])
            env = dict(common.read_env_pairs(work / ".env"))
            self.assertEqual(env["TASK_TOKEN_SECRET"], "keep-me")
            self.assertEqual(len(env["SECRETS_ENCRYPTION_KEY"]), 44)

    def test_set_list_and_unset_mask_secrets(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / ".env").write_text("A=1\n")
            run_quiet(docker.main, ["env", "set", "ADMIN_PASSWORD", "hunter 22", "--compose-dir", tmp, "--json"])
            self.assertIn('ADMIN_PASSWORD="hunter 22"', (Path(tmp) / ".env").read_text())

            _, out = run_quiet(docker.main, ["env", "list", "--compose-dir", tmp, "--json"])
            keys = {k["name"]: k for k in json.loads(out)["keys"]}
            self.assertEqual(keys["ADMIN_PASSWORD"]["display"], "**** (9 chars)")
            self.assertEqual(keys["A"]["display"], "1")

            _, out = run_quiet(docker.main, ["env", "unset", "ADMIN_PASSWORD", "--compose-dir", tmp, "--json"])
            self.assertEqual(json.loads(out)["action"], "removed")
            self.assertNotIn("ADMIN_PASSWORD", (Path(tmp) / ".env").read_text())

    def test_placeholder_detection(self):
        self.assertTrue(docker.is_placeholder(""))
        self.assertTrue(docker.is_placeholder("your_task_token_secret_here"))
        self.assertFalse(docker.is_placeholder("abc"))

    def test_compose_ps_parses_lines_and_arrays(self):
        self.assertEqual(
            docker.parse_service({"Service": "backend", "State": "running", "Health": ""}),
            {"name": "backend", "state": "running", "health": None},
        )
        self.assertTrue(docker.services_healthy([{"name": "a", "state": "running", "health": "healthy"}]))
        self.assertFalse(docker.services_healthy([{"name": "a", "state": "running", "health": "starting"}]))
        self.assertFalse(docker.services_healthy([]))


class K8sInit(unittest.TestCase):
    def test_parses_a_versioned_aws_fargate_handoff(self):
        self.assertEqual(k8s.parse_handoff(json.dumps(HANDOFF))["imageTag"], "latest")

    def test_rejects_unknown_or_empty_handoff_fields(self):
        with self.assertRaisesRegex(common.SetupError, "unknown fields"):
            k8s.parse_handoff(json.dumps({**HANDOFF, "extra": 1}))
        with self.assertRaisesRegex(common.SetupError, "must not be empty"):
            k8s.parse_handoff(json.dumps({**HANDOFF, "region": " "}))
        with self.assertRaisesRegex(common.SetupError, "Unsupported"):
            k8s.parse_handoff(json.dumps({**HANDOFF, "computeMode": "standard"}))

    def test_rejects_a_handoff_owned_override(self):
        with self.assertRaisesRegex(common.SetupError, "cannot be overridden"):
            k8s.validate_handoff_override("namespace", "another", "moatless")
        k8s.validate_handoff_override("namespace", "moatless", "moatless")

    def test_fargate_handoff_generates_s3_only_values(self):
        values = k8s.build_values(
            provider="eks",
            namespace="moatless",
            sandbox_namespace="moatless-sandboxes",
            domain="moatless.example.com",
            proxy_domain="preview.example.com",
            tag="latest",
            auth="local",
            handoff=HANDOFF,
        )
        self.assertEqual(values["storage"]["backend"], "s3")
        self.assertIs(values["storage"]["s3"]["createSharedVolume"], False)
        self.assertEqual(values["kubernetes"]["computeMode"], "fargate")
        self.assertIs(values["kubernetes"]["imagePrepull"]["enabled"], False)
        self.assertEqual(values["kubernetes"]["sandboxStorage"]["defaultMode"], "s3")
        self.assertNotIn("image", values)
        self.assertEqual(values["sandboxImage"], {"tag": "latest", "pullPolicy": "Always"})
        self.assertEqual(values["backend"]["image"]["tag"], "latest")
        self.assertEqual(values["t3"]["image"]["tag"], "latest")
        self.assertEqual(values["serviceAccount"]["name"], "moatless-backend")
        self.assertIs(values["networkPolicy"]["sandbox"]["enabled"], False)
        self.assertEqual(values["ingress"]["annotations"]["alb.ingress.kubernetes.io/healthcheck-path"], "/")
        self.assertEqual(values["proxyIngress"]["annotations"]["alb.ingress.kubernetes.io/healthcheck-path"], "/ping")

    def test_github_app_sign_in_renders_the_org_and_app(self):
        values = k8s.build_values(
            provider="generic",
            namespace="moatless",
            sandbox_namespace="moatless-sandboxes",
            domain="moatless.example.com",
            proxy_domain="preview.example.com",
            tag="latest",
            auth="github_app",
            github_org="acme",
            github_app_id=42,
        )
        self.assertEqual(values["auth"]["githubApp"]["requiredOrg"], "acme")
        self.assertEqual(
            values["connections"][0]["apps"][0],
            {
                "key": "default",
                "appId": 42,
                "privateKeySecretRef": {"key": "GITHUB_APP_PRIVATE_KEY"},
                "clientIdSecretRef": {"key": "GITHUB_APP_CLIENT_ID"},
                "clientSecretSecretRef": {"key": "GITHUB_APP_CLIENT_SECRET"},
            },
        )

    def test_github_app_sign_in_refuses_an_empty_org(self):
        with self.assertRaises(common.SetupError):
            k8s.resolve_github_org("  ")
        self.assertEqual(k8s.resolve_github_org(" acme "), "acme")

    def test_auth_aliases(self):
        self.assertEqual(k8s.parse_auth("none"), "local")
        self.assertEqual(k8s.parse_auth("GH-APP"), "github_app")
        with self.assertRaises(common.SetupError):
            k8s.parse_auth("saml")

    def test_init_writes_yaml_from_flags(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "values.local.yaml"
            argv = [
                "init", "--provider", "eks", "--domain", "a.example.com", "--proxy-domain", "p.example.com",
                "--namespace", "moatless", "--sandbox-namespace", "sb", "--tag", "v1", "--auth", "local",
                "--output", str(output), "--json",
            ]  # fmt: skip
            run_quiet(k8s.main, argv)
            text = output.read_text()
            self.assertIn('  className: "alb"', text)
            self.assertEqual(k8s.auth_provider_from_values(text), "local")
            with self.assertRaisesRegex(common.SetupError, "already exists"):
                run_quiet(k8s.main, argv)


class K8sYaml(unittest.TestCase):
    @unittest.skipUnless(importlib.util.find_spec("yaml"), "needs PyYAML")
    def test_emitted_yaml_round_trips(self):
        import yaml

        values = k8s.build_values(
            provider="eks",
            namespace="moatless",
            sandbox_namespace="sb",
            domain="a.example.com",
            proxy_domain="p.example.com",
            tag="1.0",
            auth="github_app",
            github_org="acme",
            github_app_id=7,
            handoff=HANDOFF,
        )
        self.assertEqual(yaml.safe_load(k8s.to_yaml(values)), values)

    def test_auth_provider_is_read_from_hand_edited_yaml(self):
        text = (
            "# values\nproxy:\n  provider: wrong\nauth:\n  frontendUrl: https://x\n"
            "  oidc:\n    provider: nested\n  provider: oidc # set by hand\nother: 1\n"
        )
        self.assertEqual(k8s.auth_provider_from_values(text), "oidc")
        self.assertEqual(k8s.auth_provider_from_values('{"auth": {"provider": "auth0"}}'), "auth0")
        self.assertEqual(k8s.auth_provider_from_values("auth: {}\n"), "")


class K8sSecrets(unittest.TestCase):
    def test_parses_a_basic_env_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / ".env"
            path.write_text('# c\nANTHROPIC_API_KEY=sk-ant-abc\nexport DATABASE_URL="postgres://a:b@h/c"\nEMPTY=\n1BAD=x\n')
            self.assertEqual(
                k8s.read_env_file(path),
                {"ANTHROPIC_API_KEY": "sk-ant-abc", "DATABASE_URL": "postgres://a:b@h/c", "EMPTY": ""},
            )

    def test_generates_only_the_task_token_secret(self):
        secret = k8s.generated_value("TASK_TOKEN_SECRET")
        self.assertEqual(len(secret), 64)
        int(secret, 16)
        self.assertIsNone(k8s.generated_value("SECRETS_ENCRYPTION_KEY"))

    def test_renders_a_secret_manifest(self):
        manifest = k8s.render_secret_manifest("moatless", "moatless-secrets", {"K": "v"})
        self.assertIn("namespace: moatless", manifest)
        self.assertIn("K: dg==", manifest)

    def test_keys_follow_the_auth_provider(self):
        github = {s["key"] for s in k8s.keys_for_auth("github_app")}
        self.assertTrue({"GITHUB_APP_CLIENT_ID", "GITHUB_APP_CLIENT_SECRET"} <= github)
        self.assertNotIn("AUTH0_DOMAIN", github)
        oidc = {s["key"] for s in k8s.keys_for_auth("oidc")}
        self.assertTrue({"OIDC_CLIENT_ID", "OIDC_CLIENT_SECRET"} <= oidc)
        self.assertNotIn("AUTH0_CLIENT_ID", oidc)

    def test_bootstrap_keeps_cluster_keys_and_applies_env_file_keys(self):
        kube_calls = []

        def fake_run(cmd, stdin=None):
            kube_calls.append((cmd, stdin))
            if "get" in cmd:
                data = {"data": {"DATABASE_URL": "cG9zdGdyZXM6Ly94"}}
                return common.CmdOutput(0, json.dumps(data), "")
            return common.CmdOutput(0, "", "")

        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / ".env.local"
            env_file.write_text("SECRETS_ENCRYPTION_KEY=abc\nDATABASE_URL=ignored\n")
            argv = [
                "secrets", "bootstrap", "--context", "ctx", "--values", str(Path(tmp) / "missing.yaml"),
                "--env-file", str(env_file), "--json",
            ]  # fmt: skip
            with mock.patch.object(k8s, "run", fake_run), mock.patch.object(k8s, "is_tty", return_value=False):
                with contextlib.redirect_stderr(io.StringIO()):
                    _, out = run_quiet(k8s.main, argv)

        report = json.loads(out)
        self.assertEqual(report["sources"]["DATABASE_URL"], "cluster")
        self.assertEqual(report["sources"]["SECRETS_ENCRYPTION_KEY"], "env-file")
        self.assertEqual(report["sources"]["TASK_TOKEN_SECRET"], "generated")
        apply_cmd, manifest = kube_calls[-1]
        self.assertEqual(apply_cmd[:3], ["kubectl", "--context", "ctx"])
        self.assertIn("DATABASE_URL: cG9zdGdyZXM6Ly94", manifest)


    def test_a_failed_secret_read_stops_before_any_apply(self):
        calls = []

        def fake_run(cmd, stdin=None):
            calls.append(cmd)
            if "get" in cmd:
                return common.CmdOutput(1, "", "Unable to connect to the server: i/o timeout")
            return common.CmdOutput(0, "", "")

        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / ".env.local"
            env_file.write_text("SECRETS_ENCRYPTION_KEY=abc\nDATABASE_URL=x\n")
            bootstrap = ["secrets", "bootstrap", "--values", str(Path(tmp) / "missing.yaml"), "--env-file", str(env_file)]
            with mock.patch.object(k8s, "run", fake_run), mock.patch.object(k8s, "is_tty", return_value=True), \
                    mock.patch.object(k8s, "prompt_secret", return_value="v"), contextlib.redirect_stderr(io.StringIO()):
                for argv in (bootstrap, ["secrets", "set", "OIDC_CLIENT_ID"]):
                    with self.assertRaisesRegex(common.SetupError, "i/o timeout"):
                        run_quiet(k8s.main, argv)
        self.assertFalse([c for c in calls if "apply" in c])


class K8sStatus(unittest.TestCase):
    def test_healthy_needs_a_deployed_release_and_ready_workloads(self):
        ok = [{"healthy": True}]
        self.assertTrue(k8s.installation_is_healthy("deployed", ok, []))
        self.assertFalse(k8s.installation_is_healthy("failed", ok, []))
        self.assertFalse(k8s.installation_is_healthy("deployed", [], []))
        self.assertFalse(k8s.installation_is_healthy("deployed", [{"healthy": False}], []))
        self.assertFalse(k8s.installation_is_healthy("deployed", ok, ["p (Pending)"]))

    def test_context_pins_kubectl_and_helm(self):
        kube = k8s.Kube("ctx")
        self.assertEqual(kube.kubectl_args(["get", "pods"]), ["kubectl", "--context", "ctx", "get", "pods"])
        self.assertEqual(kube.helm_args(["status", "x"]), ["helm", "--kube-context", "ctx", "status", "x"])
        self.assertEqual(k8s.Kube(None).kubectl_args(["get"]), ["kubectl", "get"])

    def test_provider_detection(self):
        self.assertEqual(k8s.detect_provider([{"spec": {"providerID": "aws:///eu/i-1"}}]), "eks")
        self.assertEqual(
            k8s.detect_provider([{"metadata": {"labels": {"kubernetes.azure.com/cluster": "x"}}}]), "aks"
        )
        self.assertIsNone(k8s.detect_provider([{"spec": {}}]))


if __name__ == "__main__":
    unittest.main()

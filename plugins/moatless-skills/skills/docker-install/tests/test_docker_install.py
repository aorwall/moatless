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
import setup_common as common  # noqa: E402  (the instance the script imports)

REPO_COMPOSE = Path(__file__).resolve().parents[5] / "docker-compose"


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


if __name__ == "__main__":
    unittest.main()

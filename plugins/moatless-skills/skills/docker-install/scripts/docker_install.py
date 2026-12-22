#!/usr/bin/env python3
"""Install and operate Moatless on Docker Compose.

Shells out to `docker compose` (or `docker-compose` v1). The work dir holding
`docker-compose.yml` and `.env` is `--compose-dir`, else a checkout's
`docker-compose/` found walking up from cwd, else `~/.moatless/compose/`,
seeded from this skill's `assets/compose/`.
"""

from __future__ import annotations

import argparse
import json
import platform
import shutil
import socket
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True
from setup_common import (  # noqa: E402
    SetupError,
    base64_32,
    confirm,
    emit,
    have_binary,
    hex_32,
    is_tty,
    main_guard,
    print_table,
    prompt_secret,
    read_env_pairs,
    run,
    run_streaming,
)

COMPOSE_FILE = "docker-compose.yml"
ENV_EXAMPLE_FILE = ".env.example"
ENV_FILE = ".env"
REPO_COMPOSE_SUBDIR = "docker-compose"
PROJECT_NAME = "moatless"
ASSETS_DIR = Path(__file__).resolve().parent.parent / "assets" / "compose"
# Work-dir name -> file name under `ASSETS_DIR`.
INSTALL_ASSETS = {COMPOSE_FILE: "docker-compose.yml", ENV_EXAMPLE_FILE: "compose.env.example"}
REQUIRED_PORTS = [(8080, "backend (Axum)"), (5432, "postgres"), (9999, "dozzle")]
# Keys `init` generates, with their format; other `.env.example` keys carry over.
GENERATED_KEYS = {
    "TASK_TOKEN_SECRET": hex_32,
    "SECRETS_ENCRYPTION_KEY": base64_32,
    "SESSION_JWT_SECRET": hex_32,
    "POSTGRES_PASSWORD": hex_32,
    "ADMIN_PASSWORD": hex_32,
}
REQUIRED_KEYS = ["CLAUDE_CODE_OAUTH_TOKEN", *GENERATED_KEYS]
# `AUTH_PROVIDER` values the backend reads as local email/password sign-in.
LOCAL_AUTH_PROVIDERS = {"", "local", "none", "disabled"}
# Shipped example values without the `your_` prefix.
PLACEHOLDERS = {"moatless_secure_password_change_me", "replace-with-at-least-12-characters"}
PLACEHOLDER_PREFIXES = ("your_", "your-", "https://your-")
# Read from the container's environment, so the password is never an argument.
SYNC_PASSWORD_SQL = "\\getenv password POSTGRES_PASSWORD\nALTER ROLE CURRENT_USER PASSWORD :'password';\n"
SECRET_KEYS = {
    "CLAUDE_CODE_OAUTH_TOKEN",
    "TASK_TOKEN_SECRET",
    "SECRETS_ENCRYPTION_KEY",
    "SESSION_JWT_SECRET",
    "POSTGRES_PASSWORD",
    "TYPESAFE_API_KEY",
    "ADMIN_PASSWORD",
    "OIDC_CLIENT_SECRET",
}
SELF = "docker_install.py"
PUBLISHED_ADMIN_PASSWORD_WARNING = (
    "ADMIN_PASSWORD is a published example value and was kept. If the stack has started with it, "
    "change the admin's password in Moatless, because editing .env does not change an existing account. "
    f"Then store the new one with `{SELF} env set ADMIN_PASSWORD`."
)


# --- work dir -----------------------------------------------------------------


def cache_compose_dir() -> Path:
    return Path.home() / ".moatless" / "compose"


def find_repo_compose_dir() -> Path | None:
    cur = Path.cwd()
    for candidate in (cur, *cur.parents):
        if (candidate / REPO_COMPOSE_SUBDIR / COMPOSE_FILE).is_file():
            return candidate / REPO_COMPOSE_SUBDIR
    return None


def resolve_compose_dir(flag: str | None) -> tuple[Path, str]:
    """Return the work dir and how it was found: `flag`, `repo` or `cache`."""
    if flag:
        return Path(flag), "flag"
    repo = find_repo_compose_dir()
    if repo is not None:
        return repo, "repo"
    return cache_compose_dir(), "cache"


def seed_assets(work_dir: Path, custom_from: Path | None, overwrite: bool) -> list[str]:
    """Copy the install assets into `work_dir`; existing files survive unless `overwrite`."""
    if custom_from is not None and not custom_from.is_dir():
        raise SetupError(f"--assets-from path is not a directory: {custom_from}")
    work_dir.mkdir(parents=True, exist_ok=True)
    copied = []
    for name, asset in INSTALL_ASSETS.items():
        dst = work_dir / name
        if dst.exists() and not overwrite:
            continue
        src = custom_from / name if custom_from is not None else ASSETS_DIR / asset
        if not src.exists():
            raise SetupError(f"Required asset missing: {src}")
        # A checkout's `docker-compose/` links to `ASSETS_DIR`; copying a file
        # onto itself truncates it, so skip when both resolve to one inode.
        if dst.exists() and src.resolve() == dst.resolve():
            continue
        if dst.is_symlink():
            dst.unlink()
        shutil.copyfile(src, dst)
        copied.append(name)
    return copied


# --- compose ------------------------------------------------------------------


def detect_compose_cmd() -> list[str]:
    if have_binary("docker") and run(["docker", "compose", "version"]).ok:
        return ["docker", "compose"]
    if have_binary("docker-compose"):
        return ["docker-compose"]
    raise SetupError(
        "Neither `docker compose` (v2 plugin) nor `docker-compose` (v1) found on PATH. "
        "Install Docker Engine 24+ with the compose plugin: https://docs.docker.com/compose/install/"
    )


def compose_args(compose: list[str], work_dir: Path, extra: list[str]) -> list[str]:
    args = [*compose, "-f", str(work_dir / COMPOSE_FILE)]
    if (work_dir / ENV_FILE).is_file():
        args += ["--env-file", str(work_dir / ENV_FILE)]
    return [*args, "-p", PROJECT_NAME, *extra]


def compose_label(compose: list[str]) -> str:
    return " ".join(compose)


def port_in_use(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        try:
            sock.bind(("127.0.0.1", port))
        except OSError:
            return True
    return False


# --- .env ---------------------------------------------------------------------


def is_placeholder(value: str) -> bool:
    """An empty value or a shipped `.env.example` value the user has not replaced."""
    return not value or value in PLACEHOLDERS or value.startswith(PLACEHOLDER_PREFIXES)


def set_pair(pairs: list[tuple[str, str]], key: str, value: str) -> None:
    for i, (k, _) in enumerate(pairs):
        if k == key:
            pairs[i] = (key, value)
            return
    pairs.append((key, value))


def write_env_file(path: Path, pairs: list[tuple[str, str]]) -> None:
    """Rewrite `.env` without the user's comments: edits go through `env set`."""
    lines = [f"# Generated by `{SELF} init`. Edit via `{SELF} env set <KEY>`."]
    for key, value in pairs:
        if any(c.isspace() or c == "#" for c in value):
            lines.append(f'{key}="{value}"')
        else:
            lines.append(f"{key}={value}")
    path.write_text("\n".join(lines) + "\n")
    path.chmod(0o600)


def mask_secret(value: str) -> str:
    return f"**** ({len(value)} chars)"


# --- subcommands --------------------------------------------------------------


def cmd_preflight(args) -> int:
    checks = []

    def check(name, ok, detail, hint=None):
        checks.append({"name": name, "ok": ok, "detail": detail, "hint": hint})

    if not have_binary("docker"):
        raise SetupError(
            "`docker` not found on PATH. Install Docker Engine 24+: https://docs.docker.com/engine/install/"
        )
    check("docker installed", True, "ok")
    try:
        compose_command = compose_label(detect_compose_cmd())
    except SetupError:
        compose_command = None
    check(
        "docker compose available",
        compose_command is not None,
        compose_command or "not found",
        None if compose_command else "Install the Docker Compose v2 plugin: https://docs.docker.com/compose/install/",
    )

    compose_dir, source = resolve_compose_dir(args.compose_dir)
    compose_present = (compose_dir / COMPOSE_FILE).is_file()
    env_present = (compose_dir / ENV_FILE).is_file()
    check("compose work dir", True, f"{compose_dir} ({source})")
    check(
        f"{COMPOSE_FILE} present",
        compose_present,
        "found" if compose_present else "missing",
        None if compose_present else f"Run `{SELF} init` to seed {compose_dir}.",
    )
    check(
        f"{ENV_FILE} present",
        env_present,
        "found" if env_present else "missing",
        None if env_present else f"Run `{SELF} init` to create {ENV_FILE}.",
    )
    for port, service in REQUIRED_PORTS:
        busy = port_in_use(port)
        check(
            f"port :{port} free",
            not busy,
            f"in use (needed by {service})" if busy else f"free (for {service})",
            f"Stop the process on :{port}, or override via {ENV_FILE} before install." if busy else None,
        )

    arch = platform.machine()
    if sys.platform == "darwin" and arch == "arm64":
        check(
            "arch",
            True,
            f"{arch} (Apple Silicon)",
            "If sandbox image startup fails, build native arm64 images: "
            "`docker/build-sandbox.sh --local --only base`",
        )
    else:
        check("arch", True, arch)

    report = {
        "compose_command": compose_command,
        "compose_dir": str(compose_dir),
        "compose_dir_source": source,
        "compose_file_present": compose_present,
        "env_file_present": env_present,
        "arch": arch,
        "checks": checks,
    }

    def human():
        print("Docker preflight\n================")
        print(f"Compose cmd:      {compose_command or '<none>'}")
        print(f"Compose work dir: {compose_dir} ({source})")
        print(f"Arch:             {arch}\n")
        print_table(
            ["STATUS", "CHECK", "DETAIL"],
            [["ok" if c["ok"] else "fail", c["name"], c["detail"]] for c in checks],
        )
        hints = [c for c in checks if c["hint"]]
        if hints:
            print("\nHints:")
            for c in hints:
                print(f"  - {c['name']}: {c['hint']}")

    emit(args.json, report, human)
    return 0


def cmd_init(args) -> int:
    compose_dir, source = resolve_compose_dir(args.compose_dir)
    compose_dir.mkdir(parents=True, exist_ok=True)
    assets_from = Path(args.assets_from) if args.assets_from else None

    needs_seed = False
    for name in INSTALL_ASSETS:
        path = compose_dir / name
        if not path.exists():
            needs_seed = True
        elif not path.is_file():
            # `docker compose` can create a missing bind source as a directory.
            # Remove only that entry: forcing `overwrite` would clobber the
            # user's hand-edited copies of the other assets.
            shutil.rmtree(path)
            needs_seed = True
    copied: list[str] = []
    if needs_seed or args.overwrite:
        copied = seed_assets(compose_dir, assets_from, args.overwrite)

    env_path = compose_dir / ENV_FILE
    env_created = not env_path.is_file()
    current = read_env_pairs(env_path)
    known = {k for k, _ in current}
    for key, value in read_env_pairs(compose_dir / ENV_EXAMPLE_FILE):
        if key not in known:
            current.append((key, value))
            known.add(key)

    prompted, generated, missing, warnings = [], [], [], []
    values = dict(current)
    for key in REQUIRED_KEYS:
        if not is_placeholder(values.get(key, "")):
            continue
        if key == "ADMIN_PASSWORD" and values.get("AUTH_PROVIDER", "").lower() not in LOCAL_AUTH_PROVIDERS:
            continue
        # The backend never changes an existing admin's password, so a new value
        # here would hide that the published one still signs in.
        if key == "ADMIN_PASSWORD" and values.get(key):
            warnings.append(PUBLISHED_ADMIN_PASSWORD_WARNING)
            continue
        if key in GENERATED_KEYS:
            set_pair(current, key, GENERATED_KEYS[key]())
            generated.append(key)
        elif args.non_interactive or not is_tty():
            missing.append(key)
        else:
            print(f"{key} is required. Generate one with `claude setup-token` if you don't have it.")
            set_pair(current, key, prompt_secret(key))
            prompted.append(key)
    write_env_file(env_path, current)

    report = {
        "compose_dir": str(compose_dir),
        "compose_dir_source": source,
        "copied_assets": copied,
        "env_file": str(env_path),
        "env_created": env_created,
        "keys_prompted": prompted,
        "keys_generated": generated,
        "keys_missing": missing,
        "warnings": warnings,
    }

    def human():
        print("Docker init\n===========")
        print(f"Work dir:       {compose_dir} ({source})")
        if copied:
            print(f"Copied assets:  {', '.join(copied)}")
        print(f"Env file:       {env_path} ({'created' if env_created else 'updated'})")
        if generated:
            print(f"Generated:      {', '.join(generated)}")
        if "ADMIN_PASSWORD" in generated:
            print(f"Admin sign-in:  {values.get('ADMIN_EMAIL')}, with ADMIN_PASSWORD from the env file")
        if prompted:
            print(f"Set via prompt: {', '.join(prompted)}")
        if missing:
            print(f"Missing keys:   {', '.join(missing)}")
            for key in missing:
                print(f"  -> {SELF} env set {key}")
        for warning in warnings:
            print(f"Warning:        {warning}")
        print(f"\nNext: `{SELF} install` to bring the stack up.")

    emit(args.json, report, human)
    return 0


def gather_services(compose_dir: Path) -> list[dict]:
    if not (compose_dir / ENV_FILE).is_file():
        return []
    out = run(compose_args(detect_compose_cmd(), compose_dir, ["ps", "--format", "json"]))
    if not out.ok:
        return []
    services = []
    # One JSON object per line; some compose versions print one array instead.
    for line in out.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            parsed = json.loads(line)
        except ValueError:
            continue
        for item in parsed if isinstance(parsed, list) else [parsed]:
            service = parse_service(item)
            if service:
                services.append(service)
    return services


def parse_service(item: dict) -> dict | None:
    name = item.get("Service") or item.get("Name")
    if not isinstance(name, str):
        return None
    return {"name": name, "state": item.get("State") or "unknown", "health": item.get("Health") or None}


def services_healthy(services: list[dict]) -> bool:
    return bool(services) and all(
        s["state"] == "running" and s["health"] in (None, "", "healthy", "none") for s in services
    )


def http_probe(name: str, url: str) -> dict:
    try:
        with urllib.request.urlopen(url, timeout=3) as resp:  # noqa: S310 - fixed localhost URL
            return {"name": name, "url": url, "ok": 200 <= resp.status < 300, "detail": f"HTTP {resp.status}"}
    except urllib.error.HTTPError as error:
        return {"name": name, "url": url, "ok": False, "detail": f"HTTP {error.code}"}
    except (urllib.error.URLError, OSError) as error:
        return {"name": name, "url": url, "ok": False, "detail": f"request failed: {error}"}


def exec_probe(name: str, args: list[str]) -> dict:
    url = "docker " + " ".join(args)
    try:
        out = run(["docker", *args])
    except SetupError as error:
        return {"name": name, "url": url, "ok": False, "detail": str(error)}
    if out.ok:
        return {"name": name, "url": url, "ok": True, "detail": out.stdout.strip()}
    return {"name": name, "url": url, "ok": False, "detail": out.stderr.strip() or f"exit {out.status}"}


def cmd_status(args) -> int:
    compose_dir, source = resolve_compose_dir(args.compose_dir)
    try:
        services = gather_services(compose_dir)
    except SetupError:
        services = []
    endpoints = [
        http_probe("backend", "http://localhost:8080/health"),
        exec_probe("postgres", ["exec", "moatless-postgres", "pg_isready", "-U", "moatless"]),
    ]
    all_healthy = services_healthy(services) and all(e["ok"] for e in endpoints)
    report = {
        "compose_dir": str(compose_dir),
        "compose_dir_source": source,
        "all_healthy": all_healthy,
        "services": services,
        "endpoints": endpoints,
    }

    def human():
        print("Docker status\n=============")
        print(f"Work dir:    {compose_dir} ({source})")
        print(f"All healthy: {'yes' if all_healthy else 'no'}\n")
        if services:
            print("Services:")
            print_table(["NAME", "STATE", "HEALTH"], [[s["name"], s["state"], s["health"] or ""] for s in services])
            print()
        print("Endpoints:")
        print_table(
            ["STATUS", "NAME", "DETAIL"],
            [["ok" if e["ok"] else "fail", e["name"], e["detail"]] for e in endpoints],
        )

    emit(args.json, report, human)
    return 0


def sync_postgres_password(compose: list[str], compose_dir: Path) -> None:
    """Set the running database role's password to the one Compose gave the container.

    Postgres reads `POSTGRES_PASSWORD` only when it creates its volume, so
    without this a changed value locks the backend out of an existing one.
    """

    def in_postgres(command: str, stdin: str | None = None):
        return run(compose_args(compose, compose_dir, ["exec", "-T", "postgres", "sh", "-c", command]), stdin)

    # Over TCP: the server that initializes a new volume listens on the socket only.
    ready = 'pg_isready -h 127.0.0.1 -U "$POSTGRES_USER"'
    deadline = time.monotonic() + 60
    while not (out := in_postgres(ready)).ok:
        if time.monotonic() >= deadline:
            raise SetupError(f"Postgres did not become ready: {(out.stderr or out.stdout).strip()}")
        time.sleep(1)
    out = in_postgres('psql -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB"', SYNC_PASSWORD_SQL)
    if not out.ok:
        raise SetupError(f"Could not set the Postgres password: {out.stderr.strip()}")


def cmd_install(args) -> int:
    compose_dir, source = resolve_compose_dir(args.compose_dir)
    compose = detect_compose_cmd()
    if not (compose_dir / ENV_FILE).is_file():
        raise SetupError(f"{compose_dir / ENV_FILE} missing — run `{SELF} init` first")

    report = {
        "compose_dir": str(compose_dir),
        "compose_dir_source": source,
        "compose_command": compose_label(compose),
        "pulled": args.pull,
        "up_exit_code": 0,
        "waited": False,
        "all_healthy": None,
        "stderr": None,
    }
    if args.pull:
        run_streaming(compose_args(compose, compose_dir, ["pull"]), compose_label(compose))
    try:
        run_streaming(compose_args(compose, compose_dir, ["up", "-d", "postgres"]), compose_label(compose))
        sync_postgres_password(compose, compose_dir)
        run_streaming(compose_args(compose, compose_dir, ["up", "-d"]), compose_label(compose))
    except SetupError as error:
        report["up_exit_code"] = 1
        report["stderr"] = str(error)
        emit(args.json, report, lambda: print_install(report))
        raise

    if args.wait:
        report["waited"] = True
        deadline = time.monotonic() + 120
        healthy = False
        while True:
            healthy = services_healthy(gather_services(compose_dir))
            if healthy or time.monotonic() >= deadline:
                break
            time.sleep(3)
        report["all_healthy"] = healthy
    else:
        report["all_healthy"] = services_healthy(gather_services(compose_dir))
    emit(args.json, report, lambda: print_install(report))
    return 0


def print_install(r: dict) -> None:
    print("Docker install\n==============")
    print(f"Work dir:        {r['compose_dir']} ({r['compose_dir_source']})")
    print(f"Compose command: {r['compose_command']}")
    print(f"Pulled:          {r['pulled']}")
    print(f"up exit:         {r['up_exit_code']}")
    if r["all_healthy"] is not None:
        if r["waited"]:
            print(f"Healthy wait:    {'all healthy' if r['all_healthy'] else 'timed out'}")
        else:
            print(f"Quick health:    {'all healthy' if r['all_healthy'] else 'some still starting'}")
    if r["stderr"]:
        print(f"Error:           {r['stderr']}")
    print(f"\nNext: `{SELF} status` to verify, or `{SELF} logs -f --service backend`.")


def cmd_logs(args) -> int:
    compose_dir, _ = resolve_compose_dir(args.compose_dir)
    compose = detect_compose_cmd()
    extra = ["logs"]
    if args.follow:
        extra.append("-f")
    if args.since:
        extra += ["--since", args.since]
    if args.service:
        extra.append(args.service)
    run_streaming(compose_args(compose, compose_dir, extra), compose_label(compose))
    return 0


def cmd_uninstall(args) -> int:
    compose_dir, source = resolve_compose_dir(args.compose_dir)
    compose = detect_compose_cmd()
    if args.purge and is_tty() and not confirm("--purge drops the postgres volume. Continue?"):
        raise SetupError("Aborted by user.")
    down = ["down", "-v"] if args.purge else ["down"]
    run_streaming(compose_args(compose, compose_dir, down), compose_label(compose))
    cache_purged = False
    if args.purge_cache and cache_compose_dir().exists():
        shutil.rmtree(cache_compose_dir())
        cache_purged = True
    report = {
        "compose_dir": str(compose_dir),
        "compose_dir_source": source,
        "volumes_purged": args.purge,
        "cache_purged": cache_purged,
    }

    def human():
        print("Docker uninstall\n================")
        print(f"Work dir:       {compose_dir} ({source})")
        print(f"Volumes purged: {args.purge}")
        print(f"Cache purged:   {cache_purged}")

    emit(args.json, report, human)
    return 0


def cmd_env_set(args) -> int:
    compose_dir, _ = resolve_compose_dir(args.compose_dir)
    env_path = compose_dir / ENV_FILE
    example = compose_dir / ENV_EXAMPLE_FILE
    created = False
    if not env_path.is_file():
        if not example.is_file():
            raise SetupError(f"{env_path} not found. Run `{SELF} init` first to seed it.")
        shutil.copyfile(example, env_path)
        created = True

    value = args.value
    if value is None:
        if not is_tty():
            raise SetupError(f"No value for {args.key} and stdin is not a terminal")
        value = prompt_secret(args.key)

    pairs = read_env_pairs(env_path)
    previous = dict(pairs).get(args.key)
    was_placeholder = previous is not None and is_placeholder(previous)
    if previous is None:
        action = "created"
    elif previous == value:
        action = "unchanged"
    else:
        action = "updated"
    if action != "unchanged":
        set_pair(pairs, args.key, value)
        write_env_file(env_path, pairs)

    report = {
        "compose_dir": str(compose_dir),
        "env_file": str(env_path),
        "key": args.key,
        "action": "created" if created else action,
        "was_placeholder": was_placeholder,
        "is_secret": args.key in SECRET_KEYS,
    }

    def human():
        print("Docker env set\n==============")
        print(f"Env file: {env_path}")
        print(f"Key:      {args.key}")
        print(f"Action:   {report['action']}")
        if was_placeholder:
            print("Note:     replaced the placeholder value")

    emit(args.json, report, human)
    return 0


def cmd_env_unset(args) -> int:
    compose_dir, _ = resolve_compose_dir(args.compose_dir)
    env_path = compose_dir / ENV_FILE
    if not env_path.is_file():
        raise SetupError(f"{env_path} not found. Nothing to unset.")
    pairs = read_env_pairs(env_path)
    kept = [(k, v) for k, v in pairs if k != args.key]
    action = "not_present"
    if len(kept) < len(pairs):
        write_env_file(env_path, kept)
        action = "removed"
    report = {"compose_dir": str(compose_dir), "env_file": str(env_path), "key": args.key, "action": action}

    def human():
        print("Docker env unset\n================")
        print(f"Env file: {env_path}")
        print(f"Key:      {args.key}")
        print(f"Action:   {action}")

    emit(args.json, report, human)
    return 0


def env_key_status(key: str, value: str) -> dict:
    secret = key in SECRET_KEYS
    status = "empty" if not value else "placeholder" if is_placeholder(value) else "set"
    display = mask_secret(value) if status == "set" and secret else value
    return {"name": key, "status": status, "is_secret": secret, "display": display}


def cmd_env_list(args) -> int:
    compose_dir, source = resolve_compose_dir(args.compose_dir)
    env_path = compose_dir / ENV_FILE
    present = env_path.is_file()
    keys = [env_key_status(k, v) for k, v in read_env_pairs(env_path)]
    report = {"compose_dir": str(compose_dir), "env_file": str(env_path), "env_present": present, "keys": keys}

    def human():
        print("Docker env list\n===============")
        print(f"Work dir: {compose_dir} ({source})")
        print(f"Env file: {env_path}")
        if not present:
            print(f"\n`.env` not found — run `{SELF} init` to seed it.")
            return
        print()
        print_table(["KEY", "STATUS", "VALUE"], [[k["name"], k["status"], k["display"]] for k in keys])

    emit(args.json, report, human)
    return 0


def parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--compose-dir", help="Explicit compose work dir")
    common.add_argument("--json", action="store_true", help="Print a JSON report")

    root = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = root.add_subparsers(dest="command", required=True)

    sub.add_parser("preflight", parents=[common], help="Report host readiness").set_defaults(func=cmd_preflight)

    p = sub.add_parser("init", parents=[common], help="Seed the work dir and bootstrap .env")
    p.add_argument("--assets-from", help="Seed from this directory instead of the skill's assets")
    p.add_argument("--overwrite", action="store_true", help="Overwrite existing assets")
    p.add_argument("--non-interactive", action="store_true", help="Report missing keys instead of prompting")
    p.set_defaults(func=cmd_init)

    p = sub.add_parser("install", parents=[common], help="docker compose up -d")
    p.add_argument("--pull", action="store_true", help="Pull images first")
    p.add_argument("--wait", action="store_true", help="Wait up to 120s for every service to be healthy")
    p.set_defaults(func=cmd_install)

    sub.add_parser("status", parents=[common], help="Report stack health").set_defaults(func=cmd_status)

    p = sub.add_parser("logs", parents=[common], help="Stream logs")
    p.add_argument("--service", help="One service: backend, postgres or dozzle")
    p.add_argument("-f", "--follow", action="store_true")
    p.add_argument("--since", help="Line count (`100`) or window (`10m`)")
    p.set_defaults(func=cmd_logs)

    p = sub.add_parser("uninstall", parents=[common], help="docker compose down")
    p.add_argument("--purge", action="store_true", help="Also drop volumes (wipes postgres data)")
    p.add_argument("--purge-cache", action="store_true", help="Also remove ~/.moatless/compose/")
    p.set_defaults(func=cmd_uninstall)

    env = sub.add_parser("env", help="Inspect or update keys in <compose-dir>/.env")
    env_sub = env.add_subparsers(dest="env_command", required=True)
    p = env_sub.add_parser("set", parents=[common], help="Write a key; prompts without echo when VALUE is omitted")
    p.add_argument("key")
    p.add_argument("value", nargs="?")
    p.set_defaults(func=cmd_env_set)
    p = env_sub.add_parser("unset", parents=[common], help="Remove a key; the next init regenerates generated keys")
    p.add_argument("key")
    p.set_defaults(func=cmd_env_unset)
    env_sub.add_parser("list", parents=[common], help="Show keys with secrets masked").set_defaults(func=cmd_env_list)
    return root


def main(argv: list[str] | None = None) -> int:
    args = parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    main_guard(main)

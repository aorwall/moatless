"""Helpers shared by `docker_install.py` and `k8s_install.py`.

`docker-install` and `k8s-install` each carry an identical copy so each skill
runs on its own; `test_setup_common_copies_match` fails when they diverge.

Standard library only, Python 3.9+: both scripts must run on a stock macOS
`python3` before anything Moatless is installed.
"""

from __future__ import annotations

import base64
import getpass
import json
import secrets
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Sequence


class SetupError(Exception):
    """A failure reported as `Error: <message>` with exit status 1."""


@dataclass
class CmdOutput:
    status: int
    stdout: str
    stderr: str

    @property
    def ok(self) -> bool:
        return self.status == 0


def run(cmd: Sequence[str], stdin: str | None = None) -> CmdOutput:
    try:
        proc = subprocess.run(
            list(cmd),
            input=stdin,
            stdin=None if stdin is not None else subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
    except OSError as error:
        raise SetupError(f"Failed to spawn {cmd[0]}: {error}") from error
    return CmdOutput(proc.returncode, proc.stdout, proc.stderr)


def run_streaming(cmd: Sequence[str], label: str) -> None:
    """Run with inherited stdout and stderr, for output the user watches."""
    try:
        status = subprocess.run(list(cmd), stdin=subprocess.DEVNULL, check=False).returncode
    except OSError as error:
        raise SetupError(f"Failed to spawn {label}: {error}") from error
    if status != 0:
        raise SetupError(f"{label} exited with status {status}")


def have_binary(name: str) -> bool:
    return shutil.which(name) is not None


def emit(json_out: bool, report: Any, human) -> None:
    if json_out:
        print(json.dumps(report, indent=2))
    else:
        human()


def print_table(headers: Sequence[str], rows: Sequence[Sequence[str]]) -> None:
    if not rows:
        print("No results.")
        return
    widths = [len(h) for h in headers]
    for row in rows:
        for i, cell in enumerate(row[: len(widths)]):
            widths[i] = max(widths[i], len(cell))
    print("  ".join(h.ljust(w) for h, w in zip(headers, widths)).rstrip())
    for row in rows:
        print("  ".join(c.ljust(w) for c, w in zip(row, widths)).rstrip())


def is_tty() -> bool:
    return sys.stdin.isatty()


def prompt(label: str, default: str | None = None, allow_empty: bool = False) -> str:
    suffix = f" [{default}]" if default else ""
    while True:
        try:
            value = input(f"{label}{suffix}: ").strip()
        except EOFError as error:
            raise SetupError(f"Prompt for {label} got no input") from error
        if not value and default is not None:
            return default
        if value or allow_empty:
            return value


def prompt_secret(label: str, allow_empty: bool = False) -> str:
    while True:
        try:
            value = getpass.getpass(f"{label}: ")
        except EOFError as error:
            raise SetupError(f"Prompt for {label} got no input") from error
        if value or allow_empty:
            return value


def confirm(label: str, default: bool = False) -> bool:
    hint = "Y/n" if default else "y/N"
    try:
        answer = input(f"{label} [{hint}] ").strip().lower()
    except EOFError:
        return default
    if not answer:
        return default
    return answer in ("y", "yes")


def select(label: str, choices: Sequence[str], default: str) -> str:
    while True:
        value = prompt(f"{label} ({'/'.join(choices)})", default)
        if value in choices:
            return value
        print(f"Choose one of: {', '.join(choices)}")


def hex_32() -> str:
    """32 random bytes, hex-encoded: the `TASK_TOKEN_SECRET` format."""
    return secrets.token_hex(32)


def base64_32() -> str:
    """32 random bytes, base64-encoded: the `SECRETS_ENCRYPTION_KEY` format."""
    return base64.b64encode(secrets.token_bytes(32)).decode()


def strip_quotes(value: str) -> str:
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
        return value[1:-1]
    return value


def read_env_pairs(path: Path) -> list[tuple[str, str]]:
    """Parse `KEY=VALUE` lines in order; comments and blank lines are dropped."""
    if not path.is_file():
        return []
    pairs: list[tuple[str, str]] = []
    for line in path.read_text().splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if stripped.startswith("export "):
            stripped = stripped[len("export ") :]
        key, sep, value = stripped.partition("=")
        if not sep:
            continue
        pairs.append((key.strip(), strip_quotes(value.strip())))
    return pairs


def main_guard(entry) -> None:
    try:
        sys.exit(entry())
    except SetupError as error:
        print(f"Error: {error}", file=sys.stderr)
        sys.exit(1)
    except KeyboardInterrupt:
        sys.exit(130)

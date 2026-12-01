#!/usr/bin/env python3
"""Run the Rust server and Vite together, restarting Rust when its sources change."""

from __future__ import annotations

import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from typing import Callable


ROOT = Path(__file__).resolve().parent.parent
POLL_SECONDS = 0.4
AUTHENTIK_COMPOSE = ROOT / "dev/authentik/compose.yaml"
AUTHENTIK_LOG = ROOT / "local/dev/authentik-up.log"

# The development provider's client, matching dev/authentik/blueprints/memberberry.yaml.
# DEVELOPMENT ONLY: the secret is fixed and public, like everything in that blueprint.
DEV_OIDC_TABLE = """
# Added by `make dev` for the development authentik on localhost:9014 (README.md).
# Remove this table to stop offering it; `make dev` adds it only when no [oidc] table exists.
[oidc]
issuer = "http://localhost:9014/application/o/memberberry/"
client_id = "memberberry-dev"
client_secret = "memberberry-dev-only-client-secret"
redirect_url = "http://localhost:9011/oidc/callback"
name = "authentik (dev)"
"""


def files_under(*roots: Path) -> list[Path]:
    files: list[Path] = []
    for root in roots:
        if root.is_file():
            files.append(root)
        elif root.is_dir():
            files.extend(path for path in root.rglob("*") if path.is_file())
    return files


def snapshot(paths: list[Path]) -> tuple[tuple[str, int, int], ...]:
    result: list[tuple[str, int, int]] = []
    for path in paths:
        try:
            stat = path.stat()
        except FileNotFoundError:
            continue
        result.append((str(path), stat.st_mtime_ns, stat.st_size))
    return tuple(sorted(result))


def rust_sources() -> list[Path]:
    return files_under(
        ROOT / "Cargo.toml",
        ROOT / "Cargo.lock",
        ROOT / "rust-toolchain.toml",
        ROOT / "crates",
    )


def wasm_sources() -> list[Path]:
    return files_under(
        ROOT / "crates/mb-core",
        ROOT / "crates/mb-wasm",
        ROOT / "crates/mb-emoji-wasm",
        ROOT / "vendor/emojibase",
        ROOT / "scripts/generate-emoji-catalog.mjs",
    )


def vite_configuration() -> list[Path]:
    return files_under(
        ROOT / "web/package.json",
        ROOT / "web/package-lock.json",
        ROOT / "web/vite.config.ts",
        ROOT / "web/svelte.config.js",
        ROOT / "web/tsconfig.json",
    )


def start(command: list[str]) -> subprocess.Popen[bytes]:
    return subprocess.Popen(command, cwd=ROOT, start_new_session=True)


def stop(process: subprocess.Popen[bytes] | None) -> None:
    if process is None or process.poll() is not None:
        return
    try:
        os.killpg(process.pid, signal.SIGINT)
    except ProcessLookupError:
        return
    try:
        process.wait(timeout=8)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()


Snapshot = tuple[tuple[str, int, int], ...]


def restart_frontend(
    frontend: subprocess.Popen[bytes],
    install: Callable[[], None],
    launch: Callable[[], subprocess.Popen[bytes]],
    watched: Callable[[], list[Path]],
) -> tuple[subprocess.Popen[bytes], Snapshot]:
    """Stops Vite, reinstalls, starts it again, and returns it with the configuration's state."""
    stop(frontend)
    install()
    # why: taken after the install, which rewrites package-lock.json even when nothing in it
    # changed. Taken before, every restart looked like a new change and Vite restarted forever.
    state = snapshot(watched())
    return launch(), state


def install_frontend() -> None:
    subprocess.run(["npm", "--prefix", "web", "install", "--silent"], cwd=ROOT, check=True)


def launch_frontend() -> subprocess.Popen[bytes]:
    return start(["npm", "--prefix", "web", "run", "dev", "--", "--host", "127.0.0.1"])


def prepare_frontend() -> None:
    subprocess.run(["make", "wasm"], cwd=ROOT, check=True)
    subprocess.run(["npm", "--prefix", "web", "install", "--silent"], cwd=ROOT, check=True)
    # why: 9010 serves dist directly; source HTML points at TypeScript URLs it cannot serve.
    # Vite on 9011 rewrites this compiled shell to use HMR without corrupting the build.
    subprocess.run(["npm", "--prefix", "web", "run", "build"], cwd=ROOT, check=True)


def dev_config_path() -> Path:
    """The server.toml `cargo run -p mb-cli -- serve` reads (mb-cli `config_path`)."""
    data_dir = os.environ.get("MEMBERBERRY_DATA_DIR")
    if data_dir:
        return Path(data_dir) / "server.toml"
    home = Path.home()
    if sys.platform == "darwin":
        return home / "Library/Application Support/memberberry/server.toml"
    xdg = os.environ.get("XDG_DATA_HOME")
    return (Path(xdg) if xdg else home / ".local/share") / "memberberry/server.toml"


def ensure_dev_oidc(config: Path) -> bool:
    """Adds the development provider to `config` unless it already has an `[oidc]` table.

    Returns whether it wrote. An existing table is the developer's and is never touched.
    """
    text = config.read_text() if config.exists() else ""
    if re.search(r"(?m)^\s*\[oidc\]", text):
        return False
    config.parent.mkdir(parents=True, exist_ok=True)
    separator = "" if text == "" or text.endswith("\n") else "\n"
    config.write_text(text + separator + DEV_OIDC_TABLE)
    return True


def start_authentik() -> None:
    """Brings the development authentik up in the background, without waiting for it.

    It stays up when `make dev` exits, so the next start signs in at once.
    """
    if shutil.which("podman") is None:
        print("dev: podman not found; provider sign-in unavailable, passwords still work", flush=True)
        return
    AUTHENTIK_LOG.parent.mkdir(parents=True, exist_ok=True)
    with AUTHENTIK_LOG.open("w") as log:
        # why: its own session, so Ctrl-C on `make dev` does not interrupt a half-pulled image
        # or a container mid-start; `up -d` is idempotent when everything already runs.
        subprocess.Popen(
            ["podman", "compose", "-f", str(AUTHENTIK_COMPOSE), "up", "-d"],
            cwd=ROOT,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
    print(f"dev: authentik starting on http://localhost:9014 (log: {AUTHENTIK_LOG.relative_to(ROOT)})", flush=True)


def backend_command() -> list[str]:
    return [os.environ.get("CARGO", "cargo"), "run", "-p", "mb-cli", "--", "serve"]


def self_test() -> None:
    with subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(30)"], start_new_session=True
    ) as process:
        stop(process)
        if process.poll() is None:
            raise SystemExit("dev-check: the supervisor did not stop its child")
    if ROOT / "Cargo.toml" not in rust_sources():
        raise SystemExit("dev-check: Cargo.toml is not watched")
    if ROOT / "web/package.json" not in vite_configuration():
        raise SystemExit("dev-check: package.json is not watched")
    restart_settles()
    dev_oidc_is_added_once_and_never_overwrites()
    print("dev-check: ok")


def dev_oidc_is_added_once_and_never_overwrites() -> None:
    with tempfile.TemporaryDirectory() as directory:
        config = Path(directory) / "nested/server.toml"
        if not ensure_dev_oidc(config) or "[oidc]" not in config.read_text():
            raise SystemExit("dev-check: a missing server.toml did not gain the dev [oidc] table")
        if ensure_dev_oidc(config) or len(re.findall(r"(?m)^\[oidc\]", config.read_text())) != 1:
            raise SystemExit("dev-check: the dev [oidc] table was added twice")

        existing = Path(directory) / "server.toml"
        mine = '[[vaults]]\nslug = "personal"\npath = "~/n"\n\n[oidc]\nissuer = "https://mine/"\n'
        existing.write_text(mine)
        if ensure_dev_oidc(existing) or existing.read_text() != mine:
            raise SystemExit("dev-check: a developer's own [oidc] table was changed")

        vaults_only = Path(directory) / "vaults.toml"
        vaults_only.write_text('[[vaults]]\nslug = "personal"\npath = "~/n"')
        ensure_dev_oidc(vaults_only)
        if not vaults_only.read_text().startswith('[[vaults]]\nslug = "personal"\npath = "~/n"\n'):
            raise SystemExit("dev-check: the dev [oidc] table was not appended after existing settings")


def restart_settles() -> None:
    """npm install rewrites package-lock.json even when nothing changed. A restart must not
    see its own install as a change, or Vite restarts forever."""
    with tempfile.TemporaryDirectory() as directory:
        lock = Path(directory) / "package-lock.json"
        lock.write_text("{}")

        def install() -> None:
            time.sleep(0.01)
            lock.write_text("{}")

        idle = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"], start_new_session=True)
        process, state = restart_frontend(
            idle,
            install,
            lambda: subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"], start_new_session=True),
            lambda: [lock],
        )
        stop(process)
        if snapshot([lock]) != state:
            raise SystemExit("dev-check: a Vite restart sees its own npm install as a change")


def run() -> int:
    start_authentik()
    if ensure_dev_oidc(dev_config_path()):
        print(f"dev: added the dev authentik [oidc] table to {dev_config_path()}", flush=True)
    prepare_frontend()
    backend = start(backend_command())
    frontend = launch_frontend()
    rust_state = snapshot(rust_sources())
    wasm_state = snapshot(wasm_sources())
    vite_state = snapshot(vite_configuration())
    print("dev: application with HMR at http://127.0.0.1:9011", flush=True)
    print("dev: Rust server at http://127.0.0.1:9010", flush=True)
    # why: authentik redirects to the registered http://localhost:9011/oidc/callback, and the
    # sign-in's state cookie belongs to the host that set it, so 127.0.0.1 cannot finish one.
    print("dev: sign in through authentik at http://localhost:9011 (not 127.0.0.1)", flush=True)

    try:
        while True:
            time.sleep(POLL_SECONDS)
            if frontend.poll() is not None:
                return frontend.returncode or 1

            current_vite = snapshot(vite_configuration())
            if current_vite != vite_state:
                frontend, vite_state = restart_frontend(
                    frontend, install_frontend, launch_frontend, vite_configuration
                )

            current_rust = snapshot(rust_sources())
            if current_rust == rust_state:
                continue
            stop(backend)
            current_wasm = snapshot(wasm_sources())
            if current_wasm != wasm_state:
                subprocess.run(["make", "wasm"], cwd=ROOT, check=False)
                wasm_state = snapshot(wasm_sources())
            backend = start(backend_command())
            rust_state = snapshot(rust_sources())
    except KeyboardInterrupt:
        return 0
    finally:
        stop(frontend)
        stop(backend)


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        raise SystemExit(0)
    if sys.argv[1:]:
        raise SystemExit("usage: scripts/dev.py [--self-test]")
    raise SystemExit(run())

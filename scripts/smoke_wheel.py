#!/usr/bin/env python3
"""Install a built Torrus wheel in a throwaway venv and smoke-test it."""

from __future__ import annotations

import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import venv
from pathlib import Path


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("Usage: smoke_wheel.py WHEEL_DIRECTORY")

    wheel_dir = Path(sys.argv[1])
    wheels = sorted(wheel_dir.glob("torrus-*.whl"))
    if len(wheels) != 1:
        raise SystemExit(
            f"Expected one torrus wheel in {wheel_dir}, found {len(wheels)}: "
            f"{[wheel.name for wheel in wheels]}"
        )
    wheel = wheels[0].resolve()

    with tempfile.TemporaryDirectory(prefix="torrus-wheel-smoke-") as temporary:
        root = Path(temporary)
        environment = root / "venv"
        venv.EnvBuilder(with_pip=True).create(environment)
        scripts = environment / ("Scripts" if os.name == "nt" else "bin")
        python = scripts / ("python.exe" if os.name == "nt" else "python")
        torrus = scripts / ("torrus.exe" if os.name == "nt" else "torrus")

        subprocess.run(
            [
                str(python),
                "-m",
                "pip",
                "install",
                "--disable-pip-version-check",
                "--no-deps",
                str(wheel),
            ],
            check=True,
        )

        version_result = subprocess.run(
            [str(torrus), "--version"], check=True, capture_output=True, text=True
        )
        version = version_result.stdout.strip().split()[-1]
        if not wheel.name.startswith(f"torrus-{version}-"):
            raise SystemExit(
                f"Wheel {wheel.name} does not match reported version {version}"
            )
        subprocess.run(
            [str(torrus), "serve", "--help"],
            check=True,
            stdout=subprocess.DEVNULL,
        )

        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]

        env = os.environ.copy()
        env.update(
            {
                "TORRUS_SESSIONS_FILE": str(root / "sessions.json"),
                "TORRUS_SSH_KNOWN_HOSTS": str(root / "known_hosts"),
                "TORRUS_LOG_FILE": str(root / "torrus.log"),
            }
        )
        with tempfile.TemporaryFile(mode="w+t") as output:
            process = subprocess.Popen(
                [
                    str(torrus),
                    "serve",
                    "--no-browser",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    str(port),
                ],
                stdout=output,
                stderr=subprocess.STDOUT,
                env=env,
            )
            try:
                url = f"http://127.0.0.1:{port}/healthz"
                deadline = time.monotonic() + 15
                while True:
                    if process.poll() is not None:
                        output.seek(0)
                        raise SystemExit(
                            f"torrus exited before becoming healthy:\n{output.read()}"
                        )
                    try:
                        with urllib.request.urlopen(url, timeout=1) as response:
                            if response.status == 200:
                                break
                    except OSError:
                        pass
                    if time.monotonic() > deadline:
                        output.seek(0)
                        raise SystemExit(
                            f"torrus did not become healthy:\n{output.read()}"
                        )
                    time.sleep(0.1)

                with urllib.request.urlopen(
                    f"http://127.0.0.1:{port}/", timeout=5
                ) as response:
                    shell = response.read(4096).lower()
                if b"<html" not in shell:
                    raise SystemExit("Embedded frontend shell was not served")
            finally:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()

    print(f"Wheel smoke passed: {wheel.name}")


if __name__ == "__main__":
    main()

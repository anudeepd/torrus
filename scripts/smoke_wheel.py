#!/usr/bin/env python3
"""Install a built Torrus wheel in a throwaway venv and smoke-test it."""

from __future__ import annotations

import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import venv
from pathlib import Path


LDAP_CONFIG = """\
ldap:
  url: ldaps://127.0.0.1:1
  bind_dn: cn=svc,dc=example,dc=com
  bind_password: secret
  base_dn: dc=example,dc=com
  user_filter: "(uid={username})"
  allowed_users: [alice]
proxy:
  secret_key: "p8Kq2vN7xR4mT9wY6cJ3hF5sD1aL0zB8"
  secure_cookies: false
  idle_timeout: 900
"""


def main() -> None:
    arguments = [argument for argument in sys.argv[1:] if argument != "--ldap"]
    ldap_mode = len(arguments) != len(sys.argv[1:])
    if len(arguments) != 1:
        raise SystemExit("Usage: smoke_wheel.py WHEEL_DIRECTORY [--ldap]")

    wheel_dir = Path(arguments[0])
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
        command = [
            str(torrus),
            "serve",
            "--no-browser",
            "--host",
            "127.0.0.1",
            "--port",
            str(port),
        ]
        if ldap_mode:
            ldap_path = root / "ldapgate.yaml"
            ldap_path.write_text(LDAP_CONFIG)
            command.extend(["--ldap-config", str(ldap_path)])
        with tempfile.TemporaryFile(mode="w+t") as output:
            process = subprocess.Popen(
                command,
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

                if ldap_mode:
                    class NoRedirect(urllib.request.HTTPRedirectHandler):
                        def redirect_request(self, req, fp, code, msg, headers, newurl):
                            return None

                    opener = urllib.request.build_opener(NoRedirect)
                    request = urllib.request.Request(
                        f"http://127.0.0.1:{port}/",
                        headers={"Accept": "text/html"},
                    )
                    try:
                        opener.open(request, timeout=5)
                        raise SystemExit("LDAP mode served the app without auth")
                    except urllib.error.HTTPError as error:
                        location = error.headers.get("Location", "")
                        if error.code not in (302, 303) or "/_auth/login" not in location:
                            raise SystemExit(
                                f"LDAP mode did not redirect to login: "
                                f"{error.code} {location}"
                            ) from error
                    with urllib.request.urlopen(
                        f"http://127.0.0.1:{port}/_auth/login?redirect=/",
                        timeout=5,
                    ) as response:
                        login = response.read(4096).lower()
                    if b"torrus" not in login:
                        raise SystemExit("LDAP login page was not served")
                else:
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

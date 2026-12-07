#!/usr/bin/env node
// Install a built Torrus wheel in a throwaway virtual environment and smoke it.
//
// Usage: node scripts/smoke-wheel.mjs WHEEL_DIRECTORY [--ldap]
//
// The wheel has no Python runtime dependencies. A Python interpreter is used
// only to run pip and create the environment that the wheel installs into.

import { execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

const LDAP_CONFIG = `\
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
`;

const args = process.argv.slice(2);
const ldapMode = args.includes("--ldap");
const wheelDir = args.find((argument) => argument !== "--ldap");
if (!wheelDir) {
  console.error("Usage: smoke-wheel.mjs WHEEL_DIRECTORY [--ldap]");
  process.exit(2);
}

const wheels = readdirSync(wheelDir)
  .filter((name) => name.startsWith("torrus-") && name.endsWith(".whl"))
  .sort();
if (wheels.length !== 1) {
  console.error(`Expected one torrus wheel in ${wheelDir}, found ${wheels.length}: ${wheels}`);
  process.exit(1);
}
const wheel = join(wheelDir, wheels[0]);
const python = process.env.PYTHON ?? (process.platform === "win32" ? "python" : "python3");

const freePort = () =>
  new Promise((resolve, reject) => {
    const server = createServer();
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
    server.on("error", reject);
  });

const waitForHealth = async (url, child, output) => {
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) throw new Error(`torrus exited before becoming healthy:\n${output()}`);
    try {
      const response = await fetch(url);
      if (response.ok) return;
    } catch {
      // Not listening yet; retry until the deadline.
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`torrus did not become healthy:\n${output()}`);
};

const stop = async (child) => {
  if (child.exitCode !== null) return;
  child.kill("SIGTERM");
  const timeout = setTimeout(() => child.kill("SIGKILL"), 10_000);
  await new Promise((resolve) => child.once("exit", resolve));
  clearTimeout(timeout);
};

const work = mkdtempSync(join(tmpdir(), "torrus-wheel-smoke-"));
try {
  const environment = join(work, "venv");
  execFileSync(python, ["-m", "venv", environment], { stdio: "inherit" });
  const scripts = join(environment, process.platform === "win32" ? "Scripts" : "bin");
  const venvPython = join(scripts, process.platform === "win32" ? "python.exe" : "python");
  execFileSync(
    venvPython,
    ["-m", "pip", "install", "--disable-pip-version-check", "--no-deps", wheel],
    { stdio: "inherit" },
  );

  const torrus = join(scripts, process.platform === "win32" ? "torrus.exe" : "torrus");
  const versionOutput = execFileSync(torrus, ["--version"], { encoding: "utf8" }).trim();
  const version = versionOutput.split(/\s+/).pop();
  if (!wheels[0].startsWith(`torrus-${version}-`)) {
    throw new Error(`Wheel ${wheels[0]} does not match reported version ${version}`);
  }
  execFileSync(torrus, ["serve", "--help"], { stdio: "ignore" });

  const data = join(work, "data");
  mkdirSync(data);
  const port = await freePort();
  const ldapPath = join(work, "ldapgate.yaml");
  if (ldapMode) writeFileSync(ldapPath, LDAP_CONFIG);
  const command = [
    torrus,
    "serve",
    "--no-browser",
    "--host",
    "127.0.0.1",
    "--port",
    String(port),
  ];
  if (ldapMode) command.push("--ldap-config", ldapPath);
  let output = "";
  const child = spawn(command[0], command.slice(1), {
    env: {
      ...process.env,
      TORRUS_SESSIONS_FILE: join(data, "sessions.json"),
      TORRUS_SSH_KNOWN_HOSTS: join(data, "known_hosts"),
      TORRUS_LOG_FILE: join(data, "torrus.log"),
    },
    stdio: ["ignore", "pipe", "pipe"],
  });
  child.stdout.on("data", (chunk) => (output += chunk));
  child.stderr.on("data", (chunk) => (output += chunk));
  try {
    const base = `http://127.0.0.1:${port}`;
    await waitForHealth(`${base}/healthz`, child, () => output);
    if (ldapMode) {
      const response = await fetch(`${base}/`, { redirect: "manual", headers: { Accept: "text/html" } });
      const location = response.headers.get("location") ?? "";
      if (![302, 303].includes(response.status) || !location.includes("/_auth/login")) {
        throw new Error(`LDAP mode did not redirect to login: ${response.status} ${location}`);
      }
      const login = await fetch(`${base}/_auth/login?redirect=/`);
      const html = (await login.text()).toLowerCase();
      if (!html.includes("torrus")) throw new Error("LDAP login page was not served");
    } else {
      const response = await fetch(`${base}/`, { headers: { Accept: "text/html" } });
      const html = (await response.text()).toLowerCase();
      if (!html.includes("<html")) throw new Error("Embedded frontend shell was not served");
    }
  } finally {
    await stop(child);
  }
  console.log(`Wheel smoke passed: ${wheels[0]}`);
} finally {
  rmSync(work, { recursive: true, force: true });
}

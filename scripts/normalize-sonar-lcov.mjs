#!/usr/bin/env node

import { existsSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const scriptsRoot = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(scriptsRoot, "..");

const reportPaths = process.argv.slice(2);

if (!reportPaths.length) {
  console.error("Usage: normalize-sonar-lcov.mjs <lcov-file> [lcov-file...]");
  process.exit(1);
}

const normalizeSourcePath = (sourcePath) => {
  // Absolute Rust paths and relative paths both resolve against the repo root.
  // Vitest emits paths relative to `frontend/`, so check that project root too.
  const candidates = path.isAbsolute(sourcePath)
    ? [sourcePath]
    : [path.resolve(repoRoot, sourcePath), path.resolve(repoRoot, "frontend", sourcePath)];
  const absolutePath = candidates.find((candidate) => existsSync(candidate)) ?? candidates[0];
  const relativePath = path.relative(repoRoot, absolutePath);

  if (relativePath === ".." || relativePath.startsWith(`..${path.sep}`)) {
    throw new Error(`LCOV source is outside the repository: ${sourcePath}`);
  }

  const normalizedPath = relativePath.split(path.sep).join("/");
  // The Rust sensor resolves report sources against the crate root
  // (rust/crates/torrus/), matching its src/... component paths.
  const crateRoot = "rust/crates/torrus/";
  return normalizedPath.startsWith(crateRoot)
    ? normalizedPath.slice(crateRoot.length)
    : normalizedPath;
};

for (const reportPath of reportPaths) {
  const absoluteReportPath = path.isAbsolute(reportPath)
    ? reportPath
    : path.resolve(repoRoot, reportPath);
  const report = readFileSync(absoluteReportPath, "utf8");
  const normalized = report.replace(
    /^SF:(.*)$/gm,
    (_line, sourcePath) => `SF:${normalizeSourcePath(sourcePath)}`,
  );
  writeFileSync(absoluteReportPath, normalized);
}

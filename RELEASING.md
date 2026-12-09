# Releasing Torrus

Releases are built and published by **Actions -> Release -> Run workflow** from
the `main` branch.

- Leave **Publish** unchecked (`false`, default) to run a dry-run preview that
  validates Rust, the frontend bundle, end-to-end tests, all 6 platform wheels,
  and wheel metadata without pushing commits, tagging, or uploading to PyPI.
- Set **Publish** to `true` and choose **Bump** (`current` if the version is
  already prepared on `main`, or `patch` / `minor` / `major`) to build all 6
  wheels, publish them to PyPI via Trusted Publishing, and create the GitHub
  Release with the 6 wheel files attached.

Before dispatching with **Bump** set to `current`:

1. Set the version across `rust/Cargo.toml`, `rust/Cargo.lock`, and
   `frontend/package*` with `node scripts/release-version.mjs set <version>`.
2. Rebuild the committed bundle with `make frontend` and commit `rust/static/`.
3. Update `CHANGELOG.md`.
4. Run `make check`.
5. Run `bash rust/scripts/e2e.sh` after building `torrus`, `torrus-ldap`, and
   `mock_ssh`.

## Targets

| Target | Runner |
| --- | --- |
| `x86_64-unknown-linux-gnu` | `ubuntu-24.04` |
| `aarch64-unknown-linux-gnu` | `ubuntu-24.04-arm` |
| `x86_64-unknown-linux-musl` | `ubuntu-24.04` (`musllinux_1_2`) |
| `aarch64-apple-darwin` | `macos-15` |
| `x86_64-apple-darwin` | `macos-15-intel` |
| `x86_64-pc-windows-msvc` | `windows-2025` |

Each glibc, macOS, and Windows wheel installs into a fresh virtual environment
and is tested twice: once without LDAP and once with an LDAP config that must
redirect to the login page. The `musllinux` wheel is smoke-tested in `python:3.12-alpine`.

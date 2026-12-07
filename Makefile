WHEEL_VENV ?= .venv-wheel

.PHONY: build frontend dev frontend-dev test lint check verify-assets wheel wheel-ldap install-smoke install-smoke-ldap clean

# Build the frontend bundle.
frontend:
	cd frontend && npm ci && npm run build

# Build the frontend bundle and the release binary.
build: frontend
	cd rust && cargo build --release -p torrus

# Run the backend (assumes the Vite dev server runs separately).
dev:
	cd rust && cargo run -- serve --no-browser

# Run the Vite dev server in a second terminal.
frontend-dev:
	cd frontend && npm run dev

test:
	cd rust && cargo test --all-targets
	cd frontend && npm test

lint:
	cd rust && cargo fmt --all --check
	cd rust && cargo clippy --all-targets -- -D warnings
	cd frontend && npm run lint

# Prove the committed bundle matches frontend/src.
verify-assets:
	cd frontend && npm ci && npm run build
	@if ! git diff --quiet -- rust/static || [ -n "$$(git ls-files --others --exclude-standard -- rust/static)" ]; then \
		echo "rust/static is stale - commit the rebuilt bundle"; \
		git --no-pager diff --stat -- rust/static; \
		git ls-files --others --exclude-standard -- rust/static; \
		exit 1; \
	fi

check: lint test verify-assets

# Build a pip wheel that carries the native binary.
wheel: frontend $(WHEEL_VENV)/bin/maturin
	$(WHEEL_VENV)/bin/maturin build --release --manifest-path rust/crates/torrus/Cargo.toml -o dist

$(WHEEL_VENV)/bin/maturin:
	python3 -m venv $(WHEEL_VENV)
	$(WHEEL_VENV)/bin/pip install --disable-pip-version-check "maturin>=1.14,<2"

# Build the LDAP-enabled wheel variant. ldapgate is linked into the binary.
wheel-ldap: frontend $(WHEEL_VENV)/bin/maturin
	$(WHEEL_VENV)/bin/maturin build --release --features ldap --manifest-path rust/crates/torrus/Cargo.toml -o dist-ldap

# Install the wheel in a throwaway venv and exercise the real binary.
install-smoke: wheel
	python3 scripts/smoke_wheel.py dist

install-smoke-ldap: wheel-ldap
	python3 scripts/smoke_wheel.py dist-ldap --ldap

clean:
	cd rust && cargo clean
	rm -rf dist dist-ldap

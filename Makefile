WHEEL_VENV ?= .venv-wheel

.PHONY: build frontend dev frontend-dev test lint check verify-assets wheel install-smoke clean

# Build the frontend bundle.
frontend:
	cd frontend && npm ci && npm run build

# Build the frontend bundle and the deployable release binary.
build: frontend
	cd rust && cargo build --release -p torrus --features ldap

# Run the backend (assumes the Vite dev server runs separately).
dev:
	cd rust && cargo run -- serve --no-browser

# Run the Vite dev server in a second terminal.
frontend-dev:
	cd frontend && npm run dev

test:
	cd rust && cargo test --all-targets
	cd rust && cargo test --all-targets --features ldap
	cd frontend && npm test

lint:
	cd rust && cargo fmt --all --check
	cd rust && cargo clippy --all-targets -- -D warnings
	cd rust && cargo clippy --all-targets --features ldap -- -D warnings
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

# Build the deployable pip wheel. LDAP is compiled in; the YAML config still
# activates authentication at runtime.
wheel: frontend $(WHEEL_VENV)/bin/maturin
	$(WHEEL_VENV)/bin/maturin build --release --manifest-path rust/crates/torrus/Cargo.toml -o dist

$(WHEEL_VENV)/bin/maturin:
	python3 -m venv $(WHEEL_VENV)
	$(WHEEL_VENV)/bin/pip install --disable-pip-version-check "maturin>=1.14,<2"

# Install the wheel in a throwaway venv and exercise the real binary, including
# the LDAP login path.
install-smoke: wheel
	node scripts/smoke-wheel.mjs dist
	node scripts/smoke-wheel.mjs dist --ldap

clean:
	cd rust && cargo clean
	rm -rf dist dist-ldap *.profraw rust/*.profraw coverage $(WHEEL_VENV)

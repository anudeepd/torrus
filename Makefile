.PHONY: build dev frontend-dev test lint check verify-assets clean

# Build the frontend bundle and the release binary.
build:
	cd frontend && npm ci && npm run build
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

clean:
	cd rust && cargo clean

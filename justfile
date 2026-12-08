# Run the full local CI battery.
ci: fmt lint test

# Format check.
fmt:
    cargo fmt --check

# Clippy, both feature sets, and the benchmark scripts.
lint:
    cargo clippy
    cargo clippy --no-default-features
    shellcheck bench/run.sh

# Unit tests.
test:
    cargo test

# Audit GitHub Actions workflows.
lint-actions:
    zizmor --format=plain --min-confidence=medium .github

# Verify every action reference is SHA-pinned with a version comment.
pinact-check:
    pinact run --check --verify --min-age 3

# Build the binary the benchmark harness loads.
release:
    cargo build --release

# Debug build, for everyday work.
build:
    cargo build

# Benchmark flake-env against the nix-direnv baseline.
bench: release
    bench/run.sh

#!/usr/bin/env bash
# Local "CI" — the same checks GitHub Actions would run, without the cloud/billing.
# Run this before pushing on any box (Linux/macOS). Windows: use scripts/ci.ps1.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== cargo fmt (check) =="
cargo fmt --all --check

echo "== cargo clippy (-D warnings) =="
cargo clippy --workspace --all-targets --all-features -- -D warnings

echo "== cargo test =="
cargo test --workspace --all-features

echo "ci: all checks passed ✓"

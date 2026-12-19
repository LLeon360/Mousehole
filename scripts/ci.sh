#!/usr/bin/env bash
# Runs the formatting, lint and test checks of .github/workflows/rust.yml locally.
# On Windows, use scripts/ci.ps1.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== cargo fmt (check) =="
cargo fmt --all --check

echo "== cargo clippy (-D warnings) =="
cargo clippy --workspace --all-targets --all-features -- -D warnings

echo "== cargo test =="
cargo test --workspace --all-features

echo "All checks passed."

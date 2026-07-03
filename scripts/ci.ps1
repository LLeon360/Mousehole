# Local "CI" for Windows (PowerShell) — same checks as scripts/ci.sh.
# The bash pre-commit hook does not run in native PowerShell, so use this on the Windows box.
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")

Write-Host "== cargo fmt (check) =="
cargo fmt --all --check
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "== cargo clippy (-D warnings) =="
cargo clippy --workspace --all-targets --all-features -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "== cargo test =="
cargo test --workspace --all-features
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "ci: all checks passed ✓"

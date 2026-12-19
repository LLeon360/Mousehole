#!/usr/bin/env bash
#
# Type-checks the macOS code on a machine that is not a Mac.
#
# `cargo check` and `cargo clippy` do not link, so the Apple libraries are not
# needed. They find wrong types and signatures in the calls to the system
# libraries, for both Mac architectures, whose C calling conventions differ.
# They cannot show whether the code works.
#
# The main crate and mousehole-share are left out because their dependency `ring`
# compiles C code, which needs an Apple toolchain.
#
# Usage, from the repository root: scripts/check-macos.sh
set -euo pipefail

TARGETS=("aarch64-apple-darwin" "x86_64-apple-darwin")

# lets the GTK build scripts use the pkg-config files of this machine
export PKG_CONFIG_ALLOW_CROSS=1

for target in "${TARGETS[@]}"; do
    if ! rustup target list --installed | grep -qx "$target"; then
        echo "== installing the Rust target $target =="
        rustup target add "$target"
    fi

    echo "== $target =="
    cargo clippy -p mousehole-gtk --all-targets --all-features --target "$target" -- -D warnings
    # the default features of these crates are the Linux backends
    cargo clippy -p input-capture -p input-emulation --all-targets --no-default-features \
        --target "$target" -- -D warnings
done

echo "The macOS code compiles. Running it needs a Mac."

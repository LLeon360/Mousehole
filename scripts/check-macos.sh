#!/usr/bin/env bash
#
# Compile-gate for the macOS-only code without a Mac (or paid macOS CI).
#
# The GTK frontend's menu-bar / tray integration is a raw `objc_msgSend` FFI
# module (lan-mouse-gtk/src/macos_status_item.rs) gated behind
# `cfg(target_os = "macos")`, so it never builds on Linux/Windows CI. This
# script cross-*checks* it against the Apple targets: `cargo check`/`clippy`
# type-check the macOS-gated code (selectors, argument/return types, the
# by-value `NSRect`/`CGRect` ABI which differs between arm64 and x86_64)
# WITHOUT linking. `check` doesn't link, so the host's Linux pkg-config
# metadata is harmless — `PKG_CONFIG_ALLOW_CROSS=1` is all that's needed to get
# past GTK's `-sys` build scripts.
#
# What this catches: compile / type / selector / ABI mistakes in the FFI.
# What it does NOT catch: runtime behavior (popover presentation, the drag
# session, pasteboard reads). That still requires real Apple hardware.
#
# Scope: only `lan-mouse-gtk` (+ its pure-Rust deps). Other crates with macOS
# code (e.g. lan-mouse-share, input-capture, input-emulation) pull C deps such
# as `ring`/`libz-sys` whose build scripts invoke the host `cc` with `-arch
# arm64`, which a non-Apple toolchain can't honor — so they can't be
# cross-checked this way and are intentionally excluded.
#
# Run from the repo root: `bash scripts/check-macos.sh`
set -euo pipefail

CRATE="lan-mouse-gtk"
TARGETS=("aarch64-apple-darwin" "x86_64-apple-darwin")

export PKG_CONFIG_ALLOW_CROSS=1

for target in "${TARGETS[@]}"; do
    if ! rustup target list --installed | grep -qx "$target"; then
        echo ">> installing rust target $target"
        rustup target add "$target"
    fi

    echo ">> cargo check -p $CRATE --target $target"
    cargo check -p "$CRATE" --all-features --target "$target"

    echo ">> cargo clippy -p $CRATE --target $target (-D warnings)"
    cargo clippy -p "$CRATE" --all-targets --all-features --target "$target" -- -D warnings
done

echo "macOS cross-compile check passed (compile-only; runtime still needs a real Mac)."

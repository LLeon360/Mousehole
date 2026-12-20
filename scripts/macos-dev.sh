#!/usr/bin/env bash
#
# Build, sign, install and relaunch Mousehole on macOS, keeping the Accessibility permission.
#
# Why this exists: macOS ties the Accessibility permission to the code signature of the app.
# `cargo bundle` leaves the app signed ad hoc, and an ad-hoc signature is identified by the hash
# of the exact build. Every rebuild therefore looks like a different app: the entry in
# Privacy & Security -> Accessibility stays switched on, but it belongs to the old build, and
# the new build silently has no permission. This script signs every build with the same local
# certificate. macOS then identifies the app by its bundle ID plus that certificate, which does
# not change when you rebuild, so you grant the permission once.
#
# The certificate is created on the first run, in your login keychain, and is only for this
# computer. It is not a Developer ID and does not make the app trusted by other Macs.
#
# Usage: scripts/macos-dev.sh [--no-install]
#   --no-install   build and sign only; do not copy to ~/Applications or relaunch
set -euo pipefail
cd "$(dirname "$0")/.."

CERT_NAME="Mousehole Local Dev"
BUNDLE_ID="dev.leonliu.Mousehole"
APP="target/release/bundle/osx/Mousehole.app"
DEST="${MOUSEHOLE_INSTALL_DIR:-$HOME/Applications}/Mousehole.app"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"

install=1
[ "${1:-}" = "--no-install" ] && install=0

cert_hash() {
  security find-certificate -c "$CERT_NAME" -Z "$KEYCHAIN" 2>/dev/null | awk '/^SHA-1 hash:/ {print $3; exit}'
}

create_certificate() {
  echo ">> creating the local code-signing certificate \"$CERT_NAME\" (first run only)"
  local dir pass
  dir="$(mktemp -d)"
  pass="$(uuidgen)"
  cat >"$dir/openssl.cnf" <<EOF
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $CERT_NAME
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF
  # /usr/bin/openssl is LibreSSL, whose PKCS#12 files `security import` accepts.
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -config "$dir/openssl.cnf" \
    -keyout "$dir/key.pem" -out "$dir/cert.pem" 2>/dev/null
  /usr/bin/openssl pkcs12 -export -inkey "$dir/key.pem" -in "$dir/cert.pem" \
    -out "$dir/identity.p12" -passout "pass:$pass" 2>/dev/null
  security import "$dir/identity.p12" -k "$KEYCHAIN" -P "$pass" -T /usr/bin/codesign >/dev/null
  rm -rf "$dir"
}

hash="$(cert_hash || true)"
if [ -z "$hash" ]; then
  create_certificate
  hash="$(cert_hash)"
fi
echo ">> signing identity: $CERT_NAME ($hash)"

# Make the icons again when the logo or the script that draws them is newer.
svg=mousehole-gtk/resources/dev.leonliu.Mousehole.svg
if [ ! -f target/icon.icns ] || [ scripts/makeicns.sh -nt target/icon.icns ] ||
  [ "$svg" -nt target/icon.icns ]; then
  scripts/makeicns.sh
fi
echo ">> cargo build --release"
cargo build --release
echo ">> cargo bundle --release"
cargo bundle --release
echo ">> copying libraries into the bundle"
scripts/copy-macos-dylib.sh "$APP/Contents/MacOS/mousehole"

# copy-macos-dylib.sh signs ad hoc, so sign again afterwards with the stable identity.
echo ">> signing with $CERT_NAME"
codesign --force --deep --sign "$hash" --identifier "$BUNDLE_ID" "$APP"
codesign --verify --deep --strict "$APP"
echo ">> requirement (must not change between builds):"
codesign -dr - "$APP" 2>&1 | sed -n 's/^[# ]*designated => /   /p'

if [ "$install" = 1 ]; then
  pkill -f "$DEST/Contents/MacOS/mousehole" 2>/dev/null || true
  sleep 1
  mkdir -p "$(dirname "$DEST")"
  rm -rf "$DEST"
  cp -R "$APP" "$DEST"
  open "$DEST"
  echo ">> installed and started: $DEST"
  echo "   First time with this certificate: grant Accessibility once. Later builds keep it."
fi

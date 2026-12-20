#!/usr/bin/env bash
#
# Build Mousehole on Windows and collect it with all its libraries in one folder.
#
# Run it in the "MSYS2 MINGW64" shell (https://www.msys2.org). With --install-deps it first installs
# the compiler and the libraries with pacman. The resulting folder does not need MSYS2 and can be
# copied to another computer. Nothing is started and nothing outside `target` is changed.
#
# Usage: scripts/build-windows.sh [--install-deps]
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "${MSYSTEM:-}" != MINGW64 ]; then
  echo "Run this in the \"MSYS2 MINGW64\" shell. This one is ${MSYSTEM:-not from MSYS2}." >&2
  exit 1
fi
# Another compiler that is installed on Windows must not be used.
export PATH=/mingw64/bin:/usr/bin:$PATH
unset CC CXX

if [ "${1:-}" = --install-deps ]; then
  P=mingw-w64-x86_64
  pacman -S --needed --noconfirm $P-rust $P-gcc $P-pkgconf $P-gtk4 $P-libadwaita $P-librsvg
fi

target=$(cygpath -u "${CARGO_TARGET_DIR:-target}")
out=$target/release/windows/Mousehole
echo ">> cargo build --release"
cargo build --release --locked

echo ">> collecting the libraries"
rm -rf "$out"
mkdir -p "$out"/bin "$out"/lib "$out"/share/{glib-2.0/schemas,icons}
cp "$target/release/mousehole.exe" "$out/bin/"
# GLib starts these by name. With gdbus, a second start opens the window that is already running.
cp /mingw64/bin/{gdbus,gspawn-win64-helper,gspawn-win64-helper-console}.exe "$out/bin/"
cp -r /mingw64/lib/gdk-pixbuf-2.0 "$out/lib/"
find "$out/lib" -name '*.a' -delete
cp /mingw64/share/glib-2.0/schemas/org.gtk.gtk4.*.xml "$out/share/glib-2.0/schemas/"
glib-compile-schemas "$out/share/glib-2.0/schemas"
cp -r /mingw64/share/icons/Adwaita /mingw64/share/icons/hicolor "$out/share/icons/"
cp LICENSE mousehole-gtk/resources/mousehole.ico build-aux/windows/Mousehole.{cmd,vbs} "$out/"

# Every DLL from MSYS2 that the programs and the image loaders import, and the ones those import.
todo=("$out"/bin/*.exe "$out"/lib/gdk-pixbuf-2.0/*/loaders/*.dll)
while [ ${#todo[@]} -gt 0 ]; do
  next=()
  for file in "${todo[@]}"; do
    for dll in $(objdump -p "$file" | sed -n 's/.*DLL Name: //p' | tr -d '\r'); do
      if [ -f "/mingw64/bin/$dll" ] && [ ! -f "$out/bin/$dll" ]; then
        cp "/mingw64/bin/$dll" "$out/bin/"
        next+=("$out/bin/$dll")
      fi
    done
  done
  todo=(${next[@]+"${next[@]}"})
done

echo ">> done: $(cygpath -w "$out")"
echo "   Start Mousehole.vbs in that folder. The command line is bin\\mousehole.exe."

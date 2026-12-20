#!/bin/sh
# Make the icons for Windows from the logo, with ImageMagick and rsvg-convert. The results are in the repository,
# so run this only when the logo has changed.
#
# The logo is dark and would be hard to see on a dark taskbar, so it gets a white background with
# round corners, like the icon for macOS.
set -eu

cd "$(dirname "$0")/.."
logo=assets/mousehole-logo.png
out=mousehole-gtk/resources
tmp=$(mktemp -d)
trap 'rm -r "$tmp"' EXIT
magick=$(command -v magick || command -v convert)

"$magick" -size 1024x1024 xc:none -fill white -draw 'roundrectangle 32,32 991,991 200,200' \
    \( "$logo" -trim +repage -resize 640x640 \) -gravity center -composite PNG32:"$tmp/icon.png"

"$magick" "$tmp/icon.png" -define icon:auto-resize=256,128,64,48,40,32,24,20,16 "$out/mousehole.ico"

"$magick" "$tmp/icon.png" -resize 32x32 -strip PNG32:"$out/tray.png"
"$magick" "$out/tray.png" -fill '#e66100' -stroke white -draw 'circle 24,24 24,17' \
    -strip PNG32:"$out/tray-controlling.png"

# A game controller over the lower half. It is as large as it can be without hiding the notch of the
# M, because Windows shows the icon with only 16 pixels on a screen without scaling. The white line
# separates it from the M.
rsvg-convert -w 512 mousehole-gtk/resources/game-controller.svg -o "$tmp/controller.png"
"$magick" "$tmp/controller.png" -background none -gravity center -extent 576x400 \
    \( +clone -alpha extract -morphology Close Disk:60 -morphology Dilate Disk:12 \
       -background white -alpha shape \) \
    \( -clone 0 -fill '#3584e4' -colorize 100 \) -delete 0 -composite \
    -trim +repage -resize 26x26 PNG32:"$tmp/badge.png"
"$magick" "$out/tray.png" "$tmp/badge.png" -gravity south -composite \
    -strip PNG32:"$out/tray-game-mode.png"

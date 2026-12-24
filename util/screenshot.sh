#!/usr/bin/env bash
# Retakes docs/screenshot.png: pxlv in recursive mode on generated pictures,
# in a virtual X server. Linux only; needs Xvfb, xauth, xdotool, ImageMagick
# and a Vulkan driver (Debian/Ubuntu: xvfb xauth xdotool imagemagick
# mesa-vulkan-drivers libxkbcommon-x11-0).
# Usage: util/screenshot.sh [OUTPUT.png]
set -euo pipefail

# Second stage, inside the virtual X server and a private mount namespace.
if [ "${1:-}" = --capture ]; then
    TMP=$2
    # An empty /home, so the folder tree shows only the sample pictures.
    mount -t tmpfs tmpfs /home
    mkdir /home/user
    cp -r "$TMP/Pictures" /home/user/
    export HOME=/home/user XDG_CACHE_HOME=$TMP/cache XDG_DATA_HOME=$TMP/data
    unset WAYLAND_DISPLAY

    "$TMP/pxlv" /home/user/Pictures &
    trap 'kill %1' EXIT
    WIN=$(timeout 20 xdotool search --sync --onlyvisible --name pxlv | tail -1)
    xdotool windowsize "$WIN" 1600 1000 windowmove "$WIN" 0 0
    sleep 1
    xdotool windowfocus --sync "$WIN"
    # Recursive mode, then the first fractal.
    for key in v r Right Right Right; do
        sleep 0.7
        xdotool key "$key"
    done
    sleep 3
    import -window root "$TMP/screenshot.png"
    exit
fi

OUT=$(realpath "${1:-$(dirname "$0")/../docs/screenshot.png}")
cd "$(dirname "$0")/.."

cargo build --release --bin pxlv --example sample_pictures
TARGET=${CARGO_TARGET_DIR:-target}
TMP=$(mktemp -d /tmp/pxlv-screenshot.XXXXXX)
trap 'rm -rf "$TMP"' EXIT
cp "$TARGET/release/pxlv" util/screenshot.sh "$TMP"
"$TARGET/release/examples/sample_pictures" "$TMP/Pictures"

unshare --user --map-root-user --mount \
    xvfb-run -a -s "-screen 0 1600x1000x24" \
    bash "$TMP/screenshot.sh" --capture "$TMP"
mv "$TMP/screenshot.png" "$OUT"
echo "Wrote $OUT"

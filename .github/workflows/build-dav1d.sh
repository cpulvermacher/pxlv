#!/bin/sh
# Static libdav1d from the hash-checked release tarball, installed into $1.
# dav1d-update.yml opens an issue when a newer release exists.
set -eu
DAV1D_VERSION=1.5.5
DAV1D_SHA256=ca96b1d0ba3f01f55de7231d775892b64994ba061aaeeaaa4f662a390b3abf9e

prefix=$1
src=dav1d-$DAV1D_VERSION
cd "${RUNNER_TEMP:-/tmp}"
curl -fsSLO "https://downloads.videolan.org/pub/videolan/dav1d/$DAV1D_VERSION/$src.tar.xz"
echo "$DAV1D_SHA256  $src.tar.xz" | shasum -a 256 -c
tar -xf "$src.tar.xz"
meson setup "$src/build" "$src" --prefix "$prefix" --libdir lib --buildtype release \
  -Ddefault_library=static -Denable_tools=false -Denable_tests=false
ninja -C "$src/build" install

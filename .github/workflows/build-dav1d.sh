#!/bin/sh
# Static libdav1d from the hash-checked release tarball, installed into $1.
# dav1d-update.yml opens an issue when a newer release exists.
set -eu
DAV1D_VERSION=1.6.0
DAV1D_SHA256=bf6e056c1260cd0de03bacc41a49c738809750c7c3544ec2629070dc512562b7

prefix=$1
src=dav1d-$DAV1D_VERSION
cd "${RUNNER_TEMP:-/tmp}"
curl -fsSLO "https://downloads.videolan.org/pub/videolan/dav1d/$DAV1D_VERSION/$src.tar.xz"
echo "$DAV1D_SHA256  $src.tar.xz" | shasum -a 256 -c
tar -xf "$src.tar.xz"
meson setup "$src/build" "$src" --prefix "$prefix" --libdir lib --buildtype release \
  -Ddefault_library=static -Denable_tools=false -Denable_tests=false
ninja -C "$src/build" install

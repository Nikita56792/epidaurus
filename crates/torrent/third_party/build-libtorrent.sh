#!/usr/bin/env bash
# Static libtorrent-rasterbar 2.1.2 (qBittorrent's engine) with encryption,
# DHT, streaming (piece deadlines) and WebTorrent; no Python bindings.
#   needs: cmake, ninja, boost (headers), openssl@4   (brew install cmake ninja boost openssl@4)
set -euo pipefail
cd "$(dirname "$0")"
SRC=libtorrent-rasterbar-2.1.2
OPENSSL="${OPENSSL_ROOT_DIR:-/opt/homebrew/opt/openssl@4}"
BOOST="${BOOST_ROOT:-/opt/homebrew/opt/boost}"
MACOSX_DEPLOYMENT_TARGET=15.0 cmake -S "$SRC" -B build -G Ninja \
  -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
  -DCMAKE_OSX_DEPLOYMENT_TARGET=15.0 -DCMAKE_OSX_ARCHITECTURES=arm64 \
  -DOPENSSL_ROOT_DIR="$OPENSSL" -DBoost_ROOT="$BOOST" \
  -Ddeprecated-functions=OFF -DCMAKE_INSTALL_PREFIX="$PWD/install" >/dev/null
cmake --build build --target install -j "$(sysctl -n hw.ncpu)" >/dev/null
echo "libtorrent installed to $PWD/install"

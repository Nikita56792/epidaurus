#!/usr/bin/env bash
# Builds a clean, playback-only LGPL-3.0-or-later shared FFmpeg (NO --enable-gpl,
# NO --enable-nonfree, NO x264/x265/lame/mpg123/svt-av1) into
# crates/ffmpeg/third_party/install/ with full Apple Silicon NEON, VideoToolbox,
# AudioToolbox, dav1d (BSD-2-Clause), opus (BSD-3-Clause), and OpenSSL TLS 1.3 (Apache-2.0).
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL="$DIR/install"
VER="${EPIDAURUS_FFMPEG_VERSION:-9.0.2}"
URL="https://ffmpeg.org/releases/ffmpeg-${VER}.tar.xz"
TARBALL_CACHE="$DIR/ffmpeg-${VER}.tar.xz"

if [[ -n "${OPENSSL_ROOT_DIR:-}" ]]; then
  OPENSSL_PREFIX="$OPENSSL_ROOT_DIR"
elif [[ -d /opt/homebrew/opt/openssl@4 ]]; then
  OPENSSL_PREFIX=/opt/homebrew/opt/openssl@4
elif [[ -d /opt/homebrew/opt/openssl@3 ]]; then
  OPENSSL_PREFIX=/opt/homebrew/opt/openssl@3
else
  OPENSSL_PREFIX=/opt/homebrew
fi

DAV1D_PREFIX="${DAV1D_PREFIX:-/opt/homebrew/opt/dav1d}"
OPUS_PREFIX="${OPUS_PREFIX:-/opt/homebrew/opt/opus}"
PKG_CONFIG_BIN="${PKG_CONFIG:-/opt/homebrew/bin/pkg-config}"
if [[ ! -x "$PKG_CONFIG_BIN" ]]; then
  PKG_CONFIG_BIN="$(command -v pkg-config)"
fi

export PKG_CONFIG_PATH="$DAV1D_PREFIX/lib/pkgconfig:$OPUS_PREFIX/lib/pkgconfig:$OPENSSL_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export MACOSX_DEPLOYMENT_TARGET=15.0

# Build in a space-free temporary directory so GNU Make & FFmpeg SHFLAGS work
# even when the repository path contains spaces.
WORKDIR="$(mktemp -d /tmp/epidaurus-ffmpeg.XXXXXX)"
trap 'rm -rf "$WORKDIR"' EXIT

if [[ ! -f "$TARBALL_CACHE" ]]; then
  echo "==> Downloading FFmpeg ${VER} (LGPL source)"
  curl -fL --retry 3 "$URL" -o "$WORKDIR/ffmpeg-${VER}.tar.xz"
  cp "$WORKDIR/ffmpeg-${VER}.tar.xz" "$TARBALL_CACHE"
fi

echo "==> Extracting FFmpeg ${VER}"
mkdir -p "$WORKDIR/src" "$WORKDIR/build" "$WORKDIR/stage"
tar -xf "$TARBALL_CACHE" -C "$WORKDIR/src" --strip-components=1

echo "==> Configuring LGPL-3.0-or-later FFmpeg ${VER}"
cd "$WORKDIR/build"
"$WORKDIR/src/configure" \
  --prefix=/usr/local \
  --install-name-dir=@rpath \
  --arch=arm64 \
  --cc=clang \
  --pkg-config="$PKG_CONFIG_BIN" \
  --extra-cflags="-mmacosx-version-min=15.0" \
  --extra-ldflags="-mmacosx-version-min=15.0 -Wl,-headerpad_max_install_names" \
  --enable-shared \
  --disable-static \
  --disable-gpl \
  --disable-nonfree \
  --enable-version3 \
  --disable-programs \
  --disable-doc \
  --disable-debug \
  --disable-avdevice \
  --disable-avfilter \
  --disable-encoders \
  --disable-muxers \
  --disable-devices \
  --enable-pthreads \
  --enable-neon \
  --enable-videotoolbox \
  --enable-audiotoolbox \
  --enable-openssl \
  --enable-libdav1d \
  --enable-libopus \
  --enable-zlib \
  --enable-bzlib \
  --enable-iconv \
  --disable-lzma \
  --disable-sdl2 \
  --disable-xlib \
  --disable-libxcb \
  --disable-vulkan \
  --disable-appkit \
  --disable-avfoundation \
  --disable-coreimage \
  --disable-metal \
  | tee "$WORKDIR/configure.log"

# Hard guard: fail immediately if GPL or nonfree ever got enabled.
if ! grep -q "License: LGPL version 3 or later" "$WORKDIR/configure.log"; then
  echo "ERROR: FFmpeg configure did NOT produce LGPL version 3 or later!" >&2
  grep -i "License:" "$WORKDIR/configure.log" >&2 || true
  exit 1
fi

echo "==> Building LGPL FFmpeg ${VER} ($(sysctl -n hw.ncpu) cores)"
make -j "$(sysctl -n hw.ncpu)"
make install DESTDIR="$WORKDIR/stage"

echo "==> Installing into $INSTALL"
rm -rf "$INSTALL"
mkdir -p "$INSTALL"
cp -R "$WORKDIR/stage/usr/local/include" "$INSTALL/include"
cp -R "$WORKDIR/stage/usr/local/lib" "$INSTALL/lib"

# Rewrite @rpath install names to $INSTALL/lib/<major.dylib> so cargo test,
# harness, and unbundled builds work with zero DYLD_LIBRARY_PATH while
# `app/build.sh --bundle` rewrites them to @rpath/ inside Contents/Frameworks/.
echo "==> Fixing install names"
for dylib in "$INSTALL"/lib/lib*.dylib; do
  [[ -L "$dylib" ]] && continue
  # Find the corresponding major-version symlink (e.g. libavcodec.63.dylib)
  base="$(basename "$dylib")"
  major="$(echo "$base" | sed -E 's/^(lib[a-z]+\.[0-9]+)\..*\.dylib$/\1.dylib/')"
  install_name_tool -id "$INSTALL/lib/$major" "$dylib"
  while IFS= read -r dep; do
    dep_name="$(basename "$dep")"
    install_name_tool -change "$dep" "$INSTALL/lib/$dep_name" "$dylib"
  done < <(otool -L "$dylib" | tail -n +2 | awk '{print $1}' | grep '^@rpath/lib' || true)
done

echo "==> Verifying ZERO GPL / unwanted libraries in linked dylibs"
BAD=$(otool -L "$INSTALL"/lib/lib*.dylib | grep -E 'x264|x265|mp3lame|mpg123|SvtAv1|libvpx|lzma' || true)
if [[ -n "$BAD" ]]; then
  echo "ERROR: Unexpected library linked into LGPL FFmpeg:" >&2
  echo "$BAD" >&2
  exit 1
fi
echo "==> LGPL-3.0-or-later FFmpeg ${VER} ready in $INSTALL"

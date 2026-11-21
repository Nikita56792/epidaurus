#!/usr/bin/env bash
# Build Epidaurus.app: Rust media core (static lib) + Swift app.
#   app/build.sh            build
#   app/build.sh --run      build and launch
#   app/build.sh --bundle   also copy FFmpeg/VVdeC/ONNX Runtime dylibs into the app (portable build)
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="$ROOT/app/build/Epidaurus.app"
BIN="$APP/Contents/MacOS/Epidaurus"
FFMPEG_PREFIX="${REALGAME_FFMPEG_PREFIX:-/opt/homebrew}"

# SwiftUI macros ship with Xcode, not with the Command Line Tools.
if [[ -d /Applications/Xcode.app/Contents/Developer ]]; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
  unset SDKROOT
fi
SDK="$(xcrun --sdk macosx --show-sdk-path)"
TARGET="arm64-apple-macosx15.0"

# C code inside crates (TLS, crypto) must target the same macOS as the app.
export MACOSX_DEPLOYMENT_TARGET=15.0

echo "==> Rust core"
(cd "$ROOT" && cargo build --release -p realgame-core)
LIB="$ROOT/target/release/librealplayer.a"

echo "==> App bundle"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/Frameworks"
cp "$ROOT/app/Info.plist" "$APP/Contents/Info.plist"
cp "$ROOT/app/Resources/Epidaurus.icns" "$APP/Contents/Resources/Epidaurus.icns"
for f in LICENSE NOTICE THIRD_PARTY_LICENSES.md; do
  [[ -f "$ROOT/$f" ]] && cp "$ROOT/$f" "$APP/Contents/Resources/$f"
done

# libtorrent (inside the core's static library) needs OpenSSL and libc++.
OPENSSL_PREFIX="${OPENSSL_ROOT_DIR:-/opt/homebrew/opt/openssl@4}"
TORRENT_LINK=(-L"$OPENSSL_PREFIX/lib" -lssl -lcrypto -lc++)

# Fraunhofer VVdeC (H.266) when the core was built with it.
VVDEC_PREFIX="${REALGAME_VVDEC_PREFIX:-/opt/homebrew/opt/vvdec}"
VVDEC_LINK=()
if [[ -f "$VVDEC_PREFIX/include/vvdec/vvdec.h" ]]; then
  VVDEC_LINK=(-L"$VVDEC_PREFIX/lib" -lvvdec -Xlinker -rpath -Xlinker "$VVDEC_PREFIX/lib")
fi

# ONNX Runtime (neural stereo-to-spatial upmix) when the core was built with it.
ORT_PREFIX="${REALGAME_ORT_PREFIX:-/opt/homebrew/opt/onnxruntime}"
ORT_LINK=()
if [[ -f "$ORT_PREFIX/include/onnxruntime/onnxruntime_c_api.h" ]]; then
  ORT_LINK=(-L"$ORT_PREFIX/lib" -lonnxruntime -Xlinker -rpath -Xlinker "$ORT_PREFIX/lib")
fi

echo "==> Swift"
SOURCES=()
while IFS= read -r f; do SOURCES+=("$f"); done < <(find "$ROOT/app/Sources" -name '*.swift' | sort)
xcrun swiftc -O -wmo \
  -swift-version 5 \
  -parse-as-library \
  -sdk "$SDK" \
  -target "$TARGET" \
  -import-objc-header "$ROOT/app/Epidaurus-Bridging-Header.h" \
  "${SOURCES[@]}" \
  -framework SwiftUI -framework AppKit -framework AVFoundation -framework CoreMedia \
  -framework CoreVideo -framework VideoToolbox -framework AudioToolbox -framework CoreAudio \
  -framework QuartzCore -framework Accelerate -framework AVKit \
  -framework Security -framework SystemConfiguration -framework CoreFoundation \
  "$LIB" \
  -L"$FFMPEG_PREFIX/lib" -lavformat -lavcodec -lavutil -lswscale -lswresample \
  ${VVDEC_LINK[@]+"${VVDEC_LINK[@]}"} \
  ${ORT_LINK[@]+"${ORT_LINK[@]}"} \
  "${TORRENT_LINK[@]}" \
  -Xlinker -rpath -Xlinker @executable_path/../Frameworks \
  -Xlinker -rpath -Xlinker "$FFMPEG_PREFIX/lib" \
  -o "$BIN" 2> >(grep -v 'built for newer version' >&2)

if [[ "${1:-}" == "--bundle" ]]; then
  echo "==> Bundling FFmpeg libraries"
  python3 - "$APP" "$FFMPEG_PREFIX" <<'PY'
import os, shutil, subprocess, sys
app, prefix = sys.argv[1], sys.argv[2]
fw = os.path.join(app, "Contents/Frameworks")
binary = os.path.join(app, "Contents/MacOS/Epidaurus")
def deps(path):
    out = subprocess.run(["otool", "-L", path], capture_output=True, text=True).stdout.splitlines()[1:]
    return [l.strip().split(" (")[0] for l in out]
todo, seen = [binary], set()
while todo:
    cur = todo.pop()
    for d in deps(cur):
        if not (d.startswith(prefix) or d.startswith("/opt/homebrew") or d.startswith("@rpath/lib")):
            continue
        real = d if not d.startswith("@rpath") else os.path.join(prefix, "lib", os.path.basename(d))
        name = os.path.basename(real)
        dst = os.path.join(fw, name)
        if name not in seen:
            seen.add(name)
            shutil.copy2(os.path.realpath(real), dst)
            os.chmod(dst, 0o755)
            subprocess.run(["install_name_tool", "-id", "@rpath/" + name, dst], check=True, capture_output=True)
            todo.append(dst)
        subprocess.run(["install_name_tool", "-change", d, "@rpath/" + name, cur], check=True, capture_output=True)
print(f"bundled {len(seen)} libraries")
PY
fi

echo "==> Signing"
codesign --force --deep -s - "$APP" >/dev/null
echo "==> Built $APP"

if [[ "${1:-}" == "--run" ]]; then
  open "$APP"
fi

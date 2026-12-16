#!/usr/bin/env bash
# Build Epidaurus.app: Rust media core (static lib) + Swift app.
#   app/build.sh            build
#   app/build.sh --run      build and launch
#   app/build.sh --bundle   copy FFmpeg/OpenSSL/VVdeC/ONNX Runtime dylibs into the app (portable build)
# Flags can be combined: app/build.sh --bundle --run
set -euo pipefail

BUNDLE=0
RUN=0
for arg in "$@"; do
  case "$arg" in
    --bundle) BUNDLE=1 ;;
    --run)    RUN=1 ;;
    *)        echo "Unknown option: $arg" >&2; exit 2 ;;
  esac
done

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
APP="$ROOT/app/build/Epidaurus.app"
BIN="$APP/Contents/MacOS/Epidaurus"
FFMPEG_PREFIX="${REALGAME_FFMPEG_PREFIX:-$ROOT/crates/ffmpeg/third_party/install}"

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
if [[ -n "${OPENSSL_ROOT_DIR:-}" ]]; then
  OPENSSL_PREFIX="$OPENSSL_ROOT_DIR"
elif [[ -d /opt/homebrew/opt/openssl@4 ]]; then
  OPENSSL_PREFIX=/opt/homebrew/opt/openssl@4
elif [[ -d /opt/homebrew/opt/openssl@3 ]]; then
  OPENSSL_PREFIX=/opt/homebrew/opt/openssl@3
else
  OPENSSL_PREFIX=/opt/homebrew
fi
TORRENT_LINK=(-L"$OPENSSL_PREFIX/lib" -lssl -lcrypto -lc++)

# Fraunhofer VVdeC (H.266) when the core was built with it.
VVDEC_PREFIX="${REALGAME_VVDEC_PREFIX:-/opt/homebrew/opt/vvdec}"
VVDEC_LINK=()
if [[ -f "$VVDEC_PREFIX/include/vvdec/vvdec.h" ]]; then
  VVDEC_LINK=(-L"$VVDEC_PREFIX/lib" -lvvdec)
fi

# ONNX Runtime (neural stereo-to-spatial upmix) when the core was built with it.
ORT_PREFIX="${REALGAME_ORT_PREFIX:-/opt/homebrew/opt/onnxruntime}"
ORT_LINK=()
if [[ -f "$ORT_PREFIX/include/onnxruntime/onnxruntime_c_api.h" ]]; then
  ORT_LINK=(-L"$ORT_PREFIX/lib" -lonnxruntime)
fi

# Put @executable_path/../Frameworks FIRST so bundled libraries always take priority
# over any host Homebrew installation.
RPATHS=(-Xlinker -rpath -Xlinker @executable_path/../Frameworks)
if [[ "$BUNDLE" -eq 0 ]]; then
  RPATHS+=(-Xlinker -rpath -Xlinker "$FFMPEG_PREFIX/lib")
  [[ ${#VVDEC_LINK[@]} -gt 0 ]] && RPATHS+=(-Xlinker -rpath -Xlinker "$VVDEC_PREFIX/lib")
  [[ ${#ORT_LINK[@]} -gt 0 ]]   && RPATHS+=(-Xlinker -rpath -Xlinker "$ORT_PREFIX/lib")
  RPATHS+=(-Xlinker -rpath -Xlinker "$OPENSSL_PREFIX/lib")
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
  -framework CoreVideo -framework VideoToolbox -framework Metal -framework AudioToolbox -framework CoreAudio \
  -framework QuartzCore -framework Accelerate -framework AVKit \
  -framework Security -framework SystemConfiguration -framework CoreFoundation \
  "$LIB" \
  -L"$FFMPEG_PREFIX/lib" -lavformat -lavcodec -lavutil -lswscale -lswresample \
  ${VVDEC_LINK[@]+"${VVDEC_LINK[@]}"} \
  ${ORT_LINK[@]+"${ORT_LINK[@]}"} \
  "${TORRENT_LINK[@]}" \
  "${RPATHS[@]}" \
  -o "$BIN" 2> >(grep -v 'built for newer version' >&2)

if [[ "$BUNDLE" -eq 1 ]]; then
  echo "==> Bundling dynamic libraries"
  python3 - "$APP" "$FFMPEG_PREFIX" "$OPENSSL_PREFIX" "$VVDEC_PREFIX" "$ORT_PREFIX" "$MACOSX_DEPLOYMENT_TARGET" <<'PY'
import os, re, shutil, subprocess, sys
app = sys.argv[1]
prefixes = [p for p in sys.argv[2:6] if p and os.path.isdir(p)]
deploy_target = tuple(int(x) for x in sys.argv[6].split("."))
fw = os.path.join(app, "Contents/Frameworks")
binary = os.path.join(app, "Contents/MacOS/Epidaurus")
search_dirs = []
for p in prefixes:
    for sub in ("lib", ""):
        d = os.path.join(p, sub) if sub else p
        if os.path.isdir(d) and d not in search_dirs:
            search_dirs.append(d)
if os.path.isdir("/opt/homebrew/lib") and "/opt/homebrew/lib" not in search_dirs:
    search_dirs.append("/opt/homebrew/lib")

def deps(path):
    out = subprocess.run(["otool", "-L", path], capture_output=True, text=True, check=True).stdout.splitlines()[1:]
    return [l.strip().split(" (")[0] for l in out]

def rpaths_of(path):
    out = subprocess.run(["otool", "-l", path], capture_output=True, text=True, check=True).stdout.splitlines()
    res = []
    for i, line in enumerate(out):
        if "cmd LC_RPATH" in line and i + 2 < len(out):
            m = re.search(r"path\s+(.+?)\s+\(offset", out[i + 2])
            if m:
                res.append(m.group(1))
    return res

def minos_of(path):
    out = subprocess.run(["otool", "-l", path], capture_output=True, text=True).stdout
    m = re.search(r"minos\s+(\d+\.\d+)", out)
    return m.group(1) if m else None

def resolve(d, cur):
    if d.startswith("@rpath/"):
        name = d[len("@rpath/"):]
        for sd in search_dirs:
            cand = os.path.join(sd, name)
            if os.path.exists(cand):
                return cand
        return None
    if d.startswith("@loader_path/"):
        cand = os.path.normpath(os.path.join(os.path.dirname(cur), d[len("@loader_path/"):]))
        return cand if os.path.exists(cand) else None
    return d if os.path.exists(d) else None

def is_non_system(d):
    if d.startswith("/System/") or d.startswith("/usr/lib/"):
        return False
    return d.startswith("/opt/homebrew") or d.startswith("@rpath/") or d.startswith("@loader_path/") or any(d.startswith(p) for p in prefixes)

todo, seen, higher_minos = [binary], set(), []
while todo:
    cur = todo.pop()
    for d in deps(cur):
        if not is_non_system(d):
            continue
        real = resolve(d, cur)
        if not real:
            print(f"warning: could not resolve {d} referenced by {cur}", file=sys.stderr)
            continue
        name = os.path.basename(real)
        dst = os.path.join(fw, name)
        if name not in seen:
            seen.add(name)
            shutil.copy2(os.path.realpath(real), dst)
            os.chmod(dst, 0o755)
            subprocess.run(["install_name_tool", "-id", "@rpath/" + name, dst], check=True, capture_output=True)
            for rp in rpaths_of(dst):
                if rp.startswith("/opt/homebrew") or any(rp.startswith(p) for p in prefixes):
                    subprocess.run(["install_name_tool", "-delete_rpath", rp, dst], capture_output=True)
            mo = minos_of(dst)
            if mo and tuple(int(x) for x in mo.split(".")[:2]) > deploy_target:
                higher_minos.append((name, mo))
            todo.append(dst)
        subprocess.run(["install_name_tool", "-change", d, "@rpath/" + name, cur], check=True, capture_output=True)

print(f"bundled {len(seen)} libraries")
if higher_minos:
    sample = ", ".join(f"{n} (minos {m})" for n, m in higher_minos[:5])
    print(f"warning: {len(higher_minos)} bundled dylibs exceed MACOSX_DEPLOYMENT_TARGET={sys.argv[6]}: {sample}", file=sys.stderr)
PY
fi

echo "==> Signing"
SIGN_ID="${CODESIGN_IDENTITY:--}"
SIGN_ARGS=(--force -s "$SIGN_ID")
if [[ "$SIGN_ID" != "-" ]]; then
  SIGN_ARGS+=(--options runtime --timestamp)
fi
# Sign nested frameworks inside-out before signing the app bundle (avoids deprecated --deep).
while IFS= read -r dylib; do
  codesign "${SIGN_ARGS[@]}" "$dylib" >/dev/null
done < <(find "$APP/Contents/Frameworks" -type f -name '*.dylib' | sort)
codesign "${SIGN_ARGS[@]}" "$APP" >/dev/null
echo "==> Built $APP"

if [[ "$RUN" -eq 1 ]]; then
  open "$APP"
fi

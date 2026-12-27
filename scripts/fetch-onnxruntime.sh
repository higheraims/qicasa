#!/usr/bin/env bash
# scripts/fetch-onnxruntime.sh - download Microsoft's official ONNX Runtime
# (x64, CPU) into third_party/onnxruntime/.
#
# Windows, Linux and Intel Mac builds of qicasa load it at run time
# (core/Cargo.toml says why), and the packages ship it with the executable;
# the packaging scripts copy it from here. `cargo run` and `cargo test` find it
# here through QICASA_ORT_DIR, which .cargo/config.toml sets. Apple Silicon
# Macs don't need this.
#
# Intel Macs get 1.23.2, the last release Microsoft built for them.
#
# Usage:
#   ./scripts/fetch-onnxruntime.sh [windows|linux|macos-x64]
#
# The platform defaults to the one this runs on. Fetching windows and linux
# is fine; they sit side by side. macos-x64 is a different version, so it
# replaces them (and they replace it). Idempotent: nothing is fetched when the pinned version is
# already there. Each download is checked against the SHA-256 GitHub publishes
# for it.

set -euo pipefail

platform="${1:-}"
if [[ -z "$platform" ]]; then
  case "$(uname -s)/$(uname -m)" in
    Linux/*) platform=linux ;;
    MINGW*|MSYS*|CYGWIN*) platform=windows ;;
    Darwin/x86_64) platform=macos-x64 ;;
    *) echo "no official ONNX Runtime needed on $(uname -s) $(uname -m)" >&2; exit 0 ;;
  esac
fi
VERSION="1.28.2"
case "$platform" in
  windows)
    NAME="onnxruntime-win-x64-$VERSION"; EXT=zip
    SHA256="c4eedd29489d5feca21866d054638416f3655bf6b18851b3b6b85c8313e95c35"
    LIB=onnxruntime.dll; MEMBER=lib/onnxruntime.dll ;;
  linux)
    NAME="onnxruntime-linux-x64-$VERSION"; EXT=tgz
    SHA256="d7209b8751b27b862b0c76332c2e20e203396edb5dab700ecf4bb485cf147415"
    # Named by its soname; the archive's libonnxruntime.so.1 is a symlink.
    LIB=libonnxruntime.so.1; MEMBER="lib/libonnxruntime.so.$VERSION" ;;
  macos-x64)
    VERSION="1.23.2"
    NAME="onnxruntime-osx-x86_64-$VERSION"; EXT=tgz
    SHA256="d10359e16347b57d9959f7e80a225a5b4a66ed7d7e007274a15cae86836485a6"
    # The archive's libonnxruntime.dylib is a symlink to this.
    LIB=libonnxruntime.dylib; MEMBER="lib/libonnxruntime.$VERSION.dylib" ;;
  *) echo "usage: $0 [windows|linux|macos-x64]" >&2; exit 2 ;;
esac
URL="https://github.com/microsoft/onnxruntime/releases/download/v$VERSION/$NAME.$EXT"

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$REPO_ROOT/third_party/onnxruntime"

if [[ -f "$DEST/$LIB" && "$(cat "$DEST/VERSION" 2>/dev/null)" == "$VERSION" ]]; then
  echo "ok: ONNX Runtime $VERSION ($platform) already in $DEST"
  exit 0
fi

# extract ZIP DIR MEMBER...: unzip where there is one. Git for Windows has no unzip, but
# Windows 10+ ships bsdtar as System32\tar.exe, which reads zip files (Git Bash's
# own tar is GNU tar, which does not).
extract() {
  local zip="$1" dir="$2"
  shift 2
  if command -v unzip >/dev/null; then
    unzip -q "$zip" "$@" -d "$dir"
  elif [[ -n "${SYSTEMROOT:-${WINDIR:-}}" ]] && command -v cygpath >/dev/null; then
    "$(cygpath -u "${SYSTEMROOT:-$WINDIR}")/System32/tar.exe" -xf "$zip" -C "$dir" "$@"
  else
    echo "need unzip to extract $zip" >&2
    exit 1
  fi
}

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

echo "fetching $NAME.$EXT..."
curl -fL --progress-bar -o "$work/ort.$EXT" "$URL"
have="$(sha256 "$work/ort.$EXT")"
if [[ "$have" != "$SHA256" ]]; then
  echo "checksum mismatch for $NAME.$EXT: got $have, want $SHA256" >&2
  exit 1
fi
files=("$MEMBER" LICENSE ThirdPartyNotices.txt)
if [[ "$EXT" == zip ]]; then
  extract "$work/ort.zip" "$work" "${files[@]/#/$NAME/}"
else
  tar -xzf "$work/ort.tgz" -C "$work" "${files[@]/#/$NAME/}"
fi

# A different version's files go; the other platform's library stays if it
# is this version.
if [[ "$(cat "$DEST/VERSION" 2>/dev/null)" != "$VERSION" ]]; then
  rm -rf "$DEST"
fi
mkdir -p "$DEST"
cp "$work/$NAME/$MEMBER" "$DEST/$LIB"
cp "$work/$NAME/LICENSE" "$work/$NAME/ThirdPartyNotices.txt" "$DEST/"
echo "$VERSION" > "$DEST/VERSION"
echo "ok: ONNX Runtime $VERSION ($platform) in $DEST"

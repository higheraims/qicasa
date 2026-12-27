#!/usr/bin/env bash
# scripts/package-macos.sh - build qicasa.app for the Mac this runs on and zip it
# into dist/qicasa-<version>-macos-<arch>.zip.
#
#   scripts/package-macos.sh [--no-build]
#
# Needs the face models (fetch-models.sh) and the GeoNames tables
# (fetch-geonames.sh). On Apple Silicon ONNX Runtime is linked into the binary
# (core/Cargo.toml), so the bundle holds only the executable, Info.plist and
# the icon. On Intel the bundle also carries Microsoft's ONNX Runtime 1.23.2
# in Contents/Frameworks (fetch-onnxruntime.sh), which needs macOS 13.4, so
# that build asks for 13.4 where the Apple Silicon one asks for 11.0.
#
# The app is signed ad hoc, not with a Developer ID, and is not notarized. A
# copy downloaded through a browser is quarantined and Gatekeeper refuses to
# open it; `xattr -dr com.apple.quarantine qicasa.app` clears that.
set -euo pipefail

build=1
[[ "${1:-}" == --no-build ]] && build=0

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target="${CARGO_TARGET_DIR:-$root/target}"
app_id="net.higheraims.qicasa"

field() { sed -n "/^\[$2\]/,/^\[/s/^$3 = \(\[\)\{0,1\}\"\([^\"]*\)\".*/\2/p" "$1" | head -1; }
version="$(field "$root/Cargo.toml" workspace.package version)"
[[ -n "$version" ]] || { echo "cannot read the version from Cargo.toml" >&2; exit 1; }

case "$(uname -m)" in
  arm64) arch=arm64; min_os=11.0 ;;
  x86_64) arch=x64; min_os=13.4 ;;
  *) echo "unknown architecture $(uname -m)" >&2; exit 1 ;;
esac

[[ -f "$root/core/data/cities1000.txt" ]] || { echo "no GeoNames tables: run scripts/fetch-geonames.sh" >&2; exit 1; }
ort="$root/third_party/onnxruntime/libonnxruntime.dylib"
if [[ "$arch" == x64 && ! -f "$ort" ]]; then
  echo "no $ort: run scripts/fetch-onnxruntime.sh" >&2; exit 1
fi

if [[ "$build" == 1 ]]; then
  (cd "$root" && cargo build --release --locked -p qicasa)
fi
bin="$target/release/qicasa"
[[ -x "$bin" ]] || { echo "no release binary at $bin" >&2; exit 1; }

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
app="$work/qicasa.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "$bin" "$app/Contents/MacOS/qicasa"
strip -x "$app/Contents/MacOS/qicasa"
if [[ "$arch" == x64 ]]; then
  # faces/engine.rs looks for it here, beside MacOS/.
  mkdir "$app/Contents/Frameworks"
  install -m 755 "$ort" "$app/Contents/Frameworks/"
  codesign --force --sign - "$app/Contents/Frameworks/libonnxruntime.dylib"
  echo "Bundled ONNX Runtime $(cat "$root/third_party/onnxruntime/VERSION")"
fi

# The icon set iconutil wants: 16 to 512 points, each at 1x and 2x, scaled down
# from the 512 px icon (so 512@2x is the 512 px image, not upscaled).
iconset="$work/qicasa.iconset"
mkdir "$iconset"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" "$root/icons/icon.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2)); (( double > 512 )) && double=512
  sips -z "$double" "$double" "$root/icons/icon.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/qicasa.icns"

cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>qicasa</string>
  <key>CFBundleDisplayName</key><string>qicasa</string>
  <key>CFBundleIdentifier</key><string>$app_id</string>
  <key>CFBundleExecutable</key><string>qicasa</string>
  <key>CFBundleIconFile</key><string>qicasa</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>$min_os</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.photography</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF

# Apple Silicon will not run an unsigned arm64 binary; an ad hoc signature is
# enough for that. Signing the bundle needs the dylib signed first (above).
codesign --force --sign - "$app"

mkdir -p "$root/dist"
out="$root/dist/qicasa-$version-macos-$arch.zip"
rm -f "$out"
# ditto keeps the bundle's symlinks, permissions and signature intact; zip does not.
ditto -c -k --keepParent "$app" "$out"
echo "ok: $out"

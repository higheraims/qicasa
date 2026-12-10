#!/usr/bin/env bash
# Build the release qicasa and install it for the current user: the binary
# and ONNX Runtime in ~/.local/lib/qicasa with a link in ~/.local/bin, icons
# and desktop file under ~/.local/share.
#
#   scripts/install.sh [--dry-run] [--no-build]
#
# --dry-run  print what would happen, change nothing (no build, no writes)
# --no-build install the release binary already in target/
#
# The binary is copied rather than run from target/: a `cargo clean` or a
# rebuild in progress then cannot break the launcher, and the desktop file's
# Exec= can be a stable absolute path. It loads ONNX Runtime from beside
# itself (the link is resolved first), so the two live together and
# scripts/fetch-onnxruntime.sh must have run.
set -euo pipefail

dry=0
build=1
for arg in "$@"; do
  case "$arg" in
    --dry-run) dry=1 ;;
    --no-build) build=0 ;;
    -h|--help) sed -n '2,12p' "$0"; exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
share="${XDG_DATA_HOME:-$HOME/.local/share}"
lib_dir="$HOME/.local/lib/qicasa"
ort_lib="$root/third_party/onnxruntime/libonnxruntime.so.1"
app_id="net.higheraims.qicasa"
target="${CARGO_TARGET_DIR:-$root/target}"
built="$target/release/qicasa"
bin="$bin_dir/qicasa"
desktop_dir="$share/applications"

# source icon, installed size
icons=(
  "32x32.png 32x32"
  "128x128.png 128x128"
  "128x128@2x.png 256x256"
  "icon.png 512x512"
)

run() {
  if [ "$dry" = 1 ]; then
    echo "would run: $*"
  else
    "$@"
  fi
}

if [ "$build" = 1 ]; then
  # A release build of the whole dependency tree can use several GB.
  avail_gb="$(free -g | awk '/^Mem:/ {print $7}')"
  echo "available memory: ${avail_gb} GB"
  if [ "$dry" = 0 ] && [ "$avail_gb" -lt 4 ]; then
    echo "under 4 GB available; close something and retry" >&2
    exit 1
  fi
  if [ "$dry" = 1 ]; then
    echo "would run: (cd $root && CARGO_BUILD_JOBS=4 cargo build --release -p qicasa)"
  else
    (cd "$root" && CARGO_BUILD_JOBS=4 cargo build --release -p qicasa)
  fi
fi

if [ "$dry" = 0 ] && [ ! -x "$built" ]; then
  echo "no release binary at $built" >&2
  exit 1
fi
if [ "$dry" = 0 ] && [ ! -f "$ort_lib" ]; then
  echo "no $ort_lib: run scripts/fetch-onnxruntime.sh" >&2
  exit 1
fi

run install -d "$lib_dir" "$bin_dir"
run install -m 755 "$built" "$lib_dir/qicasa"
run install -m 755 "$ort_lib" "$lib_dir/"
# Replaces the plain binary earlier versions of this script put here.
run ln -sfn "$lib_dir/qicasa" "$bin"

for entry in "${icons[@]}"; do
  read -r src size <<<"$entry"
  dir="$share/icons/hicolor/$size/apps"
  run install -d "$dir"
  run install -m 644 "$root/icons/$src" "$dir/$app_id.png"
done
# The SVG as well, so the icon stays sharp at sizes between the PNGs.
run install -d "$share/icons/hicolor/scalable/apps"
run install -m 644 "$root/icons/qicasa.svg" "$share/icons/hicolor/scalable/apps/$app_id.svg"

run install -d "$desktop_dir"
template="$root/packaging/$app_id.desktop"
if [ "$dry" = 1 ]; then
  echo "would write: $desktop_dir/$app_id.desktop (from $template, Exec=$bin)"
else
  sed "s|@BIN@|$bin|" "$template" >"$desktop_dir/$app_id.desktop"
fi

if command -v update-desktop-database >/dev/null; then
  run update-desktop-database "$desktop_dir"
fi
if command -v gtk-update-icon-cache >/dev/null; then
  # GTK apps read this cache; KDE does not. Another app's icon with an odd
  # file name can make it fail, and that should not fail the install.
  run gtk-update-icon-cache -f -t "$share/icons/hicolor" ||
    echo "warning: GTK icon cache not refreshed; the install is otherwise complete" >&2
fi

echo "done: $bin"

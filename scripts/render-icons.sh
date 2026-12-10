#!/usr/bin/env bash
# Redraw the PNG app icons in icons/ from icons/qicasa.svg.
#
#   scripts/render-icons.sh
#
# Run it after editing the SVG, then commit the PNGs. The egui window embeds
# 128x128@2x.png and scripts/install.sh installs all four, so the names and
# sizes here must match the icon list there. Also writes icons/qicasa.ico (16, 32,
# 48 and 256 px, PNG-compressed entries), which egui/build.rs embeds in the Windows
# exe. Needs rsvg-convert (librsvg2-tools) and python3.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
src="$root/icons/qicasa.svg"

command -v rsvg-convert >/dev/null || { echo "rsvg-convert not found; install librsvg2-tools" >&2; exit 1; }

# output name, size in pixels
for entry in "32x32.png 32" "128x128.png 128" "128x128@2x.png 256" "icon.png 512"; do
  read -r name size <<<"$entry"
  rsvg-convert --width "$size" --height "$size" --keep-aspect-ratio "$src" --output "$root/icons/$name"
  echo "wrote icons/$name (${size}px)"
done

# Windows icon: one PNG per size, packed into an .ico container (PNG entries are
# valid since Windows Vista; 256 px is stored as width/height 0 in the directory).
command -v python3 >/dev/null || { echo "python3 not found; needed for qicasa.ico" >&2; exit 1; }
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
sizes="16 32 48 256"
for size in $sizes; do
  rsvg-convert --width "$size" --height "$size" --keep-aspect-ratio "$src" --output "$tmp/$size.png"
done
python3 - "$tmp" "$root/icons/qicasa.ico" $sizes <<'PY'
import struct, sys
tmp, out, sizes = sys.argv[1], sys.argv[2], [int(n) for n in sys.argv[3:]]
pngs = [open(f"{tmp}/{n}.png", "rb").read() for n in sizes]
offset = 6 + 16 * len(sizes)
head, body = struct.pack("<HHH", 0, 1, len(sizes)), b""
for n, png in zip(sizes, pngs):
    head += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(png), offset + len(body))
    body += png
open(out, "wb").write(head + body)
PY
echo "wrote icons/qicasa.ico ($sizes px)"

#!/usr/bin/env bash
# scripts/fetch-geonames.sh - download the GeoNames tables that build.rs
# compiles into the offline place-name lookup:
# cities1000 (every place with 1,000+ people) and the admin1 names.
# CC BY 4.0, https://www.geonames.org/ -- attribution lives in About.
#
# Usage:
#   ./scripts/fetch-geonames.sh
#
# Optional: the build works without these (place names are then disabled),
# so unlike fetch-models.sh a missing file is a warning, not an error.
# Idempotent: present files are left alone; delete one to re-fetch it.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DATA_DIR="$REPO_ROOT/core/data"
BASE_URL="https://download.geonames.org/export/dump"

mkdir -p "$DATA_DIR"
cd "$DATA_DIR"

# extract ZIP MEMBER: unzip where there is one. Git for Windows has no unzip, but
# Windows 10+ ships bsdtar as System32\tar.exe, which reads zip files (Git Bash's
# own tar is GNU tar, which does not).
extract() {
  if command -v unzip >/dev/null; then
    unzip -o -q "$1" "$2"
  elif [[ -n "${SYSTEMROOT:-${WINDIR:-}}" ]] && command -v cygpath >/dev/null; then
    "$(cygpath -u "${SYSTEMROOT:-$WINDIR}")/System32/tar.exe" -xf "$1" "$2"
  else
    echo "need unzip to extract $1" >&2
    exit 1
  fi
}

if [[ ! -f cities1000.txt ]]; then
  echo "fetching cities1000.zip..."
  curl -fL --progress-bar -o cities1000.zip "$BASE_URL/cities1000.zip"
  extract cities1000.zip cities1000.txt
  rm -f cities1000.zip
fi
echo "ok: cities1000.txt ($(wc -l < cities1000.txt) places)"

if [[ ! -f admin1CodesASCII.txt ]]; then
  echo "fetching admin1CodesASCII.txt..."
  curl -fL --progress-bar -o admin1CodesASCII.txt "$BASE_URL/admin1CodesASCII.txt"
fi
echo "ok: admin1CodesASCII.txt ($(wc -l < admin1CodesASCII.txt) regions)"

echo "geonames ready in $DATA_DIR (rebuild to embed: cargo build)"

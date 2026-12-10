#!/usr/bin/env bash
# scripts/fetch-models.sh - download the two ONNX face models into
# core/models/.
#
# Usage:
#   ./scripts/fetch-models.sh
#
# Idempotent: a file already present with the right SHA-256 is left
# alone, and a download that doesn't match is rejected. A present file
# that doesn't match (partial, corrupt or swapped) is re-fetched.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MODELS_DIR="$REPO_ROOT/core/models"
BASE_URL="https://media.githubusercontent.com/media/opencv/opencv_zoo/main/models"

mkdir -p "$MODELS_DIR"

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

fetch_one() {
  local name="$1" url="$2" want_sha="$3"
  local dest="$MODELS_DIR/$name"

  if [[ -f "$dest" ]]; then
    if [[ "$(sha256 "$dest")" == "$want_sha" ]]; then
      echo "ok: $name already present"
      return
    fi
    echo "warn: $name present but its checksum is wrong, re-fetching"
  fi

  echo "fetching $name..."
  curl -fL --progress-bar -o "$dest.tmp" "$url"

  local got_sha
  got_sha="$(sha256 "$dest.tmp")"
  if [[ "$got_sha" != "$want_sha" ]]; then
    rm -f "$dest.tmp"
    echo "error: $name checksum mismatch: got $got_sha, want $want_sha" >&2
    exit 1
  fi

  mv "$dest.tmp" "$dest"
  echo "ok: $name"
}

fetch_one \
  "face_detection_yunet_2023mar.onnx" \
  "$BASE_URL/face_detection_yunet/face_detection_yunet_2023mar.onnx" \
  8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4

fetch_one \
  "face_recognition_sface_2021dec.onnx" \
  "$BASE_URL/face_recognition_sface/face_recognition_sface_2021dec.onnx" \
  0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79

echo "models ready in $MODELS_DIR"

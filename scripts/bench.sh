#!/usr/bin/env bash
# scripts/bench.sh — build and run the qicasa scan-pipeline benchmark.
#
# Usage:
#   ./scripts/bench.sh [--full]
#
#   --full   Generate a 50k-file synthetic library (slow) instead of the
#            default 5k.
#
# The synthetic library is written to /tmp/qicasa-synth-{5k|50k} and is
# reused on subsequent runs (delete the directory to regenerate).
#
# Safety: the bench binary is strictly read-only with respect to any
# library directory it is pointed at.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
WORKSPACE="$REPO_ROOT"

COUNT=5000
FOLDERS=100
LABEL="5k"

for arg in "$@"; do
  case "$arg" in
    --full)
      COUNT=50000
      FOLDERS=300
      LABEL="50k"
      ;;
    *)
      echo "unknown flag: $arg" >&2
      exit 1
      ;;
  esac
done

SYNTH_DIR="/tmp/qicasa-synth-${LABEL}"

# ── Build ─────────────────────────────────────────────────────────────────────
echo "==> Building genlib and bench (release)..."
(cd "$WORKSPACE" && cargo build --release --bin genlib --bin bench)

GENLIB="$WORKSPACE/target/release/genlib"
BENCH="$WORKSPACE/target/release/bench"

# ── Generate synthetic library ────────────────────────────────────────────────
if [ -d "$SYNTH_DIR" ]; then
  EXISTING=$(find "$SYNTH_DIR" -type f -name "*.jpg" | wc -l)
  echo "==> Synthetic library already exists at $SYNTH_DIR ($EXISTING files); skipping generation."
  echo "    Delete the directory to regenerate."
else
  echo "==> Generating ${LABEL} synthetic library at $SYNTH_DIR ..."
  "$GENLIB" "$SYNTH_DIR" --count "$COUNT" --folders "$FOLDERS"
fi

# ── Run benchmark ─────────────────────────────────────────────────────────────
echo "==> Running benchmark against $SYNTH_DIR ..."
"$BENCH" "$SYNTH_DIR"

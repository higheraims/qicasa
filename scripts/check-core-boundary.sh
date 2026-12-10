#!/usr/bin/env bash
# scripts/check-core-boundary.sh - fail if qicasa-core depends on a UI toolkit.
#
# Usage:
#   ./scripts/check-core-boundary.sh
#
# qicasa-core (core/) holds everything except the front end, so
# that any front end can be built on it. Any UI crate in its normal
# dependency tree, direct or transitive, breaks that. Exits 1 and lists the
# offending crates if one is found.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

found="$(cargo tree -p qicasa-core -e normal --prefix none | grep -E '^(egui|eframe|epaint|winit|glow)[ -]' | sort -u || true)"
if [ -n "$found" ]; then
    echo "qicasa-core depends on a UI crate:" >&2
    echo "$found" >&2
    echo "Run 'cargo tree -p qicasa-core -i <crate>' to see which dependency pulls it in." >&2
    exit 1
fi
echo "qicasa-core has no UI dependency."

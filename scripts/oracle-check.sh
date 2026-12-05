#!/usr/bin/env bash
# Usage: scripts/oracle-check.sh <base-oracle-binary> <snapshot>
# Correctness gate for engine changes: runs examples/oracle built at a base commit and at the
# working tree over the same snapshot (load, observe, observe_neg, retract, install, clock,
# what_if, uninstall, save) and requires every phase dump to be byte-identical.
set -eu
BASE_BIN=$1; SNAP=$2; ROOT=$(git rev-parse --show-toplevel); W=$(mktemp -d)
trap 'rm -rf "$W"' EXIT
(cd "$ROOT" && cargo build -q --release --features mcp --example oracle)
"$BASE_BIN" "$SNAP" "$W/out-base"
"$ROOT/target/release/examples/oracle" "$SNAP" "$W/out-new"
ok=1
for f in "$W"/out-base/*.txt; do
  cmp -s "$f" "$W/out-new/$(basename "$f")" || { ok=0; echo "DIFF $(basename "$f")"; diff "$f" "$W/out-new/$(basename "$f")" | head -8; }
done
[ $ok = 1 ] && echo "ORACLE: all phases byte-identical to base" || exit 1

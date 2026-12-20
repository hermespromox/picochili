#!/usr/bin/env bash
# Phase 0 host QA smoke gate (not the full Q02 100-turn/5-minute workload).
# Replays all golden fixtures, measures an 8 MiB synthetic workload inside a
# fresh 32 MiB cgroup v2 group with swap disabled, runs the OOM negative
# control, and emits the dependency/linkage inventory.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
: "${CARGO_TARGET_DIR:=$ROOT/target}"
export CARGO_TARGET_DIR
OUT_DIR="${QA_OUT_DIR:-$ROOT/target/qa-out}"
mkdir -p "$OUT_DIR"

cargo build --locked --manifest-path "$ROOT/Cargo.toml" -p xtask
XT="$CARGO_TARGET_DIR/debug/xtask"

echo "== replay golden fixtures"
count=0
for fixture in "$ROOT"/fixtures/golden/*.json; do
    name="$(basename "$fixture" .json)"
    if "$XT" replay "$fixture" > "$OUT_DIR/replay-$name.json"; then
        count=$((count + 1))
    else
        echo "FAIL replay $fixture; see $OUT_DIR/replay-$name.json" >&2
        exit 1
    fi
done
echo "replayed $count fixtures: all passed"

echo "== cgroup measurement smoke (8 MiB workload, memory.max=33554432, swap.max=0)"
if ! "$XT" cgroup -- "$XT" __workload 8 1500 > "$OUT_DIR/cgroup-smoke.json"; then
    echo "FAIL cgroup smoke; see $OUT_DIR/cgroup-smoke.json" >&2
    exit 1
fi

echo "== negative control (64 MiB allocation inside 32 MiB cgroup, must be OOM-killed)"
if ! "$XT" negative-control > "$OUT_DIR/negative-control.json"; then
    echo "FAIL negative control; see $OUT_DIR/negative-control.json" >&2
    exit 1
fi

echo "== inventory"
if ! "$XT" inventory > "$OUT_DIR/inventory.json"; then
    echo "FAIL inventory; see $OUT_DIR/inventory.json" >&2
    exit 1
fi

python3 - "$OUT_DIR" <<'PY'
import json
import pathlib
import sys

out = pathlib.Path(sys.argv[1])
cg = json.loads((out / "cgroup-smoke.json").read_text())
neg = json.loads((out / "negative-control.json").read_text())
inv = json.loads((out / "inventory.json").read_text())

assert cg["verdict"]["ok"], cg["verdict"]
assert neg["verdict"]["passed"], neg["verdict"]
assert inv["verdict"]["ok"], inv["verdict"]

fm = cg["measurement"]["final_metrics"]
print("cgroup peak bytes:", fm["memory_peak_bytes"])
print("cgroup swap current bytes:", fm["memory_swap_current_bytes"])
print("negative control oom_kill:", neg["verdict"]["oom_kill_count"])
print("negative control reason:", neg["verdict"]["reason"])
print("built binaries inventoried:", inv["verdict"]["built_binaries_found"])
print("all Phase 0 smoke gates passed; raw reports in", out)
PY

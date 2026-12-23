#!/usr/bin/env bash
# Reproducible cross-project benchmark: PicoChili vs closest release artifacts
# of PicoClaw, OpenClaw, Hermes Agent and ZeroClaw, measured on the same host
# with the same process-timing / VmRSS methodology as scripts/bench.sh.
#
# Downloads pinned artifacts into a scratch directory (default:
# ./compbench by default, or $COMPBENCH_DIR), installs isolated runtimes/state,
# measures, and prints a markdown table. Existing downloads/installs are
# reused, so re-running is idempotent. Refuses to run with less than 1 GiB
# free disk space.
#
# Environment overrides:
#   COMPBENCH_DIR      artifact/install scratch directory
#   COMPBENCH_OUT_DIR  raw output/log directory (default: $COMPBENCH_DIR/out)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="${COMPBENCH_DIR:-$PWD/compbench}"
OUT="${COMPBENCH_OUT_DIR:-$ROOT/out}"
WORK="$ROOT/work"
PICOCHILI_TAG="v0.2.0"
PICOCLAW_TAG="v0.3.1"
ZEROCLAW_TAG="v0.9.1"
OPENCLAW_VERSION="2026.12.18"
HERMES_TAG="v1.0.8"
NODE_VERSION="v24.24.0"

PICOCHILI_URL="https://github.com/hermespromox/picochili/releases/download/${PICOCHILI_TAG}/picochili-x86_64-unknown-linux-musl"
PICOCHILI_SUMS_URL="https://github.com/hermespromox/picochili/releases/download/${PICOCHILI_TAG}/SHA256SUMS"
PICOCLAW_URL="https://github.com/sipeed/picoclaw/releases/download/${PICOCLAW_TAG}/picoclaw_Linux_x86_64.tar.gz"
ZEROCLAW_URL="https://github.com/zeroclaw-labs/zeroclaw/releases/download/${ZEROCLAW_TAG}/zeroclaw-x86_64-unknown-linux-musl.tar.gz"
HERMES_URL="https://codeload.github.com/NousResearch/hermes-agent/tar.gz/refs/tags/${HERMES_TAG}"
NODE_URL="https://nodejs.org/dist/${NODE_VERSION}/node-${NODE_VERSION}-linux-x64.tar.xz"

say() { echo "$*" >&2; }
die() { echo "error: $*" >&2; exit 1; }

require_free() {
  local need_kb="$1"
  local avail_kb
  avail_kb="$(df -Pk "$ROOT" | awk 'NR==2 {print $4}')"
  if [[ -z "$avail_kb" || "$avail_kb" -lt "$need_kb" ]]; then
    die "refusing to run: less than $((need_kb / 1048576)) GiB free on the scratch filesystem (${avail_kb:-0} KiB available)"
  fi
}

for tool in curl python3 uv; do
  command -v "$tool" >/dev/null 2>&1 || die "required tool not found: $tool"
done

mkdir -p "$ROOT" "$OUT/logs" "$WORK"
# Hard safety floor required by the benchmark policy: refuse under 1 GiB free.
require_free 1048576

fetch() {
  local url="$1" dest="$2"
  if [[ ! -s "$dest" ]]; then
    say "downloading $url"
    curl -fsSL --retry 3 -o "$dest.part" "$url"
    mv "$dest.part" "$dest"
  fi
}

# --- PicoChili v0.2.0 release binary --------------------------------------
PICO_DIR="$ROOT/picochili"
PICO_BIN="$PICO_DIR/picochili-x86_64-unknown-linux-musl"
mkdir -p "$PICO_DIR"
fetch "$PICOCHILI_URL" "$PICO_BIN"
fetch "$PICOCHILI_SUMS_URL" "$PICO_DIR/SHA256SUMS"
(cd "$PICO_DIR" && grep -E '  picochili-x86_64-unknown-linux-musl$' SHA256SUMS | sha256sum -c -) >/dev/null 2>&1 \
  || die "PicoChili SHA-256 verification failed"
chmod +x "$PICO_BIN"

# --- PicoClaw v0.3.1 ------------------------------------------------------
PC_DIR="$ROOT/picoclaw"
mkdir -p "$PC_DIR"
if [[ ! -x "$PC_DIR/picoclaw" ]]; then
  fetch "$PICOCLAW_URL" "$PC_DIR/picoclaw_Linux_x86_64.tar.gz"
  tar -xzf "$PC_DIR/picoclaw_Linux_x86_64.tar.gz" -C "$PC_DIR"
  chmod +x "$PC_DIR/picoclaw" "$PC_DIR/picoclaw-launcher"
fi
rm -f "$PC_DIR/picoclaw_Linux_x86_64.tar.gz"

# --- ZeroClaw v0.9.1 ------------------------------------------------------
ZC_DIR="$ROOT/zeroclaw"
mkdir -p "$ZC_DIR"
if [[ ! -x "$ZC_DIR/zeroclaw" ]]; then
  fetch "$ZEROCLAW_URL" "$ZC_DIR/zeroclaw-x86_64-unknown-linux-musl.tar.gz"
  tar -xzf "$ZC_DIR/zeroclaw-x86_64-unknown-linux-musl.tar.gz" -C "$ZC_DIR"
  chmod +x "$ZC_DIR/zeroclaw" "$ZC_DIR/zerocode" "$ZC_DIR/zerorelay"
fi
rm -f "$ZC_DIR/zeroclaw-x86_64-unknown-linux-musl.tar.gz"

# --- Node.js v24.24.0 runtime floor for OpenClaw --------------------------
NODE_ROOT="$ROOT/node/node-${NODE_VERSION}-linux-x64"
if [[ ! -x "$NODE_ROOT/bin/node" ]]; then
  mkdir -p "$ROOT/node"
  fetch "$NODE_URL" "$ROOT/node/node-${NODE_VERSION}-linux-x64.tar.xz"
  tar -xJf "$ROOT/node/node-${NODE_VERSION}-linux-x64.tar.xz" -C "$ROOT/node"
  rm -f "$ROOT/node/node-${NODE_VERSION}-linux-x64.tar.xz"
fi
NODE_BIN="$NODE_ROOT/bin"

# --- OpenClaw 2026.12.18 via npm into a local prefix ----------------------
OC_DIR="$ROOT/openclaw/app"
if [[ ! -x "$OC_DIR/node_modules/.bin/openclaw" ]]; then
  require_free 1048576
  mkdir -p "$OC_DIR"
  say "installing openclaw@${OPENCLAW_VERSION} with npm --prefix $OC_DIR"
  (
    export PATH="$NODE_BIN:$PATH"
    export npm_config_cache="$ROOT/npm-cache"
    rm -rf "$ROOT/npm-cache"
    npm install --prefix "$OC_DIR" --no-fund --no-audit --loglevel=warn "openclaw@${OPENCLAW_VERSION}"
  ) > "$OUT/logs/openclaw-npm-install.log" 2>&1 || die "npm install openclaw failed (see $OUT/logs/openclaw-npm-install.log)"
  rm -rf "$ROOT/npm-cache"
fi
OC_BIN="$OC_DIR/node_modules/.bin/openclaw"

# --- Hermes Agent v1.0.8 (editable install; wheel/sdist builds are blocked
# by the project's setup.py, which directs developers to an editable install)
H_DIR="$ROOT/hermes"
if [[ ! -x "$H_DIR/venv/bin/hermes" || ! -f "$H_DIR/src/pyproject.toml" ]]; then
  require_free 1048576
  if [[ ! -f "$H_DIR/src/pyproject.toml" ]]; then
    mkdir -p "$H_DIR/src"
    fetch "$HERMES_URL" "$H_DIR/src.tar.gz"
    tar -xzf "$H_DIR/src.tar.gz" -C "$H_DIR/src" --strip-components=1
    rm -f "$H_DIR/src.tar.gz"
  fi
  if [[ ! -x "$H_DIR/venv/bin/python" ]]; then
    rm -rf "$H_DIR/venv"
    uv venv --python 3.14 "$H_DIR/venv" > "$OUT/logs/hermes-install.log" 2>&1 || die "uv venv failed"
  fi
  say "installing hermes-agent ${HERMES_TAG} editable into $H_DIR/venv"
  uv pip install --python "$H_DIR/venv/bin/python" -e "$H_DIR/src" >> "$OUT/logs/hermes-install.log" 2>&1 \
    || die "uv pip install hermes-agent failed (see $OUT/logs/hermes-install.log)"
fi
HERMES_BIN="$H_DIR/venv/bin/hermes"
PYREAL="$(readlink -f "$H_DIR/venv/bin/python")"
PYROOT="$(dirname "$(dirname "$PYREAL")")"

# --- sizes / versions / metadata ------------------------------------------
PICOCHILI_SIZE="$(stat -c %s "$PICO_BIN")"
PICOCLAW_SIZE="$(stat -c %s "$PC_DIR/picoclaw")"
ZEROCLAW_SIZE="$(stat -c %s "$ZC_DIR/zeroclaw")"
OPENCLAW_FOOTPRINT="$(du -sb "$OC_DIR" | awk '{print $1}')"
OPENCLAW_NODE_MODULES="$(du -sb "$OC_DIR/node_modules" | awk '{print $1}')"
NODE_FOOTPRINT="$(du -sb "$NODE_ROOT" | awk '{print $1}')"
# Remove runtime-generated bytecode caches so the footprint reflects the
# installed tree (fresh editable install: venv + source checkout), not artifacts
# of these measurements. Hermes regenerates __pycache__ on first import.
find "$H_DIR" -type d -name __pycache__ -prune -exec rm -rf {} + 2>/dev/null || true
HERMES_VENV="$(du -sb "$H_DIR/venv" | awk '{print $1}')"
HERMES_SRC="$(du -sb "$H_DIR/src" | awk '{print $1}')"
HERMES_FOOTPRINT=$((HERMES_VENV + HERMES_SRC))
PYTHON_FOOTPRINT="$(du -sb "$PYROOT" | awk '{print $1}')"
PICOCLAW_EXTRACTED="$(du -sb "$PC_DIR" | awk '{print $1}')"
ZEROCLAW_EXTRACTED="$(du -sb "$ZC_DIR" | awk '{print $1}')"

PICOCHILI_SHA="$(sha256sum "$PICO_BIN" | awk '{print $1}')"
PICOCLAW_SHA="$(sha256sum "$PC_DIR/picoclaw" | awk '{print $1}')"
ZEROCLAW_SHA="$(sha256sum "$ZC_DIR/zeroclaw" | awk '{print $1}')"
PICOCHILI_VERSION_TEXT="$("$PICO_BIN" --version 2>&1 | head -n 1)"
PICOCLAW_VERSION_TEXT="$("$PC_DIR/picoclaw" version 2>&1 | tr -d '\r' | grep -E 'picoclaw [0-9]+\.[0-9]+\.[0-9]+|Build:|Go:' | sed 's/^ *//' | paste -sd ' ' -)"
ZEROCLAW_VERSION_TEXT="$("$ZC_DIR/zeroclaw" --version 2>&1 | head -n 1)"
OPENCLAW_VERSION_TEXT="$(export PATH="$NODE_BIN:$PATH"; export HOME="$WORK/version-openclaw"; rm -rf "$HOME"; mkdir -p "$HOME"; "$OC_BIN" --version 2>&1 | head -n 1)"
HERMES_VERSION_TEXT="$(export HERMES_HOME="$WORK/version-hermes"; rm -rf "$HERMES_HOME"; mkdir -p "$HERMES_HOME"; "$HERMES_BIN" --version 2>&1 | head -n 1)"
NODE_VERSION_TEXT="$("$NODE_BIN/node" --version)"
PYTHON_VERSION_TEXT="$("$H_DIR/venv/bin/python" --version 2>&1)"

# --- median startup (20 runs, same Python timing as scripts/bench.sh) -----
median_ms() {
  local label="$1"; shift
  local runs="$1"; shift
  python3 - "$label" "$runs" "$@" <<'PY'
import statistics, subprocess, sys, time
label, runs = sys.argv[1], int(sys.argv[2])
cmd = sys.argv[3:]
times = []
for _ in range(runs):
    start = time.perf_counter()
    proc = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    elapsed = (time.perf_counter() - start) * 1000.0
    if proc.returncode != 0:
        raise SystemExit(f"{label}: command failed with exit {proc.returncode}: {cmd}")
    times.append(elapsed)
times.sort()
median = statistics.median(times)
p95 = times[min(len(times) - 1, int(round(0.95 * (len(times) - 1))))]
print(f"{median:.2f} {p95:.2f}")
PY
}

say "measuring startup medians (20 runs each)"
read -r PICOCHILI_MED PICOCHILI_P95 < <(median_ms "picochili --version" 20 "$PICO_BIN" --version)
# PicoClaw has no --version flag (it exits 1 and prints help); `picoclaw version`
# is the project's documented version command.
read -r PICOCLAW_MED PICOCLAW_P95 < <(median_ms "picoclaw version" 20 "$PC_DIR/picoclaw" version)
read -r ZEROCLAW_MED ZEROCLAW_P95 < <(median_ms "zeroclaw --version" 20 "$ZC_DIR/zeroclaw" --version)
read -r OPENCLAW_MED OPENCLAW_P95 < <(
  export PATH="$NODE_BIN:$PATH"
  export HOME="$WORK/startup-openclaw"; rm -rf "$HOME"; mkdir -p "$HOME"
  median_ms "openclaw --version" 20 "$OC_BIN" --version
)
read -r HERMES_MED HERMES_P95 < <(
  export HERMES_HOME="$WORK/startup-hermes"; rm -rf "$HERMES_HOME"; mkdir -p "$HERMES_HOME"
  median_ms "hermes --version" 20 "$HERMES_BIN" --version
)

# --- idle RSS helper: wait for readiness, 3 s idle, read /proc/<pid>/status --
idle_measure() {
  local label="$1" ready="$2" timeout_s="$3" run_dir="$4"; shift 4
  python3 - "$label" "$ready" "$timeout_s" "$run_dir" "$@" <<'PY'
import os, re, shutil, signal, socket, subprocess, sys, time
label, ready, timeout_s, run_dir = sys.argv[1], sys.argv[2], float(sys.argv[3]), sys.argv[4]
cmd = sys.argv[5:]
shutil.rmtree(run_dir, ignore_errors=True)
os.makedirs(run_dir, exist_ok=True)
log_path = os.path.join(run_dir, "idle.log")
logf = open(log_path, "wb")
start = time.time()
proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)

def logtail():
    try:
        return open(log_path, "rb").read().decode("utf-8", "replace")[-2000:]
    except OSError:
        return ""

try:
    deadline = start + timeout_s
    ready_ok = False
    if ready == "-":
        ready_ok = True
    elif ready.startswith("tcp:"):
        port = int(ready.split(":", 1)[1])
        while time.time() < deadline:
            if proc.poll() is not None:
                break
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                    ready_ok = True
                    break
            except OSError:
                time.sleep(0.1)
    else:
        rx = re.compile(ready)
        while time.time() < deadline:
            if proc.poll() is not None:
                break
            try:
                data = open(log_path, "rb").read().decode("utf-8", "replace")
            except OSError:
                data = ""
            if rx.search(data):
                ready_ok = True
                break
            time.sleep(0.1)
    if not ready_ok or proc.poll() is not None:
        print(f"ERROR {label}: failed to reach ready state (rc={proc.poll()}); log tail:\n{logtail()}", file=sys.stderr)
        if proc.poll() is None:
            proc.send_signal(signal.SIGTERM)
            try:
                proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        raise SystemExit(1)
    ready_time = time.time() - start
    time.sleep(3.0)
    if proc.poll() is not None:
        print(f"ERROR {label}: exited after ready (rc={proc.returncode}); log tail:\n{logtail()}", file=sys.stderr)
        raise SystemExit(1)
    status = open(f"/proc/{proc.pid}/status", encoding="utf-8").read()
    m = re.search(r"^VmRSS:\s+(\d+) kB", status, re.M)
    if not m:
        raise SystemExit(f"ERROR {label}: cannot read VmRSS from /proc/{proc.pid}/status")
    rss_kb = int(m.group(1))
    proc.send_signal(signal.SIGTERM)
    try:
        rc = proc.wait(timeout=45)
        shutdown = f"exit {rc} after SIGTERM"
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        shutdown = "forced kill after SIGTERM timeout"
    print(f"{rss_kb} {ready_time:.2f} {shutdown}")
finally:
    logf.close()
PY
}

free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

# --- PicoChili daemon: config generated by `picochili setup --non-interactive`
PICO_RUN="$WORK/idle-picochili-config"
rm -rf "$PICO_RUN"
mkdir -p "$PICO_RUN/data" "$PICO_RUN/workspace"
say "measuring idle modes"
PICOCHILI_API_KEY=bench-dummy-key \
PICOCHILI_DATA_DIR="$PICO_RUN/data" \
PICOCHILI_WORKSPACE="$PICO_RUN/workspace" \
PICOCHILI_BASE_URL="https://llm.internalhost.net/v1" \
PICOCHILI_MODEL="qwen3-8b-instruct" \
PICOCHILI_ENABLE_TELEGRAM=false \
PICOCHILI_ENABLE_WEB=false \
PICOCHILI_ENABLE_TERMINAL=false \
PICOCHILI_ENABLE_SSH=false \
"$PICO_BIN" setup --non-interactive --output "$PICO_RUN/config.toml" --force \
  > "$OUT/logs/picochili-setup.log" 2>&1 || die "picochili setup --non-interactive failed"
PICO_IDLE_OUT="$(idle_measure "picochili daemon" "-" 20 "$OUT/logs/idle-picochili" \
  "$PICO_BIN" daemon --config "$PICO_RUN/config.toml")"
read -r PICO_IDLE_KB PICO_IDLE_READY PICO_IDLE_SHUTDOWN <<< "$PICO_IDLE_OUT"

# --- PicoClaw gateway (limited mode, no model configured) -----------------
PC_HOME="$WORK/idle-picoclaw-home"
rm -rf "$PC_HOME"; mkdir -p "$PC_HOME"
PC_IDLE_OUT="$(
  export HOME="$PC_HOME"
  idle_measure "picoclaw gateway" "Gateway started on" 30 "$OUT/logs/idle-picoclaw" \
    "$PC_DIR/picoclaw" --no-color gateway -E
)"
read -r PC_IDLE_KB PC_IDLE_READY PC_IDLE_SHUTDOWN <<< "$PC_IDLE_OUT"

# --- ZeroClaw daemon (default config dir, loopback, random port) ----------
ZC_CFG="$WORK/idle-zeroclaw-config"; ZC_HOME="$WORK/idle-zeroclaw-home"
rm -rf "$ZC_CFG" "$ZC_HOME"; mkdir -p "$ZC_CFG" "$ZC_HOME"
ZC_IDLE_OUT="$(
  export HOME="$ZC_HOME"
  idle_measure "zeroclaw daemon" "ZeroClaw daemon started" 40 "$OUT/logs/idle-zeroclaw" \
    "$ZC_DIR/zeroclaw" daemon --config-dir "$ZC_CFG" --host 127.0.0.1 --port 0 --verbose
)"
read -r ZC_IDLE_KB ZC_IDLE_READY ZC_IDLE_SHUTDOWN <<< "$ZC_IDLE_OUT"

# --- OpenClaw gateway (--dev, unconfigured, auth none, loopback) ----------
OC_IDLE_HOME="$WORK/idle-openclaw-home"
rm -rf "$OC_IDLE_HOME"; mkdir -p "$OC_IDLE_HOME"
OC_PORT="$(free_port)"
OC_IDLE_OUT="$(
  export HOME="$OC_IDLE_HOME"
  export PATH="$NODE_BIN:$PATH"
  idle_measure "openclaw gateway" '\[gateway\] ready\b' 120 "$OUT/logs/idle-openclaw" \
    "$OC_BIN" --dev gateway --allow-unconfigured --auth none --bind loopback --port "$OC_PORT"
)"
read -r OC_IDLE_KB OC_IDLE_READY OC_IDLE_SHUTDOWN <<< "$OC_IDLE_OUT"

# --- Hermes gateway foreground (--force, no messaging platforms configured) -
H_IDLE_HOME="$WORK/idle-hermes-home"
rm -rf "$H_IDLE_HOME"; mkdir -p "$H_IDLE_HOME"
H_PORT="$(free_port)"
H_IDLE_OUT="$(
  export HERMES_HOME="$H_IDLE_HOME"
  idle_measure "hermes gateway" "tcp:$H_PORT" 90 "$OUT/logs/idle-hermes" \
    "$HERMES_BIN" gateway run --force --listen "127.0.0.1:$H_PORT"
)"
read -r H_IDLE_KB H_IDLE_READY H_IDLE_SHUTDOWN <<< "$H_IDLE_OUT"

# --- report ---------------------------------------------------------------
MIB="$(python3 -c 'import sys; print(f"{int(sys.argv[1])/1048576:.2f}")' "$PICOCHILI_SIZE")"
echo "# Benchmark comparators raw run"
echo
echo "Environment: $(uname -s) $(uname -r | cut -d- -f1 | cut -d. -f1,2) $(uname -m), $(nproc) vCPU, $(awk '/MemTotal:/ {printf "%.0f", $2/1048576}' /proc/meminfo) GiB RAM"
echo "Date (UTC): $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "Method: fresh process launch, median/p95 of 20 runs via Python perf_counter (as scripts/bench.sh); idle VmRSS sampled from /proc/<pid>/status 3 s after readiness (3 s after launch for PicoChili, which has no readiness line)."
echo
echo "| Project | Version / tag | Pinned artifact | Install footprint | Runtime floor | Cold-start command | Startup median (p95) | Idle mode | Idle VmRSS |"
echo "|---|---|---|---|---|---|---|---|---|"
python3 - "$PICOCHILI_SIZE" "$PICOCLAW_SIZE" "$ZEROCLAW_SIZE" "$OPENCLAW_FOOTPRINT" "$HERMES_FOOTPRINT" "$NODE_FOOTPRINT" "$PYTHON_FOOTPRINT" \
  "$PICOCHILI_VERSION_TEXT" "$PICOCLAW_VERSION_TEXT" "$ZEROCLAW_VERSION_TEXT" "$OPENCLAW_VERSION_TEXT" "$HERMES_VERSION_TEXT" \
  "$PICOCHILI_MED" "$PICOCHILI_P95" "$PICOCLAW_MED" "$PICOCLAW_P95" "$ZEROCLAW_MED" "$ZEROCLAW_P95" "$OPENCLAW_MED" "$OPENCLAW_P95" "$HERMES_MED" "$HERMES_P95" \
  "$PICO_IDLE_KB" "$PC_IDLE_KB" "$ZC_IDLE_KB" "$OC_IDLE_KB" "$H_IDLE_KB" <<'PY'
import sys
(v_pico, v_pc, v_zc, v_oc, v_hermes, v_node, v_py,
 t_pico, t_pc, t_zc, t_oc, t_hermes,
 p_med, p_p95, pc_med, pc_p95, zc_med, zc_p95, oc_med, oc_p95, h_med, h_p95,
 r_pico, r_pc, r_zc, r_oc, r_hermes) = sys.argv[1:]

def mib(n):
    return f"{int(n)/1048576:.2f} MiB"

def rss(kb):
    return f"{int(kb)} kB ({int(kb)/1024:.2f} MiB)"

rows = [
    ("PicoChili 0.2.0", t_pico, "GitHub release binary (musl, static-pie)", f"{int(v_pico):,} bytes ({mib(v_pico)})", "none", "`picochili --version`", f"{p_med} ms ({p_p95})", "`daemon --config <setup --non-interactive>`", rss(r_pico)),
    ("PicoClaw 0.3.1", t_pc, "GitHub release `picoclaw_Linux_x86_64.tar.gz`", f"{int(v_pc):,} bytes ({mib(v_pc)}) binary", "none (Go static binary)", "`picoclaw version`", f"{pc_med} ms ({pc_p95})", "`--no-color gateway -E`", rss(r_pc)),
    ("OpenClaw 2026.12.18", t_oc, "npm `openclaw@2026.12.18` in local prefix", f"{int(v_oc):,} bytes ({mib(v_oc)}) installed tree", f"Node.js {mib(v_node)}", "`openclaw --version` (Node CLI)", f"{oc_med} ms ({oc_p95})", "`--dev gateway --allow-unconfigured --auth none`", rss(r_oc)),
    ("Hermes Agent v1.0.8", t_hermes, "GitHub tag tarball, editable `uv` venv", f"{int(v_hermes):,} bytes ({mib(v_hermes)}) venv+source", f"Python 3.14 {mib(v_py)} (+ venv)", "`hermes --version` (Python CLI)", f"{h_med} ms ({h_p95})", "`gateway run --force --listen 127.0.0.1:<port>`", rss(r_hermes)),
    ("ZeroClaw 0.9.1", t_zc, "GitHub release `zeroclaw-x86_64-unknown-linux-musl.tar.gz`", f"{int(v_zc):,} bytes ({mib(v_zc)}) binary", "none (Rust static-pie binary)", "`zeroclaw --version`", f"{zc_med} ms ({zc_p95})", "`daemon --config-dir <dir> --host 127.0.0.1 --port 0 --verbose`", rss(r_zc)),
]
for row in rows:
    print("| " + " | ".join(row) + " |")
PY
echo
echo "## Details"
echo
echo "- PicoChili version: \`${PICOCHILI_VERSION_TEXT}\`; SHA-256 \`${PICOCHILI_SHA}\`; binary ${PICOCHILI_SIZE} bytes (~${MIB} MiB)."
echo "- PicoClaw version: \`${PICOCLAW_VERSION_TEXT}\`; SHA-256 \`${PICOCLAW_SHA}\`; binary ${PICOCLAW_SIZE} bytes; extracted archive ${PICOCLAW_EXTRACTED} bytes (includes \`picoclaw-launcher\`). \`--version\` is unsupported (exit 1, prints help); \`version\` used."
echo "- OpenClaw version: \`${OPENCLAW_VERSION_TEXT}\`; installed tree ${OPENCLAW_FOOTPRINT} bytes (\`node_modules\` ${OPENCLAW_NODE_MODULES} bytes); Node runtime ${NODE_VERSION_TEXT} footprint ${NODE_FOOTPRINT} bytes; measured with Node ${NODE_VERSION_TEXT} on PATH (declared engines: >=24.16.0 <25 or >=26.1.0)."
echo "- Hermes Agent source tag ${HERMES_TAG} (pyproject version 1.0.6; \`--version\` under isolated HERMES_HOME reports \`${HERMES_VERSION_TEXT}\`); editable venv ${HERMES_VENV} bytes + source checkout ${HERMES_SRC} bytes = ${HERMES_FOOTPRINT} bytes; ${PYTHON_VERSION_TEXT} runtime footprint ${PYTHON_FOOTPRINT} bytes."
echo "- ZeroClaw version: \`${ZEROCLAW_VERSION_TEXT}\`; SHA-256 \`${ZEROCLAW_SHA}\`; binary ${ZEROCLAW_SIZE} bytes; extracted archive ${ZEROCLAW_EXTRACTED} bytes (includes \`zerocode\` and \`zerorelay\`)."
echo "- Idle readiness + shutdown: PicoChili 3 s after launch, no readiness line (${PICO_IDLE_SHUTDOWN}); PicoClaw ready=${PC_IDLE_READY}s (${PC_IDLE_SHUTDOWN}); ZeroClaw ready=${ZC_IDLE_READY}s (${ZC_IDLE_SHUTDOWN}); OpenClaw ready=${OC_IDLE_READY}s (${OC_IDLE_SHUTDOWN}); Hermes ready=${H_IDLE_READY}s (${H_IDLE_SHUTDOWN})."
echo "- Raw logs: \`${OUT}/logs/\` (idle-\*/idle.log, picochili-setup.log, install logs when generated)."
echo
echo "## Ratios vs PicoChili"
echo
PICOCHILI_SIZE="$PICOCHILI_SIZE" PICOCLAW_SIZE="$PICOCLAW_SIZE" ZEROCLAW_SIZE="$ZEROCLAW_SIZE" \
OPENCLAW_FOOTPRINT="$OPENCLAW_FOOTPRINT" HERMES_FOOTPRINT="$HERMES_FOOTPRINT" \
PICOCHILI_MED="$PICOCHILI_MED" PICOCLAW_MED="$PICOCLAW_MED" ZEROCLAW_MED="$ZEROCLAW_MED" \
OPENCLAW_MED="$OPENCLAW_MED" HERMES_MED="$HERMES_MED" \
PICO_IDLE_KB="$PICO_IDLE_KB" PC_IDLE_KB="$PC_IDLE_KB" ZC_IDLE_KB="$ZC_IDLE_KB" \
OC_IDLE_KB="$OC_IDLE_KB" H_IDLE_KB="$H_IDLE_KB" python3 - <<'PY'
import os
e = os.environ
base = {"size": int(e["PICOCHILI_SIZE"]), "start": float(e["PICOCHILI_MED"]), "rss": int(e["PICO_IDLE_KB"])}
rows = [
    ("PicoClaw / PicoChili", int(e["PICOCLAW_SIZE"]), float(e["PICOCLAW_MED"]), int(e["PC_IDLE_KB"])),
    ("OpenClaw / PicoChili", int(e["OPENCLAW_FOOTPRINT"]), float(e["OPENCLAW_MED"]), int(e["OC_IDLE_KB"])),
    ("Hermes Agent / PicoChili", int(e["HERMES_FOOTPRINT"]), float(e["HERMES_MED"]), int(e["H_IDLE_KB"])),
    ("ZeroClaw / PicoChili", int(e["ZEROCLAW_SIZE"]), float(e["ZEROCLAW_MED"]), int(e["ZC_IDLE_KB"])),
]
print("| Comparison (competitor / PicoChili) | Footprint ratio | Startup median ratio | Idle RSS ratio |")
print("|---|---|---|---|")
for label, size, start, rss in rows:
    print(f"| {label} | {size/base['size']:.1f}x | {start/base['start']:.1f}x | {rss/base['rss']:.1f}x |")
PY

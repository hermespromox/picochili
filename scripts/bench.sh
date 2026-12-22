#!/usr/bin/env bash
# Reproducible local benchmark for PicoHermes (launch extras, v17b).
# Measures real values on the build host and prints a markdown table.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [[ -z "${PICOHERMES_BENCH_BIN:-}" ]]; then
  if [[ -x target/release/picohermes ]]; then
    BIN=target/release/picohermes
  elif [[ -x "${REPO_DIR}/target/release/picohermes" ]]; then
    BIN="${REPO_DIR}/target/release/picohermes"
  else
    echo "error: no release binary found; build with: cargo build --release --locked --bin picohermes" >&2
    exit 1
  fi
else
  BIN="$PICOHERMES_BENCH_BIN"
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/picohermes-bench.XXXXXX")"
MOCK_PID=""
DAEMON_PID=""
CG_DIR=""
cleanup() {
  if [[ -n "$DAEMON_PID" ]] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    kill -TERM "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
  fi
  if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
    kill "$MOCK_PID" 2>/dev/null || true
    wait "$MOCK_PID" 2>/dev/null || true
  fi
  if [[ -n "$CG_DIR" ]] && [[ -d "$CG_DIR" ]]; then
    rmdir "$CG_DIR" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

mkdir -p "${WORK}/data" "${WORK}/workspace" "${WORK}/secrets"
chmod 700 "${WORK}/data" "${WORK}/workspace" "${WORK}/secrets"
printf 'bench-test-key\n' > "${WORK}/secrets/model"
chmod 600 "${WORK}/secrets/model"

# Minimal config used for doctor/daemon: valid production-looking endpoint,
# no network calls are made. key_file exists but is never read for doctor.
cat > "${WORK}/minimal.toml" <<EOF
schema_version = 1
data_dir = "${WORK}/data"
workspace = "${WORK}/workspace"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "qwen3-8b-instruct"
key_file = "${WORK}/secrets/model"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "${WORK}/secrets/telegram-missing"
owner_id = 123456789
chat_id = 123456789

[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
EOF

median_ms() {
  # Usage: median_ms <label> <runs> <args...>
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

BIN_SIZE="$(stat -c %s "$BIN")"
BIN_SHA="$(sha256sum "$BIN" | awk '{print $1}')"
read -r VERSION_MEDIAN_MS VERSION_P95_MS < <(median_ms "--version" 20 "$BIN" --version)
read -r DOCTOR_MEDIAN_MS DOCTOR_P95_MS < <(median_ms "doctor" 20 "$BIN" doctor --config "${WORK}/minimal.toml")

# --- idle daemon RSS (+ cgroup memory.peak if delegation is writable) ---
# Start the daemon *inside* a fresh child cgroup (move-before-exec) so all
# post-exec allocations are charged there; moving an already-running process
# in cgroup v2 leaves earlier page charges in its old cgroup.
CG_DIR="/sys/fs/cgroup/picohermes-bench-$$"
CG_OK=0
if mkdir "$CG_DIR" 2>/dev/null; then
  echo "+memory" > /sys/fs/cgroup/cgroup.subtree_control 2>/dev/null || true
  if [[ -r "${CG_DIR}/memory.peak" && -w "${CG_DIR}/cgroup.procs" ]]; then
    CG_OK=1
  fi
fi

if [[ "$CG_OK" -eq 1 ]]; then
  ( echo "$BASHPID" > "${CG_DIR}/cgroup.procs"; exec "$BIN" daemon --config "${WORK}/minimal.toml" ) \
    >"${WORK}/daemon.log" 2>&1 &
else
  "$BIN" daemon --config "${WORK}/minimal.toml" >"${WORK}/daemon.log" 2>&1 &
fi
DAEMON_PID=$!

sleep 3
if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
  echo "error: daemon exited early:" >&2
  cat "${WORK}/daemon.log" >&2
  exit 1
fi
VM_RSS_KB="$(awk '/^VmRSS:/ {print $2}' "/proc/${DAEMON_PID}/status")"
CG_PEAK=""
if [[ "$CG_OK" -eq 1 ]] && [[ -r "${CG_DIR}/memory.peak" ]]; then
  CG_PEAK="$(cat "${CG_DIR}/memory.peak")"
fi
kill -TERM "$DAEMON_PID"
wait "$DAEMON_PID" || true
DAEMON_PID=""
DAEMON_EXIT_NOTE="clean SIGTERM"
if [[ -n "$CG_DIR" ]] && [[ -d "$CG_DIR" ]]; then
  rmdir "$CG_DIR" 2>/dev/null || true
fi
CG_DIR=""

# --- one-shot run against local mock OpenAI-compatible SSE provider ---
# The provider client requires HTTPS, so the mock serves TLS with a throwaway
# self-signed CA + leaf certificate trusted through provider.ca_file.
# (rustls rejects a CA certificate used directly as the server end entity.)
openssl req -x509 -newkey rsa:2048 -nodes -days 1 \
  -keyout "${WORK}/ca.key" -out "${WORK}/ca.crt" \
  -subj "/CN=PicoHermes Bench CA" \
  -addext "basicConstraints=critical,CA:TRUE" >/dev/null 2>&1
openssl req -newkey rsa:2048 -nodes \
  -keyout "${WORK}/mock.key" -out "${WORK}/mock.csr" \
  -subj "/CN=127.0.0.1" >/dev/null 2>&1
cat > "${WORK}/leaf.ext" <<'EOF'
basicConstraints=critical,CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=IP:127.0.0.1,DNS:localhost
EOF
openssl x509 -req -in "${WORK}/mock.csr" -CA "${WORK}/ca.crt" -CAkey "${WORK}/ca.key" \
  -CAcreateserial -days 1 -out "${WORK}/mock.crt" -extfile "${WORK}/leaf.ext" >/dev/null 2>&1
chmod 600 "${WORK}/mock.key" "${WORK}/ca.key"
python3 "${SCRIPT_DIR}/mock_openai.py" --port-file "${WORK}/mock.port" \
  --certfile "${WORK}/mock.crt" --keyfile "${WORK}/mock.key" \
  >"${WORK}/mock.log" 2>&1 &
MOCK_PID=$!
for _ in $(seq 1 50); do
  [[ -s "${WORK}/mock.port" ]] && break
  sleep 0.1
done
if [[ ! -s "${WORK}/mock.port" ]]; then
  echo "error: mock provider did not start" >&2
  cat "${WORK}/mock.log" >&2
  exit 1
fi
MOCK_PORT="$(cat "${WORK}/mock.port")"

cat > "${WORK}/run.toml" <<EOF
schema_version = 1
data_dir = "${WORK}/data"
workspace = "${WORK}/workspace"

[provider]
kind = "openai-compatible"
base_url = "https://127.0.0.1:${MOCK_PORT}/v1"
model = "mock-model"
key_file = "${WORK}/secrets/model"
ca_file = "${WORK}/ca.crt"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "${WORK}/secrets/telegram-missing"
owner_id = 123456789
chat_id = 123456789

[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
EOF

RUN_WALL_MS=""
RUN_RSS_KB=""
if [[ -x /usr/bin/time ]]; then
  if ! /usr/bin/time -v -o "${WORK}/time.txt" \
    "$BIN" run --prompt "Reply with OK" --config "${WORK}/run.toml" \
    >"${WORK}/run.out" 2>"${WORK}/run.err"; then
    echo "error: one-shot run failed:" >&2
    cat "${WORK}/run.err" >&2
    exit 1
  fi
  RUN_RSS_KB="$(awk -F': ' '/Maximum resident set size/ {print $2}' "${WORK}/time.txt" | tr -d ' ')"
  RUN_WALL_MS="$(python3 - "${WORK}/time.txt" <<'PY'
import re, sys
text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
m = re.search(r"Elapsed \(wall clock\) time.*?:\s*(\d+):(\d+\.\d+)", text)
if not m:
    raise SystemExit("cannot parse elapsed time")
print(f"{(int(m.group(1)) * 60 + float(m.group(2))) * 1000:.2f}")
PY
)"
else
  read -r RUN_WALL_MS RUN_RSS_KB < <(python3 - "$BIN" "${WORK}/run.toml" <<'PY'
import resource, subprocess, sys, time
start = time.perf_counter()
proc = subprocess.run([sys.argv[1], "run", "--prompt", "Reply with OK", "--config", sys.argv[2]],
                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
wall = (time.perf_counter() - start) * 1000.0
if proc.returncode != 0:
    raise SystemExit(f"run failed with exit {proc.returncode}")
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"{wall:.2f} {usage.ru_maxrss}")
PY
)
fi

# --- report ---
BIN_MIB="$(python3 -c "print(f'{$BIN_SIZE/1048576:.2f}')")"
VM_RSS_MIB="$(python3 -c "print(f'{$VM_RSS_KB/1024:.2f}')")"
RUN_RSS_MIB="$(python3 -c "print(f'{$RUN_RSS_KB/1024:.2f}')")"

echo "| Measurement | Value |"
echo "|---|---|"
echo "| Binary size (\`picohermes\` release) | ${BIN_SIZE} bytes (~${BIN_MIB} MiB) |"
echo "| Binary SHA-256 | \`${BIN_SHA}\` |"
echo "| \`--version\` startup, median of 20 runs | ${VERSION_MEDIAN_MS} ms (p95 ${VERSION_P95_MS} ms) |"
echo "| \`doctor --config <minimal>\` startup, median of 20 runs | ${DOCTOR_MEDIAN_MS} ms (p95 ${DOCTOR_P95_MS} ms) |"
echo "| Idle \`daemon\` VmRSS after 3 s | ${VM_RSS_KB} kB (~${VM_RSS_MIB} MiB) |"
if [[ -n "$CG_PEAK" ]]; then
  echo "| Idle \`daemon\` cgroup v2 \`memory.peak\` | ${CG_PEAK} bytes (~$(python3 -c "print(f'{$CG_PEAK/1048576:.2f}')") MiB) |"
else
  echo "| Idle \`daemon\` cgroup v2 \`memory.peak\` | not available (no writable cgroup v2 delegation; measured VmRSS via /proc) |"
fi
echo "| One-shot \`run --prompt\` vs local mock SSE (wall) | ${RUN_WALL_MS} ms |"
echo "| One-shot \`run --prompt\` vs local mock SSE (peak RSS) | ${RUN_RSS_KB} kB (~${RUN_RSS_MIB} MiB) |"

echo
echo "Host: $(uname -srm)"
echo "Date (UTC): $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "Binary: ${BIN}"
echo "Daemon shutdown: ${DAEMON_EXIT_NOTE}"
echo "Run output: $(head -c 120 "${WORK}/run.out" | tr '\n' ' ')"

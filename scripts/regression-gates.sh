#!/usr/bin/env bash
# Reproducible memory/size regression gates for PicoChili.
#
# Budgets (documented in docs/DISTRIBUTION.md):
#   * stripped minimal release binary: <= 7 MiB x86-64, <= 6 MiB ARMv7
#     (measured in actual bytes; other targets are reported without a budget)
#   * distributed default-profile release asset: <= 8 MiB x86-64, <= 7 MiB ARMv7
#     (--profile standard; full runtime surface, larger than minimal)
#   * minimal idle daemon RSS in the 64 MiB no-swap QEMU harness:
#     median and peak <= 6 MiB across >= 3 runs; each log must show run_rc=0,
#     a live daemon sample and a clean SIGTERM exit
#   * flag/fail an idle regression > 1 MiB above the recorded baseline median
#
# Usage:
#   scripts/regression-gates.sh size --binary BIN --target TRIPLE [--profile minimal|standard]
#   scripts/regression-gates.sh idle-rss --log R1.log --log R2.log --log R3.log
#   scripts/regression-gates.sh qemu-idle --binary BIN [--runs 3]
#
# Env: PICOCHILI_REGRESSION_BASELINE (default docs/reports/regression-baseline.json)
#      PICOCHILI_QEMU_WORK (shared kernel cache dir for qemu-idle, default ./vm64-work)
set -euo pipefail

X86_64_MAX_BYTES=$((7 * 1024 * 1024))
ARMV7_MAX_BYTES=$((6 * 1024 * 1024))
STANDARD_X86_64_MAX_BYTES=$((8 * 1024 * 1024))
STANDARD_ARMV7_MAX_BYTES=$((7 * 1024 * 1024))
IDLE_RSS_MAX_KIB=$((6 * 1024))
IDLE_REGRESSION_KIB=$((1024))
MIN_RUNS=3
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
BASELINE="${PICOCHILI_REGRESSION_BASELINE:-${REPO_DIR}/docs/reports/regression-baseline.json}"

die() {
  printf 'regression-gates: FAIL: %s\n' "$*" >&2
  exit 1
}

usage() {
  sed -n '2,20p' "$0" | sed 's/^# \{0,1\}//'
}

cmd_size() {
  local binary="" target="" profile="minimal"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --binary) binary="${2:-}"; shift 2 ;;
      --target) target="${2:-}"; shift 2 ;;
      --profile) profile="${2:-}"; shift 2 ;;
      *) die "size: unknown argument $1" ;;
    esac
  done
  [[ -f "$binary" ]] || die "binary not found: $binary"
  [[ -n "$target" ]] || die "size: --target is required"
  case "$profile" in
    minimal|standard) ;;
    *) die "size: unknown profile $profile (expected minimal or standard)" ;;
  esac
  local bytes
  bytes="$(stat -c %s "$binary")"
  local budget="" label=""
  if [[ "$profile" == "minimal" ]]; then
    case "$target" in
      x86_64-*) budget="$X86_64_MAX_BYTES"; label="x86-64 minimal" ;;
      armv7-*|arm-*) budget="$ARMV7_MAX_BYTES"; label="ARMv7 minimal" ;;
      *) label="unbudgeted minimal target" ;;
    esac
  else
    case "$target" in
      x86_64-*) budget="$STANDARD_X86_64_MAX_BYTES"; label="x86-64 standard" ;;
      armv7-*|arm-*) budget="$STANDARD_ARMV7_MAX_BYTES"; label="ARMv7 standard" ;;
      *) label="unbudgeted standard target" ;;
    esac
  fi
  local sha
  sha="$(sha256sum "$binary" | awk '{print $1}')"
  printf 'size: profile=%s target=%s bytes=%s sha256=%s' "$profile" "$target" "$bytes" "$sha"
  if [[ -n "$budget" ]]; then
    printf ' budget_bytes=%s (%s MiB)\n' "$budget" "$label"
    if (( bytes > budget )); then
      die "release size regression: $profile $target is $bytes bytes > $budget bytes ($label budget)"
    fi
  else
    printf ' budget_bytes=none (documented exception; measured only)\n'
  fi
}

extract_idle_rss() {
  # Last `VmRSS: N kB` line per log (the daemon idle sample).
  awk '/VmRSS:/ { value=$2 } END { if (value != "") print value }' "$1"
}

baseline_median() {
  [[ -f "$BASELINE" ]] || return 0
  sed -n 's/.*"idle_rss_median_kib"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$BASELINE" | head -n1
}

validate_run_log() {
  local log="$1" run_rc gate rc daemon_ok clean_ok
  if grep -Eq 'daemon exited early|daemon still running' "$log"; then
    die "run log reports daemon failure: $log"
  fi
  gate="$(sed -n 's/.*gate: run_rc=\([0-9][0-9]*\) daemon=\([01]\) clean_sigterm=\([01]\).*/\1 \2 \3/p' "$log" | tail -n1)"
  if [[ -n "$gate" ]]; then
    read -r rc daemon_ok clean_ok <<<"$gate"
    [[ "$rc" == 0 ]] || die "agent run failed: run_rc=$rc in $log"
    [[ "$daemon_ok" == 1 ]] || die "daemon was not alive for the RSS sample in $log"
    [[ "$clean_ok" == 1 ]] || die "daemon did not exit cleanly on SIGTERM in $log"
  else
    run_rc="$(sed -n 's/.*run_rc=\([0-9][0-9]*\).*/\1/p' "$log" | tail -n1)"
    [[ -z "$run_rc" || "$run_rc" == 0 ]] || die "agent run failed: run_rc=$run_rc in $log"
  fi
}

cmd_idle_rss() {
  local -a logs=()
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --log) logs+=("${2:-}"); shift 2 ;;
      --baseline) BASELINE="${2:-}"; shift 2 ;;
      *) die "idle-rss: unknown argument $1" ;;
    esac
  done
  (( ${#logs[@]} >= MIN_RUNS )) || die "idle-rss needs at least $MIN_RUNS runs (got ${#logs[@]})"
  local -a values=()
  local log value
  for log in "${logs[@]}"; do
    [[ -f "$log" ]] || die "missing log: $log"
    validate_run_log "$log"
    value="$(extract_idle_rss "$log")"
    [[ -n "$value" ]] || die "no VmRSS idle sample found in $log"
    values+=("$value")
    printf 'run: log=%s idle_rss_kib=%s\n' "$log" "$value"
  done
  local stats
  stats="$(printf '%s\n' "${values[@]}" | sort -n | awk '
    { a[NR]=$1 }
    END {
      n=NR
      if (n % 2 == 1) median=a[(n+1)/2]; else median=(a[n/2]+a[n/2+1])/2
      printf "%d %d\n", median, a[n]
    }')"
  local median peak
  read -r median peak <<<"$stats"
  printf 'idle-rss: runs=%s median_kib=%s peak_kib=%s budget_kib=%s\n' \
    "${#values[@]}" "$median" "$peak" "$IDLE_RSS_MAX_KIB"
  if (( median > IDLE_RSS_MAX_KIB || peak > IDLE_RSS_MAX_KIB )); then
    die "idle RSS $median/$peak KiB exceeds ${IDLE_RSS_MAX_KIB} KiB (6 MiB) budget"
  fi
  local baseline
  baseline="$(baseline_median || true)"
  if [[ -n "$baseline" ]]; then
    printf 'idle-rss: baseline_median_kib=%s allowed_regression_kib=%s\n' \
      "$baseline" "$IDLE_REGRESSION_KIB"
    if (( median > baseline + IDLE_REGRESSION_KIB )); then
      die "idle RSS regression: median $median KiB is > ${IDLE_REGRESSION_KIB} KiB above baseline $baseline KiB"
    fi
  elif [[ -f "$BASELINE" ]]; then
    printf 'idle-rss: baseline not recorded (idle_rss_median_kib is null) at %s (budget-only check)\n' "$BASELINE"
  else
    printf 'idle-rss: no baseline file at %s (budget-only check)\n' "$BASELINE"
  fi
}

cmd_qemu_idle() {
  local binary="" runs="$MIN_RUNS"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --binary) binary="${2:-}"; shift 2 ;;
      --runs) runs="${2:-}"; shift 2 ;;
      *) die "qemu-idle: unknown argument $1" ;;
    esac
  done
  [[ -f "$binary" ]] || die "binary not found: $binary"
  (( runs >= MIN_RUNS )) || die "qemu-idle needs at least $MIN_RUNS runs"
  local work="${PICOCHILI_QEMU_WORK:-${PWD}/vm64-work}"
  mkdir -p "$work"
  local logs_dir
  if [[ -n "${PICOCHILI_QEMU_LOGS_DIR:-}" ]]; then
    logs_dir="$PICOCHILI_QEMU_LOGS_DIR"
    mkdir -p "$logs_dir"
  else
    logs_dir="$(mktemp -d)"
  fi
  printf 'qemu-idle: raw logs in %s\n' "$logs_dir"
  local -a logs=()
  local i log
  for ((i = 1; i <= runs; i++)); do
    log="${logs_dir}/run-${i}.log"
    printf 'qemu-idle: run %s/%s\n' "$i" "$runs"
    WORK="$work" PICOCHILI_BIN="$binary" sh "${SCRIPT_DIR}/vm-64mb-demo.sh" >"$log" 2>&1 \
      || die "vm-64mb-demo.sh failed on run $i (log: $log)"
    logs+=(--log "$log")
  done
  cmd_idle_rss "${logs[@]}"
}

main() {
  local sub="${1:-}"
  [[ -n "$sub" ]] || { usage >&2; exit 2; }
  shift
  case "$sub" in
    size) cmd_size "$@" ;;
    idle-rss) cmd_idle_rss "$@" ;;
    qemu-idle) cmd_qemu_idle "$@" ;;
    -h|--help|help) usage ;;
    *) die "unknown subcommand: $sub" ;;
  esac
}

main "$@"

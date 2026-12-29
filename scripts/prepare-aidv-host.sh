#!/bin/sh
# prepare-aidv-host.sh — prepare a PicoChili host for AIDV mode (idempotent).
#
#   1. config.toml: makes sure the `terminal` tool is enabled
#      ([tools.terminal].enabled = true, "terminal" not in [tools].disabled);
#      a timestamped backup is written next to the config before any change.
#   2. workspace: initialises a git repository with an initial commit in the
#      PicoChili workspace (AIDV needs branches/worktrees per ticket), and
#      hands it to the `picochili` user when that user exists.
#   3. installs the GitHub CLI (`gh`) when missing (apt first, release tarball
#      fallback).
#   4. restarts the picochili service (when systemd knows it) and prints
#      `picochili doctor` output.
#
# Usage: sudo sh prepare-aidv-host.sh [--check-only] [--config PATH] [--workspace PATH]
#   --check-only   report what would change; modifies nothing.
# Env: PREPARE_SKIP_SYSTEM=1 skips gh install + service restart (tests).
set -eu

CONF=/etc/picochili/config.toml
WS=/srv/picochili/work
SERVICE=picochili
CHECK_ONLY=0
while [ $# -gt 0 ]; do
  case "$1" in
    --check-only) CHECK_ONLY=1 ;;
    --config) [ $# -ge 2 ] || { echo "--config needs a path" >&2; exit 2; }; CONF=$2; shift ;;
    --workspace) [ $# -ge 2 ] || { echo "--workspace needs a path" >&2; exit 2; }; WS=$2; shift ;;
    -h|--help) sed -n '2,19p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

say() { printf '%s\n' "$*"; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

# ---------- 1. config: enable the terminal tool -----------------------------
[ -f "$CONF" ] || die "config not found: $CONF (pass --config PATH)"
python3 - "$CONF" "$CHECK_ONLY" <<'PY'
import re, shutil, sys, time
try:
    import tomllib
except ModuleNotFoundError:
    sys.exit("ERROR: python3 >= 3.11 (tomllib) is required to inspect the config")

path, check_only = sys.argv[1], sys.argv[2] == "1"
raw = open(path, "r", encoding="utf-8").read()
doc = tomllib.loads(raw)
tools = doc.get("tools") or {}
term = tools.get("terminal") or {}
enabled = bool(term.get("enabled", True))          # config default is true
disabled = list(tools.get("disabled") or [])
need_enable = not enabled
need_undis = "terminal" in disabled

if not need_enable and not need_undis:
    print("[ok] config: terminal tool already enabled")
    sys.exit(0)

print("[..] config: terminal tool is disabled -> patching %s" % path)
if check_only:
    if need_enable:
        print("     would set [tools.terminal].enabled = true")
    if need_undis:
        print("     would remove \"terminal\" from [tools].disabled")
    sys.exit(10)

lines = raw.splitlines(keepends=True)
out, section = [], None
i = 0
n = len(lines)
while i < n:
    line = lines[i]
    m = re.match(r"^\s*\[([^\]]+)\]\s*(#.*)?$", line)
    if m:
        section = m.group(1).strip()
        out.append(line)
        if section == "tools.terminal" and need_enable:
            has_enabled = False
            j = i + 1
            while j < n and not re.match(r"^\s*\[", lines[j]):
                if re.match(r"^\s*enabled\s*=", lines[j]):
                    has_enabled = True
                j += 1
            if has_enabled:
                for k in range(i + 1, j):
                    if re.match(r"^\s*enabled\s*=", lines[k]):
                        lines[k] = re.sub(r"^(\s*enabled\s*=\s*).*$", r"\1true\n", lines[k])
            else:
                out.append("enabled = true\n")
        i += 1
        continue
    if section == "tools" and need_undis and re.match(r"^\s*disabled\s*=", line):
        # collect the whole (possibly multi-line) array value
        block = line
        while "]" not in block and i + 1 < n:
            i += 1
            block += lines[i]
        new_block = re.sub(r"""\s*,?\s*"terminal"\s*,?""", "", block, count=1)
        new_block = re.sub(r"\[\s*,", "[", new_block)
        out.append(new_block)
        i += 1
        continue
    out.append(line)
    i += 1
new_raw = "".join(out)
if not new_raw.endswith("\n"):
    new_raw += "\n"
# Fail-safe: only write when the patched file parses and fixes the problem.
new_doc = tomllib.loads(new_raw)
new_tools = new_doc.get("tools") or {}
if new_tools.get("terminal", {}).get("enabled", True) is not True:
    sys.exit("ERROR: patch failed ([tools.terminal].enabled still not true)")
if "terminal" in (new_tools.get("disabled") or []):
    sys.exit("ERROR: patch failed (\"terminal\" still in [tools].disabled)")
backup = "%s.bak.%d" % (path, int(time.time()))
shutil.copy2(path, backup)
open(path, "w", encoding="utf-8").write(new_raw)
print("[ok] config patched (backup: %s)" % backup)
PY
rc=$?
if [ "$rc" = 10 ]; then
  say "[--] check-only: config changes needed (see above)"
elif [ "$rc" != 0 ]; then
  exit "$rc"
fi

# ---------- 2. workspace: git repository with an initial commit -------------
if ! command -v git >/dev/null 2>&1; then
  if [ "$CHECK_ONLY" = 1 ]; then say "[--] git missing"; else die "git is not installed"; fi
else
  if [ "$CHECK_ONLY" = 1 ]; then
    if git -C "$WS" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
      say "[ok] workspace: git repository ($WS)"
    else
      say "[--] workspace: would run git init in $WS"
    fi
  else
    mkdir -p "$WS"
    if ! git -C "$WS" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
      git -C "$WS" init -b main >/dev/null
      say "[ok] workspace: git init $WS"
    fi
    git -C "$WS" config user.name >/dev/null 2>&1 || git -C "$WS" config user.name "picochili"
    git -C "$WS" config user.email >/dev/null 2>&1 || git -C "$WS" config user.email "picochili@localhost"
    if ! git -C "$WS" rev-parse --verify HEAD >/dev/null 2>&1; then
      git -C "$WS" add -A
      git -C "$WS" commit -q --allow-empty -m "init workspace"
      say "[ok] workspace: initial commit created"
    fi
    if id picochili >/dev/null 2>&1; then
      chown -R picochili:picochili "$WS" 2>/dev/null || true
    fi
  fi
fi

# ---------- 3. GitHub CLI ---------------------------------------------------
install_gh_tarball() {
  arch=$(uname -m)
  case "$arch" in
    x86_64|amd64) a=amd64 ;;
    aarch64|arm64) a=arm64 ;;
    armv7l) a=armv6 ;;
    *) die "unsupported architecture for gh tarball: $arch" ;;
  esac
  ver=2.63.2
  url="https://github.com/cli/cli/releases/download/v${ver}/gh_${ver}_linux_${a}.tar.gz"
  tmp=$(mktemp -d)
  curl -fsSL "$url" | tar -xz -C "$tmp" || { rm -rf "$tmp"; die "gh download failed: $url"; }
  install -m 0755 "$tmp/gh_${ver}_linux_${a}/bin/gh" /usr/local/bin/gh
  rm -rf "$tmp"
  say "[ok] gh installed in /usr/local/bin/gh (tarball $ver)"
}
if command -v gh >/dev/null 2>&1; then
  say "[ok] gh present: $(gh --version 2>/dev/null | head -1)"
elif [ "$CHECK_ONLY" = 1 ]; then
  say "[--] gh missing (would install it)"
elif [ "${PREPARE_SKIP_SYSTEM:-0}" = 1 ]; then
  say "[--] gh missing (skipped: PREPARE_SKIP_SYSTEM=1)"
else
  if command -v apt-get >/dev/null 2>&1; then
    apt-get update -qq || true
    if DEBIAN_FRONTEND=noninteractive apt-get install -y -qq gh >/dev/null 2>&1; then
      say "[ok] gh installed via apt"
    else
      say "[..] apt could not install gh, falling back to release tarball"
      install_gh_tarball
    fi
  elif command -v dnf >/dev/null 2>&1; then
    dnf install -y -q gh >/dev/null 2>&1 || install_gh_tarball
  else
    install_gh_tarball
  fi
fi

# ---------- 4. service restart + doctor -------------------------------------
if [ "$CHECK_ONLY" = 0 ] && [ "${PREPARE_SKIP_SYSTEM:-0}" != 1 ]; then
  if command -v systemctl >/dev/null 2>&1 && systemctl list-unit-files 2>/dev/null | grep -q "^${SERVICE}\.service"; then
    systemctl restart "$SERVICE"
    sleep 2
    if systemctl is-active --quiet "$SERVICE"; then
      say "[ok] service ${SERVICE} restarted and active"
    else
      die "service ${SERVICE} is not active after restart (journalctl -u ${SERVICE} -n 50)"
    fi
  else
    say "[--] systemd unit ${SERVICE}.service not found; restart the daemon yourself"
  fi
  if command -v picochili >/dev/null 2>&1; then
    if picochili doctor --config "$CONF" >/tmp/picochili-doctor.out 2>&1; then
      say "[ok] picochili doctor: exit 0"
    else
      say "[!] picochili doctor failed:"
      tail -20 /tmp/picochili-doctor.out
    fi
  fi
fi

say "done."

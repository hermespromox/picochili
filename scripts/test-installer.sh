#!/bin/sh
# Local, network-free tests for install.sh.
# Serves fixture release assets with python3's http.server and checks:
#   - all four architecture mappings install the right asset
#   - checksum verification succeeds; mismatch refuses without installing
#   - unknown architecture is refused
#   - --dry-run does not download/install
#   - --uninstall removes the binary (and honors --dry-run)
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
INSTALLER="$ROOT/install.sh"

[ -f "$INSTALLER" ] || { echo "missing $INSTALLER" >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "python3 is required for tests" >&2; exit 1; }
command -v sha256sum >/dev/null 2>&1 || { echo "sha256sum is required for tests" >&2; exit 1; }

WORK=$(mktemp -d)
SERVER_PID=""
cleanup() {
    if [ -n "${SERVER_PID:-}" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'cleanup; exit 1' HUP INT TERM

FAILURES=0
CASE=""
fail() {
    printf 'FAIL [%s]: %s\n' "$CASE" "$*" >&2
    FAILURES=$((FAILURES + 1))
}
ok() {
    printf 'ok   [%s]\n' "$CASE"
}

# Fixture binary: /bin/true if available, else a tiny executable script.
SRC="$WORK/picochili-fixture"
if [ -x /bin/true ]; then
    cp /bin/true "$SRC"
else
    printf '#!/bin/sh\nexit 0\n' > "$SRC"
fi
chmod 755 "$SRC"

ASSETS="picochili-x86_64-unknown-linux-musl picochili-aarch64-unknown-linux-musl picochili-armv7-unknown-linux-musleabihf picochili-riscv64gc-unknown-linux-gnu"

FIX="$WORK/www"
mkdir -p "$FIX/latest/download" "$FIX/download/bad"

for name in $ASSETS; do
    cp "$SRC" "$FIX/latest/download/$name"
    cp "$SRC" "$FIX/download/bad/$name"
done

# Good checksums (sha256sum format).
(
    cd "$FIX/latest/download"
    # shellcheck disable=SC2086
    sha256sum $ASSETS > SHA256SUMS
)

# Bad checksums: right format, wrong digests for every asset.
(
    cd "$FIX/download/bad"
    : > SHA256SUMS
    for name in $ASSETS; do
        printf '%s  %s\n' "0000000000000000000000000000000000000000000000000000000000000000" "$name" >> SHA256SUMS
    done
)

# Start a local HTTP server on an ephemeral port.
PORTFILE="$WORK/port"
python3 - "$FIX" "$PORTFILE" <<'PY' &
import functools
import http.server
import socketserver
import sys

root, portfile = sys.argv[1], sys.argv[2]

class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args):
        pass

handler = functools.partial(Handler, directory=root)
with socketserver.TCPServer(("127.0.0.1", 0), handler) as httpd:
    with open(portfile, "w") as fh:
        fh.write(str(httpd.server_address[1]))
    httpd.serve_forever()
PY
SERVER_PID=$!

i=0
while [ ! -s "$PORTFILE" ] && [ "$i" -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
done
if [ ! -s "$PORTFILE" ]; then
    echo "fixture HTTP server failed to start" >&2
    exit 1
fi
PORT=$(cat "$PORTFILE")
BASE="http://127.0.0.1:$PORT"

OUT=""
RC=0
run_installer() {
    set +e
    OUT=$( "$@" 2>&1 )
    RC=$?
    set -e
}

# 1. Architecture mapping: every supported arch installs the matching asset.
for mapping in \
    "x86_64:picochili-x86_64-unknown-linux-musl" \
    "aarch64:picochili-aarch64-unknown-linux-musl" \
    "arm64:picochili-aarch64-unknown-linux-musl" \
    "armv7l:picochili-armv7-unknown-linux-musleabihf" \
    "armhf:picochili-armv7-unknown-linux-musleabihf" \
    "riscv64:picochili-riscv64gc-unknown-linux-gnu"
do
    arch=${mapping%%:*}
    expected_asset=${mapping#*:}
    CASE="arch:$arch"
    dir="$WORK/install-$arch"
    tmp="$WORK/tmp-$arch"
    mkdir -p "$tmp"
    run_installer env PICOCHILI_TEST_ARCH="$arch" TMPDIR="$tmp" \
        "$INSTALLER" --base-url "$BASE" --dir "$dir"
    if [ "$RC" -ne 0 ]; then
        fail "installer exited $RC: $OUT"
        continue
    fi
    if [ ! -x "$dir/picochili" ]; then
        fail "picochili not installed/executable at $dir/picochili"
        continue
    fi
    if ! cmp -s "$SRC" "$dir/picochili"; then
        fail "installed binary does not match fixture for $expected_asset"
        continue
    fi
    if ! "$dir/picochili"; then
        fail "installed fixture binary did not execute"
        continue
    fi
    mode=$(stat -c '%a' "$dir/picochili" 2>/dev/null || true)
    if [ "$mode" != "755" ]; then
        fail "expected mode 755, got '$mode'"
        continue
    fi
    case "$OUT" in
        *PATH*) ;;
        *) fail "expected PATH hint in output"; continue ;;
    esac
    case "$OUT" in
        *"$expected_asset"*) ;;
        *) fail "expected asset $expected_asset in output"; continue ;;
    esac
    ok
done

# 2. Default version path "latest" was exercised above; test explicit version too.
CASE="version:bad"
dir="$WORK/install-bad"
tmp="$WORK/tmp-bad"
mkdir -p "$tmp"
run_installer env PICOCHILI_TEST_ARCH=x86_64 TMPDIR="$tmp" \
    "$INSTALLER" --base-url "$BASE" --version bad --dir "$dir"
if [ "$RC" -eq 0 ]; then
    fail "expected non-zero exit on checksum mismatch"
elif [ -e "$dir/picochili" ]; then
    fail "binary was installed despite checksum mismatch"
elif ! printf '%s' "$OUT" | grep -qi 'checksum'; then
    fail "expected checksum mismatch message, got: $OUT"
elif [ "$(find "$tmp" -mindepth 1 | wc -l)" -ne 0 ]; then
    fail "temporary directory was not cleaned up after mismatch"
else
    ok
fi

# 3. Unknown architecture refusal.
CASE="arch:unknown"
dir="$WORK/install-unknown"
tmp="$WORK/tmp-unknown"
mkdir -p "$tmp"
run_installer env PICOCHILI_TEST_ARCH=sparc64 TMPDIR="$tmp" \
    "$INSTALLER" --base-url "$BASE" --dir "$dir"
if [ "$RC" -eq 0 ]; then
    fail "expected non-zero exit for unknown arch"
elif [ -e "$dir/picochili" ]; then
    fail "binary was installed for unknown arch"
elif ! printf '%s' "$OUT" | grep -qi 'sparc64'; then
    fail "expected unknown arch message mentioning sparc64, got: $OUT"
else
    ok
fi

# 4. --dry-run: no network access needed, nothing installed, prints plan.
CASE="dry-run"
dir="$WORK/install-dry"
run_installer env PICOCHILI_TEST_ARCH=riscv64 \
    "$INSTALLER" --dry-run --base-url "http://127.0.0.1:1" \
    --version v9.9.9 --dir "$dir"
if [ "$RC" -ne 0 ]; then
    fail "dry-run exited $RC: $OUT"
elif [ -e "$dir" ]; then
    fail "dry-run created install directory"
elif ! printf '%s' "$OUT" | grep -q 'download/v9.9.9/picochili-riscv64gc-unknown-linux-gnu'; then
    fail "dry-run did not print expected asset URL: $OUT"
elif ! printf '%s' "$OUT" | grep -qi 'dry-run'; then
    fail "dry-run output missing dry-run marker: $OUT"
else
    ok
fi

# 4b. Default (latest) dry-run points at /releases/latest/download.
CASE="dry-run-latest"
run_installer env PICOCHILI_TEST_ARCH=x86_64 \
    "$INSTALLER" --dry-run --base-url "http://127.0.0.1:1" --dir "$WORK/install-dry-latest"
if [ "$RC" -ne 0 ]; then
    fail "dry-run (latest) exited $RC: $OUT"
elif ! printf '%s' "$OUT" | grep -q 'http://127.0.0.1:1/latest/download/picochili-x86_64-unknown-linux-musl'; then
    fail "dry-run (latest) did not print latest/download URL: $OUT"
else
    ok
fi

# 5. --uninstall removes the installed binary.
CASE="uninstall"
dir="$WORK/install-uninstall"
tmp="$WORK/tmp-uninstall"
mkdir -p "$tmp"
run_installer env PICOCHILI_TEST_ARCH=x86_64 TMPDIR="$tmp" \
    "$INSTALLER" --base-url "$BASE" --dir "$dir"
if [ "$RC" -ne 0 ] || [ ! -x "$dir/picochili" ]; then
    fail "setup install for uninstall test failed: $OUT"
else
    run_installer "$INSTALLER" --uninstall --dir "$dir"
    if [ "$RC" -ne 0 ]; then
        fail "uninstall exited $RC: $OUT"
    elif [ -e "$dir/picochili" ]; then
        fail "uninstall did not remove $dir/picochili"
    else
        # Uninstalling again is harmless.
        run_installer "$INSTALLER" --uninstall --dir "$dir"
        if [ "$RC" -ne 0 ]; then
            fail "second uninstall exited $RC: $OUT"
        else
            ok
        fi
    fi
fi

# 6. --uninstall --dry-run leaves the binary in place.
CASE="uninstall-dry-run"
dir="$WORK/install-uninstall-dry"
tmp="$WORK/tmp-uninstall-dry"
mkdir -p "$tmp"
run_installer env PICOCHILI_TEST_ARCH=x86_64 TMPDIR="$tmp" \
    "$INSTALLER" --base-url "$BASE" --dir "$dir"
if [ "$RC" -ne 0 ] || [ ! -x "$dir/picochili" ]; then
    fail "setup install for uninstall dry-run test failed: $OUT"
else
    run_installer "$INSTALLER" --uninstall --dry-run --dir "$dir"
    if [ "$RC" -ne 0 ]; then
        fail "uninstall --dry-run exited $RC: $OUT"
    elif [ ! -e "$dir/picochili" ]; then
        fail "uninstall --dry-run removed the binary"
    else
        ok
    fi
fi

if [ "$FAILURES" -ne 0 ]; then
    printf '%d installer test(s) failed\n' "$FAILURES" >&2
    exit 1
fi
printf 'All installer tests passed\n'

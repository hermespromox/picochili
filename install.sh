#!/bin/sh
# picochili installer — POSIX sh, no bashisms.
#
# Test hook: set PICOCHILI_TEST_ARCH to override `uname -m` (used by
# scripts/test-installer.sh). Not intended for normal users.
set -eu

BASE_URL="https://github.com/hermespromox/picochili/releases"
VERSION="latest"
INSTALL_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DRY_RUN=0
UNINSTALL=0
BIN_NAME="picochili"

usage() {
    cat <<EOF
Usage: install.sh [options]

Install picochili from GitHub releases.

Options:
  --dir DIR        Install directory (default: \${XDG_BIN_HOME:-\$HOME/.local/bin})
  --version TAG    Release tag to install (default: latest)
  --base-url URL   Base releases URL (default: $BASE_URL)
  --dry-run        Show what would be downloaded/installed; do not install
  --uninstall      Remove $BIN_NAME from the install directory
  -h, --help       Show this help

Environment:
  PICOCHILI_TEST_ARCH   Override architecture detection (test hook)

Install root: ${BASE_URL%/}/latest/download/<asset>          (default: latest)
              ${BASE_URL%/}/download/<tag>/<asset>            (with --version TAG)
Checksums:    <same base>/SHA256SUMS
EOF
}

die() {
    printf 'picochili: error: %s\n' "$*" >&2
    exit 1
}

need_value() {
    if [ "$#" -lt 2 ]; then
        printf 'picochili: error: %s requires a value\n' "$1" >&2
        exit 2
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dir)
            need_value "$@"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --dir=*)
            INSTALL_DIR="${1#*=}"
            shift
            ;;
        --version)
            need_value "$@"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#*=}"
            shift
            ;;
        --base-url)
            need_value "$@"
            BASE_URL="$2"
            shift 2
            ;;
        --base-url=*)
            BASE_URL="${1#*=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        --uninstall)
            UNINSTALL=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            if [ "$#" -gt 0 ]; then
                die "unexpected argument: $1"
            fi
            ;;
        -*)
            printf 'picochili: error: unknown option: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
        *)
            die "unexpected argument: $1"
            ;;
    esac
done

[ -n "$INSTALL_DIR" ] || die "install directory must not be empty"
[ -n "$VERSION" ] || die "version must not be empty"
[ -n "$BASE_URL" ] || die "base URL must not be empty"

# Uninstall does not need network, arch detection, or download tools.
if [ "$UNINSTALL" -eq 1 ]; then
    TARGET="${INSTALL_DIR%/}/${BIN_NAME}"
    if [ "$DRY_RUN" -eq 1 ]; then
        printf 'dry-run: would remove %s\n' "$TARGET"
        exit 0
    fi
    if [ -e "$TARGET" ] || [ -L "$TARGET" ]; then
        rm -f "$TARGET"
        printf 'Removed %s\n' "$TARGET"
    else
        printf '%s is not installed (nothing at %s)\n' "$BIN_NAME" "$TARGET"
    fi
    exit 0
fi

# OS detection: Linux only.
OS="$(uname -s)"
case "$OS" in
    Linux) ;;
    *)
        die "unsupported operating system '$OS': prebuilt binaries are Linux only"
        ;;
esac

# Architecture detection (PICOCHILI_TEST_ARCH is the documented test hook).
ARCH="${PICOCHILI_TEST_ARCH:-$(uname -m)}"
case "$ARCH" in
    x86_64|amd64)
        ASSET="picochili-x86_64-unknown-linux-musl"
        ;;
    aarch64|arm64)
        ASSET="picochili-aarch64-unknown-linux-musl"
        ;;
    armv7l|armv7*|armhf)
        ASSET="picochili-armv7-unknown-linux-musleabihf"
        ;;
    riscv64)
        ASSET="picochili-riscv64gc-unknown-linux-gnu"
        ;;
    *)
        die "unsupported architecture '$ARCH' (supported: x86_64, aarch64/arm64, armv7l/armv7*/armhf, riscv64)"
        ;;
esac

BASE_URL="${BASE_URL%/}"
if [ "$VERSION" = "latest" ]; then
  RELEASE_URL="${BASE_URL}/latest/download"
else
  RELEASE_URL="${BASE_URL}/download/${VERSION}"
fi
ASSET_URL="${RELEASE_URL}/${ASSET}"
SUMS_URL="${RELEASE_URL}/SHA256SUMS"
TARGET="${INSTALL_DIR%/}/${BIN_NAME}"

if [ "$DRY_RUN" -eq 1 ]; then
    printf 'dry-run: asset=%s\n' "$ASSET"
    printf 'dry-run: checksums URL=%s\n' "$SUMS_URL"
    printf 'dry-run: asset URL=%s\n' "$ASSET_URL"
    printf 'dry-run: would install to %s (mode 755)\n' "$TARGET"
    exit 0
fi

if ! command -v sha256sum >/dev/null 2>&1; then
    die "sha256sum is required but was not found in PATH"
fi

DOWNLOADER=""
if command -v curl >/dev/null 2>&1; then
    DOWNLOADER="curl"
elif command -v wget >/dev/null 2>&1; then
    DOWNLOADER="wget"
else
    die "curl or wget is required but neither was found in PATH"
fi

fetch() {
    # fetch URL DEST
    if [ "$DOWNLOADER" = "curl" ]; then
        curl -fsSL --retry 2 -o "$2" "$1"
    else
        wget -q -O "$2" "$1"
    fi
}

TMPDIR_WORK=""
cleanup() {
    if [ -n "${TMPDIR_WORK:-}" ] && [ -d "$TMPDIR_WORK" ]; then
        rm -rf "$TMPDIR_WORK"
    fi
}
trap cleanup EXIT
trap 'cleanup; exit 1' HUP INT TERM

TMPDIR_WORK="$(mktemp -d)" || die "failed to create temporary directory"
SUMS_FILE="${TMPDIR_WORK}/SHA256SUMS"
ASSET_FILE="${TMPDIR_WORK}/${ASSET}"

printf 'Downloading checksums from %s\n' "$SUMS_URL"
if ! fetch "$SUMS_URL" "$SUMS_FILE"; then
    die "failed to download SHA256SUMS from $SUMS_URL"
fi

EXPECTED="$(awk -v n="$ASSET" '{
    f = $2
    sub(/^\*/, "", f)
    sub(/^\.\//, "", f)
    if (f == n) { print $1; exit }
}' "$SUMS_FILE")"
if [ -z "$EXPECTED" ]; then
    die "no checksum entry for $ASSET in SHA256SUMS"
fi

printf 'Downloading %s\n' "$ASSET_URL"
if ! fetch "$ASSET_URL" "$ASSET_FILE"; then
    die "failed to download $ASSET_URL"
fi

ACTUAL="$(sha256sum "$ASSET_FILE" | awk '{ print $1 }')"
if [ "$ACTUAL" != "$EXPECTED" ]; then
    cleanup
    TMPDIR_WORK=""
    printf 'picochili: error: checksum mismatch for %s\n  expected: %s\n  actual:   %s\n' \
        "$ASSET" "$EXPECTED" "$ACTUAL" >&2
    exit 1
fi

printf 'Checksum verified: %s\n' "$ACTUAL"

if ! command -v install >/dev/null 2>&1; then
    die "install command not found in PATH"
fi

mkdir -p "$INSTALL_DIR" || die "failed to create install directory $INSTALL_DIR"
install -m 755 "$ASSET_FILE" "$TARGET" || die "failed to install $TARGET"

printf 'Installed %s to %s\n' "$BIN_NAME" "$TARGET"

case ":${PATH:-}:" in
    *":${INSTALL_DIR%/}:"*) ;;
    *)
        printf '\n%s is not on your PATH. Add it with:\n' "$INSTALL_DIR"
        printf '  export PATH="%s:$PATH"\n' "${INSTALL_DIR%/}"
        ;;
esac

printf '\nNext: run "%s setup" to configure picochili.\n' "$BIN_NAME"

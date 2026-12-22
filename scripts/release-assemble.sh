#!/bin/sh
# Assemble release assets from already-built picochili binaries.
#
# Usage: scripts/release-assemble.sh <out-dir> <src-dir> [<src-dir> ...]
#
# Each <src-dir> may contain binaries named picochili-<target> (exact
# contract names) or <target>/release/picochili. The four release targets
# are copied into <out-dir> under their exact asset names and SHA256SUMS is
# written in sha256sum format (filenames only).
set -eu

if [ "$#" -lt 2 ]; then
  echo "usage: $0 <out-dir> <src-dir> [<src-dir> ...]" >&2
  exit 2
fi

out=$1
shift
mkdir -p "$out"

targets="
x86_64-unknown-linux-musl
aarch64-unknown-linux-musl
armv7-unknown-linux-musleabihf
riscv64gc-unknown-linux-gnu
"

for target in $targets; do
  name="picochili-$target"
  found=""
  for src in "$@"; do
    if [ -f "$src/$name" ]; then
      found="$src/$name"
      break
    fi
    if [ -f "$src/$target/release/picochili" ]; then
      found="$src/$target/release/picochili"
      break
    fi
  done
  if [ -z "$found" ]; then
    echo "missing binary for $target" >&2
    exit 1
  fi
  cp "$found" "$out/$name"
  chmod 755 "$out/$name"
done

(
  cd "$out"
  # sha256sum format: "<hash>  <filename>", one line per asset.
  sha256sum picochili-* > SHA256SUMS
)
cat "$out/SHA256SUMS"

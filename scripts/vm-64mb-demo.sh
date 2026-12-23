#!/bin/sh
# Reproducible PicoChili 64 MiB Linux VM demo (QEMU, no KVM needed).
#
# Builds a tiny Linux 6.12 kernel, packs BusyBox + the static PicoChili release
# binary into an initramfs, starts the TLS mock LLM provider and boots QEMU with
# exactly 64 MiB of RAM. Prints the guest console at the end.
#
# Requirements: qemu-system-x86, busybox-static, cpio, gzip, openssl, python3,
# gcc, make, bc, flex, bison, libssl-dev, libelf-dev, curl, tar, xz.
# Env: PICOCHILI_VERSION (default v0.2.0), PICOCHILI_BIN (skip download),
#      WORK (default ./vm64-work).
set -eu

VERSION="${PICOCHILI_VERSION:-v0.2.0}"
REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
WORK="${WORK:-$PWD/vm64-work}"
mkdir -p "$WORK"
WORK="$(cd "$WORK" && pwd)"

log() { echo "== $*" >&2; }

# 1. Fetch the release binary (static musl x86_64).
BIN="${PICOCHILI_BIN:-$WORK/picochili-x86_64-unknown-linux-musl}"
if [ ! -f "$BIN" ]; then
  log "downloading $VERSION release binary"
  curl -fsSL -o "$BIN" \
    "https://github.com/hermespromox/picochili/releases/download/$VERSION/picochili-x86_64-unknown-linux-musl"
fi
chmod 755 "$BIN"

# 2. Build a tiny kernel (cached across runs).
KIMG="$WORK/vmlinuz-tiny"
if [ ! -f "$KIMG" ]; then
  log "building tiny Linux 6.12 kernel (a few minutes)"
  cd "$WORK"
  [ -f linux-6.12.tar.xz ] || curl -fsSL -O https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.12.tar.xz
  rm -rf linux-6.12 && tar xf linux-6.12.tar.xz
  cd linux-6.12
  make -s tinyconfig
  S=./scripts/config
  "$S" -e 64BIT -e SMP -e PCI -e NET -e INET -e NETDEVICES -e E1000 -e VIRTIO_PCI -e BLOCK
  "$S" -e BLK_DEV_INITRD -e RD_GZIP -e BINFMT_ELF -e BINFMT_SCRIPT
  "$S" -e DEVTMPFS -e DEVTMPFS_MOUNT -e TMPFS -e PROC_FS -e SYSFS -e MULTIUSER
  "$S" -e TTY -e SERIAL_8250 -e SERIAL_8250_CONSOLE -e PRINTK -e EARLY_PRINTK
  "$S" -e FUTEX -e EPOLL -e SIGNALFD -e TIMERFD -e EVENTFD -e AIO -e UNIX \
       -e MEMFD_CREATE -e SECCOMP -e FHANDLE -e FSNOTIFY -e INOTIFY_USER
  "$S" -e X86_64 -e X86_TSC -e HPET -e ACPI -d DRM -d SOUND -d USB_SUPPORT -d WLAN -d WIRELESS -d MODULES
  make olddefconfig >/dev/null
  # boot/compressed overrides KBUILD_CFLAGS without -std=gnu11, so a host gcc
  # whose default is C23 (gcc 15+) breaks Linux 6.12. Use KERNEL_CC (CI pins
  # gcc-13) when provided.
  KERNEL_CC="${KERNEL_CC:-gcc}"
  if ! make -j"$(nproc)" CC="$KERNEL_CC" bzImage >build.log 2>&1; then
    echo "== tiny kernel build failed; build.log tail:" >&2
    tail -40 build.log >&2
    exit 1
  fi
  cp arch/x86/boot/bzImage "$KIMG"
fi

# 3. Throwaway CA + server cert for the TLS mock provider (SAN 10.0.2.2).
NET="$WORK/net"
if [ ! -f "$NET/srv.crt" ]; then
  mkdir -p "$NET" && cd "$NET"
  openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.crt -days 30 -subj "/CN=picochili-test-ca" 2>/dev/null
  openssl req -newkey rsa:2048 -nodes -keyout srv.key -out srv.csr -subj "/CN=10.0.2.2" 2>/dev/null
  printf 'subjectAltName=IP:10.0.2.2,IP:127.0.0.1\n' > ext.cnf
  openssl x509 -req -in srv.csr -CA ca.crt -CAkey ca.key -CAcreateserial -out srv.crt -days 30 -extfile ext.cnf 2>/dev/null
fi

# 4. Start the TLS mock LLM provider on an ephemeral port (all interfaces).
rm -f "$NET/mock.port"
python3 "$REPO_DIR/scripts/mock_openai.py" --host 0.0.0.0 --port 0 \
  --port-file "$NET/mock.port" --certfile "$NET/srv.crt" --keyfile "$NET/srv.key" \
  >"$NET/mock.log" 2>&1 &
MOCK_PID=$!
trap 'kill "$MOCK_PID" 2>/dev/null || true' EXIT
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do [ -s "$NET/mock.port" ] && break; sleep 0.5; done
MOCK_PORT="$(cat "$NET/mock.port")"
log "mock LLM provider on 0.0.0.0:$MOCK_PORT"

# 5. Build the initramfs.
IR="$WORK/ir"
rm -rf "$IR"
mkdir -p "$IR/bin" "$IR/proc" "$IR/sys" "$IR/dev" "$IR/tmp" "$IR/secrets" "$IR/data" "$IR/workspace"
cp /usr/bin/busybox "$IR/bin/busybox"
for a in sh mount cat sleep ls grep head kill mkdir ifconfig route printf tail; do ln -sf busybox "$IR/bin/$a"; done
cp "$BIN" "$IR/picochili"
chmod 755 "$IR/picochili"
cp "$NET/ca.crt" "$IR/ca.crt"
echo dummy >"$IR/secrets/model"
echo dummy >"$IR/secrets/telegram-missing"
sed "s/__MOCK_PORT__/$MOCK_PORT/" >"$IR/cfg.toml" <<'EOF'
schema_version = 1
data_dir = "/data"
workspace = "/workspace"

[provider]
kind = "openai-compatible"
base_url = "https://10.0.2.2:__MOCK_PORT__/v1"
model = "mock-model"
key_file = "/secrets/model"
ca_file = "/ca.crt"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "/secrets/telegram-missing"
owner_id = 123456789
chat_id = 123456789

[limits]
active_turns = 1
queue_depth = 16
turn_timeout_secs = 180
max_calls = 16
storage_mib = 64
EOF
cat >"$IR/init" <<'EOF'
#!/bin/sh
/bin/busybox --install -s /bin 2>/dev/null
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev 2>/dev/null
echo "=== PICOCHILI 64 MiB LINUX VM DEMO"
echo "kernel: $(uname -srm)  qemu -m 64"
grep -E 'MemTotal|MemFree' /proc/meminfo
ifconfig eth0 10.0.2.15 netmask 255.255.255.0 up 2>&1 | head -2
route add default gw 10.0.2.2 2>&1 | head -2
echo "=== version:"; /picochili --version
echo "=== doctor (head):"; /picochili doctor --config /cfg.toml 2>&1 | grep -E "^(picochili|config|data_dir|provider|channels|tools|memory)" | head -8
echo "=== one-shot agent turn vs remote LLM mock (10.0.2.2):"
/picochili run --prompt "Reply with OK" --config /cfg.toml 2>/tmp/run.err
RUN_RC=$?
echo "run_rc=$RUN_RC"
echo "=== daemon idle (3s):"
/picochili daemon --config /cfg.toml >/tmp/d.out 2>/tmp/d.err &
PID=$!
sleep 3
DAEMON_OK=0
if [ -r /proc/$PID/status ]; then grep -E 'VmRSS|VmHWM' /proc/$PID/status; DAEMON_OK=1; else echo "daemon exited early"; fi
grep -E 'MemFree|MemAvailable' /proc/meminfo
kill -TERM $PID; sleep 6
CLEAN_OK=0
if [ -d /proc/$PID ]; then echo "daemon still running"; kill -9 $PID; else echo "clean SIGTERM exit"; CLEAN_OK=1; fi
echo "=== daemon stderr:"; head -2 /tmp/d.err
echo "=== data dir:"; ls /data 2>/dev/null | tr '\n' ' '; echo
echo "gate: run_rc=$RUN_RC daemon=$DAEMON_OK clean_sigterm=$CLEAN_OK"
echo "=== DONE-64MB-DEMO"
sleep 1
exit 0
EOF
chmod 755 "$IR/init"
(cd "$IR" && find . | cpio -o -H newc 2>/dev/null | gzip -9 >"$WORK/initrd64.gz")

# 6. Boot QEMU with exactly 64 MiB of RAM.
log "booting QEMU -m 64"
timeout 420 qemu-system-x86_64 -m 64 -machine pc -accel tcg -smp 1 -cpu qemu64 \
  -display none -serial mon:stdio -nic user,model=e1000 \
  -kernel "$KIMG" -initrd "$WORK/initrd64.gz" \
  -append "console=ttyS0 panic=-1 quiet" -no-reboot >"$WORK/console.log" 2>&1 || true
sed -n '/=== PICOCHILI/,$p' "$WORK/console.log" | tr -d '\r' | grep -v '^\[' || true
grep -q 'DONE-64MB-DEMO' "$WORK/console.log" || {
  echo "demo did not complete; console.log tail:" >&2
  tail -40 "$WORK/console.log" | tr -d '\r' >&2
  exit 1
}
grep -q 'gate: run_rc=0 daemon=1 clean_sigterm=1' "$WORK/console.log" \
  || { echo "guest gate failed (need run_rc=0, live daemon, clean SIGTERM); see $WORK/console.log" >&2; exit 1; }

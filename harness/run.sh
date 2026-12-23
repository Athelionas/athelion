#!/bin/bash
# Test harness for what needs a whole system. Runs entirely rootless:
#   * podman builds an Arch Linux image holding the kernel and the test
#     tools;
#   * a KVM virtual machine boots that kernel with the image as root file
#     system (9p, read-only, tmpfs overlay) and this repository at /work.
# The virtual machine has no network device: what the tests connect is
# inside it.
#
# Usage: harness/run.sh [--rebuild] [--no-build] [--cpus N] units|shell|run [ARGS...]
#   units: boots systemd and tests packaging/systemd/athelion.service as
#          the package installs it, sandbox included (guest/units.sh).
#   shell: a root shell in the VM.
#   run: executes ARGS as a command in the VM (for debugging).
#   --no-build: use target/release/athelion and athelion-daemon as they
#          are (built elsewhere, as in CI).
set -euo pipefail
HARNESS=$(cd "$(dirname "$0")" && pwd)
REPO=$(dirname "$HARNESS")
OUT=$HARNESS/out
IMAGE=athelion-harness
CPUS=4
REBUILD=
BUILD=1
while [[ $# -gt 0 ]]; do
    case $1 in
        --rebuild) REBUILD=1; shift ;;
        --no-build) BUILD=; shift ;;
        --cpus) CPUS=$2; shift 2 ;;
        *) break ;;
    esac
done
MODE=${1:-units}
shift || true
[[ $MODE =~ ^(units|shell|run)$ ]] || { echo "unknown mode $MODE" >&2; exit 2; }
[[ -w /dev/kvm ]] || { echo "/dev/kvm is not accessible" >&2; exit 1; }

if [[ -n $BUILD ]]; then
    echo ">> building athelion (the web UI must be built: see CLAUDE.md)"
    (cd "$REPO" && cargo build --locked --release --quiet -p athelion-cli -p athelion-daemon --features athelion-daemon/webui)
else
    for program in athelion athelion-daemon; do
        [[ -x $REPO/target/release/$program ]] || { echo "target/release/$program is missing" >&2; exit 1; }
    done
fi

if [[ -n $REBUILD ]] || ! podman image exists "$IMAGE"; then
    echo ">> building the $IMAGE image"
    podman build -t "$IMAGE" -f "$HARNESS/Containerfile" "$HARNESS"
fi
mkdir -p "$OUT"
IMAGE_ID=$(podman image inspect "$IMAGE" --format '{{.Id}}')
if [[ ! -f $OUT/image-id || $(cat "$OUT/image-id") != "$IMAGE_ID" ]]; then
    echo ">> exporting the root file system"
    rm -rf "$OUT/rootfs" "$OUT/boot"
    mkdir -p "$OUT/rootfs" "$OUT/boot"
    container=$(podman create "$IMAGE")
    podman export "$container" | tar -x --no-same-owner --no-same-permissions -C "$OUT/rootfs" 2>/dev/null || true
    podman run --rm -v "$OUT/boot:/out:Z" "$IMAGE" make-initramfs /out
    podman rm -f "$container" >/dev/null
    echo "$IMAGE_ID" >"$OUT/image-id"
fi

rm -f "$OUT/status"
: >"$OUT/args"
for arg in "$@"; do printf '%s\n' "$arg" >>"$OUT/args"; done
echo ">> booting $(cat "$OUT/boot/kernel-version") with $CPUS CPUs ($MODE)"
qemu-system-x86_64 \
    -machine q35,accel=kvm -cpu host -smp "$CPUS" -m 2048 \
    -nographic -no-reboot -nic none \
    -kernel "$OUT/boot/vmlinuz" -initrd "$OUT/boot/initramfs.img" \
    -append "console=ttyS0 panic=-1 quiet loglevel=4 harness.mode=$MODE" \
    -virtfs "local,path=$OUT/rootfs,mount_tag=rootfs,security_model=none,readonly=on" \
    -virtfs "local,path=$REPO,mount_tag=work,security_model=none"
status=$(cat "$OUT/status" 2>/dev/null || echo "no status (the VM crashed?)")
echo ">> $MODE finished: $status"
[[ $status == 0 ]]

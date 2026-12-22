#!/usr/bin/env bash
# build-btrfs-image.sh RUN_ID IMAGE -- the matrix's image op: put a fresh
# copy of IMAGE in $HOST_IMAGE_DIR/RUN_ID/ for one scenario.
#
# The images are scripts/build-fixtures.sh's: mkfs.btrfs, populated by the
# kernel. That needs Linux and root, so a Windows runner cannot make them;
# CI builds them on ubuntu-latest and points BTRFS_PREBUILT_IMAGES at them.
# Without it, a Linux root shell builds them here; anywhere else this
# fails and says what to do, rather than running the matrix against
# nothing.
set -euo pipefail

[ $# -eq 2 ] || { echo "build-btrfs-image.sh: usage: build-btrfs-image.sh RUN_ID IMAGE" >&2; exit 2; }
run_id="$1"
image="$2"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dest="${HOST_IMAGE_DIR:?build-btrfs-image.sh: HOST_IMAGE_DIR is not set; run through scripts/run-matrix.sh}/$run_id"

src_dir="${BTRFS_PREBUILT_IMAGES:-}"
if [ -z "$src_dir" ]; then
    if [ "$(uname -s)" = Linux ] && [ "$(id -u)" = 0 ]; then
        src_dir="$repo_root/.fixtures"
        [ -f "$src_dir/$image" ] || bash "$repo_root/scripts/build-fixtures.sh" "$src_dir"
    else
        echo "build-btrfs-image.sh: no BTRFS_PREBUILT_IMAGES, and the images need mkfs.btrfs and root (Linux)." >&2
        echo "  Build them on Linux with: sudo scripts/build-fixtures.sh DIR, then set BTRFS_PREBUILT_IMAGES=DIR." >&2
        exit 1
    fi
fi
[ -f "$src_dir/$image" ] || { echo "build-btrfs-image.sh: $src_dir has no $image" >&2; exit 1; }
mkdir -p "$dest"
cp "$src_dir/$image" "$dest/$image"
echo "[build-btrfs-image] $image -> $dest"
# The two-device RAID1 pool fixture is two files: staging either member
# stages both, so every scenario that names btrfs-pool-1.img has the
# second member beside it for --device.
if [ "$image" = "btrfs-pool-1.img" ]; then
    [ -f "$src_dir/btrfs-pool-2.img" ] || { echo "build-btrfs-image.sh: $src_dir has no btrfs-pool-2.img" >&2; exit 1; }
    cp "$src_dir/btrfs-pool-2.img" "$dest/btrfs-pool-2.img"
    echo "[build-btrfs-image] btrfs-pool-2.img -> $dest"
fi

#!/usr/bin/env bash
#
# Build the Btrfs images the tests and the Windows matrix read.
#
# A real filesystem, made by mkfs.btrfs and populated by the Linux kernel,
# so a test that reads it checks this driver against what Btrfs actually
# writes rather than against our own idea of it. An image this repository
# built by hand would share the driver's reading of the format, and the
# two would agree with each other while disagreeing with every real
# volume.
#
# Fixtures built:
#
# - btrfs-content.img: one 300 MiB single-device volume.
# - btrfs-pool-1.img + btrfs-pool-2.img: a two-device pool with RAID1
#   metadata and data, the same deliberate content on both members so a
#   pool read is compared with the single-device read and with what the
#   Linux kernel mounted from the same bytes.
# - btrfs-md-1.img + btrfs-md-2.img: a two-member Linux md RAID1 array
#   with mdadm metadata, carrying the same deliberate Btrfs content.
# - btrfs-lvm.img: a disk holding an LVM physical volume, volume group
#   and logical volume with the same deliberate Btrfs content.
# - btrfs-partitioned-md.img: a GPT disk whose two Linux partitions are
#   the members of an md RAID1 array carrying the same Btrfs content.
# - btrfs-partitioned-lvm.img: a GPT disk with a plain Btrfs partition
#   beside an LVM PV/VG/LV partition, both carrying the same content.
# - btrfs-unsupported-layer.img: a GPT disk whose Linux partition holds
#   an LVM physical volume with no volume group, so the layer is named
#   as unsupported rather than reported as a Btrfs superblock error.
#
# WHAT IT NEEDS. mkfs.btrfs and btrfs (btrfs-progs), mdadm, lvm2 and
# root, to loop-mount the images and populate them. That means Linux:
# CI runs it on ubuntu-latest. On macOS there is no mkfs.btrfs.
#
# THE CONTENT IS DELIBERATE. Every file exists because a test asserts
# something specific about it (tests/mount_reads.rs, test-matrix.json).
# Adding a case means adding a file here and asserting on it there.
#
# Usage:  scripts/build-fixtures.sh [output-dir]     (default: .fixtures)
set -euo pipefail

OUT=${1:-.fixtures}
IMG="$OUT/btrfs-content.img"
POOL1="$OUT/btrfs-pool-1.img"
POOL2="$OUT/btrfs-pool-2.img"
MD1="$OUT/btrfs-md-1.img"
MD2="$OUT/btrfs-md-2.img"
LVMIMG="$OUT/btrfs-lvm.img"
PMDIMG="$OUT/btrfs-partitioned-md.img"
PLVMIMG="$OUT/btrfs-partitioned-lvm.img"
UNSUPIMG="$OUT/btrfs-unsupported-layer.img"

for tool in mkfs.btrfs btrfs python3 chattr lsattr losetup mdadm pvcreate vgcreate lvcreate sfdisk; do
  command -v "$tool" >/dev/null || {
    echo "build-fixtures.sh: $tool not found. Install btrfs-progs, e2fsprogs, util-linux, mdadm and lvm2 (Linux); this cannot run on macOS." >&2
    exit 1
  }
done
[ "$(id -u)" = 0 ] || { echo "build-fixtures.sh: must run as root: the image has to be mounted to populate it" >&2; exit 1; }

mkdir -p "$OUT"

# --- the deliberate content ------------------------------------------

populate() {
  local mnt="$1"

  # A short file whose exact bytes a test compares. Small enough that Btrfs
  # stores it inline, inside its extent item in the tree, rather than in a
  # data extent: a different read path from every larger file here.
  printf 'hello btrfs' > "$mnt/small.txt"

  # Empty: a zero-length read must succeed and return nothing.
  : > "$mnt/empty.txt"

  # 3 MiB with a POSITION-DEPENDENT pattern: each 8-byte group holds its own
  # index, little-endian. A ranged read that returns the right NUMBER of
  # bytes from the WRONG OFFSET fails, which a constant fill would hide.
  python3 - "$mnt/pattern.bin" <<'PY'
import sys
size = 3 * 1024 * 1024
with open(sys.argv[1], "wb") as f:
    f.write(b"".join(i.to_bytes(8, "little") for i in range(size // 8)))
PY

  # A nodatacow file: the one kind the driver overwrites in place. +C on the
  # directory, before anything is written into it, makes the kernel create
  # each file in it NODATACOW and NODATASUM; on a file that already holds data
  # the attribute does nothing. 1 MiB of the same position-dependent pattern,
  # so an overwrite that lands at the wrong offset, or disturbs a byte beside
  # it, shows. Checked with lsattr: a kernel that ignored +C would leave the
  # write tests with nothing to write.
  mkdir -p "$mnt/nocow"
  chattr +C "$mnt/nocow"
  python3 - "$mnt/nocow/data.bin" <<'PY'
import sys
size = 1024 * 1024
with open(sys.argv[1], "wb") as f:
    f.write(b"".join(i.to_bytes(8, "little") for i in range(size // 8)))
PY
  lsattr "$mnt/nocow/data.bin" | awk '{print $1}' | grep -q C || {
    echo "build-fixtures.sh: nocow/data.bin did not come out nodatacow" >&2
    exit 1
  }

  # Nested directories, so path walking goes past one level.
  mkdir -p "$mnt/dir/nested/deep"
  printf 'level three' > "$mnt/dir/nested/deep/leaf.txt"
  printf 'level one' > "$mnt/dir/one.txt"

  # 200 entries: a directory whose index spans more than one tree leaf.
  mkdir -p "$mnt/manyentries"
  for i in $(seq 1 200); do printf 'e%s' "$i" > "$mnt/manyentries/entry-$i.txt"; done

  # Symlinks: to a file, to a directory, into a subvolume, to the nodatacow
  # file, and two that fail -- a dangling target is a normal thing on disk
  # rather than an error, and a relative target climbing above the volume root
  # must not resolve to somewhere else on the host.
  ln -s /small.txt "$mnt/link-to-small"
  ln -s /nowhere-at-all "$mnt/dangling-link"
  ln -s /dir "$mnt/link-to-dir"
  ln -s /subvol/inside.txt "$mnt/link-to-subvol"
  ln -s /nocow/data.bin "$mnt/link-to-nocow"
  ln -s ../../outside "$mnt/escaping-link"

  # A name that is not ASCII. Btrfs stores names as bytes.
  printf 'unicode name' > "$mnt/naïve-café.txt"

  # Directory names with bytes Windows cannot show unchanged, and names whose
  # representation would exceed Windows's 255 UTF-16-unit component limit.
  # They live below /compressed so the kernel text oracle on the root listing
  # still compares ordinary names exactly.
  mkdir -p "$mnt/compressed/names"
  printf 'short entry' > "$mnt/compressed/names/short.txt"
  python3 - "$mnt/compressed/names" <<'NAMES'
import os, sys
base = os.fsencode(sys.argv[1])
for name, data in [
    (b"back\\slash.txt", b"backslash entry"),
    (b"colon:name.txt", b"colon entry"),
    (b"CON", b"reserved entry"),
    (b"trailing.", b"trailing dot entry"),
    (b"long-" + b"\xff" * 126, b"long non-utf8 entry"),
]:
    fd = os.open(os.path.join(base, name), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    os.write(fd, data)
    os.close(fd)
NAMES

  # Crafted symlink chains: one exceeds the total component limit, the other
  # exceeds the total expanded-target byte limit, while both stay well within
  # MAX_SYMLINKS=40 and Linux's per-link PATH_MAX.
  mkdir -p "$mnt/compressed/chain"
  python3 - "$mnt/compressed/chain" <<'CHAINS'
import os, sys
base = os.fsencode(sys.argv[1])
# 24 links, each target 12 repeats of the 255-byte name and `..`: 24*30
# components (< component cap) but ~24*3.1 KiB of target bytes.
long_name = b"a" * 255
os.mkdir(os.path.join(base, long_name))
for i in range(22, -1, -1):
    if i == 22:
        target = b"/small.txt"
    else:
        target = (long_name + b"/../") * 12 + b"bytes-link-%02d" % (i + 1)
    os.symlink(target, os.path.join(base, b"bytes-link-%02d" % i))
# 12 links, each target 60 repeats of `dir/..`: 12*124 components > 1024.
for i in range(11, -1, -1):
    if i == 11:
        target = b"/dir/../" * 60 + b"small.txt"
    else:
        target = b"/dir/../" * 60 + b"compressed/chain/" + b"component-link-%02d" % (i + 1)
    os.symlink(target, os.path.join(base, b"component-link-%02d" % i))
CHAINS

  # A directory holding a name with a byte that is not valid UTF-8. Linux
  # and Btrfs allow it; Windows cannot be handed those bytes directly, so
  # the driver's listing represents it deterministically instead of
  # dropping it. It lives in its own directory so the kernel text oracle
  # on the root listing keeps comparing ordinary names exactly.
  mkdir -p "$mnt/raw-names"
  python3 - "$mnt/raw-names" <<'INNER'
import os, sys
name = b"nonutf-\xff.txt"
path = os.path.join(os.fsencode(sys.argv[1]), name)
fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
os.write(fd, b"non-utf8 content")
os.close(fd)
INNER

  # Compressed extents, one file per algorithm the kernel writes: zlib, lzo
  # and zstd each have their own decoder in the reader. The property on the
  # directory makes the kernel compress what is written into it; the content
  # is compressible text, so it does compress, and every line carries its
  # own number so a misplaced block fails the hash.
  mkdir -p "$mnt/compressed"
  for algo in zlib lzo zstd; do
    btrfs property set "$mnt/compressed" compression "$algo"
    python3 - "$mnt/compressed/$algo.txt" <<'PY'
import sys
with open(sys.argv[1], "w") as f:
    for i in range(65536):
        f.write(f"compressible line {i:08d}\n")
PY
    sync
  done

  # A subvolume, and a read-only snapshot of it: a directory entry that
  # names another tree rather than an inode, which the driver must cross.
  btrfs subvolume create "$mnt/subvol" >/dev/null
  printf 'inside a subvolume' > "$mnt/subvol/inside.txt"
  sync
  btrfs subvolume snapshot -r "$mnt/subvol" "$mnt/snap" >/dev/null
  sync
}

# --- the single-device fixture ---------------------------------------

rm -f "$IMG"
MNT=$(mktemp -d)
SINGLE_LOOP=""
cleanup_single() {
  umount "$MNT" 2>/dev/null || true
  rmdir "$MNT" 2>/dev/null || true
  if [ -n "$SINGLE_LOOP" ]; then
    losetup -d "$SINGLE_LOOP" 2>/dev/null || true
  fi
}
trap cleanup_single EXIT

# 300 MiB: comfortably over mkfs.btrfs's minimum for a single device,
# small enough to build in seconds and to hand between CI jobs.
truncate -s 300M "$IMG"
mkfs.btrfs -q -L WINTEST -U 8b41f7c2-19d5-4e6a-b0f3-62ad95c07e1f "$IMG"
SINGLE_LOOP=$(losetup --find --show "$IMG")
mount "$SINGLE_LOOP" "$MNT"
populate "$MNT"
umount "$MNT"
rmdir "$MNT"
losetup -d "$SINGLE_LOOP"
SINGLE_LOOP=""
trap - EXIT

# --- the two-device RAID1 pool fixture --------------------------------

rm -f "$POOL1" "$POOL2"
POOL_MNT=$(mktemp -d)
POOL_LA=""
POOL_LB=""
cleanup_pool() {
  umount "$POOL_MNT" 2>/dev/null || true
  rmdir "$POOL_MNT" 2>/dev/null || true
  [ -z "$POOL_LA" ] || losetup -d "$POOL_LA" 2>/dev/null || true
  [ -z "$POOL_LB" ] || losetup -d "$POOL_LB" 2>/dev/null || true
}
trap cleanup_pool EXIT

# 128 MiB per member, RAID1 metadata and data: the same deliberate
# content on a pool spanning two files, so every read path is exercised
# across member extents as well as on the single-device image.
truncate -s 128M "$POOL1" "$POOL2"
mkfs.btrfs -q -L POOLTEST -d raid1 -m raid1 "$POOL1" "$POOL2"
POOL_LA=$(losetup --find --show "$POOL1")
POOL_LB=$(losetup --find --show "$POOL2")
mount -t btrfs "$POOL_LA" "$POOL_MNT" -o "device=$POOL_LB"
populate "$POOL_MNT"
umount "$POOL_MNT"
rmdir "$POOL_MNT"
losetup -d "$POOL_LA" "$POOL_LB"
POOL_LA=""
POOL_LB=""
trap - EXIT

# --- the Linux md RAID1 fixture ---------------------------------------

rm -f "$MD1" "$MD2"
MD_MNT=$(mktemp -d)
MD_LA=""
MD_LB=""
MD_ARRAY=""
cleanup_md() {
  umount "$MD_MNT" 2>/dev/null || true
  rmdir "$MD_MNT" 2>/dev/null || true
  if [ -n "$MD_ARRAY" ]; then
    mdadm --stop "$MD_ARRAY" >/dev/null 2>&1 || true
  fi
  [ -z "$MD_LA" ] || losetup -d "$MD_LA" 2>/dev/null || true
  [ -z "$MD_LB" ] || losetup -d "$MD_LB" 2>/dev/null || true
}
trap cleanup_md EXIT

# 128 MiB per member, RAID1 with an mdadm 1.2 superblock: every member
# carries the whole array, so a driver that understands the md layer can
# read the Btrfs volume from one member image.
truncate -s 128M "$MD1" "$MD2"
MD_LA=$(losetup --find --show "$MD1")
MD_LB=$(losetup --find --show "$MD2")
MD_ARRAY="/dev/md/btrfsmd"
mdadm --create "$MD_ARRAY" --run --metadata=1.2 --level=raid1 --raid-devices=2 \
  --bitmap=none "$MD_LA" "$MD_LB"
mkfs.btrfs -q -L MDTEST "$MD_ARRAY"
mount "$MD_ARRAY" "$MD_MNT"
populate "$MD_MNT"
umount "$MD_MNT"
rmdir "$MD_MNT"
MD_MNT=""
mdadm --stop "$MD_ARRAY"
MD_ARRAY=""
losetup -d "$MD_LA" "$MD_LB"
MD_LA=""
MD_LB=""
trap - EXIT

# --- the LVM fixture ---------------------------------------------------

rm -f "$LVMIMG"
LVM_MNT=$(mktemp -d)
LVM_LOOP=""
LVM_VG="btrfsvgtest"
LVM_LV="btrfslv"
cleanup_lvm() {
  umount "$LVM_MNT" 2>/dev/null || true
  rmdir "$LVM_MNT" 2>/dev/null || true
  lvchange -an "$LVM_VG/$LVM_LV" 2>/dev/null || true
  vgchange -an "$LVM_VG" 2>/dev/null || true
  vgremove -ff -y "$LVM_VG" >/dev/null 2>&1 || true
  if [ -n "$LVM_LOOP" ]; then
    pvremove -ff -y "$LVM_LOOP" >/dev/null 2>&1 || true
    losetup -d "$LVM_LOOP" 2>/dev/null || true
  fi
}
trap cleanup_lvm EXIT

# A 256 MiB disk with one PV, one VG and a 200 MiB logical volume
# carrying the Btrfs filesystem.
truncate -s 256M "$LVMIMG"
LVM_LOOP=$(losetup --find --show "$LVMIMG")
pvcreate -ff -y "$LVM_LOOP"
vgcreate -y "$LVM_VG" "$LVM_LOOP"
lvcreate -y -L 200M -n "$LVM_LV" "$LVM_VG"
LVM_DEV="/dev/$LVM_VG/$LVM_LV"
mkfs.btrfs -q -L LVMTEST "$LVM_DEV"
mount "$LVM_DEV" "$LVM_MNT"
populate "$LVM_MNT"
umount "$LVM_MNT"
rmdir "$LVM_MNT"
LVM_MNT=""
# Deactivate the volume and detach the loop, leaving the PV label, VG
# metadata and logical volume on the disk image exactly as an attached
# Linux disk has them. Removing the VG or PV here would wipe the very
# metadata the fixture exists to exercise.
lvchange -an "$LVM_VG/$LVM_LV"
vgchange -an "$LVM_VG"
losetup -d "$LVM_LOOP"
LVM_LOOP=""
trap - EXIT

# --- the partitioned md RAID1 fixture ----------------------------------

rm -f "$PMDIMG"
PMD_LOOP=""
PMD_ARRAY="/dev/md/btrfspmd"
cleanup_partitioned_md() {
  if [ -n "$PMD_ARRAY" ]; then
    mdadm --stop "$PMD_ARRAY" >/dev/null 2>&1 || true
  fi
  if [ -n "$PMD_LOOP" ]; then
    losetup -d "$PMD_LOOP" 2>/dev/null || true
  fi
}
trap cleanup_partitioned_md EXIT

# One 300 MiB GPT disk with two 140 MiB Linux partitions; the partitions
# are the two RAID1 members, so the array exists only behind the partition
# table.
truncate -s 300M "$PMDIMG"
printf 'label: gpt\n, 140M, L\n, 140M, L\n' | sfdisk --quiet "$PMDIMG"
PMD_LOOP=$(losetup --find --show --partscan "$PMDIMG")
for _ in $(seq 1 50); do [ -b "${PMD_LOOP}p1" ] && [ -b "${PMD_LOOP}p2" ] && break; sleep 0.1; done
mdadm --create "$PMD_ARRAY" --run --metadata=1.2 --level=raid1 --raid-devices=2 \
  --bitmap=none "${PMD_LOOP}p1" "${PMD_LOOP}p2"
mkfs.btrfs -q -L MDPART "$PMD_ARRAY"
PMD_MNT=$(mktemp -d)
mount "$PMD_ARRAY" "$PMD_MNT"
populate "$PMD_MNT"
umount "$PMD_MNT"
rmdir "$PMD_MNT"
mdadm --stop "$PMD_ARRAY"
PMD_ARRAY=""
losetup -d "$PMD_LOOP"
PMD_LOOP=""
trap - EXIT

# --- the partitioned LVM fixture ---------------------------------------

rm -f "$PLVMIMG"
PLVM_LOOP=""
PLVM_VG="btrfspartvg"
PLVM_LV="btrfspartlv"
cleanup_partitioned_lvm() {
  lvchange -an "$PLVM_VG/$PLVM_LV" 2>/dev/null || true
  vgchange -an "$PLVM_VG" 2>/dev/null || true
  if [ -n "$PLVM_LOOP" ]; then
    losetup -d "$PLVM_LOOP" 2>/dev/null || true
  fi
}
trap cleanup_partitioned_lvm EXIT

# A 320 MiB GPT disk: partition 1 is a plain Btrfs filesystem and partition
# 2 is an LVM PV/VG/LV holding another. Both carry the deliberate content,
# so a test can select either partition by number and compare with the
# single-device fixture.
truncate -s 320M "$PLVMIMG"
printf 'label: gpt\n, 140M, L\n, 150M, L\n' | sfdisk --quiet "$PLVMIMG"
PLVM_LOOP=$(losetup --find --show --partscan "$PLVMIMG")
for _ in $(seq 1 50); do [ -b "${PLVM_LOOP}p1" ] && [ -b "${PLVM_LOOP}p2" ] && break; sleep 0.1; done
mkfs.btrfs -q -L PARTTEST "${PLVM_LOOP}p1"
PLVM_MNT=$(mktemp -d)
mount "${PLVM_LOOP}p1" "$PLVM_MNT"
populate "$PLVM_MNT"
umount "$PLVM_MNT"
pvcreate -ff -y "${PLVM_LOOP}p2" >/dev/null
vgcreate -y "$PLVM_VG" "${PLVM_LOOP}p2" >/dev/null
lvcreate -y -L 110M -n "$PLVM_LV" "$PLVM_VG" >/dev/null
PLVM_DEV="/dev/$PLVM_VG/$PLVM_LV"
mkfs.btrfs -q -L LVMPART "$PLVM_DEV"
mount "$PLVM_DEV" "$PLVM_MNT"
populate "$PLVM_MNT"
umount "$PLVM_MNT"
rmdir "$PLVM_MNT"
lvchange -an "$PLVM_VG/$PLVM_LV"
vgchange -an "$PLVM_VG"
losetup -d "$PLVM_LOOP"
PLVM_LOOP=""
trap - EXIT

# --- the unsupported-layer fixture -------------------------------------

rm -f "$UNSUPIMG"
UNSUP_LOOP=""
cleanup_unsupported() {
  if [ -n "$UNSUP_LOOP" ]; then
    losetup -d "$UNSUP_LOOP" 2>/dev/null || true
  fi
}
trap cleanup_unsupported EXIT

# A 64 MiB GPT disk with one LVM physical volume partition and no volume
# group: the walker refuses it as an unclaimed physical volume, which the
# driver reports as an unsupported disk layer.
truncate -s 64M "$UNSUPIMG"
printf 'label: gpt\n, 60M, L\n' | sfdisk --quiet "$UNSUPIMG"
UNSUP_LOOP=$(losetup --find --show --partscan "$UNSUPIMG")
for _ in $(seq 1 50); do [ -b "${UNSUP_LOOP}p1" ] && break; sleep 0.1; done
pvcreate -ff -y "${UNSUP_LOOP}p1" >/dev/null
losetup -d "$UNSUP_LOOP"
UNSUP_LOOP=""
trap - EXIT

echo "built $IMG"
ls -la "$IMG"
echo "built $POOL1 and $POOL2"
ls -la "$POOL1" "$POOL2"
echo "built $MD1 and $MD2"
ls -la "$MD1" "$MD2"
echo "built $LVMIMG"
ls -la "$LVMIMG"
echo "built $PMDIMG"
ls -la "$PMDIMG"
echo "built $PLVMIMG"
ls -la "$PLVMIMG"
echo "built $UNSUPIMG"
ls -la "$UNSUPIMG"

#!/usr/bin/env bash
# oracle-pool.sh BINARY IMAGE1 IMAGE2 -- the multi-device pool read and
# write paths, judged by the Linux kernel and Btrfs's own tools rather
# than by this driver.
#
# On copies of the two RAID1 member images (scripts/build-fixtures.sh's),
# BINARY's `info`, `ls` and `cat` with `--device` must read the same
# entries and bytes as the Linux kernel mounting both members, and the
# kernel's own `-o degraded` reading of one member must match the
# explicit `--degraded` path. Without every member, the driver must fail
# and name the missing device.
#
# On another copy, BINARY's `write` with `--device` overwrites
# /pattern.bin and /nocow/data.bin and creates and grows
# /oracle-pool-new.txt; then `btrfs check` must find each member clean,
# the kernel must mount both members and read exactly what was written
# with the rest unchanged, and the driver must read the same bytes back.
#
# Needs Linux, root (the kernel mount), btrfs-progs, util-linux and
# python3: CI's fixtures job runs it. Ends with
# "oracle-pool.sh: all checks passed".
set -uo pipefail

[ $# -eq 3 ] || { echo "oracle-pool.sh: usage: oracle-pool.sh BINARY IMAGE1 IMAGE2" >&2; exit 2; }
bin="$1"
image1="$2"
image2="$3"
for tool in btrfs python3 mount umount losetup; do
  command -v "$tool" >/dev/null || { echo "oracle-pool.sh: $tool not found (Linux, btrfs-progs, util-linux)" >&2; exit 1; }
done
[ "$(id -u)" = 0 ] || { echo "oracle-pool.sh: must run as root, to mount the images" >&2; exit 1; }
[ -x "$bin" ] || { echo "oracle-pool.sh: $bin is not an executable; build it with cargo build first" >&2; exit 1; }
for image in "$image1" "$image2"; do
  [ -f "$image" ] || { echo "oracle-pool.sh: no image at $image; build it with sudo scripts/build-fixtures.sh" >&2; exit 1; }
done

fails=0
ok() { echo "ok - $1"; }
fail() { echo "FAIL - $1" >&2; fails=$((fails + 1)); }

work=$(mktemp -d)
mnt="$work/mnt"
mkdir "$mnt"
la=""
lb=""
cleanup() {
  umount "$mnt" 2>/dev/null || true
  [ -z "$la" ] || losetup -d "$la" 2>/dev/null || true
  [ -z "$lb" ] || losetup -d "$lb" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

# --- the read oracle ----------------------------------------------------

ra="$work/read-1.img"
rb="$work/read-2.img"
cp "$image1" "$ra"
cp "$image2" "$rb"

la=$(losetup --find --show "$ra")
lb=$(losetup --find --show "$rb")
if mount -t btrfs "$la" "$mnt" -o "ro,device=$lb" 2>"$work/err"; then
  ok "the kernel mounted both members read-only"
else
  fail "the kernel would not mount the two members: $(cat "$work/err")"
fi

info=$("$bin" info "$ra" --device "$rb" 2>"$work/err")
if [ $? -eq 0 ] &&
  grep -qF 'label            "POOLTEST"' <<<"$info" &&
  grep -qF 'devices          2' <<<"$info" &&
  grep -qF 'total bytes      268435456' <<<"$info" &&
  grep -qF 'device 1' <<<"$info" &&
  grep -qF 'device 2' <<<"$info"; then
  ok "the driver info reports the pool label, both devices and total size"
else
  fail "the driver info did not report the pool: $info $(cat "$work/err")"
fi

"$bin" ls "$ra" / --device "$rb" >"$work/ls.out" 2>"$work/err"
if [ $? -ne 0 ]; then
  fail "the driver ls failed on the pool: $(cat "$work/err")"
elif [ -d "$mnt" ] && [ -n "$(ls -A "$mnt" 2>/dev/null)" ]; then
  if python3 -I - "$work/ls.out" "$mnt" <<'PY'; then
import os, sys

out, mnt = sys.argv[1], sys.argv[2]
got = sorted(
    line.split()[-1]
    for line in open(out, encoding="utf-8")
    if line.strip()
)
want = sorted(os.listdir(mnt))
if got != want:
    print(f"ls drift: got={got} want={want}", file=sys.stderr)
    sys.exit(1)
PY
    ok "the driver lists the same root entries as the kernel"
  else
    fail "the driver's root listing differs from the kernel's"
  fi
else
  fail "the kernel mount was empty or unavailable to compare the listing"
fi

for path in /small.txt /pattern.bin /nocow/data.bin /compressed/zstd.txt /dir/nested/deep/leaf.txt /subvol/inside.txt /snap/inside.txt; do
  if "$bin" cat "$ra" "$path" --device "$rb" >"$work/got" 2>"$work/err" &&
    cmp -s "$work/got" "$mnt$path"; then
    ok "the driver reads the same $path bytes as the kernel"
  else
    fail "the driver's $path differs from the kernel's: $(cat "$work/err")"
  fi
done

if "$bin" cat "$ra" /pattern.bin --degraded >"$work/degraded" 2>"$work/err"; then
  if cmp -s "$work/degraded" "$mnt/pattern.bin"; then
    ok "the explicit degraded read of the first member matches the kernel"
  else
    fail "the explicit degraded read returned different bytes"
  fi
else
  fail "the explicit degraded read failed: $(cat "$work/err")"
fi

if "$bin" cat "$ra" /pattern.bin >"$work/missing.out" 2>"$work/missing.err"; then
  fail "a one-member read without --degraded silently succeeded"
elif grep -qF "missing device 2" "$work/missing.err"; then
  ok "a one-member read without --degraded names missing device 2"
else
  fail "a one-member read did not name missing device 2: $(cat "$work/missing.err")"
fi

if printf 'x' | "$bin" write "$ra" /small.txt --rw --degraded >/dev/null 2>"$work/err"; then
  fail "a writable degraded pool was accepted"
elif grep -qF "read-only" "$work/err" && grep -qF "degraded" "$work/err"; then
  ok "a writable degraded pool is refused as read-only and degraded"
else
  fail "a writable degraded pool was refused without saying why: $(cat "$work/err")"
fi

umount "$mnt"
[ -z "$la" ] || losetup -d "$la"
[ -z "$lb" ] || losetup -d "$lb"
la=""
lb=""

# --- the write oracle ---------------------------------------------------

wa="$work/write-1.img"
wb="$work/write-2.img"
cp "$image1" "$wa"
cp "$image2" "$wb"

pattern_payload='written to the pool oracle'
pattern_offset=4090
inplace_payload='in place pool oracle'
inplace_offset=4090
new_payload='new file on the pool oracle'
grow_payload='grown on the pool oracle'

if printf '%s' "$pattern_payload" | "$bin" write "$wa" /pattern.bin --offset "$pattern_offset" --device "$wb" >/dev/null 2>"$work/err"; then
  ok "the driver overwrote /pattern.bin on the pool"
else
  fail "the driver did not overwrite /pattern.bin on the pool: $(cat "$work/err")"
fi

if printf '%s' "$inplace_payload" | "$bin" write "$wa" /nocow/data.bin --offset "$inplace_offset" --device "$wb" >/dev/null 2>"$work/err"; then
  ok "the driver overwrote /nocow/data.bin in place on the pool"
else
  fail "the driver did not overwrite /nocow/data.bin in place on the pool: $(cat "$work/err")"
fi

if "$bin" create "$wa" /oracle-pool-new.txt --device "$wb" >/dev/null 2>"$work/err"; then
  ok "the driver created /oracle-pool-new.txt on the pool"
else
  fail "the driver did not create /oracle-pool-new.txt on the pool: $(cat "$work/err")"
fi

if printf '%s' "$new_payload" | "$bin" write "$wa" /oracle-pool-new.txt --offset 0 --device "$wb" >/dev/null 2>"$work/err"; then
  ok "the driver wrote /oracle-pool-new.txt on the pool"
else
  fail "the driver did not write /oracle-pool-new.txt on the pool: $(cat "$work/err")"
fi

if printf '%s' "$grow_payload" | "$bin" write "$wa" /oracle-pool-new.txt --offset 4096 --device "$wb" >/dev/null 2>"$work/err"; then
  ok "the driver grew /oracle-pool-new.txt past its end on the pool"
else
  fail "the driver did not grow /oracle-pool-new.txt on the pool: $(cat "$work/err")"
fi

for member in "$wa" "$wb"; do
  if btrfs check --readonly "$member" >"$work/check.log" 2>&1; then
    ok "btrfs check finds nothing wrong on $(basename "$member") after the pool writes"
  else
    fail "btrfs check rejects $(basename "$member") after the pool writes:"
    tail -30 "$work/check.log" >&2
  fi
done

la=$(losetup --find --show "$wa")
lb=$(losetup --find --show "$wb")
if mount -t btrfs "$la" "$mnt" -o "ro,device=$lb" 2>"$work/err"; then
  if python3 -I - "$mnt" "$pattern_offset" "$pattern_payload" "$inplace_offset" "$inplace_payload" "$new_payload" "$grow_payload" <<'PY'; then
import sys

mnt = sys.argv[1]
pattern_offset, pattern_payload = int(sys.argv[2]), sys.argv[3].encode()
inplace_offset, inplace_payload = int(sys.argv[4]), sys.argv[5].encode()
new_payload, grow_payload = sys.argv[6].encode(), sys.argv[7].encode()

def pattern(size):
    return b"".join(i.to_bytes(8, "little") for i in range(size // 8))

bad = []
want = bytearray(pattern(3 * 1024 * 1024))
want[pattern_offset:pattern_offset + len(pattern_payload)] = pattern_payload
with open(f"{mnt}/pattern.bin", "rb") as f:
    got = f.read()
if got != want:
    first = next((i for i in range(min(len(got), len(want))) if got[i] != want[i]), None)
    bad.append(f"pattern.bin: {len(got)} bytes, first difference at {first}")

want = bytearray(pattern(1024 * 1024))
want[inplace_offset:inplace_offset + len(inplace_payload)] = inplace_payload
with open(f"{mnt}/nocow/data.bin", "rb") as f:
    got = f.read()
if got != want:
    first = next((i for i in range(min(len(got), len(want))) if got[i] != want[i]), None)
    bad.append(f"nocow/data.bin: {len(got)} bytes, first difference at {first}")

want = bytearray(new_payload)
want.extend(bytes(4096 - len(new_payload)))
want.extend(grow_payload)
with open(f"{mnt}/oracle-pool-new.txt", "rb") as f:
    got = f.read()
if got != want:
    first = next((i for i in range(min(len(got), len(want))) if got[i] != want[i]), None)
    bad.append(f"oracle-pool-new.txt: {len(got)} bytes, first difference at {first}")

with open(f"{mnt}/small.txt", "rb") as f:
    if f.read() != b"hello btrfs":
        bad.append("small.txt changed")

for b in bad:
    print(f"kernel read: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
    ok "the kernel reads exactly the pool bytes written, and the other files unchanged"
  else
    fail "the kernel reads something other than what was written to the pool"
  fi

  # The driver must read the same written bytes back from the same pool.
  "$bin" cat "$wa" /pattern.bin --device "$wb" >"$work/got" 2>"$work/err"
  if cmp -s "$work/got" "$mnt/pattern.bin"; then
    ok "the driver reads back the same /pattern.bin bytes as the kernel"
  else
    fail "the driver's /pattern.bin read-back differs from the kernel's: $(cat "$work/err")"
  fi
  "$bin" cat "$wa" /oracle-pool-new.txt --device "$wb" >"$work/got" 2>"$work/err"
  if cmp -s "$work/got" "$mnt/oracle-pool-new.txt"; then
    ok "the driver reads back the same /oracle-pool-new.txt bytes as the kernel"
  else
    fail "the driver's /oracle-pool-new.txt read-back differs from the kernel's: $(cat "$work/err")"
  fi
  umount "$mnt"
  [ -z "$la" ] || losetup -d "$la"
  [ -z "$lb" ] || losetup -d "$lb"
  la=""
  lb=""
else
  fail "the kernel would not mount the pool after the writes: $(cat "$work/err")"
fi

if [ "$fails" -gt 0 ]; then
  echo "oracle-pool.sh: $fails check(s) failed" >&2
  exit 1
fi
echo "oracle-pool.sh: all checks passed"

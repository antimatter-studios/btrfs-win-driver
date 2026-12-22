#!/usr/bin/env bash
# oracle-write.sh BINARY IMAGE -- the in-place write path, judged by Btrfs's
# own tools rather than by this driver.
#
# tests/write_in_place.rs reads back what the driver wrote through the
# driver, which proves the driver agrees with itself and nothing more: a
# misreading of the format would be baked into the write and the read
# alike. Here the judges are independent of it. On a copy of IMAGE
# (scripts/build-fixtures.sh's), BINARY's `write` subcommand
#
#   1. overwrites 46 bytes of /nocow/data.bin across a page boundary;
#   2. overwrites /pattern.bin, an ordinary copy-on-write file, on the
#      same bytes it had, allocating new extents;
#   3. creates /grown.txt, writes it and grows it past its end;
#   4. truncates /nocow/data.bin down to 8192 bytes, extends it to
#      16384 and writes past its end;
#   5. renames /small.txt to /renamed.txt, /dir to /moved-dir, and
#      replaces /empty.txt with /renamed.txt;
#   6. deletes /compressed/lzo.txt, /moved-dir/nested/deep/leaf.txt,
#      /moved-dir/one.txt and the empty directories /moved-dir/nested/deep,
#      /moved-dir/nested and /moved-dir, and is refused for /manyentries
#      (not empty) and /subvol/inside.txt (another subvolume);
#   7. overwrites /subvol/inside.txt in a writable non-default
#      subvolume shared with the read-only snapshot /snap, and is refused
#      for /snap/inside.txt in the read-only snapshot;
#
# and then `btrfs check` must find nothing wrong with the image, and the
# Linux kernel must mount it and read /nocow/data.bin as the fixture's
# first 8192 bytes with exactly those 46 bytes replaced followed by 8192
# zeros and the grown tail, /pattern.bin as the pattern with exactly the
# copy-on-write bytes replaced, /grown.txt as the bytes written with
# zeros in between, /small.txt, /dir, /renamed.txt and
# /compressed/lzo.txt gone, /compressed/zlib.txt still decodes,
# /empty.txt is "hello btrfs", /moved-dir and its contents are gone,
# /subvol/inside.txt is the subvolume payload, and /snap/inside.txt is
# still "inside a subvolume". The kernel's own stat must also see
# /nocow/data.bin's mtime and ctime move at the first in-place write,
# and /pattern.bin's and /grown.txt's move with their writes.
#
# Needs Linux, root (the kernel mount), btrfs-progs and python3: CI's
# fixtures job runs it. Ends with "oracle-write.sh: all checks passed".
set -uo pipefail

[ $# -eq 2 ] || { echo "oracle-write.sh: usage: oracle-write.sh BINARY IMAGE" >&2; exit 2; }
bin="$1"
image="$2"
for tool in btrfs python3 mount umount; do
  command -v "$tool" >/dev/null || { echo "oracle-write.sh: $tool not found (Linux, btrfs-progs)" >&2; exit 1; }
done
[ "$(id -u)" = 0 ] || { echo "oracle-write.sh: must run as root, to mount the image" >&2; exit 1; }
[ -x "$bin" ] || { echo "oracle-write.sh: $bin is not an executable; build it with cargo build first" >&2; exit 1; }
[ -f "$image" ] || { echo "oracle-write.sh: no image at $image; build it with sudo scripts/build-fixtures.sh" >&2; exit 1; }

fails=0
ok() { echo "ok - $1"; }
fail() { echo "FAIL - $1" >&2; fails=$((fails + 1)); }

work=$(mktemp -d)
copy="$work/oracle.img"
mnt="$work/mnt"
mkdir "$mnt"
cleanup() {
  umount "$mnt" 2>/dev/null || true
  rm -f "$copy" "$work/err" "$work/check.log"
  rmdir "$mnt" "$work" 2>/dev/null || true
}
trap cleanup EXIT
cp "$image" "$copy"

# The fixture's own timestamps, read through the kernel before the
# driver writes anything, so an updated timestamp is a change the
# kernel sees rather than a value the driver built into the fixture.
if mount -o loop,ro "$copy" "$mnt"; then
  python3 -I - "$mnt" >"$work/before" <<'PY' || fail "stat the fixture before the writes"
import os, sys
mnt = sys.argv[1]
for path in ("nocow/data.bin", "pattern.bin"):
    st = os.stat(f"{mnt}/{path}")
    print(f"{path}\t{st.st_mtime_ns}\t{st.st_ctime_ns}")
PY
  umount "$mnt"
else
  fail "the kernel would not mount the image before the writes"
fi
baseline_start=$(date +%s)

payload='written by the driver, read back by the kernel'
offset=4090
nocow_size=$((1024 * 1024))
cow_payload='overwritten on a copy-on-write file'
cow_offset=4090
new_payload='a new file written by the driver'
new_offset=100
grow_payload='grown past its end'
subvol_payload='written in a subvolume'

# --- the writes, through the driver --------------------------------------

if printf '%s' "$payload" | "$bin" write "$copy" /nocow/data.bin --offset "$offset" >/dev/null 2>"$work/err"; then
  ok "the driver overwrote /nocow/data.bin at $offset"
else
  fail "the driver did not overwrite /nocow/data.bin: $(cat "$work/err")"
fi

if mount -o loop,ro "$copy" "$mnt"; then
  if python3 -I - "$mnt" "$work/before" <<'PY'; then
import os, sys

mnt, before = sys.argv[1], sys.argv[2]
baseline = {}
with open(before) as f:
    for line in f:
        path, mtime, ctime = line.rstrip("\n").split("\t")
        baseline[path] = (int(mtime), int(ctime))
st = os.stat(f"{mnt}/nocow/data.bin")
mtime, ctime = baseline["nocow/data.bin"]
if st.st_mtime_ns <= mtime or st.st_ctime_ns <= ctime:
    print(
        "kernel stat: nocow/data.bin timestamps did not move: "
        f"mtime {mtime} -> {st.st_mtime_ns}, ctime {ctime} -> {st.st_ctime_ns}",
        file=sys.stderr,
    )
    sys.exit(1)
PY
    ok "the kernel reads /nocow/data.bin's mtime and ctime moved by the write"
  else
    fail "the in-place write did not move /nocow/data.bin's timestamps"
  fi
  umount "$mnt"
else
  fail "the kernel would not mount the image after the in-place write"
fi

if printf '%s' "$cow_payload" | "$bin" write "$copy" /pattern.bin --offset "$cow_offset" >/dev/null 2>"$work/err"; then
  ok "the driver overwrote /pattern.bin copy-on-write at $cow_offset"
else
  fail "the driver did not overwrite /pattern.bin: $(cat "$work/err")"
fi

if "$bin" create "$copy" /grown.txt >/dev/null 2>"$work/err"; then
  ok "the driver created /grown.txt"
else
  fail "the driver did not create /grown.txt: $(cat "$work/err")"
fi

if printf '%s' "$new_payload" | "$bin" write "$copy" /grown.txt --offset 0 >/dev/null 2>"$work/err"; then
  ok "the driver wrote the new file /grown.txt"
else
  fail "the driver did not write /grown.txt: $(cat "$work/err")"
fi

if printf '%s' "$grow_payload" | "$bin" write "$copy" /grown.txt --offset "$new_offset" >/dev/null 2>"$work/err"; then
  ok "the driver grew /grown.txt past its end"
else
  fail "the driver did not grow /grown.txt: $(cat "$work/err")"
fi

if "$bin" truncate "$copy" /nocow/data.bin 8192 >/dev/null 2>"$work/err"; then
  ok "the driver truncated /nocow/data.bin down to 8192 bytes"
else
  fail "the driver did not truncate /nocow/data.bin down: $(cat "$work/err")"
fi

if "$bin" truncate "$copy" /nocow/data.bin 16384 >/dev/null 2>"$work/err"; then
  ok "the driver extended /nocow/data.bin to 16384 bytes"
else
  fail "the driver did not extend /nocow/data.bin: $(cat "$work/err")"
fi

if printf '%s' "$grow_payload" | "$bin" write "$copy" /nocow/data.bin --offset 16384 >/dev/null 2>"$work/err"; then
  ok "the driver grew /nocow/data.bin past 16384 bytes"
else
  fail "the driver did not grow /nocow/data.bin: $(cat "$work/err")"
fi

if "$bin" rename "$copy" /small.txt /renamed.txt >/dev/null 2>"$work/err"; then
  ok "the driver renamed /small.txt to /renamed.txt"
else
  fail "the driver did not rename /small.txt: $(cat "$work/err")"
fi

if "$bin" rename "$copy" /dir /moved-dir >/dev/null 2>"$work/err"; then
  ok "the driver renamed /dir to /moved-dir"
else
  fail "the driver did not rename /dir: $(cat "$work/err")"
fi

if "$bin" rename "$copy" /renamed.txt /empty.txt --replace >/dev/null 2>"$work/err"; then
  ok "the driver replaced /empty.txt with the renamed file"
else
  fail "the driver did not replace /empty.txt: $(cat "$work/err")"
fi

if "$bin" delete "$copy" /subvol/inside.txt >/dev/null 2>"$work/err"; then
  fail "the driver deleted /subvol/inside.txt, a file in another subvolume"
else
  ok "the driver refused deleting another subvolume: $(tail -1 "$work/err")"
fi

if "$bin" delete "$copy" /manyentries >/dev/null 2>"$work/err"; then
  fail "the driver deleted /manyentries, a non-empty directory"
else
  ok "the driver refused deleting a non-empty directory: $(tail -1 "$work/err")"
fi

if "$bin" delete "$copy" /compressed/lzo.txt >/dev/null 2>"$work/err"; then
  ok "the driver deleted /compressed/lzo.txt"
else
  fail "the driver did not delete /compressed/lzo.txt: $(cat "$work/err")"
fi

for path in /moved-dir/nested/deep/leaf.txt /moved-dir/one.txt /moved-dir/nested/deep /moved-dir/nested /moved-dir; do
  if "$bin" delete "$copy" "$path" >/dev/null 2>"$work/err"; then
    ok "the driver deleted $path"
  else
    fail "the driver did not delete $path: $(cat "$work/err")"
  fi
done

if printf '%s' "$subvol_payload" | "$bin" write "$copy" /subvol/inside.txt --offset 0 >/dev/null 2>"$work/err"; then
  ok "the driver wrote /subvol/inside.txt in a writable subvolume"
else
  fail "the driver did not write /subvol/inside.txt: $(cat "$work/err")"
fi

if printf 'x' | "$bin" write "$copy" /snap/inside.txt --offset 0 >/dev/null 2>"$work/err"; then
  fail "the driver wrote /snap/inside.txt in a read-only snapshot"
else
  ok "the driver refused writing the read-only snapshot: $(tail -1 "$work/err")"
fi

# --- the judges ------------------------------------------------------------

if btrfs check --readonly "$copy" >"$work/check.log" 2>&1; then
  ok "btrfs check finds nothing wrong after the writes"
else
  fail "btrfs check rejects the image after the writes:"
  tail -30 "$work/check.log" >&2
fi

if mount -o loop,ro "$copy" "$mnt"; then
  if python3 -I - "$mnt" "$offset" "$payload" "$cow_offset" "$cow_payload" "$new_offset" "$new_payload" "$grow_payload" "$subvol_payload" "$work/before" "$baseline_start" <<'PY'; then
import os, sys

mnt = sys.argv[1]
offset, payload = int(sys.argv[2]), sys.argv[3].encode()
cow_offset, cow_payload = int(sys.argv[4]), sys.argv[5].encode()
new_offset, new_payload, grow_payload = int(sys.argv[6]), sys.argv[7].encode(), sys.argv[8].encode()
subvol_payload = sys.argv[9].encode()
before, baseline_start = sys.argv[10], int(sys.argv[11])
baseline = {}
with open(before) as f:
    for line in f:
        path, mtime, ctime = line.rstrip("\n").split("\t")
        baseline[path] = (int(mtime), int(ctime))

def pattern(size):
    return b"".join(i.to_bytes(8, "little") for i in range(size // 8))

want = bytearray(pattern(8192))
want[offset:offset + len(payload)] = payload
want.extend(bytes(8192))
want.extend(grow_payload)
bad = []
with open(f"{mnt}/nocow/data.bin", "rb") as f:
    got = f.read()
if got != want:
    first = next((i for i in range(min(len(got), len(want))) if got[i] != want[i]), None)
    bad.append(f"nocow/data.bin: {len(got)} bytes, first difference at {first}")
want = bytearray(pattern(3 * 1024 * 1024))
want[cow_offset:cow_offset + len(cow_payload)] = cow_payload
with open(f"{mnt}/pattern.bin", "rb") as f:
    got = f.read()
if got != want:
    first = next((i for i in range(min(len(got), len(want))) if got[i] != want[i]), None)
    bad.append(f"pattern.bin: {len(got)} bytes, first difference at {first}")
want = bytearray(new_payload)
want.extend(bytes(new_offset - len(new_payload)))
want.extend(grow_payload)
with open(f"{mnt}/grown.txt", "rb") as f:
    got = f.read()
if got != want:
    first = next((i for i in range(min(len(got), len(want))) if got[i] != want[i]), None)
    bad.append(f"grown.txt: {len(got)} bytes, first difference at {first}")
import os
for old in ("small.txt", "dir", "renamed.txt"):
    if os.path.lexists(f"{mnt}/{old}"):
        bad.append(f"{old} is still present")
with open(f"{mnt}/empty.txt", "rb") as f:
    if f.read() != b"hello btrfs":
        bad.append("empty.txt is not the replaced file")
for gone in ("compressed/lzo.txt", "moved-dir", "dir/one.txt"):
    if os.path.lexists(f"{mnt}/{gone}"):
        bad.append(f"{gone} is still present after deletion")
with open(f"{mnt}/compressed/zlib.txt", "rb") as f:
    if not f.read().startswith(b"compressible line 00000000\n"):
        bad.append("compressed/zlib.txt changed")
with open(f"{mnt}/subvol/inside.txt", "rb") as f:
    if f.read() != subvol_payload:
        bad.append("subvol/inside.txt is not the written payload")
with open(f"{mnt}/snap/inside.txt", "rb") as f:
    if f.read() != b"inside a subvolume":
        bad.append("snap/inside.txt changed")
st = os.stat(f"{mnt}/pattern.bin")
mtime, ctime = baseline["pattern.bin"]
if st.st_mtime_ns <= mtime or st.st_ctime_ns <= ctime:
    bad.append(
        "pattern.bin timestamps did not move: "
        f"mtime {mtime} -> {st.st_mtime_ns}, ctime {ctime} -> {st.st_ctime_ns}"
    )
st = os.stat(f"{mnt}/nocow/data.bin")
mtime, ctime = baseline["nocow/data.bin"]
if st.st_mtime_ns <= mtime or st.st_ctime_ns <= ctime:
    bad.append(
        "nocow/data.bin timestamps did not move: "
        f"mtime {mtime} -> {st.st_mtime_ns}, ctime {ctime} -> {st.st_ctime_ns}"
    )
st = os.stat(f"{mnt}/grown.txt")
if st.st_mtime_ns < baseline_start * 1_000_000_000 or st.st_ctime_ns < baseline_start * 1_000_000_000:
    bad.append(
        "grown.txt timestamps are before the writes: "
        f"mtime {st.st_mtime_ns}, ctime {st.st_ctime_ns}, start {baseline_start}"
    )
for b in bad:
    print(f"kernel read: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
    ok "the kernel reads exactly the bytes written, and the refused file unchanged"
  else
    fail "the kernel reads something other than what was written"
  fi
  umount "$mnt"
else
  fail "the kernel would not mount the image after the writes"
fi

if [ "$fails" -gt 0 ]; then
  echo "oracle-write.sh: $fails check(s) failed" >&2
  exit 1
fi
echo "oracle-write.sh: all checks passed"

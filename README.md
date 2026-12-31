# btrfs-win-driver

Mount and read **Btrfs** volumes on Windows, as drive letters, through
[WinFsp](https://winfsp.dev/), on the pure-Rust
[rust-fs-btrfs](https://github.com/antimatter-studios/rust-fs-btrfs) reader.

The driver runs in **user mode**. A fault in it takes down the mount, not
Windows, which is the trade against a kernel driver: it is slower, and it
cannot crash the machine. It mounts **read-only** unless asked otherwise,
which is what you want when the reason you are reading a Linux disk on Windows
is to get data off it.

The Windows plumbing -- the SCM service, the disk-arrival watcher,
WinFsp.Launcher integration, the partition-table walker, raw-device I/O and the
installer templates -- comes from
[winfsp-fs-skeleton](https://github.com/antimatter-studios/winfsp-fs-skeleton).
This repository supplies the Btrfs part: the superblock probe, the WinFsp
`FileSystemContext` over the reader, and the tests.

## Status

Read-only by default, with in-place overwrites of `nodatacow` files on request,
and tested against real filesystems. Released as a pre-release: [v0.1.1](https://github.com/antimatter-studios/btrfs-win-driver/releases/tag/v0.1.1).

- `btrfs info`, `ls` and `cat` read an image or device from the command line,
  on Windows, Linux or macOS. Linux md RAID arrays and LVM2 logical volumes
  are found through the skeleton's partition walk, read-only, including a
  degraded md array that still has its data and a whole-disk image whose
  md/LVM layer sits inside a partition selected with `--part N`.
- `btrfs mount IMAGE --drive X:` mounts a volume read-only through WinFsp,
  with `--part N` for one partition of a whole-disk image.
- **Subvolumes and snapshots** are crossed into, so they appear as the
  directories they are under Linux.
- **Symlinks** are listed as links and followed: opening a file symlink
  reads its target's bytes, a directory symlink lists and walks through
  its target, and symlinks into a subvolume resolve as a path crossing
  does. A dangling target, one climbing above the volume root, or a loop
  is refused as not found rather than serving another file.
- **Compressed files** (zlib, lzo and zstd) decompress, and every checksum type
  Btrfs uses is verified by the reader.
- The ranged-read path serves exactly the window Windows asks for, so a
  sequential read of a large file costs its size once.
- **`--rw` overwrites, writes, grows, creates, truncates, renames and
  deletes files and directories in the default subvolume.** A file the
  kernel marked `nodatacow` (`chattr +C`, as VM images and database
  files often are) in the default subvolume can have bytes inside its
  current size overwritten, through the mount or with `btrfs write`. Any
  regular file of the default subvolume or of a writable non-default
  subvolume can be written, including growing a new or existing file
  past its end, and an ordinary copy-on-write file is overwritten by
  allocating new extents rather than overwriting shared ones, through
  the mount or with `btrfs write`. A file a snapshot shares is copied
  on write, so the snapshot keeps the bytes it was taken with. An empty
  file can be created with `btrfs create` or the mount, and an empty
  directory through the mount, a file of the default subvolume can be
  truncated down or extended up through the mount or with `btrfs
  truncate`, a name in the default subvolume can be moved through the
  mount or with `btrfs rename` (replacing an existing name with
  `--replace`), and a file or empty directory in the default subvolume
  can be deleted through the mount or with `btrfs delete`, releasing
  the file's data extents as `btrfs check` confirms. A write moves the
  file's modification and change times to the write, and an explicit
  timestamp update from Windows (`set_basic_info`) or `Mount::set_times`
  stores an offered file's access and modification times in the inode
  and moves its change time to now. A file in a read-only subvolume or
  snapshot carries the read-only attribute, and opening it for writing
  is refused at the open, not later by Windows' lazy writer; a
  timestamp update there, or on a read-only mount, is refused as
  read-only.
- **Multi-device pools** open by naming every member with `--device PATH`,
  across `info`, `ls`, `cat`, `write`, `create`, `truncate`, `rename`,
  `delete` and `mount`. Pools are read-only by default, like single-device
  images; `--rw` writes through rust-fs-btrfs's pool handle and flushes
  every member. A member missing from the set is refused naming the
  device that is missing, and `--degraded` opens an incomplete pool
  read-only through the reader's degraded read. `btrfs info` lists each
  member's device id, path, size and UUID.
- **Non-UTF-8 and Windows-unsafe directory names are represented, never
  aliased.** A name that is valid UTF-8, safe as a Windows path component
  and does not start with `%btrfs-raw-` is listed and opened unchanged.
  Every other name (bytes that are not valid UTF-8, a backslash or other
  Windows-invalid character, a trailing dot or space, a reserved device
  name, or a valid UTF-8 name already starting with that prefix) is shown
  on Windows and by `btrfs ls` as `%btrfs-raw-` followed by every stored
  byte in lowercase hexadecimal; opening that represented name on the
  mount decodes it back to the stored bytes, so the entry is visible and
  addressable. A represented name that would exceed Windows's 255
  UTF-16-unit component limit is skipped from the Windows directory
  listing so its siblings still list, while `btrfs ls` and `Mount::children`
  still return it in full.
- **Opt-in auto-mount.** The installer registers `BtrfsWatcher` as a
  demand-start service and does not start it during install or at boot, so
  inserted disks are not parsed at SYSTEM by default; `btrfs mount` stays
  the on-demand path. When you want background auto-mount, start the
  watcher locally (`btrfs watch`, the Start Menu shortcut, or
  `sc start BtrfsWatcher`): the watcher and `btrfs watch` declare a probe
  window reaching the 64 KiB + 0x40 magic, so a plugged-in Btrfs disk
  mounts on a free drive letter (read-only by default) and releases it when
  removed. The watcher keeps the **Option 4** baseline: its lifetime stays
  an opt-in **LocalSystem** service, because it must remain privileged for
  later disk arrivals and its launcher calls; the **residual risk** of
  that LocalSystem service lifetime is accepted and documented here. On the
  launcher auto-mount path, the untrusted Btrfs parsing runs in a separate
  **lower-privilege** parser process: a privileged helper opens the raw
  disk handle read-only and delegates it to a restricted-token child,
  which reads through the inherited handle and mounts the volume. The
  privileged process does not parse filesystem metadata.

Not yet:

- **Creating, truncating, renaming and deleting outside the default
  subvolume.** Writing an existing file in a writable non-default
  subvolume works, but other changes there are refused as read-only and
  an explicit timestamp update there is refused as unsupported.

## Usage

```
btrfs info  <image> [--device IMAGE]... [--degraded] [--part N]           # label, UUID, sizes, checksum, devices
btrfs ls    <image> [path] [--device IMAGE]... [--degraded] [--part N]    # one directory, crossing into subvolumes
btrfs cat   <image> <path> [--device IMAGE]... [--degraded] [--part N]    # a regular file's bytes, to stdout
btrfs write <image> <path> [--offset N] [--device IMAGE]... [--degraded] [--part N] < bytes   # write, grow or COW
btrfs create <image> <path> [--device IMAGE]... [--degraded] [--part N]   # create an empty regular file
btrfs truncate <image> <path> <size> [--device IMAGE]... [--degraded] [--part N]   # shorten or extend
btrfs rename <image> <from> <to> [--replace] [--device IMAGE]... [--degraded] [--part N]   # rename
btrfs delete <image> <path> [--device IMAGE]... [--degraded] [--part N]    # delete a file or empty dir
btrfs mount <image> [--device IMAGE]... [--degraded] --drive X: [--part N] [--rw]
```

For a multi-device pool, repeat `--device PATH` for every other member;
members are told apart by their own superblocks, so order does not matter.
Without `--device` a member of a multi-device pool is refused, naming the
device that is missing. `--degraded` opens an incomplete pool read-only
through the reader's degraded read; it is refused with `--rw`. A pool is
read-only unless `--rw` is given, just like a single-device image.

`mount` needs Windows with WinFsp installed and a build with
`--features mount`. It blocks until Ctrl-C, which unmounts. With `--rw`
existing files in the default subvolume and writable non-default
subvolumes can be written; without it, nothing is written. `write` makes
the same write or grow from the command line, and says why when it
refuses. `<image>` may be a
raw device: `\\.\PhysicalDrive2`, `\\.\X:` and `\\?\STORAGE#Disk#...` are read
with sector-aligned I/O, so 4Kn drives work.

A mounted volume reports a security descriptor that gives SYSTEM and
Administrators full access and every other user read and traverse access,
so writes on a `--rw` mount are limited to Administrators and SYSTEM. An
auto-mount is read-only by default.

## Install

Run the `btrfs-win-driver-<ver>-<arch>-Setup.exe` from
[Releases](https://github.com/antimatter-studios/btrfs-win-driver/releases)
(`x64` or `arm64`). It is not on winget yet.
The installer chains WinFsp if it is missing, puts `btrfs.exe` and
`Mount-Btrfs.ps1` in `C:\Program Files\btrfs-win-driver\`, and adds a
**Mount as btrfs** verb to `.img` files in Explorer. Its WinFsp launcher
class can be started, stopped or queried only by SYSTEM and Administrators.
The `BtrfsWatcher` auto-mount service is installed demand-start and is not
started by the installer or at boot; start it locally when you want
auto-mount. It keeps the Option 4 LocalSystem baseline (residual risk
accepted for the opt-in service lifetime), while its launcher mount path
forwards the raw-disk handle to a separate lower-privilege parser process
for parsing.

## Build

```
chore siblings                              # the sibling checkouts, at the pins in chores.yml
cargo build --release                       # the CLI, any platform
cargo build --release --features mount      # + the WinFsp mount (Windows)
```

The manifest path-depends on `../rust-fs-core`, `../rust-fs-btrfs`,
`../winfsp-fs-skeleton` and `../winfsp-rs`. `chores.yml` pins each, URL beside
ref, and CI reads the same pins. The WinFsp build needs WinFsp 2.1+, LLVM
(`libclang` for bindgen) and LLVM-MinGW for the `*-pc-windows-gnullvm`
targets; `.github/workflows/ci.yml`'s Windows job is the reference setup.

## Testing

Three layers, all in CI:

| what | where | against |
|---|---|---|
| unit and text checks | `cargo test` | the code, and the workflows read as text |
| the read paths | `cargo test --features fixtures` | a Btrfs image `mkfs.btrfs` made and the Linux kernel populated |
| the writes | `scripts/oracle-write.sh` | that image after the driver's writes: `btrfs check`, and the kernel reading the file back |
| the pool reads and writes | `cargo test --features fixtures`, `scripts/oracle-pool.sh` | the two-device RAID1 pool fixture against the kernel mount and `btrfs check` on both members |
| the mount | `test-matrix.json` through fs-windows-test-harness | that image, the pool, the md RAID member and the LVM logical volume, mounted through WinFsp on a Windows runner, read-only and with `--rw` |

The images are built by `scripts/build-fixtures.sh` (Linux, root, btrfs-progs):
a single-device image, a two-device RAID1 pool, Linux md RAID and LVM2
layered images, a GPT disk whose partitions hold an md array or an LVM
logical volume, and a GPT disk whose partition holds an unsupported LVM
layer, each with inline, empty, multi-extent, compressed and `nodatacow`
files, a 200-entry directory, symlinks, a non-ASCII name, a `raw-names`
directory holding a non-UTF-8 name, a subvolume and a read-only snapshot. An image
this repository built itself would share the driver's reading of the format,
so the oracle is the kernel's own writes. A fixture test with no image fails
rather than skipping; both the fixture job and the matrix hold their runs to a
floor of executed tests.

To run the matrix on your own Windows VM, see
[fs-windows-test-harness](https://github.com/antimatter-studios/fs-windows-test-harness)
and `fs-windows-test-harness.toml`.

## Changelog

The latest releases; every change, with the reasoning behind it, is in
[CHANGELOG.md](CHANGELOG.md).

- [v0.1.1](https://github.com/antimatter-studios/btrfs-win-driver/releases/tag/v0.1.1): security hardening, non-UTF-8 name representation and the winget hashes, a pre-release.
- [v0.1.0](https://github.com/antimatter-studios/btrfs-win-driver/releases/tag/v0.1.0): the first release, a pre-release.

## Licence

GPL-3.0-or-later ([LICENSE](LICENSE)), inherited from what the executable links:
winfsp-fs-skeleton in every build and, with `--features mount`, the WinFsp
Rust bindings ([winfsp-rs](https://github.com/antimatter-studios/winfsp-rs)),
both GPL-3.0. The repository carries the licence of the program it builds,
as ext4-win-driver, xfs-win-driver and erofs-win-driver do. rust-fs-btrfs,
the driver library underneath, is a separate project under its own MIT
licence.

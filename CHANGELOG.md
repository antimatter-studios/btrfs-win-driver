# Changelog

Notable changes to `btrfs-win-driver`, newest first. Each release's section is
written before it is tagged, and the GitHub release's notes are that section.

Changes not yet released are fragments in [`changelog.d/`](changelog.d/), one per
pull request; a release gathers them into a section here.

## [Unreleased]

## [0.1.1] — 2026-12-27

### Changed

- **The installer bundles the newest WinFsp release.** It is resolved when
  the installer is built, and its checksum and signature are verified.

### Fixed

- **The winget manifests carry the published v0.1.0 installers' SHA-256 hashes.** `winget/installer.yaml` no longer holds placeholder hashes, so the manifests name the real published `Setup.exe` assets.

- **A corrupt GPT no longer overflows the partition parser.** An entry array
  past the last addressable byte is an error naming its LBA, where a release
  build could accept a table elsewhere on the disk.
- **`btrfs service` fails in a build without the `service` feature.** It printed
  a hint and exited 0 with nothing mounted.

- **Directory entries with non-UTF-8 names are represented rather than
  silently dropped.** A non-UTF-8 name is shown on Windows mounts and by
  `btrfs ls` as `%btrfs-raw-` followed by its bytes in lowercase
  hexadecimal, and opening that represented name decodes it back to the
  stored bytes; valid UTF-8 names not starting with the prefix are
  unchanged, while one that does start with it is escaped too. A directory
  entry whose represented name exceeds Windows's 255 UTF-16-unit limit,
  or that WinFsp refuses, now fails the listing explicitly instead of
  being omitted.

### Security

- **The installer's WinFsp launcher class is limited to SYSTEM and
  Administrators.** Other local users can no longer start, stop or query
  the launcher's mounts.
- **WinFsp is loaded from its registered installation directory before
  initialization.** The mount resolves the full DLL path from the registry
  instead of searching the current directory or `PATH` by bare name.
- **Mounted volumes report a security descriptor.** SYSTEM and
  Administrators have full access, other users can read and traverse, and
  writes on a `--rw` mount are limited to Administrators and SYSTEM.

## [0.1.0] — 2026-12-22

### Added

- **A `--rw` mount creates, writes, grows, truncates, renames and
  deletes files and directories in the default subvolume.**
  `Mount::create` and `Mount::mkdir` add an entry as one committed
  transaction, the WinFsp create callback serves both, and `btrfs create`
  creates an empty file on the command line. `Mount::write` and the
  WinFsp `write` callback write any regular file of the default
  subvolume or of a writable non-default subvolume, growing a new or
  existing file to the write's end, and overwriting an ordinary
  copy-on-write file by allocating new extents, with `btrfs write` on
  the command line; a `nodatacow` file with blocks is still overwritten
  in place, and a file a snapshot shares is copied on write so the
  snapshot keeps its bytes. `Mount::truncate` and the WinFsp
  `set_file_size` callback shrink or extend a file, with `btrfs truncate`
  on the command line. `Mount::rename` and the WinFsp `rename` callback
  move a name (replacing an existing one only when asked), with
  `btrfs rename` on the command line. `Mount::delete` and the WinFsp
  `set_delete` and `cleanup` callbacks delete a file or an empty
  directory, releasing the file's data extents in the same transaction,
  with `btrfs delete` on the command line. A file in a read-only
  subvolume or snapshot is refused as read-only, and creating,
  truncating, renaming and deleting in another subvolume remain refused
  as read-only.

- **Multi-device Btrfs pools open through the CLI and the mount.**
  `--device PATH`, repeatable, names the other members of a pool across
  `info`, `ls`, `cat`, `write`, `create`, `truncate`, `rename`, `delete`
  and `mount`; members are told apart by the `devid` in each one's own
  superblock, so order does not matter. `btrfs info` lists each member's
  device id, path, size and UUID beside the device count and total size.
  A missing member is refused naming the device that is missing, and an
  incomplete pool reads only through `--degraded`, read-only, through
  rust-fs-btrfs's degraded read; `--rw` refuses a degraded pool. A pool
  is read-only by default, and with `--rw` writes through the reader's
  pool handle, flushing every member and writing each copy of a mirrored
  chunk to the member extent the reader selects. A single-device image
  and a whole-disk image keep their existing path and output.

- **Btrfs volumes mount read-only on Windows through WinFsp.** `btrfs mount
  IMAGE --drive X:` lists directories and serves files from rust-fs-btrfs,
  crossing into subvolumes and snapshots, decompressing zlib, lzo and
  zstd extents, and reading each callback's window with a ranged read.
- **`btrfs info`, `ls` and `cat` read a volume without mounting it**, on
  Windows, Linux or macOS, with `--part N` for a partition of a whole-disk
  image.
- **The read paths are tested against a filesystem the Linux kernel wrote.**
  `scripts/build-fixtures.sh` builds the image with mkfs.btrfs and a loop
  mount; `tests/mount_reads.rs` and the 17-scenario Windows matrix read it,
  each held to a floor of executed tests.
- **CI, the release workflow and the installer follow the sibling Windows
  drivers.** A release is built for x64 and arm64, tested installed through
  the matrix before it is attached, and submitted to winget when a token is
  configured.
- **`btrfs mount --rw` overwrites bytes of `nodatacow` files in place.** A
  file that cannot be written carries the read-only attribute, and opening
  it for writing is refused at the open rather than by Windows' lazy writer
  after the application was told it succeeded.
- **`btrfs write` makes the same overwrite from the command line**, from
  stdin at `--offset`, and prints rust-fs-btrfs's reason when it refuses.
- **The in-place write is judged by `btrfs check` and the Linux kernel.**
  `scripts/oracle-write.sh` writes into the fixture through the driver, then
  checks the image and has the kernel read the file back; three Windows
  matrix scenarios write through a `--rw` mount and refuse through a
  read-only one.

- **A mounted volume's serial number is its own**, the first eight digits of
  the filesystem's UUID, as `vol X:` prints it.

### Changed

- **The repository is GPL-3.0-or-later, the licence of the program it builds.** It
  was MIT, but the executable links winfsp-fs-skeleton and the WinFsp Rust
  bindings, both GPL-3.0, so what users install is GPL-3.0; the LICENSE,
  `Cargo.toml`, README and winget manifest now say so, as they do for the
  ext4, xfs and erofs drivers and winfsp-fs-skeleton.

### Fixed

- **Auto-mount recognises a plugged-in Btrfs partition.** The
  `BtrfsWatcher` service and `btrfs watch` probed only a fixed 4 KiB
  window, while Btrfs's magic sits 64 KiB + 0x40 into the partition, so a
  Btrfs disk was never detected and never mounted. `BtrfsBackend` now
  declares `PROBE_BYTES` (0x1_0048), and the skeleton's probe reads a
  window at least that large, rounded up to whole 4 KiB sectors, for the
  watcher and the service. Non-Btrfs partitions still do not match, and
  the release checklist's real-device auto-mount check is updated.

- **A write updates the file's timestamps, and Windows can set them.**
  An in-place write and a copy-on-write write move the inode's mtime and
  ctime to the write, visible to Linux and across remounts. The WinFsp
  `set_basic_info` callback and `Mount::set_times` store an offered
  file's access and modification times in its inode, moving ctime to
  now; a read-only mount or a file not offered for writing refuses a
  timestamp change as read-only.

- **Symlinks are followed to their targets.** `Mount::resolve` resolves
  each component and follows a symlink, absolute from the volume root or
  relative beside the link, crossing into subvolumes as the reader's path
  does. Opening or reading a file symlink reads the target's bytes,
  listing or walking through a directory symlink reaches the target
  directory, and opening a link on a `--rw` mount uses the target's
  write offer so a link to a writable `nodatacow` file is writable while
  a read-only mount keeps it read-only. A dangling target, a target that
  climbs above the volume root, or more than 40 links in one path fails
  as not found rather than being clamped or serving wrong data.

- **Explorer no longer lists a directory for ever.** winfsp-rs 0.13.2 stops
  `set_name` writing a NUL into directory entries, which kept WinFSP from
  finding where a listing had got to.

- **A failed WinFsp install fails its own step.** When the Chocolatey feed
  could not serve WinFsp, `choco install` passed having installed nothing and
  the build failed later in winfsp-sys. Every workflow now installs through
  `scripts/install-winfsp.ps1`, which retries and then checks the headers are
  on disk (#4).


### Added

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

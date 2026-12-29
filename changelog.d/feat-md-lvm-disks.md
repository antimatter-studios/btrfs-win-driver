### Added

- **Linux md RAID arrays and LVM2 logical volumes open read-only through the
  skeleton's partition walk.** `winfsp-fs-skeleton` is pinned to its v0.3.0
  release, whose `partition::walk` hands whole disks and partitions to
  rust-disk-partitions' md/LVM scan; `Mount::open` reads the Btrfs volume on
  the assembled array or logical volume, and `--rw` refuses a layered volume
  clearly instead of writing under its metadata.

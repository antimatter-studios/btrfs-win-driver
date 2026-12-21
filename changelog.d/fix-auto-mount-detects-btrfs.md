### Fixed

- **Auto-mount recognises a plugged-in Btrfs partition.** The
  `BtrfsWatcher` service and `btrfs watch` probed only a fixed 4 KiB
  window, while Btrfs's magic sits 64 KiB + 0x40 into the partition, so a
  Btrfs disk was never detected and never mounted. `BtrfsBackend` now
  declares `PROBE_BYTES` (0x1_0048), and the skeleton's probe reads a
  window at least that large, rounded up to whole 4 KiB sectors, for the
  watcher and the service. Non-Btrfs partitions still do not match, and
  the release checklist's real-device auto-mount check is updated.

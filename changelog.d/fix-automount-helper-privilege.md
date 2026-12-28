### Changed

- **Auto-mount is opt-in.** The installer registers `BtrfsWatcher` as a
  demand-start service and no longer starts it during install or at boot, so
  inserted disks are not parsed at SYSTEM by default. `btrfs mount` remains
  the on-demand path; start the watcher locally (`btrfs watch` or
  `sc start BtrfsWatcher`) when background auto-mount is wanted.

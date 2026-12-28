### Fixed

- **4Kn partition mounts use the partition's logical sector size with checked
  arithmetic.** Partition base and length are computed from
  `Partition.sector_size`, a partition whose geometry overflows or runs past
  the device end is refused cleanly, and a partitioned device's base plus
  offset overflow is reported instead of wrapping or panicking.
- **The installer and `Mount-Btrfs.ps1` no longer resolve executables through
  `PATH`.** The context-menu command and Start Menu shortcut invoke
  `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` with
  `-NoProfile`, and the script uses `btrfs.exe` next to itself (or an explicit
  `-BtrfsExe` development override) instead of a `PATH` fallback.

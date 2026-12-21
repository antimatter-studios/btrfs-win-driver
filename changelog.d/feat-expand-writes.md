### Added

- **A `--rw` mount creates empty files and directories, truncates and
  renames files and directories in the default subvolume.**
  `Mount::create` and `Mount::mkdir` add an entry as one committed
  transaction, the WinFsp create callback serves both, and `Mount::truncate`
  and the WinFsp `set_file_size` callback shrink or extend a file, with
  `btrfs truncate` on the command line. `Mount::rename` and the WinFsp
  `rename` callback move a name (replacing an existing one only when
  asked), with `btrfs rename` on the command line. Writing, growing and
  deleting remain refused.

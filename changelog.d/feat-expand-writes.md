### Added

- **A `--rw` mount creates empty files and directories and truncates
  files in the default subvolume.** `Mount::create` and `Mount::mkdir`
  add an entry as one committed transaction, the WinFsp create callback
  serves both, and `Mount::truncate` and the WinFsp `set_file_size`
  callback shrink or extend a file, with `btrfs truncate` on the command
  line. Writing, growing, renaming and deleting remain refused.

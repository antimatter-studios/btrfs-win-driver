### Added

- **A `--rw` mount creates, truncates, renames and deletes files and
  directories in the default subvolume.**
  `Mount::create` and `Mount::mkdir` add an entry as one committed
  transaction, the WinFsp create callback serves both, and `Mount::truncate`
  and the WinFsp `set_file_size` callback shrink or extend a file, with
  `btrfs truncate` on the command line. `Mount::rename` and the WinFsp
  `rename` callback move a name (replacing an existing one only when
  asked), with `btrfs rename` on the command line. `Mount::delete` and
  the WinFsp `set_delete` and `cleanup` callbacks delete a file or an
  empty directory, releasing the file's data extents in the same
  transaction, with `btrfs delete` on the command line. Writing and
  growing remain refused.

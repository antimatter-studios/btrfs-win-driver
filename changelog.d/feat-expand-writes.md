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

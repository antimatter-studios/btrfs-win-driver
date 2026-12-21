### Added

- **A `--rw` mount creates empty files and directories in the default
  subvolume.** `Mount::create` and `Mount::mkdir` add the entry as one
  committed transaction, and the WinFsp create callback serves both, so
  applications can make new empty entries. Writing, growing, truncating,
  renaming and deleting remain refused.

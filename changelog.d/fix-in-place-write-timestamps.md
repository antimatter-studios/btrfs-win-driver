### Fixed

- **A write updates the file's timestamps, and Windows can set them.**
  An in-place write and a copy-on-write write move the inode's mtime and
  ctime to the write, visible to Linux and across remounts. The WinFsp
  `set_basic_info` callback and `Mount::set_times` store an offered
  file's access and modification times in its inode, moving ctime to
  now; a read-only mount or a file not offered for writing refuses a
  timestamp change as read-only.

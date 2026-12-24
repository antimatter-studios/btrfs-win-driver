### Fixed

- **Directory entries with non-UTF-8 names are represented rather than
  silently dropped.** A non-UTF-8 name is shown on Windows mounts and by
  `btrfs ls` as `%btrfs-raw-` followed by its bytes in lowercase
  hexadecimal, and opening that represented name decodes it back to the
  stored bytes; valid UTF-8 names not starting with the prefix are
  unchanged, while one that does start with it is escaped too. A directory
  entry whose represented name exceeds Windows's 255 UTF-16-unit limit,
  or that WinFsp refuses, now fails the listing explicitly instead of
  being omitted.

### Fixed

- **The Windows watcher and service compile for 32-bit Windows.** The
  `winfsp-fs-skeleton` pin moves to its v0.3.1 release, whose shared
  window-user-data conversion stores and loads the pointer for either target
  width on `i686-pc-windows-gnullvm`; 64-bit builds are unchanged.

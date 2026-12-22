### Fixed

- **Symlinks are followed to their targets.** `Mount::resolve` resolves
  each component and follows a symlink, absolute from the volume root or
  relative beside the link, crossing into subvolumes as the reader's path
  does. Opening or reading a file symlink reads the target's bytes,
  listing or walking through a directory symlink reaches the target
  directory, and opening a link on a `--rw` mount uses the target's
  write offer so a link to a writable `nodatacow` file is writable while
  a read-only mount keeps it read-only. A dangling target, a target that
  climbs above the volume root, or more than 40 links in one path fails
  as not found rather than being clamped or serving wrong data.

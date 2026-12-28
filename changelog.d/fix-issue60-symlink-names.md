### Fixed

- Symlink resolution walks each component once with bounded total components and expanded path length, so a crafted chain or long target cannot make it quadratic or unbounded.
- Names containing backslashes, Windows-invalid characters, trailing dots or spaces, or Windows device names are escaped reversibly and stay addressable without aliasing directory paths.
- A long non-UTF-8 entry whose representation exceeds Windows's 255-unit component limit is skipped from a Windows directory listing instead of failing the whole directory.

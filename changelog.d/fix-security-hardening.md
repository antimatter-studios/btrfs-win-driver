### Security

- **The installer's WinFsp launcher class is limited to SYSTEM and
  Administrators.** Other local users can no longer start, stop or query
  the launcher's mounts.
- **WinFsp is loaded from its registered installation directory before
  initialization.** The mount resolves the full DLL path from the registry
  instead of searching the current directory or `PATH` by bare name.
- **Mounted volumes report a security descriptor.** SYSTEM and
  Administrators have full access, other users can read and traverse, and
  writes on a `--rw` mount are limited to Administrators and SYSTEM.

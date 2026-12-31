### Fixed

- The low-privilege watcher parser child starts detached and keeps the logon SID, `BUILTIN\Users` and `BUILTIN\Administrators` in its restricting list, so it no longer exits with `STATUS_DLL_INIT_FAILED`, can read the WinFsp registry key, and can mount a drive letter through WinFsp's Mount Manager.

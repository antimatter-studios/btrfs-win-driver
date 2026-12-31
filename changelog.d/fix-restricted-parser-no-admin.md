### Fixed

- The restricted parser excludes `BUILTIN\Administrators` from its restricting SIDs: the privileged helper creates a temporary mount directory and owns the drive-letter mapping with `DefineDosDeviceW`, and the parser mounts that directory through the inherited handle.

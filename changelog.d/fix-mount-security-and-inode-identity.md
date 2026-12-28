### Fixed

- **Mounted entries carry descriptors derived from their Btrfs permissions.** `get_security_by_name` and `get_security` build a per-entry DACL from the inode's uid, gid, mode and `system.posix_acl_access` xattr; SYSTEM and administrators keep full control, the Unix owner and group map through well-known SIDs, Builtin Users receive only other-class rights, and a malformed ACL fails closed. `set_security` reports the unsupported mapping explicitly instead of discarding the request.
- **Handle operations are bound to the captured inode and entry identity.** Truncate, workspace refresh, rename, delete checks and cleanup use the parent/name/inode captured at open, fail cleanly when a replacement has taken the name, and track the delete disposition instead of re-resolving paths.

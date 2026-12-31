### Security

- **The opt-in watcher's launcher mount delegates Btrfs parsing to a lower-privilege process.** The privileged helper opens the raw disk image read-only and hands that handle to a restricted-token parser child, so untrusted filesystem metadata is parsed outside LocalSystem; the watcher keeps its documented Option 4 LocalSystem baseline and residual risk.

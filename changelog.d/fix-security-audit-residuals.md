### Security

- **The BtrfsWatcher service gets an explicit restrictive SDDL.** The installer applies a protected DACL granting service control only to SYSTEM and Administrators instead of leaving the SCM default.
- **The installer's WinFsp signer check is anchored to the complete organization RDN.** A certificate whose organization only starts with Navimatics no longer passes.
- **Allocation-size rounding uses checked arithmetic.** A crafted inode with metadata near `u64::MAX` saturates at the largest 4096-byte multiple instead of panicking under `panic = "abort"`.
- **`btrfs write` bounds stdin reads to 64 MiB**, refusing a larger stream before opening the image.
- **The winget submission validates `WINGET_TOKEN` as a single safe argv value** before passing it to wingetcreate.
- **C1 control characters are escaped in represented names**, so `btrfs ls` cannot emit terminal control sequences through them.

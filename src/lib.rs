//! Library face of btrfs-win-driver.
//!
//! Exposes the modules the binary's `main.rs` consumes so the integration
//! tests under `tests/` can reach them too. No logic of its own.

pub mod lowpriv;
pub mod mount;
pub mod probe;

use winfsp_fs_skeleton::FsBackend;

/// The Btrfs backend the watcher, the service and the CLI identify to
/// `winfsp-fs-skeleton`.
pub struct BtrfsBackend;

impl FsBackend for BtrfsBackend {
    const FS_NAME: &'static str = "btrfs";
    const SERVICE_NAME: &'static str = "BtrfsWatcher";
    const LAUNCHER_SERVICE_CLASS: &'static str = "btrfs-mount";
    const FILE_EXTENSION: &'static str = "img";
    /// The primary superblock is 64 KiB into the partition and the magic
    /// is 0x40 into it, so the skeleton's probe must read at least that
    /// far to see it.
    const PROBE_BYTES: usize = probe::PROBE_BYTES;

    fn detect(bytes: &[u8]) -> bool {
        probe::is_btrfs(bytes)
    }
}

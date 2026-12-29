//! The Btrfs image the fixture tests read, and a failure naming how to
//! build it when there is none.
//!
//! The image is a real filesystem built by `mkfs.btrfs` and populated by
//! the kernel -- `scripts/build-fixtures.sh` lists what is in it and why.
//! It is gitignored, so a fresh clone has none.
//!
//! **Nothing here skips.** A test that cannot find its fixture fails,
//! naming the command that provides it: a skipped test reads exactly like
//! a passing one. CI's portable jobs therefore run only the unit tests
//! (`--lib --bins`) and the text checks; the job that builds the fixture
//! runs everything.

use std::path::PathBuf;

use btrfs_win_driver::mount::Mount;

/// The fixture: `BTRFS_TEST_IMAGE` if set (CI sets it), else
/// `.fixtures/btrfs-content.img`. Panics when neither exists.
pub fn fixture() -> PathBuf {
    let path = match std::env::var("BTRFS_TEST_IMAGE") {
        Ok(explicit) => PathBuf::from(explicit),
        Err(_) => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".fixtures/btrfs-content.img"),
    };
    assert!(
        path.exists(),
        "no Btrfs fixture at {}. Build it on Linux with `sudo scripts/build-fixtures.sh` \
         (needs mkfs.btrfs and root), or set BTRFS_TEST_IMAGE.",
        path.display()
    );
    path
}

/// The fixture, opened through the driver's own mount path.
pub fn mount() -> Mount {
    Mount::open(&fixture(), None).expect("Mount::open on the Btrfs fixture")
}

/// The directory holding the built fixtures: `BTRFS_TEST_POOL_DIR` if set
/// (CI sets it), else `.fixtures`.
fn fixture_dir() -> PathBuf {
    match std::env::var("BTRFS_TEST_POOL_DIR") {
        Ok(explicit) => PathBuf::from(explicit),
        Err(_) => PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".fixtures"),
    }
}

/// The two member images of the RAID1 pool fixture. Panics unless both
/// images exist.
pub fn pool_fixture() -> (PathBuf, PathBuf) {
    let dir = fixture_dir();
    let a = dir.join("btrfs-pool-1.img");
    let b = dir.join("btrfs-pool-2.img");
    for path in [&a, &b] {
        assert!(
            path.exists(),
            "no multi-device Btrfs fixture at {}. Build it on Linux with \
             `sudo scripts/build-fixtures.sh` (needs mkfs.btrfs and root), or set \
             BTRFS_TEST_POOL_DIR.",
            path.display()
        );
    }
    (a, b)
}

/// The first member of the Linux md RAID1 fixture. Panics when it does
/// not exist.
pub fn md_fixture() -> PathBuf {
    let path = fixture_dir().join("btrfs-md-1.img");
    assert!(
        path.exists(),
        "no md RAID Btrfs fixture at {}. Build it on Linux with \
         `sudo scripts/build-fixtures.sh` (needs mdadm, mkfs.btrfs and root), \
         or set BTRFS_TEST_POOL_DIR.",
        path.display()
    );
    path
}

/// The disk image holding the LVM physical volume, volume group and
/// logical volume with Btrfs. Panics when it does not exist.
pub fn lvm_fixture() -> PathBuf {
    let path = fixture_dir().join("btrfs-lvm.img");
    assert!(
        path.exists(),
        "no LVM Btrfs fixture at {}. Build it on Linux with \
         `sudo scripts/build-fixtures.sh` (needs lvm2, mkfs.btrfs and root), \
         or set BTRFS_TEST_POOL_DIR.",
        path.display()
    );
    path
}

/// The GPT disk whose two partitions are the members of an md RAID1 array
/// carrying Btrfs. Panics when it does not exist.
pub fn partitioned_md_fixture() -> PathBuf {
    let path = fixture_dir().join("btrfs-partitioned-md.img");
    assert!(
        path.exists(),
        "no partitioned md RAID Btrfs fixture at {}. Build it on Linux with \
         `sudo scripts/build-fixtures.sh` (needs sfdisk, mdadm, mkfs.btrfs and root), \
         or set BTRFS_TEST_POOL_DIR.",
        path.display()
    );
    path
}

/// The GPT disk whose first partition is plain Btrfs and whose second is an
/// LVM PV/VG/LV holding Btrfs. Panics when it does not exist.
pub fn partitioned_lvm_fixture() -> PathBuf {
    let path = fixture_dir().join("btrfs-partitioned-lvm.img");
    assert!(
        path.exists(),
        "no partitioned LVM Btrfs fixture at {}. Build it on Linux with \
         `sudo scripts/build-fixtures.sh` (needs sfdisk, lvm2, mkfs.btrfs and root), \
         or set BTRFS_TEST_POOL_DIR.",
        path.display()
    );
    path
}

/// The GPT disk whose one partition is an LVM physical volume with no
/// volume group. Panics when it does not exist.
pub fn unsupported_layer_fixture() -> PathBuf {
    let path = fixture_dir().join("btrfs-unsupported-layer.img");
    assert!(
        path.exists(),
        "no unsupported-layer fixture at {}. Build it on Linux with \
         `sudo scripts/build-fixtures.sh` (needs sfdisk, lvm2 and root), \
         or set BTRFS_TEST_POOL_DIR.",
        path.display()
    );
    path
}

/// The pool fixture, opened read-only through the driver's pool path.
pub fn pool_mount() -> Mount {
    let (a, b) = pool_fixture();
    Mount::open_pool(&[a, b]).expect("Mount::open_pool on the Btrfs pool fixture")
}

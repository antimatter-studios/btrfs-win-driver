//! What the driver writes into a real Btrfs filesystem, and what it
//! refuses to.
//!
//! Each test writes into its own copy of the fixture (`mkfs.btrfs`,
//! populated by the kernel: `scripts/build-fixtures.sh`), so no write leaks
//! into another test or into the image the read tests use. These read the
//! result back through the driver, which proves the driver agrees with
//! itself; that the kernel reads the same bytes and `btrfs check` finds
//! nothing wrong is `scripts/oracle-write.sh`'s job, run beside these in CI.

mod common;

use std::path::{Path, PathBuf};

use btrfs_win_driver::mount::Mount;
use fs_btrfs::Error;

/// The nodatacow file build-fixtures.sh makes, and its size.
const NOCOW: &str = "/nocow/data.bin";
const NOCOW_SIZE: usize = 1024 * 1024;

/// A copy of the fixture for one test, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(test: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "btrfs-win-driver-{}-{test}.img",
            std::process::id()
        ));
        std::fs::copy(common::fixture(), &path).expect("copy the fixture");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn open_rw(&self) -> Mount {
        Mount::open_rw(self.path(), None).expect("Mount::open_rw on a copy of the fixture")
    }

    /// The file at `path`, read through a fresh read-only mount, so nothing
    /// cached by the writing mount can stand in for what reached the image.
    fn reread(&self, path: &str) -> Vec<u8> {
        Mount::open(self.path(), None)
            .expect("Mount::open after the write")
            .read_path(path)
            .unwrap_or_else(|e| panic!("read {path} after the write: {e}"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// build-fixtures.sh's position-dependent content: each 8-byte group,
/// little-endian, is its own index.
fn pattern(len: usize) -> Vec<u8> {
    (0..(len / 8) as u64).flat_map(u64::to_le_bytes).collect()
}

/// The nodatacow file is offered for writing, and every extent of it can
/// be overwritten in place.
#[test]
fn a_nodatacow_file_is_offered_for_writing() {
    let scratch = Scratch::new("offered");
    let m = scratch.open_rw();
    assert!(m.is_writable());
    let target = m.resolve(NOCOW.as_bytes()).expect("resolve");
    assert!(target.tree.is_none(), "{NOCOW} is in the default subvolume");
    assert!(m.offers_write(true, &target.inode));
    assert!(m.can_write(&target).expect("can_write"));
}

/// An overwrite that crosses two page boundaries lands exactly where it
/// was asked to, and not one byte beside it moves.
#[test]
fn an_overwrite_lands_in_place_and_nothing_beside_it_moves() {
    let scratch = Scratch::new("overwrite");
    let offset = 4090usize;
    let data = vec![0xA5u8; 5000];
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(NOCOW.as_bytes()).expect("resolve");
        let n = m
            .write_in_place(&target, offset as u64, &data)
            .expect("write_in_place");
        assert_eq!(n, data.len());
    }
    let mut want = pattern(NOCOW_SIZE);
    want[offset..offset + data.len()].copy_from_slice(&data);
    let got = scratch.reread(NOCOW);
    assert_eq!(got.len(), NOCOW_SIZE, "the size did not change");
    assert!(
        got == want,
        "the file is not the pattern with exactly those bytes replaced"
    );
}

/// A write running past the end would grow the file, which allocates: it
/// is refused whole, and no part of it is written.
#[test]
fn a_write_that_would_grow_the_file_is_refused_and_writes_nothing() {
    let scratch = Scratch::new("grow");
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(NOCOW.as_bytes()).expect("resolve");
        let r = m.write_in_place(&target, (NOCOW_SIZE - 10) as u64, &[0xEE; 20]);
        assert!(
            matches!(r, Err(Error::UnsupportedFeature(_))),
            "a growing write gave {r:?}"
        );
    }
    assert!(
        scratch.reread(NOCOW) == pattern(NOCOW_SIZE),
        "the refused write changed the file"
    );
}

/// An ordinary copy-on-write file is offered for writing and is written
/// copy-on-write: its bytes outside the write stay as they were, and a
/// fresh read-only mount sees the new bytes.
#[test]
fn a_copy_on_write_file_is_offered_and_overwritten() {
    let scratch = Scratch::new("cow");
    let data = b"overwritten";
    let mut want = pattern(3 * 1024 * 1024);
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(b"/pattern.bin").expect("resolve");
        assert!(m.offers_write(true, &target.inode));
        assert!(m.can_write(&target).expect("can_write"));
        let n = m.write(&target, 0, data).expect("write copy-on-write file");
        assert_eq!(n, data.len());
        want[..data.len()].copy_from_slice(data);
    }
    assert!(
        scratch.reread("/pattern.bin") == want,
        "the copy-on-write write did not land in pattern.bin"
    );
}

/// A new file is written and grown to a new size on a `--rw` mount, and a
/// fresh read-only mount reads back exactly the bytes written, with zeros
/// in the hole between them.
#[test]
fn a_rw_mount_writes_and_grows_a_new_file() {
    let scratch = Scratch::new("write-new");
    let first = b"hello new file";
    let last = b"grown";
    {
        let mut m = scratch.open_rw();
        m.create(b"/written.txt", 0o644).expect("create written.txt");
        let target = m.resolve(b"/written.txt").expect("resolve");
        assert!(m.offers_write(true, &target.inode));
        assert!(m.can_write(&target).expect("can_write"));
        m.write(&target, 0, first).expect("write new file");
        let target = m.resolve(b"/written.txt").expect("resolve");
        m.write(&target, 4096, last).expect("grow new file");
        let target = m.resolve(b"/written.txt").expect("resolve");
        assert_eq!(
            target.inode.size,
            4096 + last.len() as u64,
            "the file did not grow to the write's end"
        );
    }
    let mut want = first.to_vec();
    want.resize(4096, 0);
    want.extend_from_slice(last);
    assert_eq!(
        scratch.reread("/written.txt"),
        want,
        "a fresh read-only mount did not read the written and grown file back"
    );
}

/// A file in a writable non-default subvolume that a read-only snapshot
/// shares is written copy-on-write: the subvolume sees the new bytes and
/// the snapshot keeps the bytes it was taken with.
#[test]
fn a_writable_subvolume_file_is_written_and_leaves_its_snapshot_unchanged() {
    let scratch = Scratch::new("subvol-write");
    let data = b"written in a subvolume";
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(b"/subvol/inside.txt").expect("resolve");
        assert!(target.tree.is_some(), "inside.txt is in another tree");
        assert!(m.can_write(&target).expect("can_write"));
        let n = m
            .write(&target, 0, data)
            .expect("write file in writable subvolume");
        assert_eq!(n, data.len());
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    assert_eq!(
        m.read_path("/subvol/inside.txt")
            .expect("read written subvolume file"),
        data
    );
    assert_eq!(
        m.read_path("/snap/inside.txt").expect("read snapshot file"),
        b"inside a subvolume",
        "writing the subvolume file changed the snapshot"
    );
}

/// A file in a read-only snapshot is not offered for writing and is
/// refused as read-only, leaving the snapshot unchanged.
#[test]
fn a_read_only_snapshot_file_is_refused_as_read_only() {
    let scratch = Scratch::new("snap-ro");
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(b"/snap/inside.txt").expect("resolve");
        assert!(target.tree.is_some(), "inside.txt is in another tree");
        assert!(!m.can_write(&target).expect("can_write"));
        let r = m.write(&target, 0, b"x");
        assert!(
            matches!(r, Err(Error::ReadOnly)),
            "a read-only snapshot gave {r:?}"
        );
    }
    assert_eq!(scratch.reread("/snap/inside.txt"), b"inside a subvolume");
}

/// An in-place write moves the file's mtime and ctime to the write, and
/// leaves its access time where it was, visible after a fresh read-only
/// mount.
#[test]
fn an_in_place_write_updates_the_timestamps() {
    let scratch = Scratch::new("timestamps-in-place");
    let (before_atime, before_mtime, before_ctime) = {
        let m = Mount::open(scratch.path(), None).expect("open read-only");
        let inode = m.resolve(NOCOW.as_bytes()).expect("resolve").inode;
        (inode.atime, inode.mtime, inode.ctime)
    };
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(NOCOW.as_bytes()).expect("resolve");
        m.write_in_place(&target, 4090, b"timestamped in place")
            .expect("write_in_place");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    let inode = m.resolve(NOCOW.as_bytes()).expect("resolve").inode;
    assert_eq!(inode.atime, before_atime, "the write changed atime");
    assert!(
        (inode.mtime.sec, inode.mtime.nsec) > (before_mtime.sec, before_mtime.nsec),
        "the write left mtime at {before_mtime:?}, now {:?}",
        inode.mtime
    );
    assert!(
        (inode.ctime.sec, inode.ctime.nsec) > (before_ctime.sec, before_ctime.nsec),
        "the write left ctime at {before_ctime:?}, now {:?}",
        inode.ctime
    );
}

/// A copy-on-write write that keeps the file's length moves its mtime and
/// ctime too, and leaves its access time alone, visible after a fresh
/// read-only mount.
#[test]
fn a_copy_on_write_write_updates_the_timestamps() {
    let scratch = Scratch::new("timestamps-write");
    let (before_atime, before_mtime, before_ctime) = {
        let m = Mount::open(scratch.path(), None).expect("open read-only");
        let inode = m.resolve(b"/pattern.bin").expect("resolve").inode;
        (inode.atime, inode.mtime, inode.ctime)
    };
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(b"/pattern.bin").expect("resolve");
        m.write(&target, 4090, b"timestamped copy-on-write")
            .expect("write copy-on-write file");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    let inode = m.resolve(b"/pattern.bin").expect("resolve").inode;
    assert_eq!(inode.atime, before_atime, "the write changed atime");
    assert!(
        (inode.mtime.sec, inode.mtime.nsec) > (before_mtime.sec, before_mtime.nsec),
        "the write left mtime at {before_mtime:?}, now {:?}",
        inode.mtime
    );
    assert!(
        (inode.ctime.sec, inode.ctime.nsec) > (before_ctime.sec, before_ctime.nsec),
        "the write left ctime at {before_ctime:?}, now {:?}",
        inode.ctime
    );
}

/// An explicit timestamp update changes the stored inode's atime and
/// mtime, moves its ctime to now, and persists across a fresh read-only
/// mount.
#[test]
fn an_explicit_timestamp_update_changes_the_inode() {
    let scratch = Scratch::new("set-times");
    let atime = (1_000_000_000i64, 111_000_000u32);
    let mtime = (1_000_000_123i64, 456_000_000u32);
    {
        let mut m = scratch.open_rw();
        let target = m.resolve(b"/small.txt").expect("resolve");
        m.set_times(&target, Some(atime), Some(mtime))
            .expect("set_times on an offered file");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    let inode = m.resolve(b"/small.txt").expect("resolve").inode;
    assert_eq!(
        (inode.atime.sec, inode.atime.nsec),
        atime,
        "the update did not store atime"
    );
    assert_eq!(
        (inode.mtime.sec, inode.mtime.nsec),
        mtime,
        "the update did not store mtime"
    );
    assert!(
        (inode.ctime.sec, inode.ctime.nsec) > mtime,
        "the update left ctime at {:?}",
        inode.ctime
    );
}

/// A read-only mount and a file in a read-only snapshot both refuse a
/// timestamp update as read-only and leave the stored inode timestamps
/// alone.
#[test]
fn timestamps_are_refused_on_a_read_only_mount_and_a_read_only_snapshot() {
    let scratch = Scratch::new("set-times-refused");
    let before = {
        let m = Mount::open(scratch.path(), None).expect("open read-only");
        let inode = m.resolve(b"/small.txt").expect("resolve").inode;
        (inode.atime, inode.mtime, inode.ctime)
    };
    {
        let mut m = Mount::open(scratch.path(), None).expect("open read-only");
        let target = m.resolve(b"/small.txt").expect("resolve");
        assert_eq!(
            m.set_times(&target, None, Some((1, 0))),
            Err(Error::ReadOnly),
            "a read-only mount accepted a timestamp update"
        );
    }
    {
        let mut m = scratch.open_rw();
        let snap = m.resolve(b"/snap/inside.txt").expect("resolve");
        assert_eq!(
            m.set_times(&snap, None, Some((1, 0))),
            Err(Error::ReadOnly),
            "a read-only snapshot accepted a timestamp update"
        );
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    let inode = m.resolve(b"/small.txt").expect("resolve").inode;
    assert_eq!(
        (inode.atime, inode.mtime, inode.ctime),
        before,
        "a refused timestamp update changed the file"
    );
}

/// A mount opened without `--rw` offers nothing and writes nothing, the
/// nodatacow file included.
#[test]
fn a_read_only_mount_offers_nothing_and_refuses_every_write() {
    let mut m = common::mount();
    assert!(!m.is_writable());
    let target = m.resolve(NOCOW.as_bytes()).expect("resolve");
    assert!(!m.offers_write(true, &target.inode));
    assert!(!m.can_write(&target).expect("can_write"));
    let r = m.write_in_place(&target, 0, b"x");
    assert!(
        matches!(r, Err(Error::ReadOnly)),
        "a read-only mount gave {r:?}"
    );
}

/// On a `--rw` mount a directory of the default subvolume is offered for
/// writing, so Windows does not mark it read-only and refuse new entries.
#[test]
fn a_rw_mount_offers_a_directory_for_creating_entries() {
    let scratch = Scratch::new("offers-dir");
    let m = scratch.open_rw();
    let root = m.resolve(b"/").expect("resolve /");
    assert!(
        m.offers_write(true, &root.inode),
        "a --rw mount marked the root directory read-only"
    );
    assert!(m.can_write(&root).expect("can_write on the root directory"));
}

/// Creating an empty file and an empty directory on a `--rw` mount lands
/// in the image: both are listed after a fresh read-only mount, the file
/// reads as zero bytes and the directory is empty.
#[test]
fn a_rw_mount_creates_an_empty_file_and_directory() {
    let scratch = Scratch::new("create");
    {
        let mut m = scratch.open_rw();
        m.create(b"/created.txt", 0o644).expect("create file");
        m.mkdir(b"/created-dir", 0o755).expect("mkdir");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    assert_eq!(
        m.read_path("/created.txt").expect("read created file"),
        Vec::<u8>::new()
    );
    let root = m.children(b"/").expect("list /");
    for name in ["created.txt", "created-dir"] {
        assert!(
            root.iter().any(|c| c.name == name.as_bytes()),
            "{name} is not listed after the write"
        );
    }
    let dir = m.resolve(b"/created-dir").expect("resolve created-dir");
    assert!(dir.inode.is_dir(), "created-dir is not a directory");
    assert!(
        m.children(b"/created-dir").expect("list created-dir").is_empty(),
        "created-dir is not empty"
    );
}

/// Truncating a file down or extending it up on a `--rw` mount changes
/// its length and zero-fills the extension, visible after a fresh
/// read-only mount.
#[test]
fn a_rw_mount_truncates_down_and_extends_up() {
    let scratch = Scratch::new("truncate");
    {
        let mut m = scratch.open_rw();
        m.truncate(b"/nocow/data.bin", 4096).expect("truncate down");
    }
    assert_eq!(
        scratch.reread(NOCOW),
        pattern(4096),
        "truncating down did not cut the file to 4096 bytes"
    );
    {
        let mut m = scratch.open_rw();
        m.truncate(b"/nocow/data.bin", 8192).expect("truncate up");
    }
    let got = scratch.reread(NOCOW);
    let mut want = pattern(4096);
    want.extend_from_slice(&vec![0u8; 4096]);
    assert_eq!(
        got, want,
        "extending up did not zero-fill the file to 8192 bytes"
    );
}

/// Renaming a file and a directory on a `--rw` mount moves the names in
/// the image: after a fresh read-only mount the old names are gone and
/// the new ones name the same contents.
#[test]
fn a_rw_mount_renames_a_file_and_a_directory() {
    let scratch = Scratch::new("rename");
    {
        let mut m = scratch.open_rw();
        m.rename(b"/small.txt", b"/renamed.txt", false)
            .expect("rename file");
        m.rename(b"/dir", b"/moved-dir", false)
            .expect("rename directory");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    assert_eq!(
        m.read_path("/renamed.txt").expect("read renamed.txt"),
        b"hello btrfs"
    );
    assert!(
        matches!(m.resolve(b"/small.txt"), Err(Error::NotFound)),
        "the old file name is still present"
    );
    assert!(
        matches!(m.resolve(b"/dir"), Err(Error::NotFound)),
        "the old directory name is still present"
    );
    assert_eq!(
        m.read_path("/moved-dir/nested/deep/leaf.txt")
            .expect("read moved-dir/nested/deep/leaf.txt"),
        b"level three"
    );
}

/// Renaming onto an existing file with replace succeeds and the old name
/// is gone; without replace it is refused and both names stay as they
/// were.
#[test]
fn a_rw_mount_renames_over_an_existing_file_only_when_replacing() {
    let scratch = Scratch::new("replace");
    {
        let mut m = scratch.open_rw();
        let r = m.rename(b"/small.txt", b"/empty.txt", false);
        assert!(
            matches!(r, Err(Error::UnsupportedFeature(_))),
            "renaming over an existing file without replace gave {r:?}"
        );
    }
    {
        let m = Mount::open(scratch.path(), None).expect("reopen read-only");
        assert_eq!(
            m.read_path("/small.txt").expect("read small.txt"),
            b"hello btrfs"
        );
        assert_eq!(
            m.read_path("/empty.txt").expect("read empty.txt"),
            Vec::<u8>::new()
        );
    }
    {
        let mut m = scratch.open_rw();
        m.rename(b"/small.txt", b"/empty.txt", true)
            .expect("rename replacing empty.txt");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    assert_eq!(
        m.read_path("/empty.txt").expect("read replaced empty.txt"),
        b"hello btrfs"
    );
    assert!(
        matches!(m.resolve(b"/small.txt"), Err(Error::NotFound)),
        "the replaced file's old name is still present"
    );
}

/// Deleting a file and an empty directory on a `--rw` mount removes
/// them from the image: after a fresh read-only mount neither is there,
/// and the rest of the volume is unchanged.
#[test]
fn a_rw_mount_deletes_a_file_and_an_empty_directory() {
    let scratch = Scratch::new("delete");
    {
        let mut m = scratch.open_rw();
        m.mkdir(b"/gone-dir", 0o755).expect("mkdir gone-dir");
        m.delete(b"/gone-dir").expect("delete gone-dir");
        m.delete(b"/nocow/data.bin").expect("delete data.bin");
    }
    let m = Mount::open(scratch.path(), None).expect("reopen read-only");
    assert!(
        matches!(m.resolve(b"/gone-dir"), Err(Error::NotFound)),
        "the deleted directory is still present"
    );
    assert!(
        matches!(m.resolve(b"/nocow/data.bin"), Err(Error::NotFound)),
        "the deleted file is still present"
    );
    assert_eq!(
        m.read_path("/small.txt").expect("read small.txt"),
        b"hello btrfs"
    );
}

/// Deleting a non-empty directory, a file inside another subvolume or
/// anything on a read-only mount is refused and leaves the image as it
/// was.
#[test]
fn deleting_a_non_empty_directory_another_subvolume_or_read_only_is_refused() {
    let scratch = Scratch::new("delete-refused");
    {
        let mut m = scratch.open_rw();
        assert!(
            m.delete(b"/dir").is_err(),
            "deleting non-empty /dir was accepted"
        );
        assert_eq!(
            m.delete(b"/subvol/inside.txt"),
            Err(Error::ReadOnly),
            "deleting inside another subvolume was not refused as read-only"
        );
    }
    let mut m = Mount::open(scratch.path(), None).expect("reopen read-only");
    assert_eq!(
        m.read_path("/dir/nested/deep/leaf.txt")
            .expect("read leaf.txt"),
        b"level three"
    );
    assert_eq!(
        m.read_path("/subvol/inside.txt")
            .expect("read subvol/inside.txt"),
        b"inside a subvolume"
    );
    assert_eq!(
        m.delete(b"/small.txt"),
        Err(Error::ReadOnly),
        "a read-only mount deleted /small.txt"
    );
}

/// Following a symlink to the nodatacow file reaches a file the mount
/// offers for writing on `--rw` and not on a read-only mount; the link
/// entry itself is never offered for writing because it is not a file.
#[test]
fn a_symlink_to_a_nodatacow_file_follows_the_targets_write_offer() {
    let scratch = Scratch::new("link-nocow");
    {
        let m = Mount::open(scratch.path(), None).expect("open read-only");
        let target = m.resolve(b"/link-to-nocow").expect("resolve link");
        assert!(target.inode.is_regular_file());
        assert!(!m.offers_write(true, &target.inode));
        assert!(!m.can_write(&target).expect("can_write"));
        let root = m.children(b"/").expect("list /");
        let link = root
            .iter()
            .find(|c| c.name == b"link-to-nocow")
            .expect("link-to-nocow is listed");
        assert!(link.inode.is_symlink());
        assert!(!m.offers_write(true, &link.inode));
    }
    {
        let m = scratch.open_rw();
        let target = m.resolve(b"/link-to-nocow").expect("resolve link");
        assert!(m.offers_write(true, &target.inode));
        assert!(m.can_write(&target).expect("can_write"));
    }
}

/// Copies of both member images of the two-device RAID1 pool fixture for
/// one test, removed when the test ends.
struct PoolScratch(PathBuf, PathBuf);

impl PoolScratch {
    fn new(test: &str) -> Self {
        let (src_a, src_b) = common::pool_fixture();
        let base = std::env::temp_dir();
        let a = base.join(format!(
            "btrfs-win-driver-pool-{}-{test}-1.img",
            std::process::id()
        ));
        let b = base.join(format!(
            "btrfs-win-driver-pool-{}-{test}-2.img",
            std::process::id()
        ));
        std::fs::copy(&src_a, &a).expect("copy the first pool fixture");
        std::fs::copy(&src_b, &b).expect("copy the second pool fixture");
        Self(a, b)
    }

    fn paths(&self) -> [&Path; 2] {
        [&self.0, &self.1]
    }

    fn open_rw(&self) -> Mount {
        Mount::open_pool_rw(&[self.0.clone(), self.1.clone()])
            .expect("Mount::open_pool_rw on a copy of the pool fixture")
    }

    fn reread(&self, path: &str) -> Vec<u8> {
        Mount::open_pool(&[self.0.clone(), self.1.clone()])
            .expect("Mount::open_pool after the write")
            .read_path(path)
            .unwrap_or_else(|e| panic!("read {path} after the pool write: {e}"))
    }
}

impl Drop for PoolScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(&self.1);
    }
}

fn run_cli_write(scratch: &PoolScratch, path: &str, offset: usize, data: &[u8]) -> std::process::Output {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let [a, b] = scratch.paths();
    let mut child = Command::new(env!("CARGO_BIN_EXE_btrfs"))
        .arg("write")
        .arg(a)
        .arg(path)
        .arg("--offset")
        .arg(offset.to_string())
        .arg("--device")
        .arg(b)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn btrfs write");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(data)
        .expect("write stdin");
    child.wait_with_output().expect("wait for btrfs write")
}

/// A copy-on-write overwrite, an in-place nodatacow overwrite and a new
/// grown file all land on the two-device pool and read back through a
/// fresh read-only pool exactly as the single-device fixture writes them.
#[test]
fn a_multi_device_pool_writes_copy_on_write_and_in_place_and_reads_back() {
    let scratch = PoolScratch::new("write");
    let cow_offset = 4090usize;
    let cow = b"written to a multi-device pool";
    let inplace_offset = 4090usize;
    let inplace = b"in place on a multi-device pool";
    let first = b"new file on the pool";
    let last = b"grown";
    {
        let mut m = scratch.open_rw();
        assert!(m.is_writable());
        let target = m.resolve(b"/pattern.bin").expect("resolve pattern.bin");
        assert!(m.offers_write(true, &target.inode));
        assert!(m.can_write(&target).expect("can_write pattern.bin"));
        let n = m.write(&target, cow_offset as u64, cow).expect("write pattern.bin");
        assert_eq!(n, cow.len());

        let target = m.resolve(NOCOW.as_bytes()).expect("resolve nocow");
        assert!(m.can_write(&target).expect("can_write nocow"));
        let n = m
            .write_in_place(&target, inplace_offset as u64, inplace)
            .expect("write_in_place nocow");
        assert_eq!(n, inplace.len());

        m.create(b"/pool-new.txt", 0o644).expect("create pool-new.txt");
        let target = m.resolve(b"/pool-new.txt").expect("resolve pool-new.txt");
        assert!(m.can_write(&target).expect("can_write pool-new.txt"));
        m.write(&target, 0, first).expect("write pool-new.txt");
        let target = m.resolve(b"/pool-new.txt").expect("resolve grown");
        m.write(&target, 4096, last).expect("grow pool-new.txt");
        let target = m.resolve(b"/pool-new.txt").expect("resolve size");
        assert_eq!(target.inode.size, 4096 + last.len() as u64);
    }

    let mut want_cow = pattern(3 * 1024 * 1024);
    want_cow[cow_offset..cow_offset + cow.len()].copy_from_slice(cow);
    assert_eq!(
        scratch.reread("/pattern.bin"),
        want_cow,
        "the copy-on-write pool write did not read back"
    );

    let mut want_inplace = pattern(NOCOW_SIZE);
    want_inplace[inplace_offset..inplace_offset + inplace.len()].copy_from_slice(inplace);
    assert_eq!(
        scratch.reread(NOCOW),
        want_inplace,
        "the in-place pool write did not read back"
    );

    let mut want_new = first.to_vec();
    want_new.resize(4096, 0);
    want_new.extend_from_slice(last);
    assert_eq!(
        scratch.reread("/pool-new.txt"),
        want_new,
        "the new grown file on the pool did not read back"
    );
    assert_eq!(
        scratch.reread("/small.txt"),
        b"hello btrfs",
        "a file beside the writes changed"
    );
}

/// `btrfs write` names the other pool members with `--device` and
/// writes copy-on-write and in-place data through the pool.
#[test]
fn the_cli_writes_a_multi_device_pool() {
    let scratch = PoolScratch::new("cli-write");
    let cow_offset = 4090usize;
    let cow = b"cli write to a multi-device pool";
    let out = run_cli_write(&scratch, "/pattern.bin", cow_offset, cow);
    assert!(
        out.status.success(),
        "btrfs write failed on the pool: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut want_cow = pattern(3 * 1024 * 1024);
    want_cow[cow_offset..cow_offset + cow.len()].copy_from_slice(cow);
    assert_eq!(
        scratch.reread("/pattern.bin"),
        want_cow,
        "the CLI copy-on-write write to the pool did not read back"
    );

    let inplace_offset = 4090usize;
    let inplace = b"cli in place on a pool";
    let out = run_cli_write(&scratch, NOCOW, inplace_offset, inplace);
    assert!(
        out.status.success(),
        "btrfs write failed in place on the pool: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut want_inplace = pattern(NOCOW_SIZE);
    want_inplace[inplace_offset..inplace_offset + inplace.len()].copy_from_slice(inplace);
    assert_eq!(
        scratch.reread(NOCOW),
        want_inplace,
        "the CLI in-place write to the pool did not read back"
    );
}

// ---------------------------------------------------------------------------
// Per-entry security policy and inode-bound handle operations (#58, #57)
// ---------------------------------------------------------------------------

use btrfs_win_driver::mount::{
    parse_posix_acl, security_sddl_for, security_sddl_or_fail_closed,
};

fn acl_xattr(entries: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut out = 2u32.to_le_bytes().to_vec();
    for &(tag, perm, id) in entries {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

fn ace_rights_for<'a>(sddl: &'a str, sid: &str) -> Vec<&'a str> {
    sddl.split('(')
        .filter_map(|ace| {
            let ace = ace.trim_end_matches(')');
            let fields: Vec<&str> = ace.split(';').collect();
            if fields.len() == 6 && fields[0] == "A" && fields[5] == sid {
                Some(fields[2])
            } else {
                None
            }
        })
        .collect()
}

#[test]
fn a_restricted_mode_does_not_grant_builtin_users() {
    for (mode, label) in [(0o100600, "0600 file"), (0o040700, "0700 dir")] {
        let sddl = security_sddl_for(1000, 1000, mode, None)
            .unwrap_or_else(|e| panic!("{label}: valid mode refused: {e}"));
        assert!(
            ace_rights_for(&sddl, "BU").is_empty(),
            "{label} still grants Builtin Users: {sddl}"
        );
        assert!(
            ace_rights_for(&sddl, "WD").is_empty(),
            "{label} still grants Everyone: {sddl}"
        );
        assert_eq!(
            ace_rights_for(&sddl, "SY"),
            vec!["FA"],
            "{label}: SYSTEM must keep full access: {sddl}"
        );
        assert_eq!(
            ace_rights_for(&sddl, "BA"),
            vec!["FA"],
            "{label}: administrators must keep full access: {sddl}"
        );
        assert!(
            sddl.contains("S-1-22-1-1000"),
            "{label}: the Unix owner has no ACE: {sddl}"
        );
    }

    let file_0644 = security_sddl_for(1000, 1000, 0o100644, None).expect("0644 file");
    let bu = ace_rights_for(&file_0644, "BU");
    assert_eq!(bu.len(), 1, "0644 should grant Builtin Users exactly once: {file_0644}");
    assert!(bu[0].contains("FR"), "0644 does not grant Builtin Users read: {file_0644}");
    assert!(!bu[0].contains("FW"), "0644 grants Builtin Users write: {file_0644}");
    assert!(!bu[0].contains("FA"), "0644 grants Builtin Users full control: {file_0644}");

    let dir_0755 = security_sddl_for(1000, 1000, 0o040755, None).expect("0755 dir");
    let bu = ace_rights_for(&dir_0755, "BU");
    assert_eq!(bu.len(), 1, "0755 dir should grant Builtin Users exactly once: {dir_0755}");
    assert!(
        bu[0].contains("FR") && bu[0].contains("FX"),
        "0755 dir does not grant Builtin Users read and traverse: {dir_0755}"
    );
}

#[test]
fn malformed_posix_acls_fail_closed() {
    let truncated = vec![2, 0, 0, 0, 1, 0, 6, 0];
    assert!(parse_posix_acl(&truncated).is_err());
    let sddl = security_sddl_or_fail_closed(1000, 1000, 0o100644, Some(&truncated));
    assert_eq!(sddl, "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)");
    assert!(!sddl.contains(";;;BU)"));
    assert!(!sddl.contains("S-1-22-1-1000"));

    let bad_version = {
        let mut v = acl_xattr(&[
            (0x01, 6, 0xffff_ffff),
            (0x04, 4, 0xffff_ffff),
            (0x20, 4, 0xffff_ffff),
        ]);
        v[0] = 3;
        v
    };
    assert!(parse_posix_acl(&bad_version).is_err());

    let missing_other = acl_xattr(&[(0x01, 6, 0xffff_ffff), (0x04, 4, 0xffff_ffff)]);
    assert!(parse_posix_acl(&missing_other).is_err());

    let unknown_tag = acl_xattr(&[
        (0x01, 6, 0xffff_ffff),
        (0x04, 4, 0xffff_ffff),
        (0x40, 4, 0xffff_ffff),
        (0x20, 4, 0xffff_ffff),
    ]);
    assert!(parse_posix_acl(&unknown_tag).is_err());

    let bad_perm = acl_xattr(&[
        (0x01, 0o10, 0xffff_ffff),
        (0x04, 4, 0xffff_ffff),
        (0x20, 4, 0xffff_ffff),
    ]);
    assert!(parse_posix_acl(&bad_perm).is_err());

    let named_without_mask = acl_xattr(&[
        (0x01, 6, 0xffff_ffff),
        (0x02, 4, 2000),
        (0x04, 4, 0xffff_ffff),
        (0x20, 0, 0xffff_ffff),
    ]);
    assert!(parse_posix_acl(&named_without_mask).is_err());

    let good = acl_xattr(&[
        (0x01, 6, 0xffff_ffff),
        (0x02, 4, 2000),
        (0x04, 0, 0xffff_ffff),
        (0x10, 4, 0xffff_ffff),
        (0x20, 0, 0xffff_ffff),
    ]);
    assert!(parse_posix_acl(&good).is_ok());
    let sddl = security_sddl_for(1000, 1000, 0o100640, Some(&good)).expect("valid ACL");
    assert!(
        sddl.contains("S-1-22-1-2000"),
        "the named ACL user has no ACE: {sddl}"
    );
    assert!(
        ace_rights_for(&sddl, "BU").is_empty(),
        "an ACL with other=--- still grants Builtin Users: {sddl}"
    );
}

#[test]
fn a_captured_identity_does_not_follow_a_replaced_path() {
    let scratch = Scratch::new("identity-replaced");
    let mut m = scratch.open_rw();
    let root_ino = m.resolve(b"/").expect("resolve /").inode.ino;
    let target = m.resolve(b"/small.txt").expect("resolve small.txt");
    let id = m.entry_identity(b"/small.txt").expect("entry identity");
    assert_eq!(id.parent_ino, root_ino);
    assert_eq!(id.name, b"small.txt");
    assert_eq!(id.ino, target.inode.ino);

    // Replace the name: the original inode moves away and a new one takes its place.
    m.rename(b"/small.txt", b"/moved.txt", false).expect("move original away");
    m.create(b"/small.txt", 0o600).expect("create replacement");
    let replacement = m.resolve(b"/small.txt").expect("resolve replacement");
    assert_ne!(replacement.inode.ino, target.inode.ino);
    m.write(&replacement, 0, b"replacement").expect("write replacement");

    // Refreshing the captured handle reads the original inode, not the new name.
    let refreshed = m.refresh_target(&target).expect("refresh captured target");
    assert_eq!(refreshed.inode.ino, target.inode.ino);
    assert_eq!(refreshed.inode.size, target.inode.size);

    // Truncating through the captured target truncates the original, not the replacement.
    m.truncate_target(&target, 3).expect("truncate original by target");
    assert_eq!(m.read_path("/moved.txt").expect("read original"), b"hel");
    assert_eq!(
        m.read_path("/small.txt").expect("read replacement"),
        b"replacement",
        "the replacement was truncated"
    );

    // Delete and check-delete bound to the captured identity refuse once the name
    // names another inode, and leave the replacement in place.
    assert!(
        m.check_delete_identity(&id).is_err(),
        "check-delete accepted a replacement inode"
    );
    assert!(
        m.delete_identity(&id).is_err(),
        "delete removed a replacement inode"
    );
    assert_eq!(m.read_path("/small.txt").expect("replacement survives"), b"replacement");

    // Rename bound to the captured identity refuses too: neither the replacement
    // nor the original is moved.
    assert!(
        m.rename_identity(&id, b"/renamed.txt", false).is_err(),
        "rename moved a replacement inode"
    );
    assert_eq!(m.read_path("/small.txt").expect("replacement survives"), b"replacement");
    assert!(m.resolve(b"/renamed.txt").is_err(), "rename created /renamed.txt");
}

#[test]
fn a_captured_identity_renames_and_deletes_the_original_entry() {
    let scratch = Scratch::new("identity-ok");
    let mut m = scratch.open_rw();
    let id = m.entry_identity(b"/small.txt").expect("entry identity");
    m.rename_identity(&id, b"/renamed.txt", false).expect("rename through identity");
    assert!(m.resolve(b"/small.txt").is_err(), "/small.txt survived the rename");
    assert_eq!(m.read_path("/renamed.txt").expect("read renamed"), b"hello btrfs");

    let moved = m.entry_identity(b"/renamed.txt").expect("new identity");
    assert_eq!(moved.ino, id.ino);
    m.check_delete_identity(&moved).expect("check-delete the renamed entry");
    m.delete_identity(&moved).expect("delete through identity");
    assert!(m.resolve(b"/renamed.txt").is_err(), "/renamed.txt survived delete");
    assert_eq!(m.read_path("/empty.txt").expect("read empty.txt"), Vec::<u8>::new());
}

#[test]
fn a_captured_symlink_identity_deletes_only_the_link() {
    let scratch = Scratch::new("identity-symlink");
    let mut m = scratch.open_rw();
    let target = m.resolve(b"/link-to-small").expect("resolve symlink target");
    assert!(target.inode.is_regular_file());
    let id = m.entry_identity(b"/link-to-small").expect("symlink entry identity");
    assert_ne!(
        id.ino, target.inode.ino,
        "the entry identity must name the symlink entry, not its target"
    );
    m.delete_identity(&id).expect("delete symlink entry");
    assert!(m.resolve(b"/link-to-small").is_err(), "the symlink is still present");
    assert_eq!(
        m.read_path("/small.txt").expect("read symlink target"),
        b"hello btrfs",
        "deleting the symlink removed or changed its target"
    );
}

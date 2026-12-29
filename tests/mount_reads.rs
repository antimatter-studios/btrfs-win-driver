//! What the driver reads out of a real Btrfs filesystem.
//!
//! The image was made by `mkfs.btrfs` and populated by the Linux kernel
//! (`scripts/build-fixtures.sh`), so these compare this driver against
//! what Btrfs actually writes. Every expected value is a fact the fixture
//! script wrote deliberately.
//!
//! These need the fixture, so they fail without one: CI's fixture job
//! builds it and runs them.

mod common;

use btrfs_win_driver::mount::{name_from_represented, represented_name, windows_listing_names, Mount};
use common::{fixture, mount};
use fs_btrfs::Error;

fn names(m: &Mount, path: &str) -> Vec<String> {
    let mut v: Vec<String> = m
        .children(path.as_bytes())
        .unwrap_or_else(|e| panic!("list {path}: {e}"))
        .into_iter()
        .map(|c| String::from_utf8(c.name).expect("fixture names are UTF-8"))
        .collect();
    v.sort();
    v
}

/// The volume opens and the superblock is the one mkfs.btrfs wrote.
#[test]
fn the_volume_opens_with_the_label_mkfs_gave_it() {
    let m = mount();
    assert_eq!(m.label(), "WINTEST");
    let sb = m.fs.superblock();
    assert_eq!(sb.total_bytes, 300 * 1024 * 1024, "the image is 300 MiB");
    assert!(sb.sectorsize.is_power_of_two());
}

/// Exactly what the fixture script made at the root, no more and no
/// less, with `.` and `..` not among them.
#[test]
fn the_root_lists_every_entry_and_nothing_else() {
    let m = mount();
    let mut want = vec![
        "compressed",
        "dangling-link",
        "dir",
        "empty.txt",
        "escaping-link",
        "link-to-dir",
        "link-to-nocow",
        "link-to-small",
        "link-to-subvol",
        "manyentries",
        "naïve-café.txt",
        "nocow",
        "pattern.bin",
        "raw-names",
        "small.txt",
        "snap",
        "subvol",
    ];
    want.sort();
    assert_eq!(names(&m, "/"), want);
}

#[test]
fn a_small_inline_file_reads_its_exact_bytes() {
    let m = mount();
    assert_eq!(m.read_path("/small.txt").expect("read"), b"hello btrfs");
}

#[test]
fn an_empty_file_reads_as_no_bytes() {
    let m = mount();
    assert_eq!(m.read_path("/empty.txt").expect("read"), Vec::<u8>::new());
}

#[test]
fn nested_paths_resolve() {
    let m = mount();
    assert_eq!(
        m.read_path("/dir/nested/deep/leaf.txt").expect("read"),
        b"level three"
    );
    assert_eq!(m.read_path("/dir/one.txt").expect("read"), b"level one");
    assert_eq!(names(&m, "/dir/nested/deep"), vec!["leaf.txt"]);
}

#[test]
fn a_non_ascii_name_resolves() {
    let m = mount();
    assert_eq!(
        m.read_path("/naïve-café.txt").expect("read"),
        b"unicode name"
    );
}

/// The non-UTF-8 fixture entry is returned by Mount::children as the bytes
/// stored on disk, and resolves by those bytes.
#[test]
fn a_non_utf8_name_is_listed_through_children_and_readable() {
    let m = mount();
    let children = m.children(b"/raw-names").expect("list /raw-names");
    assert_eq!(children.len(), 1, "the directory fixture holds one entry");
    let child = children
        .iter()
        .find(|c| c.name == b"nonutf-\xff.txt")
        .expect("the non-UTF-8 fixture entry is listed with its raw name bytes");
    assert!(!child.subvolume);
    let target = m
        .resolve(b"/raw-names/nonutf-\xff.txt")
        .expect("resolve raw bytes");
    let mut buf = vec![0u8; 32];
    let n = m.read_at(&target, 0, &mut buf).expect("read_at");
    assert_eq!(&buf[..n], b"non-utf8 content");
}

/// `btrfs ls` prints a non-UTF-8 name with the documented representation,
/// never a lossy replacement, and prints valid UTF-8 names unchanged.
#[test]
fn btrfs_ls_prints_a_non_utf8_name_unambiguously() {
    let image = fixture();
    let out = run(&["ls", "{PATH}", "/raw-names"], &[image.as_path()]);
    assert!(
        out.status.success(),
        "btrfs ls failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("btrfs ls emits a UTF-8 representation");
    let want = "%btrfs-raw-6e6f6e7574662dff2e747874";
    assert!(
        stdout.lines().any(|line| line.ends_with(want)),
        "btrfs ls did not print the documented representation {want}: {stdout}"
    );
    assert!(
        !stdout.contains('\u{fffd}'),
        "btrfs ls printed a lossy replacement instead of the documented representation: {stdout}"
    );
    let root = run(&["ls", "{PATH}", "/"], &[image.as_path()]);
    assert!(
        root.status.success(),
        "btrfs ls / failed: {}",
        String::from_utf8_lossy(&root.stderr)
    );
    let root_out = String::from_utf8(root.stdout).expect("btrfs ls emits UTF-8");
    assert!(
        root_out.lines().any(|line| line.ends_with(" naïve-café.txt")),
        "btrfs ls changed the valid UTF-8 name: {root_out}"
    );
}

/// Every 8-byte group of pattern.bin is its own index, so a block read
/// from the wrong offset fails even when the length is right.
#[test]
fn a_large_file_reads_back_at_the_right_offsets() {
    let m = mount();
    let all = m.read_path("/pattern.bin").expect("read");
    assert_eq!(all.len(), 3 * 1024 * 1024);
    let (groups, tail) = all.as_chunks::<8>();
    assert!(tail.is_empty());
    for (index, chunk) in groups.iter().enumerate() {
        let value = u64::from_le_bytes(*chunk);
        assert_eq!(value, index as u64, "byte offset {} is wrong", index * 8);
    }
}

/// The ranged read the WinFsp callback uses returns the window asked for,
/// across an extent boundary and short at end of file.
#[test]
fn ranged_reads_return_the_window_asked_for() {
    let m = mount();
    let target = m.resolve(b"/pattern.bin").expect("resolve");
    let size = 3 * 1024 * 1024u64;

    let mut buf = vec![0u8; 64 * 1024];
    let offset = 1024 * 1024 - 32 * 1024;
    let n = m.read_at(&target, offset, &mut buf).expect("read_at");
    assert_eq!(n, buf.len());
    for (i, chunk) in buf.as_chunks::<8>().0.iter().enumerate() {
        let want = offset / 8 + i as u64;
        assert_eq!(u64::from_le_bytes(*chunk), want);
    }

    let mut tail = vec![0u8; 4096];
    let n = m.read_at(&target, size - 1000, &mut tail).expect("read_at");
    assert_eq!(n, 1000, "a read past the end is short, not an error");
}

/// zlib, lzo and zstd extents each go through their own decoder.
#[test]
fn every_compression_algorithm_decodes() {
    let m = mount();
    let want: String = (0..65536)
        .map(|i| format!("compressible line {i:08}\n"))
        .collect();
    for algo in ["zlib", "lzo", "zstd"] {
        let got = m
            .read_path(&format!("/compressed/{algo}.txt"))
            .unwrap_or_else(|e| panic!("read {algo}.txt: {e}"));
        assert!(
            got == want.as_bytes(),
            "{algo}.txt does not decode to what was written"
        );
    }
}

#[test]
fn a_directory_of_200_entries_lists_them_all() {
    let m = mount();
    let got = names(&m, "/manyentries");
    assert_eq!(got.len(), 200);
    for i in 1..=200 {
        assert!(
            got.contains(&format!("entry-{i}.txt")),
            "entry-{i}.txt is missing"
        );
    }
}

/// A subvolume and a snapshot are directories whose contents live in
/// another tree; the driver crosses into each.
#[test]
fn subvolumes_and_snapshots_are_crossed() {
    let m = mount();
    let root = m.children(b"/").expect("list /");
    for name in ["subvol", "snap"] {
        let c = root
            .iter()
            .find(|c| c.name == name.as_bytes())
            .unwrap_or_else(|| panic!("{name} is not listed"));
        assert!(c.subvolume, "{name} is a subvolume");
        assert!(c.inode.is_dir(), "{name} shows as a directory");
        assert_eq!(names(&m, &format!("/{name}")), vec!["inside.txt"]);
        assert_eq!(
            m.read_path(&format!("/{name}/inside.txt")).expect("read"),
            b"inside a subvolume"
        );
    }
}

/// A symlink is still listed as a symlink, and opens as what it names:
/// a regular file reads its target's bytes, a directory lists and walks
/// through its target, and a target in another subvolume is reached as a
/// path crossing would reach it.
#[test]
fn symlinks_are_listed_and_followed() {
    let m = mount();
    let root = m.children(b"/").expect("list /");
    for name in [
        "link-to-small",
        "dangling-link",
        "link-to-dir",
        "link-to-subvol",
        "link-to-nocow",
        "escaping-link",
    ] {
        let c = root
            .iter()
            .find(|c| c.name == name.as_bytes())
            .unwrap_or_else(|| panic!("{name} is not listed"));
        assert!(c.inode.is_symlink(), "{name} is a symlink");
    }

    let target = m.resolve(b"/link-to-small").expect("resolve link-to-small");
    assert!(target.inode.is_regular_file());
    assert_eq!(m.read_path("/link-to-small").expect("read"), b"hello btrfs");
    let mut buf = [0u8; 5];
    let n = m.read_at(&target, 0, &mut buf).expect("read_at target");
    assert_eq!(&buf[..n], b"hello");

    assert_eq!(names(&m, "/link-to-dir"), vec!["nested", "one.txt"]);
    assert_eq!(
        m.read_path("/link-to-dir/nested/deep/leaf.txt").expect("read through dir link"),
        b"level three"
    );
    assert_eq!(
        m.read_path("/link-to-subvol").expect("read link into subvolume"),
        b"inside a subvolume"
    );
    assert!(
        m.read_path("/link-to-nocow").expect("read link to nodatacow").starts_with(&[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]),
        "link-to-nocow reads the nodatacow pattern"
    );

    for bad in ["/dangling-link", "/escaping-link"] {
        assert!(
            matches!(m.resolve(bad.as_bytes()), Err(Error::NotFound)),
            "{bad} must resolve as not found"
        );
        assert!(
            matches!(m.read_path(bad), Err(Error::NotFound)),
            "{bad} must read as not found"
        );
    }
}

#[test]
fn missing_paths_and_directories_are_refused() {
    let m = mount();
    for missing in [
        "/definitely-not-here",
        "/dir/not-here-either",
        "/small.txt/treated-as-a-directory",
        "/dir",
    ] {
        assert!(
            m.read_path(missing).is_err(),
            "{missing} must not read as a file"
        );
    }
}

#[test]
fn a_partition_index_on_an_unpartitioned_image_is_refused() {
    assert!(Mount::open(&fixture(), Some(1)).is_err());
}

#[test]
fn volume_totals_are_the_superblocks() {
    let m = mount();
    let sb = m.fs.superblock();
    let (total, free) = m.volume_totals();
    assert_eq!(total, sb.total_bytes);
    assert_eq!(free, sb.total_bytes - sb.bytes_used);
    assert!(free < total);
}

/// The CLI binary under test, built alongside the integration tests.
fn btrfs_cmd() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_btrfs"))
}

fn run(args: &[&str], paths: &[&std::path::Path]) -> std::process::Output {
    let mut command = btrfs_cmd();
    let mut paths = paths.iter();
    for arg in args {
        if *arg == "{PATH}" {
            command.arg(paths.next().expect("a path for {PATH}"));
        } else {
            command.arg(arg);
        }
    }
    command
        .args(paths.map(|p| p.as_os_str().to_str().expect("UTF-8 path")))
        .output()
        .expect("run btrfs")
}

/// A two-device RAID1 pool opens, reports both members, and reads the same
/// bytes and listings as the single-device fixture and the Linux kernel
/// wrote.
#[test]
fn a_multi_device_pool_reads_the_same_bytes_and_listings_as_the_single_device() {
    let (a, b) = common::pool_fixture();
    let m = Mount::open_pool(&[a, b]).expect("Mount::open_pool");
    assert!(!m.is_writable(), "a pool is read-only by default");
    assert_eq!(m.label(), "POOLTEST");
    let sb = m.fs.superblock();
    assert_eq!(sb.num_devices, 2, "the pool spans two devices");
    assert_eq!(
        sb.total_bytes,
        2 * 128 * 1024 * 1024,
        "the pool is two 128 MiB members"
    );
    let devices = m.devices();
    assert_eq!(devices.len(), 2, "both members are reported");
    let mut ids: Vec<u64> = devices.iter().map(|d| d.devid).collect();
    ids.sort();
    assert_eq!(ids, vec![1, 2], "the members' device ids");
    for d in devices {
        assert_eq!(d.total_bytes, 128 * 1024 * 1024, "device {}", d.devid);
        assert!(d.path.exists(), "device {} path {}", d.devid, d.path.display());
    }
    assert!(
        m.missing_devices().is_empty(),
        "a complete pool has no missing members"
    );

    let single = mount();
    assert_eq!(
        names(&m, "/"),
        names(&single, "/"),
        "the pool lists the same root entries as the single-device fixture"
    );
    for path in [
        "/small.txt",
        "/pattern.bin",
        "/dir/nested/deep/leaf.txt",
        "/dir/one.txt",
        "/naïve-café.txt",
        "/compressed/zlib.txt",
        "/compressed/lzo.txt",
        "/compressed/zstd.txt",
        "/subvol/inside.txt",
        "/snap/inside.txt",
    ] {
        assert_eq!(
            m.read_path(path).unwrap_or_else(|e| panic!("read {path}: {e}")),
            single.read_path(path).unwrap_or_else(|e| panic!("single read {path}: {e}")),
            "pool read of {path} differs from the single-device fixture"
        );
    }
    assert_eq!(m.read_path("/small.txt").expect("read small"), b"hello btrfs");
    assert_eq!(
        m.read_path("/dir/nested/deep/leaf.txt").expect("read leaf"),
        b"level three"
    );

    // A ranged read crossing extent and member boundaries returns the
    // exact window the single fixture returns.
    let target = m.resolve(b"/pattern.bin").expect("resolve");
    let offset = 1024 * 1024 - 32 * 1024;
    let mut buf = vec![0u8; 64 * 1024];
    let n = m.read_at(&target, offset, &mut buf).expect("read_at");
    assert_eq!(n, buf.len());
    let mut want = vec![0u8; 64 * 1024];
    let single_target = single.resolve(b"/pattern.bin").expect("resolve");
    let wn = single
        .read_at(&single_target, offset, &mut want)
        .expect("single read_at");
    assert_eq!(wn, n);
    assert_eq!(buf, want, "the ranged pool read differs from single");
}

/// `btrfs info`, `ls` and `cat` open the pool by naming every member
/// with `--device`.
#[test]
fn the_cli_opens_a_multi_device_pool_for_info_ls_and_cat() {
    let (a, b) = common::pool_fixture();
    let info = run(
        &["info", "{PATH}", "--device", "{PATH}"],
        &[a.as_path(), b.as_path()],
    );
    assert!(
        info.status.success(),
        "btrfs info failed: {}",
        String::from_utf8_lossy(&info.stderr)
    );
    let out = String::from_utf8_lossy(&info.stdout);
    assert!(out.contains("label            \"POOLTEST\""), "{out}");
    assert!(out.contains("devices          2"), "{out}");
    assert!(out.contains("total bytes      268435456"), "{out}");
    assert!(out.contains("device 1"), "info does not name device 1: {out}");
    assert!(out.contains("device 2"), "info does not name device 2: {out}");
    assert!(
        out.contains(&a.display().to_string()),
        "info does not name the first member's path: {out}"
    );
    assert!(
        out.contains(&b.display().to_string()),
        "info does not name the second member's path: {out}"
    );

    let ls = run(
        &["ls", "{PATH}", "/", "--device", "{PATH}"],
        &[a.as_path(), b.as_path()],
    );
    assert!(
        ls.status.success(),
        "btrfs ls failed: {}",
        String::from_utf8_lossy(&ls.stderr)
    );
    let out = String::from_utf8_lossy(&ls.stdout);
    for name in ["small.txt", "pattern.bin", "dir", "compressed", "subvol", "snap", "nocow"] {
        assert!(out.contains(name), "btrfs ls omitted {name}: {out}");
    }

    let cat = run(
        &["cat", "{PATH}", "/small.txt", "--device", "{PATH}"],
        &[a.as_path(), b.as_path()],
    );
    assert!(
        cat.status.success(),
        "btrfs cat failed: {}",
        String::from_utf8_lossy(&cat.stderr)
    );
    assert_eq!(cat.stdout, b"hello btrfs");

    let cat = run(
        &["cat", "{PATH}", "/pattern.bin", "--device", "{PATH}"],
        &[a.as_path(), b.as_path()],
    );
    assert!(
        cat.status.success(),
        "btrfs cat /pattern.bin failed: {}",
        String::from_utf8_lossy(&cat.stderr)
    );
    assert_eq!(
        cat.stdout,
        mount().read_path("/pattern.bin").expect("single read"),
        "btrfs cat of the pool differs from the single device fixture"
    );
}

/// A member is never silently skipped: opening the pool without every
/// member is refused, and the error names the device that is missing.
#[test]
fn an_incomplete_pool_is_refused_naming_the_missing_device() {
    let (a, _b) = common::pool_fixture();

    let err = match Mount::open_pool(std::slice::from_ref(&a)) {
        Ok(_) => panic!("Mount::open_pool opened a two-device pool given one member"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("missing device 2"),
        "open_pool did not name the missing device: {err}"
    );

    let err = match Mount::open(&a, None) {
        Ok(_) => panic!("Mount::open silently opened one member of a two-device pool"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("missing device 2"),
        "Mount::open did not name the missing device: {err}"
    );

    let err = match Mount::open_pool_rw(std::slice::from_ref(&a)) {
        Ok(_) => panic!("Mount::open_pool_rw opened one member of a two-device pool"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("missing device 2"),
        "open_pool_rw did not name the missing device: {err}"
    );

    for args in [
        vec!["info", "{PATH}"],
        vec!["ls", "{PATH}", "/"],
        vec!["cat", "{PATH}", "/small.txt"],
    ] {
        let out = run(&args, &[a.as_path()]);
        assert!(
            !out.status.success(),
            "btrfs {} silently opened one member of a two-device pool",
            args[0]
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("missing device 2"),
            "btrfs {} did not name the missing device: {stderr}",
            args[0]
        );
    }
}

/// An incomplete pool is readable only when the degraded read is
/// explicitly requested, and only read-only.
#[test]
fn a_degraded_pool_reads_only_when_explicitly_requested() {
    let (a, _b) = common::pool_fixture();
    let single = mount();

    let m = Mount::open_pool_degraded(std::slice::from_ref(&a))
        .expect("Mount::open_pool_degraded with one RAID1 member");
    assert_eq!(m.label(), "POOLTEST");
    assert_eq!(m.devices().len(), 1);
    assert_eq!(m.missing_devices(), &[2], "degraded reports device 2 missing");
    assert_eq!(names(&m, "/"), names(&single, "/"));
    assert_eq!(
        m.read_path("/pattern.bin").expect("degraded read pattern"),
        single.read_path("/pattern.bin").expect("single read pattern"),
        "the degraded pool read differs from the single-device fixture"
    );
    assert_eq!(
        m.read_path("/dir/nested/deep/leaf.txt").expect("degraded read leaf"),
        b"level three"
    );

    let cat = run(&["cat", "{PATH}", "/pattern.bin", "--degraded"], &[a.as_path()]);
    assert!(
        cat.status.success(),
        "btrfs cat --degraded failed: {}",
        String::from_utf8_lossy(&cat.stderr)
    );
    assert_eq!(
        cat.stdout,
        single.read_path("/pattern.bin").expect("single read pattern"),
        "btrfs cat --degraded differs from the single-device fixture"
    );

    let err = match Mount::open_members(&[(a.clone(), None)], true, true) {
        Ok(_) => panic!("a degraded pool was opened for writing"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("degraded") && err.contains("read-only"),
        "a writable degraded pool was not refused clearly: {err}"
    );

    let write = run(
        &["write", "{PATH}", "/small.txt", "--rw", "--degraded"],
        &[a.as_path()],
    );
    assert!(
        !write.status.success(),
        "btrfs write --rw --degraded opened a degraded pool for writing"
    );
    let stderr = String::from_utf8_lossy(&write.stderr);
    assert!(
        stderr.contains("degraded") && stderr.contains("read-only"),
        "btrfs write did not refuse a degraded writable pool clearly: {stderr}"
    );
}

/// The single-device image keeps its output and single-device path: no
/// member lines are added, and its info, ls and cat still read it.
#[test]
fn a_single_device_image_keeps_its_cli_output_and_path() {
    let image = fixture();
    let m = mount();
    assert_eq!(m.devices().len(), 1);
    assert!(m.missing_devices().is_empty());

    let info = run(&["info", "{PATH}"], &[image.as_path()]);
    assert!(info.status.success(), "btrfs info failed");
    let out = String::from_utf8_lossy(&info.stdout);
    assert!(out.contains("label            \"WINTEST\""), "{out}");
    assert!(out.contains("devices          1"), "{out}");
    assert!(
        !out.contains("device 1"),
        "single-device info gained a member line: {out}"
    );
    assert!(
        !out.contains("missing device"),
        "single-device info reports a missing device: {out}"
    );

    let cat = run(&["cat", "{PATH}", "/small.txt"], &[image.as_path()]);
    assert!(cat.status.success(), "btrfs cat failed");
    assert_eq!(cat.stdout, b"hello btrfs");
}


/// Names that are unsafe on Windows (backslash, invalid punctuation, reserved
/// device names, trailing dot/space) are escaped reversibly so the entry is
/// listed and addressable, and a long non-UTF-8 name does not make its
/// siblings unlistable.
#[test]
fn unsafe_and_long_names_are_listed_and_addressable() {
    let m = mount();
    let names: Vec<Vec<u8>> = m
        .children(b"/compressed/names")
        .expect("list /compressed/names")
        .into_iter()
        .map(|c| c.name)
        .collect();
    let long = {
        let mut n = b"long-".to_vec();
        n.extend(std::iter::repeat_n(0xff, 126));
        n
    };
    for name in [
        b"short.txt".as_slice(),
        b"back\\slash.txt",
        b"colon:name.txt",
        b"CON",
        b"trailing.",
        long.as_slice(),
    ] {
        assert!(names.iter().any(|got| got == name), "missing {:?}", String::from_utf8_lossy(name));
    }
    assert_eq!(
        m.read_path("/compressed/names/back\\slash.txt").expect("read backslash name"),
        b"backslash entry"
    );
    let escaped = represented_name(b"back\\slash.txt");
    assert!(escaped.starts_with("%btrfs-raw-"));
    assert_eq!(
        name_from_represented(&escaped).as_deref(),
        Some(b"back\\slash.txt".as_slice())
    );
    for name in &names {
        let shown = represented_name(name);
        assert_eq!(name_from_represented(&shown).as_ref(), Some(name));
    }
    let listed = windows_listing_names(names.iter().map(Vec::as_slice));
    assert!(listed.iter().any(|n| n == "short.txt"), "{listed:?}");
    assert!(
        !listed.iter().any(|n| n.starts_with(represented_name(&long).as_str())),
        "a name over Windows's limit must be skipped, not fail the directory: {listed:?}"
    );
    assert_eq!(
        listed.iter().filter(|n| n.starts_with("%btrfs-raw-")).count(),
        4,
        "four representable escaped names: {listed:?}"
    );
}

/// A crafted symlink chain cannot make resolution walk an unbounded number of
/// components or expand an unbounded target length.
#[test]
fn a_crafted_symlink_chain_is_bounded() {
    let m = mount();
    let err = match m.resolve(b"/compressed/chain/component-link-00") {
        Ok(_) => panic!("a chain over the total component limit is refused"),
        Err(err) => err,
    };
    assert!(matches!(err, Error::UnsupportedFeature(_)), "{err:?}");
    assert!(err.to_string().contains("component"), "{err}");

    let err = match m.resolve(b"/compressed/chain/bytes-link-00") {
        Ok(_) => panic!("a chain over the total expanded byte limit is refused"),
        Err(err) => err,
    };
    assert!(matches!(err, Error::UnsupportedFeature(_)), "{err:?}");
    assert!(err.to_string().contains("bytes") || err.to_string().contains("length"), "{err}");
}

/// An md RAID1 member is read through its mdadm metadata: the Btrfs
/// volume opens read-only and lists and reads what the kernel wrote
/// through the array, matching the single-device fixture.
#[test]
fn an_md_raid_member_opens_and_reads_the_same_as_the_single_device() {
    let path = common::md_fixture();
    let single = mount();
    let m = Mount::open(&path, None)
        .unwrap_or_else(|e| panic!("Mount::open on the md fixture {}: {e:#}", path.display()));
    assert!(!m.is_writable(), "an md disk is read-only by default");
    assert_eq!(m.label(), "MDTEST");
    assert_eq!(
        names(&m, "/"),
        names(&single, "/"),
        "the md member lists a different root from the single-device fixture"
    );
    for path in [
        "/small.txt",
        "/pattern.bin",
        "/dir/nested/deep/leaf.txt",
        "/dir/one.txt",
        "/compressed/zstd.txt",
        "/subvol/inside.txt",
        "/snap/inside.txt",
    ] {
        assert_eq!(
            m.read_path(path).unwrap_or_else(|e| panic!("md read {path}: {e}")),
            single
                .read_path(path)
                .unwrap_or_else(|e| panic!("single read {path}: {e}")),
            "md read of {path} differs from the single-device fixture"
        );
    }
}

/// An LVM physical volume with a volume group and a Btrfs logical volume
/// is read through its LVM metadata: the volume opens read-only and
/// lists and reads what the kernel wrote through the logical volume.
#[test]
fn an_lvm_logical_volume_opens_and_reads_the_same_as_the_single_device() {
    let path = common::lvm_fixture();
    let single = mount();
    let m = Mount::open(&path, None)
        .unwrap_or_else(|e| panic!("Mount::open on the LVM fixture {}: {e:#}", path.display()));
    assert!(!m.is_writable(), "an LVM disk is read-only by default");
    assert_eq!(m.label(), "LVMTEST");
    assert_eq!(
        names(&m, "/"),
        names(&single, "/"),
        "the LVM volume lists a different root from the single-device fixture"
    );
    for path in [
        "/small.txt",
        "/pattern.bin",
        "/dir/nested/deep/leaf.txt",
        "/dir/one.txt",
        "/compressed/zstd.txt",
        "/subvol/inside.txt",
        "/snap/inside.txt",
    ] {
        assert_eq!(
            m.read_path(path).unwrap_or_else(|e| panic!("LVM read {path}: {e}")),
            single
                .read_path(path)
                .unwrap_or_else(|e| panic!("single read {path}: {e}")),
            "LVM read of {path} differs from the single-device fixture"
        );
    }
}

/// A GPT disk whose two partitions are the members of an md RAID1 array
/// opens both as a whole disk and from one member partition selected with
/// `--part`, read-only, matching the single-device fixture.
#[test]
fn a_partitioned_md_raid_disk_opens_whole_and_from_one_member_partition() {
    let path = common::partitioned_md_fixture();
    let single = mount();
    for (what, m) in [
        (
            "whole disk",
            Mount::open(&path, None).unwrap_or_else(|e| {
                panic!("Mount::open on partitioned md {}: {e:#}", path.display())
            }),
        ),
        (
            "partition 1",
            Mount::open_partition(&path, 1).unwrap_or_else(|e| {
                panic!(
                    "Mount::open_partition(1) on partitioned md {}: {e:#}",
                    path.display()
                )
            }),
        ),
    ] {
        assert_eq!(m.label(), "MDPART", "{what}");
        assert!(!m.is_writable(), "partitioned md {what} is read-only by default");
        assert_eq!(
            names(&m, "/"),
            names(&single, "/"),
            "partitioned md {what} lists a different root"
        );
        for file in ["/small.txt", "/pattern.bin", "/dir/nested/deep/leaf.txt"] {
            assert_eq!(
                m.read_path(file).unwrap_or_else(|e| panic!("md {what} read {file}: {e}")),
                single
                    .read_path(file)
                    .unwrap_or_else(|e| panic!("single read {file}: {e}")),
                "partitioned md {what} read of {file} differs"
            );
        }
    }
    let rw = match Mount::open_rw(&path, None) {
        Ok(_) => panic!("partitioned md must refuse --rw"),
        Err(e) => format!("{e:#}"),
    };
    assert!(rw.contains("md array"), "rw refusal must name the md layer: {rw}");
    assert!(rw.contains("read-only"), "rw refusal must say read-only: {rw}");
}

/// A GPT disk with a plain Btrfs partition beside an LVM PV/VG/LV partition
/// opens the layered volume as a whole disk and either partition by number,
/// read-only, matching the single-device fixture.
#[test]
fn a_partitioned_lvm_disk_opens_whole_plain_partition_and_logical_volume() {
    let path = common::partitioned_lvm_fixture();
    let single = mount();
    for (what, partition, label) in [
        ("whole disk", None, "LVMPART"),
        ("partition 1", Some(1), "PARTTEST"),
        ("partition 2", Some(2), "LVMPART"),
    ] {
        let m = Mount::open(&path, partition).unwrap_or_else(|e| {
            panic!(
                "Mount::open on partitioned LVM {} ({what}): {e:#}",
                path.display()
            )
        });
        assert_eq!(m.label(), label, "partitioned LVM {what}");
        assert!(!m.is_writable(), "partitioned LVM {what} is read-only by default");
        assert_eq!(
            names(&m, "/"),
            names(&single, "/"),
            "partitioned LVM {what} lists a different root"
        );
        for file in ["/small.txt", "/pattern.bin", "/dir/nested/deep/leaf.txt"] {
            assert_eq!(
                m.read_path(file).unwrap_or_else(|e| panic!("LVM {what} read {file}: {e}")),
                single
                    .read_path(file)
                    .unwrap_or_else(|e| panic!("single read {file}: {e}")),
                "partitioned LVM {what} read of {file} differs"
            );
        }
    }
    let rw = match Mount::open_rw(&path, Some(2)) {
        Ok(_) => panic!("partitioned LVM must refuse --rw"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        rw.contains("LVM") || rw.contains("logical volume") || rw.contains(&format!("{}/", "btrfspartvg")),
        "rw refusal must name the LVM layer: {rw}"
    );
    assert!(rw.contains("read-only"), "rw refusal must say read-only: {rw}");
}

/// A disk whose layer cannot be opened names the unsupported layer, both
/// for the whole disk and for the partition selected with `--part`, rather
/// than reporting a misleading Btrfs superblock error.
#[test]
fn a_partitioned_unsupported_layer_names_the_layer_for_whole_disk_and_partition() {
    let path = common::unsupported_layer_fixture();
    for (what, partition) in [("whole disk", None), ("partition 1", Some(1))] {
        let err = Mount::open(&path, partition)
            .err()
            .unwrap_or_else(|| panic!("unsupported layer {what} unexpectedly opened"));
        let text = format!("{err:#}");
        assert!(
            text.contains("unsupported or damaged disk layer"),
            "{what} error must name an unsupported disk layer: {text}"
        );
        assert!(
            text.contains("LVM2 physical volume"),
            "{what} error must name the LVM physical volume layer: {text}"
        );
        assert!(
            !text.contains("not a Btrfs volume"),
            "{what} error must not be a misleading superblock error: {text}"
        );
    }
}

/// `btrfs info`, `ls` and `cat` open both the md RAID member and the
/// LVM logical-volume disk image by their own path.
#[test]
fn the_cli_opens_md_and_lvm_images_for_info_ls_and_cat() {
    for (path, label) in [
        (common::md_fixture(), "MDTEST"),
        (common::lvm_fixture(), "LVMTEST"),
    ] {
        let info = run(&["info", "{PATH}"], &[path.as_path()]);
        assert!(
            info.status.success(),
            "btrfs info failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&info.stderr)
        );
        let out = String::from_utf8_lossy(&info.stdout);
        assert!(
            out.contains(&format!("label            \"{label}\"")),
            "btrfs info on {} did not report label {label}: {out}",
            path.display()
        );

        let ls = run(&["ls", "{PATH}", "/"], &[path.as_path()]);
        assert!(
            ls.status.success(),
            "btrfs ls failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&ls.stderr)
        );
        let out = String::from_utf8_lossy(&ls.stdout);
        for name in ["small.txt", "pattern.bin", "dir", "compressed", "subvol", "snap"] {
            assert!(
                out.contains(name),
                "btrfs ls on {} omitted {name}: {out}",
                path.display()
            );
        }

        let cat = run(&["cat", "{PATH}", "/small.txt"], &[path.as_path()]);
        assert!(
            cat.status.success(),
            "btrfs cat failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&cat.stderr)
        );
        assert_eq!(cat.stdout, b"hello btrfs");
    }
}

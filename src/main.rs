//! btrfs-win-driver CLI entry point.

use anyhow::{anyhow, Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

use winfsp_fs_skeleton::FsBackend;

use btrfs_win_driver::{mount, probe};

struct BtrfsBackend;

impl FsBackend for BtrfsBackend {
    const FS_NAME: &'static str = "btrfs";
    const SERVICE_NAME: &'static str = "BtrfsWatcher";
    const LAUNCHER_SERVICE_CLASS: &'static str = "btrfs-mount";
    const FILE_EXTENSION: &'static str = "img";

    fn detect(bytes: &[u8]) -> bool {
        probe::is_btrfs(bytes)
    }
}

#[derive(Parser)]
#[command(
    name = "btrfs",
    about = "Browse Btrfs volumes, and mount them on Windows through WinFsp"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct ImgArg {
    /// Btrfs filesystem image or device.
    image: PathBuf,
    /// 1-indexed partition within a whole-disk image.
    #[arg(long)]
    part: Option<usize>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the superblock: label, UUID, sizes, checksum, devices.
    Info(ImgArg),
    /// List the directory at PATH (default `/`), crossing into subvolumes.
    Ls {
        #[command(flatten)]
        img: ImgArg,
        #[arg(default_value = "/")]
        path: String,
    },
    /// Print a regular file's contents to stdout.
    Cat {
        #[command(flatten)]
        img: ImgArg,
        path: String,
    },
    /// Write bytes to an existing file from stdin, at OFFSET.
    ///
    /// A `nodatacow` file is overwritten in place where it has blocks;
    /// any other write, or one growing the file, allocates copy-on-write.
    /// A file in a writable non-default subvolume is written through
    /// that subvolume, copying shared snapshot extents on write; a file
    /// in a read-only subvolume or snapshot is refused as read-only.
    Write {
        #[command(flatten)]
        img: ImgArg,
        path: String,
        /// Byte offset in the file to write at.
        #[arg(long, default_value_t = 0)]
        offset: u64,
    },
    /// Create an empty regular file in the default subvolume.
    Create {
        #[command(flatten)]
        img: ImgArg,
        path: String,
    },
    /// Set the length of an existing regular file.
    ///
    /// Only what rust-fs-btrfs can truncate: a file of the default
    /// subvolume. Shrinking releases what lies past the new end, and
    /// growing records a hole; anything else is refused with the reason.
    Truncate {
        #[command(flatten)]
        img: ImgArg,
        path: String,
        /// New length of the file in bytes.
        size: u64,
    },
    /// Move a file or directory name within the default subvolume.
    Rename {
        #[command(flatten)]
        img: ImgArg,
        from: String,
        to: String,
        /// Replace a name already at TO.
        #[arg(long)]
        replace: bool,
    },
    /// Delete a file or an empty directory from the default subvolume.
    Delete {
        #[command(flatten)]
        img: ImgArg,
        path: String,
    },
    /// Foreground auto-mount watcher (development).
    Watch,
    /// SCM service variant -- started by `sc start BtrfsWatcher`.
    #[cfg(windows)]
    Service,
    /// Mount a volume on a drive letter through WinFsp, read-only unless
    /// `--rw`. Blocks until Ctrl-C. Needs Windows and a build with
    /// `--features mount`.
    Mount {
        disk: String,
        #[arg(long)]
        drive: String,
        #[arg(long)]
        part: Option<usize>,
        /// Accept writes rust-fs-btrfs makes: overwrites and writes
        /// that grow a file (copy-on-write for an ordinary file and in
        /// place for `nodatacow` blocks) in the default subvolume or a
        /// writable non-default subvolume, creating files and
        /// directories, truncating, renaming and deleting in the default
        /// subvolume. A file in a read-only subvolume or snapshot is
        /// still refused as read-only.
        #[arg(long)]
        rw: bool,
    },
}

fn open(img: &ImgArg) -> Result<mount::Mount> {
    mount::Mount::open(&img.image, img.part)
        .with_context(|| format!("opening {}", img.image.display()))
}

fn uuid(bytes: &[u8; 16]) -> String {
    let h: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn cmd_info(img: &ImgArg) -> Result<()> {
    let m = open(img)?;
    let sb = m.fs.superblock();
    println!("label            {:?}", sb.label.trim_end_matches('\0'));
    println!("uuid             {}", uuid(&sb.fsid));
    println!("generation       {}", sb.generation);
    println!("sector size      {}", sb.sectorsize);
    println!("node size        {}", sb.nodesize);
    println!("total bytes      {}", sb.total_bytes);
    println!("bytes used       {}", sb.bytes_used);
    println!("devices          {}", sb.num_devices);
    println!("checksum         {:?}", sb.csum_type);
    println!("incompat flags   0x{:016X}", sb.incompat_flags);
    println!("compat_ro flags  0x{:016X}", sb.compat_ro_flags);
    Ok(())
}

fn cmd_ls(img: &ImgArg, path: &str) -> Result<()> {
    let m = open(img)?;
    let children = m
        .children(path.as_bytes())
        .map_err(|e| anyhow!("list {path}: {e}"))?;
    for c in children {
        // Names are bytes: Btrfs neither NUL-terminates them nor requires
        // valid UTF-8.
        let name = String::from_utf8_lossy(&c.name);
        let kind = if c.subvolume {
            "Subvolume".to_string()
        } else {
            match c.inode.file_type() {
                Some(t) => format!("{t:?}"),
                None => "?".to_string(),
            }
        };
        println!("{:<10} {:>10} {}", kind, c.inode.ino, name);
    }
    Ok(())
}

fn cmd_cat(img: &ImgArg, path: &str) -> Result<()> {
    use std::io::Write;
    let m = open(img)?;
    let buf = m.read_path(path).map_err(|e| anyhow!("read {path}: {e}"))?;
    std::io::stdout().write_all(&buf)?;
    Ok(())
}

fn cmd_write(img: &ImgArg, path: &str, offset: u64) -> Result<()> {
    use std::io::Read;
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data)?;
    let mut m = mount::Mount::open_rw(&img.image, img.part)
        .with_context(|| format!("opening {} for writing", img.image.display()))?;
    let target = m
        .resolve(path.as_bytes())
        .map_err(|e| anyhow!("lookup {path}: {e}"))?;
    let n = m
        .write(&target, offset, &data)
        .map_err(|e| anyhow!("write {path} at {offset}: {e}"))?;
    println!("wrote {n} bytes to {path} at {offset}");
    Ok(())
}

fn cmd_create(img: &ImgArg, path: &str) -> Result<()> {
    let mut m = mount::Mount::open_rw(&img.image, img.part)
        .with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.create(path.as_bytes(), 0o644)
        .map_err(|e| anyhow!("create {path}: {e}"))?;
    println!("created {path}");
    Ok(())
}

fn cmd_truncate(img: &ImgArg, path: &str, size: u64) -> Result<()> {
    let mut m = mount::Mount::open_rw(&img.image, img.part)
        .with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.truncate(path.as_bytes(), size)
        .map_err(|e| anyhow!("truncate {path} to {size}: {e}"))?;
    println!("truncated {path} to {size} bytes");
    Ok(())
}

fn cmd_rename(img: &ImgArg, from: &str, to: &str, replace: bool) -> Result<()> {
    let mut m = mount::Mount::open_rw(&img.image, img.part)
        .with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.rename(from.as_bytes(), to.as_bytes(), replace)
        .map_err(|e| anyhow!("rename {from} to {to}: {e}"))?;
    println!("renamed {from} to {to}");
    Ok(())
}

fn cmd_delete(img: &ImgArg, path: &str) -> Result<()> {
    let mut m = mount::Mount::open_rw(&img.image, img.part)
        .with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.delete(path.as_bytes())
        .map_err(|e| anyhow!("delete {path}: {e}"))?;
    println!("deleted {path}");
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Info(a) => cmd_info(&a),
        Cmd::Ls { img, path } => cmd_ls(&img, &path),
        Cmd::Cat { img, path } => cmd_cat(&img, &path),
        Cmd::Write { img, path, offset } => cmd_write(&img, &path, offset),
        Cmd::Create { img, path } => cmd_create(&img, &path),
        Cmd::Truncate { img, path, size } => cmd_truncate(&img, &path, size),
        Cmd::Rename {
            img,
            from,
            to,
            replace,
        } => cmd_rename(&img, &from, &to, replace),
        Cmd::Delete { img, path } => cmd_delete(&img, &path),
        Cmd::Watch => winfsp_fs_skeleton::watch::run::<BtrfsBackend>(),
        #[cfg(windows)]
        Cmd::Service => winfsp_fs_skeleton::service::run::<BtrfsBackend>(),
        Cmd::Mount {
            disk,
            drive,
            part,
            rw,
        } => {
            let path = PathBuf::from(&disk);
            let m = if rw {
                mount::Mount::open_rw(&path, part)
            } else {
                mount::Mount::open(&path, part)
            }
            .with_context(|| format!("opening Btrfs on {disk}"))?;
            m.run(&drive)
        }
    }
}

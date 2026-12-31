//! btrfs-win-driver CLI entry point.

use anyhow::{anyhow, Context, Result};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

use btrfs_win_driver::{mount, BtrfsBackend};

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
    /// Btrfs filesystem image or device (the first member of a pool).
    image: PathBuf,
    /// 1-indexed partition within a whole-disk image.
    #[arg(long)]
    part: Option<usize>,
    /// Additional member of a multi-device Btrfs pool; repeat for every
    /// member. Members are told apart by their own superblocks.
    #[arg(long = "device", value_name = "IMAGE")]
    devices: Vec<PathBuf>,
    /// Allow a pool with missing members to be opened read-only, through
    /// rust-fs-btrfs's degraded read. Refused with --rw.
    #[arg(long)]
    degraded: bool,
}

impl ImgArg {
    /// Every member of the pool, the positional image first.
    fn members(&self) -> Vec<(PathBuf, Option<usize>)> {
        let mut members = vec![(self.image.clone(), self.part)];
        members.extend(self.devices.iter().map(|path| (path.clone(), None)));
        members
    }

    /// Whether this names a pool rather than the single-device path:
    /// additional members, or an explicit degraded read.
    fn is_pool(&self) -> bool {
        !self.devices.is_empty() || self.degraded
    }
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
        /// Accepted for symmetry with `mount --rw`; `write` is always
        /// read-write.
        #[arg(long)]
        rw: bool,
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
    /// Foreground auto-mount watcher (opt-in on-demand).
    Watch,
    /// SCM service variant -- start locally with `sc start BtrfsWatcher`
    /// (installed demand-start, not started by the installer).
    /// A build without the `service` feature returns an error.
    #[cfg(windows)]
    Service,
    /// Mount a volume on a drive letter through WinFsp, read-only unless
    /// `--rw`. Blocks until Ctrl-C. Needs Windows and a build with
    /// `--features mount`.
    Mount {
        #[command(flatten)]
        img: ImgArg,
        #[arg(long)]
        drive: String,
        /// Accept writes rust-fs-btrfs makes: overwrites and writes
        /// that grow a file (copy-on-write for an ordinary file and in
        /// place for `nodatacow` blocks) in the default subvolume or a
        /// writable non-default subvolume, creating files and
        /// directories, truncating, renaming and deleting in the default
        /// subvolume. A file in a read-only subvolume or snapshot is
        /// still refused as read-only.
        #[arg(long)]
        rw: bool,
        /// Open the raw disk while privileged and parse it in a separate
        /// restricted child process (internal, used by the launcher class).
        #[arg(long, hide = true)]
        delegate: bool,
        /// Inherited raw-disk handle from the privileged helper (internal).
        #[arg(long, hide = true)]
        delegated_handle: Option<u64>,
        /// Byte length of the inherited raw-disk handle (internal).
        #[arg(long, hide = true)]
        delegated_size: Option<u64>,
        /// Sector alignment of the inherited raw-disk handle (internal).
        #[arg(long, hide = true)]
        delegated_sector: Option<u64>,
    },
}

fn open(img: &ImgArg) -> Result<mount::Mount> {
    if img.is_pool() {
        mount::Mount::open_members(&img.members(), false, img.degraded)
            .with_context(|| format!("opening {}", img.image.display()))
    } else {
        mount::Mount::open(&img.image, img.part)
            .with_context(|| format!("opening {}", img.image.display()))
    }
}

fn open_rw(img: &ImgArg) -> Result<mount::Mount> {
    if img.is_pool() {
        mount::Mount::open_members(&img.members(), true, img.degraded)
            .with_context(|| format!("opening {}", img.image.display()))
    } else {
        mount::Mount::open_rw(&img.image, img.part)
            .with_context(|| format!("opening {}", img.image.display()))
    }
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
    if m.devices().len() > 1 || sb.num_devices > 1 {
        for d in m.devices() {
            println!(
                "device {:<9} {} ({} bytes, uuid {})",
                d.devid,
                d.path.display(),
                d.total_bytes,
                uuid(&d.uuid)
            );
        }
        if !m.missing_devices().is_empty() {
            let ids: Vec<String> = m
                .missing_devices()
                .iter()
                .map(|id| id.to_string())
                .collect();
            println!("missing devices  {}", ids.join(", "));
        }
    }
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
        // valid UTF-8. A valid UTF-8 name safe on Windows and not starting
        // with `%btrfs-raw-` prints unchanged; every other name prints as
        // the documented reversible `%btrfs-raw-` plus lowercase hex.
        let name = mount::represented_name(&c.name);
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

/// The most bytes `btrfs write` accepts on stdin before refusing the write.
const MAX_STDIN_BYTES: u64 = 64 * 1024 * 1024;

/// Read stdin up to `limit` bytes, refusing anything longer rather than
/// buffering an unbounded stream.
fn read_stdin_bounded<R: std::io::Read>(reader: R, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut data = Vec::new();
    reader.take(limit.saturating_add(1)).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        anyhow::bail!("stdin is larger than the {limit}-byte limit");
    }
    Ok(data)
}

fn cmd_write(img: &ImgArg, path: &str, offset: u64) -> Result<()> {
    let data = read_stdin_bounded(std::io::stdin().lock(), MAX_STDIN_BYTES)?;
    let mut m =
        open_rw(img).with_context(|| format!("opening {} for writing", img.image.display()))?;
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
    let mut m =
        open_rw(img).with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.create(path.as_bytes(), 0o644)
        .map_err(|e| anyhow!("create {path}: {e}"))?;
    println!("created {path}");
    Ok(())
}

fn cmd_truncate(img: &ImgArg, path: &str, size: u64) -> Result<()> {
    let mut m =
        open_rw(img).with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.truncate(path.as_bytes(), size)
        .map_err(|e| anyhow!("truncate {path} to {size}: {e}"))?;
    println!("truncated {path} to {size} bytes");
    Ok(())
}

fn cmd_rename(img: &ImgArg, from: &str, to: &str, replace: bool) -> Result<()> {
    let mut m =
        open_rw(img).with_context(|| format!("opening {} for writing", img.image.display()))?;
    m.rename(from.as_bytes(), to.as_bytes(), replace)
        .map_err(|e| anyhow!("rename {from} to {to}: {e}"))?;
    println!("renamed {from} to {to}");
    Ok(())
}

fn cmd_delete(img: &ImgArg, path: &str) -> Result<()> {
    let mut m =
        open_rw(img).with_context(|| format!("opening {} for writing", img.image.display()))?;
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
        Cmd::Write {
            img,
            path,
            offset,
            rw: _,
        } => cmd_write(&img, &path, offset),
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
            img,
            drive,
            rw,
            delegate,
            delegated_handle,
            delegated_size,
            delegated_sector,
        } => {
            if let Some(handle) = delegated_handle {
                let size = delegated_size.ok_or_else(|| {
                    anyhow!("--delegated-handle requires --delegated-size")
                })?;
                let sector = delegated_sector.unwrap_or(1);
                return btrfs_win_driver::lowpriv::run_parser(
                    handle,
                    size,
                    sector,
                    &img.image,
                    img.part,
                    &drive,
                );
            }
            if delegate {
                if img.is_pool() {
                    anyhow::bail!("btrfs mount --delegate supports one member; use the manual mount path for pools");
                }
                return btrfs_win_driver::lowpriv::run_delegated_mount(
                    &img.image, &drive, img.part,
                );
            }
            let m = if rw { open_rw(&img) } else { open(&img) }
                .with_context(|| format!("opening Btrfs on {}", img.image.display()))?;
            m.run(&drive)
        }
    }
}

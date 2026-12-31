//! Btrfs mount handle and (with the `mount` feature) the WinFsp adapter.
//!
//! [`Mount`] opens a Btrfs volume -- an image file or, on Windows, a raw
//! device such as `\\.\PhysicalDriveN` -- optionally inside one partition
//! of a whole-disk image. Everything a WinFsp callback needs to answer is
//! a method here, written portably, so the tests in `tests/` exercise it
//! against real filesystems on Linux; the adapter at the bottom of the
//! file only translates those answers into WinFsp's types.
//!
//! **Read-only by default.** [`Mount::open`] uses `Filesystem::mount`,
//! which cannot write, and on such a mount WinFsp's `read_only_volume`
//! flag is set, so the cache manager refuses writes before any callback
//! sees them.
//!
//! **Writes with `--rw`: overwrites, creating, writing, growing,
//! truncating, renaming and deleting.** [`Mount::open_rw`] opens the
//! volume with `Filesystem::mount_rw`. [`Mount::write_in_place`]
//! overwrites a `nodatacow` file of the default subvolume inside its
//! current size where rust-fs-btrfs accepts one, and [`Mount::write`]
//! writes any regular file of the default subvolume or of a writable
//! non-default subvolume, copy-on-write for an ordinary file and
//! allocating for a `nodatacow` write that meets a hole or the end,
//! growing the file to where the write stops. A file a snapshot shares
//! is copied on write, so the snapshot keeps the bytes it was taken
//! with. [`Mount::create`] and [`Mount::mkdir`] add an empty regular
//! file or directory to the default subvolume as one committed
//! transaction, [`Mount::truncate`] shrinks or extends a file of the
//! default subvolume, [`Mount::rename`] moves a file or directory name
//! within the default subvolume, replacing an existing name only when
//! asked to, and [`Mount::delete`] removes a file or an empty directory
//! from it, releasing the file's data extents in the same transaction.
//! A write moves the file's modification and change times to the write,
//! and [`Mount::set_times`] sets an offered file's access and
//! modification times (`set_basic_info` on Windows), moving its change
//! time to now. A file in a read-only subvolume or snapshot is still refused as
//! read-only, and creating, truncating, renaming and deleting in
//! another subvolume are refused as read-only. Each refusal is the
//! reader's, passed on, so the driver never claims a write the format
//! layer did not make.
//!
//! **A refusal comes when the file is opened, not after the write.**
//! Windows writes through its cache, so a refusal from the write callback
//! would arrive later, from the lazy writer, as a "delayed write failed"
//! after the application was told it had succeeded. So on a writable
//! mount every file that cannot be written carries the read-only
//! attribute ([`Mount::offers_write`]) and opening one for writing is
//! refused there and then ([`Mount::can_write`]); directories of the
//! default subvolume are offered so new entries can be created in them.
//!
//! **Subvolumes are crossed.** A Btrfs directory entry can name another
//! subvolume's tree rather than an inode. Paths resolve through
//! `Filesystem::resolve_path_bytes`, which follows the kernel's rule for
//! crossing into one, so a subvolume or snapshot appears as the directory
//! it is under Linux and its contents are readable through it. Files in
//! a writable non-default subvolume are written through that
//! subvolume's own handle, so a snapshot's bytes are kept; a read-only
//! subvolume's files are refused as read-only.

use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs_btrfs::inode::Inode;
use fs_btrfs::subvol::{PathTarget, EMPTY_SUBVOL_DIR_OBJECTID};
use fs_btrfs::superblock::{read_superblock, Superblock};
use fs_btrfs::Filesystem;
use fs_core::{BlockDevice, BlockRead};
use winfsp_fs_skeleton::device::{BlockSource, FileSource};
use winfsp_fs_skeleton::partition;

/// A device over a `BlockSource` (sector-aligned raw-disk reads on
/// Windows, plain `pread` elsewhere), offset by `base` so the reader can
/// be handed one partition of a disk without knowing about the rest, and
/// reporting `len` as the device's size so an access past the partition's
/// end is refused rather than served from the next partition.
struct PartitionDevice {
    src: Arc<dyn BlockSource>,
    base: u64,
    len: u64,
    writable: bool,
}

impl PartitionDevice {
    /// The absolute offset in the underlying source, refusing an overflow.
    fn absolute(&self, offset: u64) -> fs_core::Result<u64> {
        self.base.checked_add(offset).ok_or_else(|| {
            fs_core::Error::Custom(format!(
                "partition offset overflows u64: {} + {offset}",
                self.base
            ))
        })
    }

    /// `offset..offset+want` inside the partition, or the short read that
    /// says how far it got.
    fn bound(&self, offset: u64, want: usize) -> fs_core::Result<()> {
        let end = offset
            .checked_add(want as u64)
            .ok_or(fs_core::Error::ShortRead {
                offset,
                want,
                got: 0,
            })?;
        if end > self.len {
            return Err(fs_core::Error::ShortRead {
                offset,
                want,
                got: self.len.saturating_sub(offset) as usize,
            });
        }
        Ok(())
    }
}

impl BlockRead for PartitionDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.bound(offset, buf.len())?;
        let absolute = self.absolute(offset)?;
        self.src
            .read_at(absolute, buf)
            .map_err(fs_core::Error::Io)
    }

    fn size_bytes(&self) -> u64 {
        self.len
    }
}

impl BlockDevice for PartitionDevice {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        if !self.writable {
            return Err(fs_core::Error::ReadOnly);
        }
        // A write past the partition's end would land in the next one.
        self.bound(offset, buf.len())?;
        let absolute = self.absolute(offset)?;
        self.src
            .write_at(absolute, buf)
            .map_err(fs_core::Error::Io)
    }

    fn flush(&self) -> fs_core::Result<()> {
        self.src.flush().map_err(fs_core::Error::Io)
    }

    fn is_writable(&self) -> bool {
        self.writable
    }
}

/// A read-only `BlockSource` slice of another source, used to hand one
/// partition selected with `--part` to the skeleton's partition walk so an
/// md or LVM layer inside that partition is resolved by itself.
struct SliceSource {
    src: Arc<dyn BlockSource>,
    base: u64,
    len: u64,
}

impl BlockSource for SliceSource {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        offset
            .checked_add(buf.len() as u64)
            .filter(|end| *end <= self.len)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!(
                        "read of {} bytes at {offset} past partition end {}",
                        buf.len(),
                        self.len
                    ),
                )
            })?;
        let absolute = self.base.checked_add(offset).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("partition offset overflows u64: {} + {offset}", self.base),
            )
        })?;
        self.src.read_at(absolute, buf)
    }

    fn size(&self) -> u64 {
        self.len
    }
}

/// One entry of a directory listing: its name as stored, the inode it
/// resolves to (in whichever tree it lives), and whether reaching it
/// crossed into another subvolume.
pub struct Child {
    /// The name exactly as stored. Btrfs names are bytes with no
    /// encoding rule; the CLI and the WinFsp adapter show a name that is
    /// not valid UTF-8 through [`represented_name`], because Windows
    /// cannot be handed those bytes directly.
    pub name: Vec<u8>,
    pub inode: Inode,
    pub subvolume: bool,
}

/// The prefix that marks a directory entry name in its escaped form.
pub const RAW_NAME_PREFIX: &str = "%btrfs-raw-";

/// Whether a valid UTF-8 name cannot be used unchanged as a Windows path
/// component: a control character or one of Windows's invalid name
/// characters, a trailing dot or space Windows would trim, or a reserved
/// device name such as `CON` or `LPT1`.
fn windows_unsafe_component(s: &str) -> bool {
    if s.starts_with(RAW_NAME_PREFIX) {
        return true;
    }
    if s.chars().any(|c| {
        c.is_control()
            || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
    }) {
        return true;
    }
    if s.ends_with(' ') || s.ends_with('.') {
        return true;
    }
    let base = s.split('.').next().unwrap_or(s).to_ascii_uppercase();
    matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && matches!(base.as_bytes()[3], b'1'..=b'9'))
}

/// The documented Windows and CLI representation of a directory entry
/// name. Valid UTF-8 that is safe as a Windows path component and does not
/// start with [`RAW_NAME_PREFIX`] is unchanged; every other name is
/// [`RAW_NAME_PREFIX`] followed by every stored byte in lowercase
/// hexadecimal. The encoding is reversible and collision-free, including
/// for valid UTF-8 names that start with the prefix, contain a backslash
/// or another Windows-invalid character, end in a dot or space, or are a
/// Windows device name: those are escaped too, so their represented form
/// always starts with the prefix followed by hex.
pub fn represented_name(name: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(name) {
        if !windows_unsafe_component(s) {
            return s.to_string();
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(RAW_NAME_PREFIX.len() + name.len() * 2);
    out.push_str(RAW_NAME_PREFIX);
    for byte in name {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Decode one path component from its [`represented_name`] form back to
/// the bytes Btrfs stores. `None` means the component starts with
/// [`RAW_NAME_PREFIX`] but its suffix is not an even number of hex
/// digits, so it cannot be a represented name.
pub fn name_from_represented(component: &str) -> Option<Vec<u8>> {
    let Some(hex) = component.strip_prefix(RAW_NAME_PREFIX) else {
        return Some(component.as_bytes().to_vec());
    };
    let bytes = hex.as_bytes();
    if bytes.len() % 2 != 0 {
        return None;
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = nibble(pair[0])?;
        let lo = nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// A represented name for a Windows directory entry, or the reason it
/// cannot be one: WinFsp's directory entry name field holds at most 255
/// UTF-16 code units, and a longer representation would be refused
/// rather than silently dropped.
pub fn windows_listing_name(name: &[u8]) -> std::result::Result<String, String> {
    let shown = represented_name(name);
    let units = shown.encode_utf16().count();
    if units > 255 {
        return Err(format!(
            "represented name {shown:?} needs {units} UTF-16 code units, over Windows's limit of 255"
        ));
    }
    Ok(shown)
}

/// The represented names a Windows directory listing can carry, skipping
/// any single entry whose representation exceeds Windows's 255-unit
/// component limit so one long non-UTF-8 name cannot fail its siblings.
pub fn windows_listing_names<'a>(
    names: impl IntoIterator<Item = &'a [u8]>,
) -> Vec<String> {
    names
        .into_iter()
        .filter_map(|name| windows_listing_name(name).ok())
        .collect()
}

/// One member of a multi-device Btrfs pool, as its own superblock
/// records it: the device id chunks refer to, the image path given on
/// the command line, its size, and its device UUID.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub devid: u64,
    pub path: PathBuf,
    pub total_bytes: u64,
    pub uuid: [u8; 16],
}

/// An opened Btrfs volume.
pub struct Mount {
    /// The volume, opened on its default subvolume's tree.
    pub fs: Filesystem,
    /// The devices under it, kept to flush after a write: one for a
    /// single-device volume, every member for a pool.
    devices: Vec<Arc<PartitionDevice>>,
    /// Each given member as its superblock records it.
    members: Vec<DeviceInfo>,
    /// Device ids the pool references that were not given, empty unless
    /// the pool was opened with an explicit degraded read.
    missing: Vec<u64>,
    /// Whether the pool was opened with an explicit degraded read.
    degraded: bool,
    /// Original first image path, kept for diagnostic messages.
    #[allow(dead_code)]
    image: PathBuf,
}

impl Mount {
    /// Open a Btrfs volume read-only. `partition` selects a 1-indexed
    /// partition in a whole-disk image; `None` or `Some(0)` means "treat
    /// `image` as the volume directly".
    ///
    /// `Some(0)` is accepted as "no partition" because the auto-mount
    /// launcher passes `--part 0` unconditionally, through a fixed
    /// command line, for a disk with no partition table.
    ///
    /// A member of a multi-device pool is refused here naming the device
    /// it is missing: open the whole pool with [`Mount::open_pool`] and
    /// `--device`, or with [`Mount::open_pool_degraded`] for an explicit
    /// read-only degraded mount.
    pub fn open(image: &Path, partition: Option<usize>) -> Result<Self> {
        Self::open_with(image, partition, false)
    }

    /// Open a Btrfs volume for in-place writes (see the module docs for
    /// exactly which). Refused, with the reader's reason, for a volume
    /// rust-fs-btrfs will not write: a non-empty log tree, an unknown
    /// compat_ro feature, a seed device.
    pub fn open_rw(image: &Path, partition: Option<usize>) -> Result<Self> {
        Self::open_with(image, partition, true)
    }

    /// Open the image as a single, unpartitioned Btrfs volume, read-only.
    pub fn open_direct(image: &Path) -> Result<Self> {
        Self::open_with(image, None, false)
    }

    /// Open the Nth partition (1-indexed) inside `image`, read-only.
    pub fn open_partition(image: &Path, n: usize) -> Result<Self> {
        Self::open_with(image, Some(n), false)
    }

    /// Open a multi-device Btrfs pool read-only, given every member.
    /// The devices are told apart by their own superblocks' device ids,
    /// so order does not matter. An incomplete set is refused naming the
    /// missing device.
    pub fn open_pool(images: &[PathBuf]) -> Result<Self> {
        Self::open_pool_members(images, false, false)
    }

    /// Open a multi-device pool with members missing, read-only, only
    /// when the degraded read is explicitly requested. The reader refuses
    /// the mount when any chunk cannot be read without the missing
    /// members.
    pub fn open_pool_degraded(images: &[PathBuf]) -> Result<Self> {
        Self::open_pool_members(images, false, true)
    }

    /// Open a multi-device pool for writing, given every member.
    pub fn open_pool_rw(images: &[PathBuf]) -> Result<Self> {
        Self::open_pool_members(images, true, false)
    }

    fn open_pool_members(images: &[PathBuf], writable: bool, degraded: bool) -> Result<Self> {
        let members: Vec<(PathBuf, Option<usize>)> =
            images.iter().map(|p| (p.clone(), None)).collect();
        Self::open_members(&members, writable, degraded)
    }

    /// Open one or more members of a Btrfs volume. One member with no
    /// explicit degraded read keeps the single-device path exactly,
    /// `partition` selecting a partition inside a whole-disk image;
    /// several members, or any explicit degraded read, open through the
    /// pool's reader. `writable` brings the write capability, and is
    /// refused with `degraded`: rust-fs-btrfs cannot write a pool with
    /// missing members, so a degraded pool is read-only.
    pub fn open_members(
        members: &[(PathBuf, Option<usize>)],
        writable: bool,
        degraded: bool,
    ) -> Result<Self> {
        if members.is_empty() {
            bail!("a Btrfs pool needs at least one device");
        }
        if members.len() == 1 && !degraded {
            return Self::open_with(&members[0].0, members[0].1, writable);
        }
        if writable && degraded {
            bail!(
                "a degraded Btrfs pool can only be mounted read-only; \
                 rust-fs-btrfs cannot write a pool with missing members"
            );
        }
        let describe = members
            .iter()
            .map(|(p, _)| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        // Read every member's superblock read-only first, so a missing
        // member is refused naming it before any member is opened for
        // writing: a read-only fixture must still report the missing
        // device, not a permission error on a file it never needed to
        // open writable.
        let mut probe_devices = Vec::with_capacity(members.len());
        let mut sbs: Vec<(PathBuf, Superblock)> = Vec::with_capacity(members.len());
        for (path, partition) in members {
            let (device, what) = Self::open_device(path, *partition, false)
                .with_context(|| format!("opening {}", path.display()))?;
            let sb = read_sb(&device)
                .map_err(|e| anyhow!("open Btrfs pool at {}{what}: {e}", path.display()))?;
            sbs.push((path.clone(), sb));
            probe_devices.push(device);
        }
        let mut missing = Vec::new();
        // The reader distinguishes different filesystems and seed/sprout
        // sets itself; only a set of members of one filesystem is
        // checked here for a missing device, so the refusal names it.
        let same_fs = sbs.iter().all(|(_, sb)| sb.fsid == sbs[0].1.fsid);
        if same_fs {
            let num_devices = sbs.iter().map(|(_, sb)| sb.num_devices).max().unwrap_or(1);
            let given: BTreeSet<u64> = sbs.iter().map(|(_, sb)| sb.dev_item.devid).collect();
            let (_, ids) = missing_from_sbs(&sbs, num_devices, &given);
            if num_devices > 1 && (given.len() as u64) < num_devices && !degraded {
                bail!(
                    "open Btrfs pool at {describe}: {}",
                    missing_pool_error(num_devices, &given, &ids)
                );
            }
            missing = ids;
        }
        let devices = if writable {
            // The read-only probe sources hold shared OS locks; release them
            // before opening the same members for writing, which needs an
            // exclusive lock (winfsp-fs-skeleton 0.3.0).
            drop(probe_devices);
            let mut devices = Vec::with_capacity(members.len());
            for (path, partition) in members {
                let (device, _) = Self::open_device(path, *partition, true)
                    .with_context(|| format!("opening {}", path.display()))?;
                devices.push(device);
            }
            devices
        } else {
            probe_devices
        };
        let read_devices: Vec<Arc<dyn BlockRead>> = devices
            .iter()
            .map(|d| d.clone() as Arc<dyn BlockRead>)
            .collect();
        let write_devices: Vec<Arc<dyn BlockDevice>> = devices
            .iter()
            .map(|d| d.clone() as Arc<dyn BlockDevice>)
            .collect();
        let mounted = if writable {
            Filesystem::mount_pool_rw(write_devices)
        } else if degraded {
            Filesystem::mount_pool_degraded(read_devices)
        } else {
            Filesystem::mount_pool(read_devices)
        };
        let fs = mounted.map_err(|e| anyhow!("open Btrfs pool at {describe}: {e}"))?;
        let infos = sbs
            .iter()
            .map(|(path, sb)| DeviceInfo {
                devid: sb.dev_item.devid,
                path: path.clone(),
                total_bytes: sb.dev_item.total_bytes,
                uuid: sb.dev_item.uuid,
            })
            .collect();
        Ok(Self {
            fs,
            devices,
            members: infos,
            missing,
            degraded,
            image: members[0].0.clone(),
        })
    }

    fn device_from_source(
        src: Arc<dyn BlockSource>,
        image: &Path,
        partition: Option<usize>,
        writable: bool,
    ) -> Result<(Arc<PartitionDevice>, String)> {
        let (base, len, what) = match partition {
            None | Some(0) => (0, src.size(), String::new()),
            Some(n) => {
                let (base, len, kind) = partition_extent(src.as_ref(), image, n)?;
                (base, len, format!(" partition {n} ({kind})"))
            }
        };
        Ok((
            Arc::new(PartitionDevice {
                src,
                base,
                len,
                writable,
            }),
            what,
        ))
    }

    fn open_device(
        image: &Path,
        partition: Option<usize>,
        writable: bool,
    ) -> Result<(Arc<PartitionDevice>, String)> {
        let src: Arc<dyn BlockSource> = Arc::new(if writable {
            FileSource::open_rw(image)?
        } else {
            FileSource::open(image)?
        });
        Self::device_from_source(src, image, partition, writable)
    }

    fn open_with(image: &Path, partition: Option<usize>, writable: bool) -> Result<Self> {
        // A single image that belongs to a multi-device pool is refused
        // here, naming the device ids it is missing, rather than asking
        // the reader to read one disk of a pool as though it were the
        // whole pool. Read the superblock read-only first, so the
        // refusal comes before a writable open even when the fixture is
        // read-only.
        let mut info = None;
        let mut probe_ok = false;
        let mut layered = None;
        let mut degraded = false;
        if let Ok((probe, _)) = Self::open_device(image, partition, false) {
            if let Ok(sb) = read_sb(&probe) {
                probe_ok = true;
                info = Some(Self::pool_member_info(image, &sb)?);
            }
        }
        if !probe_ok {
            if let Some((device, what, is_degraded)) = Self::open_layered(image, partition, writable)? {
                let sb = read_sb(&device).map_err(|e| {
                    anyhow!("open Btrfs at {}{what}: {e}", image.display())
                })?;
                info = Some(Self::pool_member_info(image, &sb)?);
                degraded = is_degraded;
                layered = Some((device, what));
            }
        }
        let (device, what) = match layered {
            Some(found) => found,
            None => Self::open_device(image, partition, writable)?,
        };
        // rust-fs-btrfs 0.12.0 deprecates the read-only opener for one
        // release: `BtrfsVolume::open` validates through the same mount
        // but only lends it, while the write path here needs to own the
        // `Filesystem` for its committed transactions. Open read-only
        // through the deprecated opener until the volume lends an owned one.
        #[allow(deprecated)]
        let mounted = if writable {
            Filesystem::mount_rw(device.clone() as Arc<dyn BlockDevice>)
        } else {
            Filesystem::mount(device.clone() as Arc<dyn BlockRead>)
        };
        let fs = mounted.map_err(|e| {
            let hint = if partition.is_none() {
                partition_hint(image)
            } else {
                String::new()
            };
            anyhow!("open Btrfs at {}{what}: {e}{hint}", image.display())
        })?;
        let info = info.unwrap_or_else(|| {
            let sb = fs.superblock();
            DeviceInfo {
                devid: sb.dev_item.devid,
                path: image.to_path_buf(),
                total_bytes: sb.dev_item.total_bytes,
                uuid: sb.dev_item.uuid,
            }
        });
        Ok(Self {
            fs,
            devices: vec![device],
            members: vec![info],
            missing: Vec::new(),
            degraded,
            image: image.to_path_buf(),
        })
    }

    /// Open a read-only Btrfs volume over an already-open block source,
    /// such as a raw-disk handle inherited from the privileged watcher
    /// helper (#68). `image` is used only for diagnostics and partition
    /// hint text; no filesystem bytes are read from it.
    pub fn open_source(
        src: Arc<dyn BlockSource>,
        image: &Path,
        partition: Option<usize>,
    ) -> Result<Self> {
        let (probe, what) = Self::device_from_source(src.clone(), image, partition, false)?;
        let mut info = None;
        let mut layered = None;
        let mut degraded = false;
        if let Ok(sb) = read_sb(&probe) {
            info = Some(Self::pool_member_info(image, &sb)?);
        } else if let Some((device, what, is_degraded)) =
            Self::open_layered_source(src, image, partition, false)?
        {
            let sb = read_sb(&device)
                .map_err(|e| anyhow!("open Btrfs at {}{what}: {e}", image.display()))?;
            info = Some(Self::pool_member_info(image, &sb)?);
            degraded = is_degraded;
            layered = Some((device, what));
        }
        let (device, what) = match layered {
            Some(found) => found,
            None => (probe, what),
        };
        #[allow(deprecated)]
        let mounted = Filesystem::mount(device.clone() as Arc<dyn BlockRead>);
        let fs = mounted.map_err(|e| {
            let hint = if partition.is_none() {
                partition_hint(image)
            } else {
                String::new()
            };
            anyhow!("open Btrfs at {}{what}: {e}{hint}", image.display())
        })?;
        let info = info.unwrap_or_else(|| {
            let sb = fs.superblock();
            DeviceInfo {
                devid: sb.dev_item.devid,
                path: image.to_path_buf(),
                total_bytes: sb.dev_item.total_bytes,
                uuid: sb.dev_item.uuid,
            }
        });
        Ok(Self {
            fs,
            devices: vec![device],
            members: vec![info],
            missing: Vec::new(),
            degraded,
            image: image.to_path_buf(),
        })
    }

    /// Refuse a single image that belongs to a multi-device Btrfs pool,
    /// naming the missing devices, and otherwise return its device info.
    fn pool_member_info(image: &Path, sb: &Superblock) -> Result<DeviceInfo> {
        if sb.num_devices > 1 {
            let given: BTreeSet<u64> = [sb.dev_item.devid].into_iter().collect();
            let sbs = [(image.to_path_buf(), sb.clone())];
            let (_, ids) = missing_from_sbs(&sbs, sb.num_devices, &given);
            return Err(anyhow!(
                "open Btrfs at {}: {}",
                image.display(),
                missing_pool_error(sb.num_devices, &given, &ids)
            ));
        }
        Ok(DeviceInfo {
            devid: sb.dev_item.devid,
            path: image.to_path_buf(),
            total_bytes: sb.dev_item.total_bytes,
            uuid: sb.dev_item.uuid,
        })
    }

    /// Find a Btrfs volume behind Linux md RAID or LVM2 metadata through the
    /// skeleton's partition walk. `None` when the walk finds no md/LVM volume,
    /// so the caller keeps the direct open path and its diagnostics. When
    /// `partition` names one partition, the walk starts from that partition's
    /// extent so an md array or LVM volume inside it is resolved the same way.
    fn open_layered(
        image: &Path,
        partition: Option<usize>,
        writable: bool,
    ) -> Result<Option<(Arc<PartitionDevice>, String, bool)>> {
        let (device, at, part_what) = match partition {
            None | Some(0) => {
                let device = partition::Device::open(image)
                    .with_context(|| format!("opening {}", image.display()))?;
                (
                    device,
                    image.display().to_string(),
                    String::new(),
                )
            }
            Some(n) => {
                let src: Arc<dyn BlockSource> = Arc::new(
                    FileSource::open(image)
                        .with_context(|| format!("opening {}", image.display()))?,
                );
                let (base, len, kind) = partition_extent(src.as_ref(), image, n)?;
                let at = format!("{} partition {n} ({kind})", image.display());
                let source = Arc::new(SliceSource { src, base, len });
                (
                    partition::Device::from_source(at.clone(), source),
                    at,
                    format!(" partition {n} ({kind})"),
                )
            }
        };
        Self::walk_layered(device, image, at, part_what, writable)
    }

    fn open_layered_source(
        src: Arc<dyn BlockSource>,
        image: &Path,
        partition: Option<usize>,
        writable: bool,
    ) -> Result<Option<(Arc<PartitionDevice>, String, bool)>> {
        let (device, at, part_what) = match partition {
            None | Some(0) => {
                let at = image.display().to_string();
                let device = partition::Device::from_source(at.clone(), src);
                (device, at, String::new())
            }
            Some(n) => {
                let (base, len, kind) = partition_extent(src.as_ref(), image, n)?;
                let at = format!("{} partition {n} ({kind})", image.display());
                let source = Arc::new(SliceSource { src, base, len });
                (
                    partition::Device::from_source(at.clone(), source),
                    at,
                    format!(" partition {n} ({kind})"),
                )
            }
        };
        Self::walk_layered(device, image, at, part_what, writable)
    }

    fn walk_layered(
        device: partition::Device,
        image: &Path,
        at: String,
        part_what: String,
        writable: bool,
    ) -> Result<Option<(Arc<PartitionDevice>, String, bool)>> {
        let walked = partition::walk(vec![device]);
        let display = image.display().to_string();
        let mut layered: Vec<_> = walked
            .volumes
            .into_iter()
            .filter(|v| v.name().starts_with("md array ") || v.name() != display)
            .filter(|v| !v.name().contains(" partition "))
            .collect();
        if layered.is_empty() {
            if !walked.refused.is_empty() {
                let reasons = walked
                    .refused
                    .iter()
                    .map(|r| r.to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                bail!("open Btrfs at {at}: unsupported or damaged disk layer: {reasons}");
            }
            return Ok(None);
        }
        let mut found = Vec::new();
        let mut names = Vec::new();
        for volume in layered.drain(..) {
            let source = volume.source().clone();
            let device = Arc::new(PartitionDevice {
                len: source.size(),
                src: source,
                base: 0,
                writable: false,
            });
            names.push(volume.name().to_string());
            if read_sb(&device).is_ok() {
                found.push((device, volume.name().to_string(), volume.is_degraded()));
            }
        }
        if found.is_empty() {
            bail!(
                "open Btrfs at {at}: no Btrfs volume found in {}",
                names.join(", ")
            );
        }
        if found.len() > 1 {
            let names: Vec<&str> = found.iter().map(|(_, name, _)| name.as_str()).collect();
            bail!(
                "open Btrfs at {at}: several Btrfs volumes found ({}); name one explicitly",
                names.join(", ")
            );
        }
        let (device, name, is_degraded) = found.pop().expect("one Btrfs volume");
        if writable {
            bail!(
                "open Btrfs at {at}: {name} is read-only; writing through an md array or LVM \
                 logical volume is not supported"
            );
        }
        Ok(Some((device, format!("{part_what} ({name})"), is_degraded)))
    }

    /// Each given member of this volume, as its superblock records it.
    pub fn devices(&self) -> &[DeviceInfo] {
        &self.members
    }

    /// Device ids this pool references that were not given, empty unless
    /// the mount was an explicit degraded read.
    pub fn missing_devices(&self) -> &[u64] {
        &self.missing
    }

    /// Whether the pool was opened with an explicit degraded read.
    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// Flush every given device after a write.
    fn flush_devices(&self) -> fs_btrfs::Result<()> {
        for device in &self.devices {
            device
                .flush()
                .map_err(|e| fs_btrfs::Error::Io(e.to_string()))?;
        }
        Ok(())
    }

    /// Reopen the writable volume after a commit: the single-device
    /// opener for one device, the pool's for several.
    fn reopen_rw(devices: &[Arc<PartitionDevice>]) -> fs_btrfs::Result<Filesystem> {
        if devices.len() == 1 {
            Filesystem::mount_rw(devices[0].clone() as Arc<dyn BlockDevice>)
        } else {
            Filesystem::mount_pool_rw(
                devices
                    .iter()
                    .map(|d| d.clone() as Arc<dyn BlockDevice>)
                    .collect(),
            )
        }
    }

    /// Whether this mount accepts writes at all.
    pub fn is_writable(&self) -> bool {
        self.fs.is_writable()
    }

    /// Overwrite `data` at `offset` in the file `target`, and flush it to
    /// the device. Everything rust-fs-btrfs's in-place write refuses is
    /// refused with its error; a file inside another subvolume is refused
    /// as read-only, because that tree's handle cannot write. The whole
    /// range is written or none of it.
    pub fn write_in_place(
        &mut self,
        target: &PathTarget,
        offset: u64,
        data: &[u8],
    ) -> fs_btrfs::Result<usize> {
        if target.tree.is_some() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let n = self.fs.write_at(target.inode.ino, offset, data)?;
        if n > 0 {
            self.fs
                .set_times(target.inode.ino, None, Some(unix_now()))?;
        }
        self.flush_devices()?;
        Ok(n)
    }

    /// Write `data` at `offset` in the regular file `target`, and flush
    /// it to the device. A `nodatacow` file whose range has blocks is
    /// overwritten in place; any other write, including one that grows
    /// the file past its end or fills a hole, allocates copy-on-write in
    /// one committed transaction. A file in a writable non-default
    /// subvolume is written through that subvolume's own handle, so a
    /// shared extent is copied and the snapshot keeps its bytes; a file in
    /// a read-only subvolume, or a snapshot taken read-only, is refused
    /// as read-only. Everything rust-fs-btrfs's write refuses is refused
    /// with its error.
    pub fn write(
        &mut self,
        target: &PathTarget,
        offset: u64,
        data: &[u8],
    ) -> fs_btrfs::Result<usize> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let id = self.subvolume_id(target)?;
        let update_times = id.is_none();
        let n = self.in_tree(id, |fs| {
            let n = fs.write(target.inode.ino, offset, data)?;
            if n > 0 && update_times {
                fs.set_times(target.inode.ino, None, Some(unix_now()))?;
            }
            Ok(n)
        })?;
        self.flush_devices()?;
        Ok(n)
    }

    /// Set the access and modification times of `target`; `None` leaves
    /// that one as it is. The reader moves the inode's change time to
    /// now. A read-only mount, a file not offered for writing, or a file
    /// in a read-only subvolume is refused as read-only; a writable
    /// non-default subvolume is refused by the reader, whose inode update
    /// is only for the top-level subvolume. Everything is flushed to the
    /// device before returning.
    pub fn set_times(
        &mut self,
        target: &PathTarget,
        atime: Option<(i64, u32)>,
        mtime: Option<(i64, u32)>,
    ) -> fs_btrfs::Result<()> {
        if !self.can_write(target)? {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let id = self.subvolume_id(target)?;
        if id.is_some() {
            return Err(fs_btrfs::Error::UnsupportedFeature(
                "timestamps of a file in a non-default subvolume are not written".into(),
            ));
        }
        self.in_tree(id, |fs| fs.set_times(target.inode.ino, atime, mtime))?;
        self.flush_devices()?;
        Ok(())
    }

    /// The non-default subvolume `target` belongs to, or `None` when it
    /// is in the default subvolume this mount reads.
    fn subvolume_id(&self, target: &PathTarget) -> fs_btrfs::Result<Option<u64>> {
        if target.tree.is_none() {
            return Ok(None);
        }
        // The rerooted handle's own top is the subvolume it was resolved
        // from, and `subvolume_at` names the subvolume whose root that is.
        Ok(Some(target.fs(&self.fs).subvolume_at(b"/")?))
    }

    /// Whether the subvolume `target` belongs to is writable: the mount
    /// is writable, and the subvolume is neither read-only nor a snapshot
    /// taken read-only. A directory the snapshot shows where a nested
    /// subvolume was has no ROOT_ITEM of its own and is not writable.
    pub fn tree_writable(&self, target: &PathTarget) -> fs_btrfs::Result<bool> {
        if !self.is_writable() {
            return Ok(false);
        }
        let id = match self.subvolume_id(target) {
            Ok(Some(id)) => id,
            Ok(None) => return Ok(true),
            Err(fs_btrfs::Error::NotFound) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(self
            .fs
            .subvolumes()?
            .iter()
            .any(|s| s.id == id && !s.read_only))
    }

    /// Run `f` on the writable handle for the tree `id` names: the
    /// default subvolume uses this mount's own handle, and any other
    /// subvolume opens a handle on it and reloads the default handle
    /// afterwards, because the commit moved the volume's generation.
    fn in_tree<R>(
        &mut self,
        id: Option<u64>,
        f: impl FnOnce(&mut Filesystem) -> fs_btrfs::Result<R>,
    ) -> fs_btrfs::Result<R> {
        match id {
            None => f(&mut self.fs),
            Some(id) => {
                let mut sub = self.fs.open_subvolume(id)?;
                let out = f(&mut sub);
                // Reload even after a refused write: a refused handle
                // changes nothing, and a handle left on a stale root
                // would refuse the next read or write.
                self.fs = Self::reopen_rw(&self.devices)?;
                out
            }
        }
    }

    /// Set the length of the regular file at `path` to `size`, flushing
    /// it to the device. Everything rust-fs-btrfs's truncate refuses is
    /// refused with its error; a file inside another subvolume is refused
    /// as read-only, because that tree's handle cannot write.
    pub fn truncate(&mut self, path: &[u8], size: u64) -> fs_btrfs::Result<()> {
        let target = self.fs.resolve_path_bytes(path)?;
        self.truncate_target(&target, size)
    }

    /// Truncate the regular file `target` by its captured inode, never by
    /// re-resolving a path that may have been replaced. A file in another
    /// subvolume is refused as read-only, as [`Mount::truncate`] does.
    pub fn truncate_target(&mut self, target: &PathTarget, size: u64) -> fs_btrfs::Result<()> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if target.tree.is_some() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if !target.inode.is_regular_file() {
            return Err(fs_btrfs::Error::NotAFile);
        }
        self.fs.truncate(target.inode.ino, size)?;
        self.flush_devices()?;
        Ok(())
    }

    /// Read `target`'s inode again through the tree it belongs to, keeping
    /// the captured inode identity rather than re-resolving a path.
    pub fn refresh_target(&self, target: &PathTarget) -> fs_btrfs::Result<PathTarget> {
        match &target.tree {
            None => Ok(PathTarget {
                tree: None,
                inode: self.fs.read_inode(target.inode.ino)?,
            }),
            Some(tree) => {
                let id = tree.subvolume_at(b"/")?;
                let fresh = self.fs.open_subvolume(id)?;
                let inode = fresh.read_inode(target.inode.ino)?;
                Ok(PathTarget {
                    tree: Some(fresh),
                    inode,
                })
            }
        }
    }

    /// Capture the directory entry identity at `path` without following a
    /// final symlink.
    pub fn entry_identity(&self, path: &[u8]) -> fs_btrfs::Result<EntryIdentity> {
        if path.is_empty() || path == b"/" {
            let root = self.fs.resolve_path_bytes(b"/")?;
            return Ok(EntryIdentity {
                parent_ino: root.inode.ino,
                name: Vec::new(),
                ino: root.inode.ino,
                in_default_subvolume: root.tree.is_none(),
            });
        }
        let (parent_path, name) = Self::parent_name(path)?;
        let parent = self.fs.resolve_path_bytes(&parent_path)?;
        if !parent.inode.is_dir() {
            return Err(fs_btrfs::Error::NotADirectory);
        }
        let entry = self.fs.resolve_path_bytes(path)?;
        Ok(EntryIdentity {
            parent_ino: parent.inode.ino,
            name,
            ino: entry.inode.ino,
            in_default_subvolume: parent.tree.is_none() && entry.tree.is_none(),
        })
    }

    /// Look up the entry an identity captured, failing when the name now
    /// names another inode (or has gone), or when it is not in the default
    /// subvolume.
    fn lookup_identity(&self, identity: &EntryIdentity) -> fs_btrfs::Result<Inode> {
        if !identity.in_default_subvolume {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if identity.name.is_empty() {
            return Err(fs_btrfs::Error::UnsupportedFeature(
                "the root directory has no parent entry".to_string(),
            ));
        }
        let parent = self.fs.read_inode(identity.parent_ino)?;
        if !parent.is_dir() {
            return Err(fs_btrfs::Error::NotADirectory);
        }
        let inode = self.fs.lookup(identity.parent_ino, &identity.name)?;
        if inode.ino != identity.ino {
            return Err(fs_btrfs::Error::NotFound);
        }
        Ok(inode)
    }

    /// Check that the entry an identity captured can be deleted, and that
    /// the name still names that inode.
    pub fn check_delete_identity(&self, identity: &EntryIdentity) -> fs_btrfs::Result<()> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let inode = self.lookup_identity(identity)?;
        if inode.is_dir() && !self.fs.read_dir(inode.ino)?.is_empty() {
            return Err(fs_btrfs::Error::UnsupportedFeature(format!(
                "directory {:?} is not empty",
                String::from_utf8_lossy(&identity.name)
            )));
        }
        Ok(())
    }

    /// Delete the entry an identity captured, under the mount lock, only
    /// while its parent and name still resolve to the captured inode.
    pub fn delete_identity(&mut self, identity: &EntryIdentity) -> fs_btrfs::Result<()> {
        self.check_delete_identity(identity)?;
        let inode = self.lookup_identity(identity)?;
        if inode.is_dir() {
            self.fs.rmdir(identity.parent_ino, &identity.name)?;
        } else {
            self.fs.unlink(identity.parent_ino, &identity.name)?;
        }
        self.flush_devices()?;
        Ok(())
    }

    /// Rename the entry an identity captured to `new`, under the mount lock,
    /// only while its parent and name still resolve to the captured inode.
    pub fn rename_identity(
        &mut self,
        identity: &EntryIdentity,
        new: &[u8],
        replace: bool,
    ) -> fs_btrfs::Result<()> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        self.lookup_identity(identity)?;
        let (new_parent_path, new_name) = Self::parent_name(new)?;
        let new_parent = self.fs.resolve_path_bytes(&new_parent_path)?;
        if new_parent.tree.is_some() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if !new_parent.inode.is_dir() {
            return Err(fs_btrfs::Error::NotADirectory);
        }
        if !replace {
            match self.fs.resolve_path_bytes(new) {
                Ok(_) => {
                    return Err(fs_btrfs::Error::UnsupportedFeature(format!(
                        "destination {:?} already exists",
                        String::from_utf8_lossy(&new_name)
                    )))
                }
                Err(fs_btrfs::Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        self.fs.rename(
            identity.parent_ino,
            &identity.name,
            new_parent.inode.ino,
            &new_name,
        )?;
        self.flush_devices()?;
        Ok(())
    }

    /// The SDDL security descriptor for `target` from its uid, gid, mode and
    /// `system.posix_acl_access` xattr, failing closed on a malformed or
    /// unreadable ACL.
    pub fn security_sddl_for_target(&self, target: &PathTarget) -> String {
        match target
            .fs(&self.fs)
            .get_xattr(target.inode.ino, POSIX_ACL_ACCESS_XATTR)
        {
            Ok(acl) => security_sddl_or_fail_closed(
                target.inode.uid,
                target.inode.gid,
                target.inode.mode,
                acl.as_deref(),
            ),
            Err(_) => FAIL_CLOSED_SECURITY_SDDL.to_string(),
        }
    }

    /// Move the name `old` to `new` inside the default subvolume,
    /// flushing it to the device. A name already at `new` is replaced
    /// only when `replace` is set. Everything rust-fs-btrfs's rename
    /// refuses is refused with its error; a name in another subvolume is
    /// refused as read-only, because that tree's handle cannot write.
    pub fn rename(&mut self, old: &[u8], new: &[u8], replace: bool) -> fs_btrfs::Result<()> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let (old_parent_path, old_name) = Self::parent_name(old)?;
        let (new_parent_path, new_name) = Self::parent_name(new)?;
        let old_parent = self.fs.resolve_path_bytes(&old_parent_path)?;
        let new_parent = self.fs.resolve_path_bytes(&new_parent_path)?;
        for parent in [&old_parent, &new_parent] {
            if parent.tree.is_some() {
                return Err(fs_btrfs::Error::ReadOnly);
            }
            if !parent.inode.is_dir() {
                return Err(fs_btrfs::Error::NotADirectory);
            }
        }
        if !replace {
            match self.fs.resolve_path_bytes(new) {
                Ok(_) => {
                    return Err(fs_btrfs::Error::UnsupportedFeature(format!(
                        "destination {:?} already exists",
                        String::from_utf8_lossy(&new_name)
                    )))
                }
                Err(fs_btrfs::Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        }
        self.fs.rename(
            old_parent.inode.ino,
            &old_name,
            new_parent.inode.ino,
            &new_name,
        )?;
        self.flush_devices()?;
        Ok(())
    }

    /// Check that `path` can be deleted from the default subvolume: the
    /// mount is writable, both the name and its parent are in the default
    /// subvolume, the parent is a directory, and an empty directory or a
    /// file other than a directory is named. Everything rust-fs-btrfs's
    /// unlink or rmdir refuses beyond that is refused by [`Mount::delete`].
    pub fn check_delete(&self, path: &[u8]) -> fs_btrfs::Result<()> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let (parent_path, _) = Self::parent_name(path)?;
        let parent = self.fs.resolve_path_bytes(&parent_path)?;
        if parent.tree.is_some() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if !parent.inode.is_dir() {
            return Err(fs_btrfs::Error::NotADirectory);
        }
        let target = self.fs.resolve_path_bytes(path)?;
        if target.tree.is_some() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if target.inode.is_dir() && !self.children(path)?.is_empty() {
            return Err(fs_btrfs::Error::UnsupportedFeature(format!(
                "directory {:?} is not empty",
                String::from_utf8_lossy(path)
            )));
        }
        Ok(())
    }

    /// Delete the file or empty directory at `path` from the default
    /// subvolume, flushing it to the device. A file's last name takes its
    /// data extents, back references and checksums with it in the same
    /// committed transaction. Everything rust-fs-btrfs's unlink or rmdir
    /// refuses is refused with its error; a name in another subvolume is
    /// refused as read-only, because that tree's handle cannot write.
    pub fn delete(&mut self, path: &[u8]) -> fs_btrfs::Result<()> {
        let identity = self.entry_identity(path)?;
        self.delete_identity(&identity)
    }

    /// Whether `inode` of a tree that is writable (`tree_writable`) is
    /// offered for writing on this mount: the mount is writable and the
    /// inode is not verity-protected, and either it is a directory (so
    /// new entries can be created inside it) or it is a regular file.
    /// Read from the inode alone, so it can mark every entry of a listing.
    pub fn offers_write(&self, tree_writable: bool, inode: &Inode) -> bool {
        let writable_file =
            inode.is_regular_file() && inode.flags & fs_btrfs::verity::INODE_RO_VERITY == 0;
        self.is_writable() && tree_writable && (inode.is_dir() || writable_file)
    }

    /// Whether `target` can be written: [`Mount::offers_write`] for the
    /// tree it belongs to. A file in a writable non-default subvolume is
    /// writable, and a file in a read-only subvolume or snapshot is not.
    pub fn can_write(&self, target: &PathTarget) -> fs_btrfs::Result<bool> {
        let tree_writable = self.tree_writable(target)?;
        Ok(self.offers_write(tree_writable, &target.inode))
    }

    /// Split a `path` into the directory path and the last component.
    fn parent_name(path: &[u8]) -> fs_btrfs::Result<(Vec<u8>, Vec<u8>)> {
        let trimmed = match path.iter().rposition(|&b| b != b'/') {
            Some(end) => &path[..=end],
            None => {
                return Err(fs_btrfs::Error::UnsupportedFeature(
                    "the root directory cannot be created".to_string(),
                ))
            }
        };
        let (dir, name) = match trimmed.iter().rposition(|&b| b == b'/') {
            Some(0) => (&b"/"[..], &trimmed[1..]),
            Some(at) => (&trimmed[..at], &trimmed[at + 1..]),
            None => (&b"/"[..], trimmed),
        };
        if name.is_empty() || name == b"." || name == b".." {
            return Err(fs_btrfs::Error::UnsupportedFeature(
                "a name a directory can hold is required".to_string(),
            ));
        }
        Ok((dir.to_vec(), name.to_vec()))
    }

    /// Create an empty regular file at `path` in the default subvolume,
    /// with permission bits `mode`, owned like its directory, as one
    /// committed transaction, and flush it to the device. Returns the new
    /// inode number.
    pub fn create(&mut self, path: &[u8], mode: u32) -> fs_btrfs::Result<u64> {
        self.make(path, mode, false)
    }

    /// Create an empty directory at `path` in the default subvolume. As
    /// [`Mount::create`].
    pub fn mkdir(&mut self, path: &[u8], mode: u32) -> fs_btrfs::Result<u64> {
        self.make(path, mode, true)
    }

    fn make(&mut self, path: &[u8], mode: u32, dir: bool) -> fs_btrfs::Result<u64> {
        if !self.is_writable() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        let (parent_path, name) = Self::parent_name(path)?;
        let parent = self.fs.resolve_path_bytes(&parent_path)?;
        if parent.tree.is_some() {
            return Err(fs_btrfs::Error::ReadOnly);
        }
        if !parent.inode.is_dir() {
            return Err(fs_btrfs::Error::NotADirectory);
        }
        let made = if dir {
            self.fs.mkdir(
                parent.inode.ino,
                &name,
                mode,
                parent.inode.uid,
                parent.inode.gid,
            )
        } else {
            self.fs.create(
                parent.inode.ino,
                &name,
                mode,
                parent.inode.uid,
                parent.inode.gid,
            )
        }?;
        self.flush_devices()?;
        Ok(made)
    }

    /// Resolve a `/`-separated path, following each symlink it meets
    /// and crossing into subvolumes as the reader's path does. An
    /// absolute link target starts again at the volume root, a relative
    /// one beside the link, and a target that climbs above the root or
    /// dangles is not found rather than clamped to another file. More
    /// than 40 links in one path is refused as a loop, and the total
    /// components and expanded path length are bounded so a crafted
    /// image cannot make resolution expensive. The returned target
    /// names the tree its inode belongs to; read it through
    /// `target.fs(&mount.fs)`.
    pub fn resolve(&self, path: &[u8]) -> fs_btrfs::Result<PathTarget> {
        use std::collections::VecDeque;
        // Every resolved component is looked up once in the directory that
        // holds it, rather than re-resolving the whole prefix each time.
        // `..` pops a directory and may not pop past the root, so a link
        // target cannot escape the volume. The limits bound the total work
        // of a crafted chain or target.
        const MAX_SYMLINKS: usize = 40;
        const MAX_COMPONENTS: usize = 1024;
        const MAX_EXPANDED_BYTES: usize = 64 * 1024;
        if path.len() > MAX_EXPANDED_BYTES {
            return Err(fs_btrfs::Error::UnsupportedFeature(format!(
                "path is {} bytes, over the {MAX_EXPANDED_BYTES}-byte resolution limit",
                path.len()
            )));
        }
        let mut expanded_bytes = path.len();
        let mut current: Vec<Vec<u8>> = Vec::new();
        let mut pending: VecDeque<Vec<u8>> = path
            .split(|&b| b == b'/')
            .filter(|c| !c.is_empty() && *c != b".")
            .map(|c| c.to_vec())
            .collect();
        let mut followed = 0usize;
        let mut steps = 0usize;
        // The walk so far as (tree index, inode), and each subvolume tree
        // crossed into; `current` holds the same names for the fallback
        // path through a subvolume entry.
        let mut trees: Vec<Option<Filesystem>> = Vec::new();
        let mut walked: Vec<(Option<usize>, Inode)> = vec![(None, self.fs.root_inode()?)];
        while let Some(component) = pending.pop_front() {
            steps += 1;
            if steps > MAX_COMPONENTS {
                return Err(fs_btrfs::Error::UnsupportedFeature(format!(
                    "path exceeds the {MAX_COMPONENTS}-component resolution limit"
                )));
            }
            if component == b".." {
                if current.pop().is_none() {
                    return Err(fs_btrfs::Error::NotFound);
                }
                walked.pop();
                continue;
            }
            if component.contains(&0) {
                return Err(fs_btrfs::Error::NotFound);
            }
            let (tree_idx, inode) = walked.last().expect("the root is never popped").clone();
            if !inode.is_dir() {
                return Err(fs_btrfs::Error::NotADirectory);
            }
            if inode.ino == EMPTY_SUBVOL_DIR_OBJECTID {
                return Err(fs_btrfs::Error::NotFound);
            }
            let here = match tree_idx {
                Some(i) => trees[i].as_ref().expect("taken only at the end"),
                None => &self.fs,
            };
            match here.lookup(inode.ino, &component) {
                Ok(next) => walked.push((tree_idx, next)),
                Err(fs_btrfs::Error::UnsupportedFeature(_)) => {
                    // A subvolume entry: cross it with the reader's own rule.
                    let mut candidate = Vec::new();
                    for part in current.iter().chain(std::iter::once(&component)) {
                        candidate.push(b'/');
                        candidate.extend_from_slice(part);
                    }
                    let target = self.fs.resolve_path_bytes(&candidate)?;
                    trees.push(target.tree);
                    walked.push((Some(trees.len() - 1), target.inode));
                }
                Err(e) => return Err(e),
            }
            let (top_tree, top_inode) = walked.last().expect("just pushed").clone();
            if !top_inode.is_symlink() {
                current.push(component);
                continue;
            }
            followed += 1;
            if followed > MAX_SYMLINKS {
                return Err(fs_btrfs::Error::UnsupportedFeature(
                    "too many levels of symbolic links".to_string(),
                ));
            }
            let link = match top_tree {
                Some(i) => trees[i]
                    .as_ref()
                    .expect("taken only at the end")
                    .read_link(top_inode.ino)?,
                None => self.fs.read_link(top_inode.ino)?,
            };
            if link.is_empty() || link.contains(&0) {
                return Err(fs_btrfs::Error::NotFound);
            }
            expanded_bytes = expanded_bytes
                .checked_add(link.len())
                .filter(|&bytes| bytes <= MAX_EXPANDED_BYTES)
                .ok_or_else(|| {
                    fs_btrfs::Error::UnsupportedFeature(format!(
                        "expanded path length exceeds the {MAX_EXPANDED_BYTES}-byte resolution limit"
                    ))
                })?;
            // The link itself is not a directory in the walk; `..` inside
            // its target returns to the directory that held the link.
            walked.pop();
            if link.starts_with(b"/") {
                current.clear();
                walked.clear();
                walked.push((None, self.fs.root_inode()?));
            }
            for part in link
                .split(|&b| b == b'/')
                .filter(|c| !c.is_empty() && *c != b".")
                .rev()
            {
                pending.push_front(part.to_vec());
            }
        }
        let (tree_idx, inode) = walked.pop().expect("the root is never popped");
        let tree = tree_idx.map(|i| trees[i].take().expect("taken once"));
        Ok(PathTarget { tree, inode })
    }

    /// The entries of the directory at `path`, `.` and `..` excluded,
    /// each with its inode read from the tree it lives in. An entry that
    /// names a subvolume is followed into it, so it carries that
    /// subvolume's top directory, as the kernel shows it.
    pub fn children(&self, path: &[u8]) -> fs_btrfs::Result<Vec<Child>> {
        let target = self.resolve(path)?;
        if !target.inode.is_dir() {
            return Err(fs_btrfs::Error::NotADirectory);
        }
        // The kernel's stand-in for a subvolume nothing references (a
        // snapshot's copy of a nested subvolume): an empty directory.
        if target.inode.ino == EMPTY_SUBVOL_DIR_OBJECTID {
            return Ok(Vec::new());
        }
        let tree = target.fs(&self.fs);
        let mut out = Vec::new();
        for entry in tree.read_dir(target.inode.ino)? {
            if entry.is_inode() {
                let inode = tree.read_inode(entry.ino)?;
                out.push(Child {
                    name: entry.name,
                    inode,
                    subvolume: false,
                });
            } else {
                let child = join(path, &entry.name);
                let inode = self.resolve(&child)?.inode;
                out.push(Child {
                    name: entry.name,
                    inode,
                    subvolume: true,
                });
            }
        }
        Ok(out)
    }

    /// Read `buf.len()` bytes of the regular file `target` at `offset`.
    /// Returns how many were read; fewer than asked means end of file.
    pub fn read_at(
        &self,
        target: &PathTarget,
        offset: u64,
        buf: &mut [u8],
    ) -> fs_btrfs::Result<usize> {
        target.fs(&self.fs).read_at(target.inode.ino, offset, buf)
    }

    /// A regular file's whole content.
    pub fn read_path(&self, path: &str) -> fs_btrfs::Result<Vec<u8>> {
        let target = self.resolve(path.as_bytes())?;
        if !target.inode.is_regular_file() {
            return Err(fs_btrfs::Error::NotAFile);
        }
        target.fs(&self.fs).read_file(target.inode.ino)
    }

    /// The volume's size and free space in bytes, as the superblock
    /// records them: `total_bytes`, and what of it `bytes_used` leaves.
    pub fn volume_totals(&self) -> (u64, u64) {
        let sb = self.fs.superblock();
        (sb.total_bytes, sb.total_bytes.saturating_sub(sb.bytes_used))
    }

    /// The volume label, or `btrfs` when it has none: Explorer shows an
    /// empty label as "Local Disk", which says nothing about the volume.
    pub fn label(&self) -> String {
        let label = self.fs.superblock().label.trim_end_matches('\0');
        if label.is_empty() {
            "btrfs".to_string()
        } else {
            label.to_string()
        }
    }

    /// Mount this filesystem on a Windows drive letter or empty
    /// directory, read-only unless it was opened with [`Mount::open_rw`].
    /// Blocks until Ctrl-C.
    ///
    /// Off Windows, or without the `mount` feature, prints why it cannot
    /// and returns an error, so a script that expected a mount does not
    /// carry on as though it had one.
    pub fn run(self, mount_point: &str) -> Result<()> {
        run_impl(self, mount_point)
    }
}

/// Read a member's superblock.
fn read_sb(device: &PartitionDevice) -> fs_btrfs::Result<Superblock> {
    let (sb, _) = read_superblock(device)?;
    Ok(sb)
}

/// The device ids the pool spans that were not given: the stripes the
/// given superblocks' system chunk arrays name, or, if they name none
/// beyond the given devices, the ids in `1..=num_devices` absent from
/// `given`.
fn missing_from_sbs(
    sbs: &[(PathBuf, Superblock)],
    num_devices: u64,
    given: &BTreeSet<u64>,
) -> (u64, Vec<u64>) {
    let first_fsid = sbs.first().map(|(_, sb)| sb.fsid);
    let mut referenced = BTreeSet::new();
    for (_, sb) in sbs {
        if Some(sb.fsid) != first_fsid {
            continue;
        }
        if let Ok(map) = fs_btrfs::chunk::ChunkMap::bootstrap(sb) {
            for chunk in map.chunks() {
                for stripe in &chunk.stripes {
                    referenced.insert(stripe.devid);
                }
            }
        }
    }
    for id in given {
        referenced.remove(id);
    }
    if referenced.is_empty() && (given.len() as u64) < num_devices {
        for id in 1..=num_devices {
            if !given.contains(&id) {
                referenced.insert(id);
            }
        }
    }
    (num_devices, referenced.into_iter().collect())
}

/// The refusal of an incomplete pool, naming the missing device ids and
/// saying how to supply them or ask for a read-only degraded mount.
fn missing_pool_error(num_devices: u64, given: &BTreeSet<u64>, missing: &[u64]) -> String {
    let provided = given.len();
    let wording = if provided == 1 { "was" } else { "were" };
    let devid_s = if provided == 1 { "devid" } else { "devids" };
    let given_list = given
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let missing_part = match missing.len() {
        0 => format!(
            "{} member(s) are missing",
            num_devices.saturating_sub(provided as u64)
        ),
        1 => format!("missing device {}", missing[0]),
        _ => format!(
            "missing devices {}",
            missing
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    format!(
        "this Btrfs pool spans {num_devices} devices and only {provided} {wording} given \
         ({devid_s} {given_list}); {missing_part}; supply every member with --device PATH, \
         or pass --degraded for a read-only degraded mount"
    )
}

/// The current time as seconds since the Unix epoch and nanoseconds.
fn unix_now() -> (i64, u32) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs() as i64, d.subsec_nanos())
}

/// `dir` and `name` joined with one `/`.
fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = dir.to_vec();
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

/// The POSIX access ACL extended attribute on a Btrfs inode.
pub const POSIX_ACL_ACCESS_XATTR: &[u8] = b"system.posix_acl_access";

const POSIX_ACL_XATTR_VERSION: u32 = 2;
const POSIX_ACL_USER_OBJ: u16 = 0x01;
const POSIX_ACL_USER: u16 = 0x02;
const POSIX_ACL_GROUP_OBJ: u16 = 0x04;
const POSIX_ACL_GROUP: u16 = 0x08;
const POSIX_ACL_MASK: u16 = 0x10;
const POSIX_ACL_OTHER: u16 = 0x20;
const POSIX_ACL_UNDEFINED_ID: u32 = 0xffff_ffff;

/// The descriptor used when an inode's ACL cannot be read or parsed: only
/// SYSTEM and administrators keep access, and no other principal is
/// granted anything.
pub const FAIL_CLOSED_SECURITY_SDDL: &str = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// A validated POSIX access ACL, with named entries and the group class
/// already masked as the kernel applies them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PosixAcl {
    pub user_obj: u8,
    pub group_obj: u8,
    pub other: u8,
    pub mask: Option<u8>,
    pub named_users: Vec<(u32, u8)>,
    pub named_groups: Vec<(u32, u8)>,
}

/// Parse the little-endian `system.posix_acl_access` xattr value.
///
/// Malformed input is refused rather than guessed at: wrong version,
/// truncated or oversized records, unknown tags, duplicate entries,
/// out-of-range permission bits, malformed ids and named entries without a
/// mask all fail closed.
pub fn parse_posix_acl(bytes: &[u8]) -> Result<PosixAcl, String> {
    if bytes.len() < 4 + 3 * 8 {
        return Err(format!("POSIX ACL is {} bytes, shorter than three entries", bytes.len()));
    }
    if !(bytes.len() - 4).is_multiple_of(8) {
        return Err("POSIX ACL has a partial entry".to_string());
    }
    let version = u32::from_le_bytes(bytes[..4].try_into().expect("four bytes"));
    if version != POSIX_ACL_XATTR_VERSION {
        return Err(format!("POSIX ACL has version {version}, expected {POSIX_ACL_XATTR_VERSION}"));
    }
    let mut user_obj: Option<u8> = None;
    let mut group_obj: Option<u8> = None;
    let mut other: Option<u8> = None;
    let mut mask: Option<u8> = None;
    let mut named_users: Vec<(u32, u8)> = Vec::new();
    let mut named_groups: Vec<(u32, u8)> = Vec::new();
    for entry in bytes[4..].as_chunks::<8>().0 {
        let tag = u16::from_le_bytes(entry[..2].try_into().expect("two bytes"));
        let perm_raw = u16::from_le_bytes(entry[2..4].try_into().expect("two bytes"));
        let id = u32::from_le_bytes(entry[4..8].try_into().expect("four bytes"));
        if perm_raw & !7 != 0 {
            return Err(format!("POSIX ACL entry has permission bits {perm_raw:#x}"));
        }
        let perm = perm_raw as u8;
        match tag {
            POSIX_ACL_USER_OBJ => {
                if id != POSIX_ACL_UNDEFINED_ID || user_obj.replace(perm).is_some() {
                    return Err("POSIX ACL has a malformed or duplicate user_obj entry".to_string());
                }
            }
            POSIX_ACL_USER => {
                if id == POSIX_ACL_UNDEFINED_ID || named_users.iter().any(|(u, _)| *u == id) {
                    return Err(format!("POSIX ACL has a malformed or duplicate user entry {id}"));
                }
                named_users.push((id, perm));
            }
            POSIX_ACL_GROUP_OBJ => {
                if id != POSIX_ACL_UNDEFINED_ID || group_obj.replace(perm).is_some() {
                    return Err(
                        "POSIX ACL has a malformed or duplicate group_obj entry".to_string()
                    );
                }
            }
            POSIX_ACL_GROUP => {
                if id == POSIX_ACL_UNDEFINED_ID || named_groups.iter().any(|(g, _)| *g == id) {
                    return Err(format!("POSIX ACL has a malformed or duplicate group entry {id}"));
                }
                named_groups.push((id, perm));
            }
            POSIX_ACL_MASK => {
                if id != POSIX_ACL_UNDEFINED_ID || mask.replace(perm).is_some() {
                    return Err("POSIX ACL has a malformed or duplicate mask entry".to_string());
                }
            }
            POSIX_ACL_OTHER => {
                if id != POSIX_ACL_UNDEFINED_ID || other.replace(perm).is_some() {
                    return Err("POSIX ACL has a malformed or duplicate other entry".to_string());
                }
            }
            _ => return Err(format!("POSIX ACL has unknown entry tag {tag:#x}")),
        }
    }
    let user_obj = user_obj.ok_or_else(|| "POSIX ACL has no user_obj entry".to_string())?;
    let group_obj = group_obj.ok_or_else(|| "POSIX ACL has no group_obj entry".to_string())?;
    let other = other.ok_or_else(|| "POSIX ACL has no other entry".to_string())?;
    if (!named_users.is_empty() || !named_groups.is_empty()) && mask.is_none() {
        return Err("POSIX ACL has named entries without a mask".to_string());
    }
    let group_mask = mask.unwrap_or(7);
    let group_obj = group_obj & group_mask;
    let named_users = named_users
        .into_iter()
        .map(|(id, perm)| (id, perm & group_mask))
        .collect();
    let named_groups = named_groups
        .into_iter()
        .map(|(id, perm)| (id, perm & group_mask))
        .collect();
    Ok(PosixAcl {
        user_obj,
        group_obj,
        other,
        mask,
        named_users,
        named_groups,
    })
}

fn push_allow_ace(sddl: &mut String, perm: u8, sid: &str) {
    let perm = perm & 7;
    if perm == 0 {
        return;
    }
    let mut rights = String::new();
    if perm & 4 != 0 {
        rights.push_str("FR");
    }
    if perm & 1 != 0 {
        rights.push_str("FX");
    }
    if perm & 2 != 0 {
        rights.push_str("FW");
    }
    sddl.push_str(&format!("(A;;{rights};;;{sid})"));
}

/// Build the per-entry SDDL security descriptor for an inode from its Unix
/// mode and POSIX ACL xattr.
///
/// SYSTEM and administrators keep full control. The Unix owner maps to the
/// WSL/Samba well-known SID `S-1-22-1-<uid>`, the owning group to
/// `S-1-22-2-<gid>`, and any named ACL entries to their respective
/// `S-1-22-1-*` / `S-1-22-2-*` SIDs. Builtin Users (`BU`) receives only
/// the rights the `other` class (or the ACL's `other` entry) allows, so a
/// 0600 file or 0700 directory grants it nothing. Malformed ACLs are
/// returned as an error for the caller to fail closed.
pub fn security_sddl_for(
    uid: u32,
    gid: u32,
    mode: u32,
    acl: Option<&[u8]>,
) -> Result<String, String> {
    let (owner, group, other, named_users, named_groups) = match acl {
        Some(bytes) => {
            let parsed = parse_posix_acl(bytes)?;
            (
                parsed.user_obj,
                parsed.group_obj,
                parsed.other,
                parsed.named_users,
                parsed.named_groups,
            )
        }
        None => (
            ((mode >> 6) & 7) as u8,
            ((mode >> 3) & 7) as u8,
            (mode & 7) as u8,
            Vec::new(),
            Vec::new(),
        ),
    };
    let mut sddl = String::from("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)");
    push_allow_ace(&mut sddl, owner, &format!("S-1-22-1-{uid}"));
    for (id, perm) in named_users {
        push_allow_ace(&mut sddl, perm, &format!("S-1-22-1-{id}"));
    }
    push_allow_ace(&mut sddl, group, &format!("S-1-22-2-{gid}"));
    for (id, perm) in named_groups {
        push_allow_ace(&mut sddl, perm, &format!("S-1-22-2-{id}"));
    }
    push_allow_ace(&mut sddl, other, "BU");
    Ok(sddl)
}

/// [`security_sddl_for`], replacing a malformed ACL with the fail-closed
/// descriptor that grants access only to SYSTEM and administrators.
pub fn security_sddl_or_fail_closed(
    uid: u32,
    gid: u32,
    mode: u32,
    acl: Option<&[u8]>,
) -> String {
    security_sddl_for(uid, gid, mode, acl)
        .unwrap_or_else(|_| FAIL_CLOSED_SECURITY_SDDL.to_string())
}

/// A directory entry's identity captured when a handle is opened: the
/// parent directory inode, the entry name and the inode the name resolved
/// to, without following a final symlink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryIdentity {
    pub parent_ino: u64,
    pub name: Vec<u8>,
    pub ino: u64,
    /// The parent and entry both belong to the default subvolume.
    pub in_default_subvolume: bool,
}


/// The 4096-byte-rounded allocation size reported to Windows for a file
/// whose untrusted metadata records `nbytes` and `file_size`. Rounding is
/// checked so a crafted inode cannot overflow and abort the process; a value
/// too large to round saturates at the largest representable 4096-byte
/// multiple.
pub fn allocation_size(file_size: u64, nbytes: u64) -> u64 {
    file_size
        .max(nbytes)
        .checked_next_multiple_of(4096)
        .unwrap_or(!4095u64)
}

#[cfg(not(all(windows, feature = "mount")))]
fn run_impl(_mount: Mount, _mount_point: &str) -> Result<()> {
    bail!("btrfs: a WinFsp mount needs Windows and a build with --features mount")
}

#[cfg(all(windows, feature = "mount"))]
fn run_impl(mount: Mount, mount_point: &str) -> Result<()> {
    winfsp_adapter::run(mount, mount_point)
}

/// The byte range of partition `n` (1-indexed) of `src`, checked to lie
/// inside the device, and its type for messages.
fn partition_extent(src: &dyn BlockSource, image: &Path, n: usize) -> Result<(u64, u64, String)> {
    let parts = partition::list_from_source(src)
        .with_context(|| format!("listing partitions in {}", image.display()))?;
    if parts.is_empty() {
        bail!("no partitions found in {}", image.display());
    }
    if n == 0 || n > parts.len() {
        bail!("--part {n} out of range (1..={})", parts.len());
    }
    let p = &parts[n - 1];
    let sector_size = p.sector_size;
    if sector_size == 0 || !sector_size.is_power_of_two() {
        bail!("partition {n} has implausible logical sector size: {sector_size}");
    }
    let base = p.start_lba.checked_mul(sector_size).ok_or_else(|| {
        anyhow!(
            "partition {n} start offset overflows u64: {} * {sector_size}",
            p.start_lba
        )
    })?;
    let len = p.num_sectors.checked_mul(sector_size).ok_or_else(|| {
        anyhow!(
            "partition {n} length overflows u64: {} * {sector_size}",
            p.num_sectors
        )
    })?;
    let end = base
        .checked_add(len)
        .ok_or_else(|| anyhow!("partition {n} geometry overflows u64"))?;
    if end > src.size() {
        bail!(
            "partition {n} extends past device end: {end} > {} bytes",
            src.size()
        );
    }
    Ok((base, len, p.kind.to_string()))
}

fn partition_hint(image: &Path) -> String {
    match partition::list(image) {
        Ok(parts) if !parts.is_empty() => {
            let mut s =
                String::from("\nhint: this looks like a partitioned device. Try --part N:\n");
            for (i, p) in parts.iter().enumerate() {
                s.push_str(&format!(
                    "  {}: {} sectors @ LBA {} ({})\n",
                    i + 1,
                    p.num_sectors,
                    p.start_lba,
                    p.kind,
                ));
            }
            s
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// WinFsp adapter (feature = "mount", windows only)
// ---------------------------------------------------------------------------

#[cfg(all(windows, feature = "mount"))]
mod winfsp_adapter {
    //! Bridge between WinFsp's `FileSystemContext` and [`Mount`].
    //!
    //! Path conversion: WinFsp hands over backslash-separated UTF-16
    //! (`\foo\bar`); the reader wants slash-separated bytes (`/foo/bar`).
    //!
    //! License posture: this module is the only place that links against
    //! the GPL-3.0 winfsp-rs crate, which is why this repository, like the
    //! program it builds, is GPL-3.0-or-later (rust-fs-btrfs underneath stays MIT).

    use anyhow::{anyhow, bail, Context, Result};
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use widestring::U16CStr;
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::{
        LocalFree, HLOCAL, NTSTATUS, STATUS_ACCESS_DENIED, STATUS_END_OF_FILE,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_INVALID_DEVICE_REQUEST, STATUS_MEDIA_WRITE_PROTECTED,
        STATUS_NOT_A_DIRECTORY, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_INVALID,
        STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR};
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
        FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_WRITE_DATA,
    };
    use windows::Win32::System::LibraryLoader::{
        LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
        LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    // WideNameInfo is the trait that gives DirInfo its reset, set_name,
    // append_to_buffer and finalize_buffer.
    use winfsp::constants::FspCleanupFlags;
    use winfsp::filesystem::{
        DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, ModificationDescriptor,
        OpenFileInfo, VolumeInfo, WideNameInfo,
    };
    use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
    use winfsp::Result as FspResult;
    use winfsp_sys::{FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES};

    use fs_btrfs::inode::Inode;
    use fs_btrfs::subvol::PathTarget;

    use super::Mount;

    /// IO_REPARSE_TAG_SYMLINK. Symlinks are surfaced as reparse points so
    /// Explorer shows them as links; [`Mount::resolve`] follows them in the
    /// driver, so opening or reading through one reaches its target.
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

    use winfsp_fs_skeleton::translate::{filetime_to_unix, unix_to_filetime};

    /// `\foo\bar` (UTF-16) to `/foo/bar` (bytes), decoding each
    /// component from its [`super::represented_name`] form. Empty is the
    /// root. A component that starts with `%btrfs-raw-` but is not valid
    /// hex, or decodes to a slash or NUL, is refused.
    fn winpath_to_unix(name: &U16CStr) -> FspResult<Vec<u8>> {
        let s = name
            .to_string()
            .map_err(|_| winfsp::FspError::from(STATUS_OBJECT_NAME_INVALID))?;
        if s.is_empty() {
            return Ok(b"/".to_vec());
        }
        let invalid = || winfsp::FspError::from(STATUS_OBJECT_NAME_INVALID);
        let mut out = Vec::new();
        for part in s.split('\\').filter(|p| !p.is_empty()) {
            let raw = super::name_from_represented(part).ok_or_else(invalid)?;
            if raw.contains(&b'/') || raw.contains(&0) {
                return Err(invalid());
            }
            out.push(b'/');
            out.extend_from_slice(&raw);
        }
        if out.is_empty() {
            out.push(b'/');
        }
        Ok(out)
    }

    /// Every entry is read-only except a file this mount offers for
    /// writing ([`Mount::offers_write`]), so Windows and the applications
    /// on it see which files can be written before trying, rather than
    /// learning it from a write that already reported success.
    fn file_attributes(inode: &Inode, writable: bool) -> u32 {
        let mut a = if writable {
            0
        } else {
            FILE_ATTRIBUTE_READONLY.0
        };
        if inode.is_dir() {
            a |= FILE_ATTRIBUTE_DIRECTORY.0;
        }
        if inode.is_symlink() {
            a |= FILE_ATTRIBUTE_REPARSE_POINT.0;
        }
        if a == 0 {
            a = FILE_ATTRIBUTE_NORMAL.0;
        }
        a
    }

    fn populate_file_info(inode: &Inode, info: &mut FileInfo, writable: bool) {
        info.file_attributes = file_attributes(inode, writable);
        info.reparse_tag = if inode.is_symlink() {
            IO_REPARSE_TAG_SYMLINK
        } else {
            0
        };
        info.file_size = if inode.is_dir() { 0 } else { inode.size };
        // nbytes is what the file occupies on disk; zero for one stored
        // inline in its extent item, which Windows reads as "no space".
        info.allocation_size = super::allocation_size(info.file_size, inode.nbytes);
        info.creation_time = unix_to_filetime(inode.otime.sec, inode.otime.nsec);
        info.last_access_time = unix_to_filetime(inode.atime.sec, inode.atime.nsec);
        info.last_write_time = unix_to_filetime(inode.mtime.sec, inode.mtime.nsec);
        info.change_time = unix_to_filetime(inode.ctime.sec, inode.ctime.nsec);
        info.index_number = inode.ino;
        info.hard_links = 0;
        info.ea_size = 0;
    }

    /// A reader error as the NTSTATUS a WinFsp callback returns. Path
    /// problems read as "not found", so Explorer treats them uniformly;
    /// device and format errors stay distinct so they surface.
    fn err_to_status(err: fs_btrfs::Error) -> NTSTATUS {
        use fs_btrfs::Error as E;
        match err {
            E::NotFound | E::NotAFile => STATUS_OBJECT_NAME_NOT_FOUND,
            E::NotADirectory => STATUS_OBJECT_PATH_NOT_FOUND,
            _ => STATUS_INVALID_DEVICE_REQUEST,
        }
    }

    /// A refused write as its NTSTATUS: a read-only volume or tree reads
    /// as write-protected, a write the reader cannot make (shared or
    /// compressed extent, or another refusal it names) as not supported.
    fn write_err_to_status(err: fs_btrfs::Error) -> NTSTATUS {
        use fs_btrfs::Error as E;
        match err {
            E::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
            E::UnsupportedFeature(_) => STATUS_NOT_SUPPORTED,
            other => err_to_status(other),
        }
    }

    /// Per-open state: the path, the inode it resolved to with the
    /// subvolume tree that inode belongs to, the directory entry identity
    /// captured at open and the tracked delete disposition.
    pub struct BtrfsFileContext {
        path: Mutex<Vec<u8>>,
        target: Mutex<PathTarget>,
        identity: Mutex<Option<super::EntryIdentity>>,
        delete_pending: Mutex<bool>,
    }

    impl BtrfsFileContext {
        fn new(
            path: Vec<u8>,
            target: PathTarget,
            identity: Option<super::EntryIdentity>,
        ) -> Self {
            Self {
                path: Mutex::new(path),
                target: Mutex::new(target),
                identity: Mutex::new(identity),
                delete_pending: Mutex::new(false),
            }
        }

        /// The path the handle names, after any rename.
        fn lock_path(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
            self.path.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// The inode the path resolved to when the handle was opened or
        /// last changed, shared or exclusively.
        fn lock_target(&self) -> std::sync::MutexGuard<'_, PathTarget> {
            self.target.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// The parent/name/inode identity captured at open or last rename.
        fn lock_identity(
            &self,
        ) -> std::sync::MutexGuard<'_, Option<super::EntryIdentity>> {
            self.identity.lock().unwrap_or_else(|e| e.into_inner())
        }

        /// Whether a delete was requested through `set_delete`.
        fn lock_delete_pending(&self) -> std::sync::MutexGuard<'_, bool> {
            self.delete_pending.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    /// Expand the generic file rights in `sddl` into the explicit file
    /// rights they stand for. WinFsp checks access against the descriptor
    /// without applying the file-object generic mapping, so an ACE carrying
    /// `GA` or `GRGX` matches no specific right a file open asks for and
    /// the open is refused. The policy above stays in its readable generic
    /// spelling; the binary handed to WinFsp holds the explicit masks.
    fn explicit_file_rights(sddl: &str) -> String {
        sddl.replace("(A;;GA;;;", "(A;;FA;;;")
            .replace("(A;;GRGX;;;", "(A;;FRFX;;;")
    }

    /// Parse an SDDL string into its self-relative binary security
    /// descriptor, copied before the Windows allocation is freed.
    fn read_sddl(sddl: &str) -> Result<Vec<u8>> {
        let sddl = explicit_file_rights(sddl);
        let wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        let mut size = 0u32;
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                Some(&mut size),
            )?;
        }
        if descriptor.0.is_null() {
            bail!("SDDL parsing returned a null security descriptor");
        }
        let len = unsafe { GetSecurityDescriptorLength(descriptor) } as usize;
        let bytes = unsafe { std::slice::from_raw_parts(descriptor.0 as *const u8, len) }.to_vec();
        unsafe {
            let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        }
        Ok(bytes)
    }

    /// The DLL name for the target architecture, matching WinFsp's layout.
    #[cfg(target_arch = "x86_64")]
    const WINFSP_DLL: &str = "winfsp-x64.dll";
    #[cfg(target_arch = "x86")]
    const WINFSP_DLL: &str = "winfsp-x86.dll";
    #[cfg(target_arch = "aarch64")]
    const WINFSP_DLL: &str = "winfsp-a64.dll";

    /// WinFsp's installation directory from the registry, trying the
    /// 32-bit view first as WinFsp's installer writes it there.
    fn winfsp_install_dir() -> Result<PathBuf> {
        for subkey in [w!("SOFTWARE\\WOW6432Node\\WinFsp"), w!("SOFTWARE\\WinFsp")] {
            let mut path = [0u16; 512];
            let mut size = (path.len() * std::mem::size_of::<u16>()) as u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    subkey,
                    w!("InstallDir"),
                    RRF_RT_REG_SZ,
                    None,
                    Some(path.as_mut_ptr().cast()),
                    Some(&mut size),
                )
            };
            if status.is_err() {
                continue;
            }
            let mut units = (size as usize) / std::mem::size_of::<u16>();
            while units > 0 && path[units - 1] == 0 {
                units -= 1;
            }
            let dir = String::from_utf16(&path[..units])
                .context("WinFsp InstallDir is not valid UTF-16")?;
            if !dir.is_empty() {
                return Ok(PathBuf::from(dir));
            }
        }
        bail!("WinFsp's InstallDir was not found in the registry")
    }

    /// Load WinFsp's DLL by its full registered path before `winfsp_init`
    /// runs, so the bare-name load finds the already-loaded module instead
    /// of searching the current directory or `PATH`.
    fn preload_winfsp() -> Result<()> {
        let dir = winfsp_install_dir()?;
        let dll = dir.join("bin").join(WINFSP_DLL);
        let wide = HSTRING::from(dll.as_os_str());
        unsafe {
            LoadLibraryExW(
                PCWSTR(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR
                    | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS
                    | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map(|_| ())
        .map_err(|e| anyhow!("loading {}: {e}", dll.display()))
    }

    pub struct BtrfsContext {
        /// A committed write moves the trees this mount reads, so the
        /// mount sits behind a lock: reads take it shared and committed
        /// operations (create, mkdir) take it exclusively.
        mount: Mutex<Mount>,
        label: String,
        totals: (u64, u64),
        read_only: bool,
    }

    impl BtrfsContext {
        fn with_mount<T>(&self, f: impl FnOnce(&Mount) -> T) -> T {
            let mount = self.mount.lock().unwrap_or_else(|e| e.into_inner());
            f(&mount)
        }

        fn with_mount_mut<T>(&self, f: impl FnOnce(&mut Mount) -> T) -> T {
            let mut mount = self.mount.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut mount)
        }

        fn ensure_writable(&self) -> FspResult<()> {
            if self.read_only {
                Err(STATUS_MEDIA_WRITE_PROTECTED.into())
            } else {
                Ok(())
            }
        }

        /// Whether the file `target` is offered for writing.
        fn offered(&self, target: &PathTarget) -> bool {
            self.with_mount(|m| m.can_write(target).unwrap_or(false))
        }

        /// Refuses a file that is not offered for writing.
        fn ensure_offered(&self, target: &PathTarget) -> FspResult<()> {
            self.ensure_writable()?;
            if self.offered(target) {
                Ok(())
            } else {
                Err(STATUS_ACCESS_DENIED.into())
            }
        }

        fn resolve(&self, path: &[u8]) -> FspResult<PathTarget> {
            self.with_mount(|m| m.resolve(path))
                .map_err(|e| err_to_status(e).into())
        }

        /// Build the binary security descriptor for a captured target from
        /// its on-disk permissions and ACL, failing closed if the ACL is
        /// malformed.
        fn descriptor_for(&self, target: &PathTarget) -> FspResult<Vec<u8>> {
            let sddl = self.with_mount(|m| m.security_sddl_for_target(target));
            read_sddl(&sddl).map_err(|_| STATUS_ACCESS_DENIED.into())
        }
    }

    impl FileSystemContext for BtrfsContext {
        type FileContext = BtrfsFileContext;

        fn get_security_by_name(
            &self,
            file_name: &U16CStr,
            security_descriptor: Option<&mut [c_void]>,
            _resolve_reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
        ) -> FspResult<FileSecurity> {
            let target = self.resolve(&winpath_to_unix(file_name)?)?;
            let descriptor = self.descriptor_for(&target)?;
            let size = descriptor.len() as u64;
            if let Some(buffer) = security_descriptor {
                if (buffer.len() as u64) >= size {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            descriptor.as_ptr(),
                            buffer.as_mut_ptr() as *mut u8,
                            descriptor.len(),
                        );
                    }
                }
            }
            Ok(FileSecurity {
                reparse: false,
                sz_security_descriptor: size,
                attributes: file_attributes(&target.inode, self.offered(&target)),
            })
        }

        fn get_security(
            &self,
            context: &Self::FileContext,
            security_descriptor: Option<&mut [c_void]>,
        ) -> FspResult<u64> {
            let target = context.lock_target();
            let descriptor = self.descriptor_for(&target)?;
            let size = descriptor.len() as u64;
            if let Some(buffer) = security_descriptor {
                if (buffer.len() as u64) >= size {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            descriptor.as_ptr(),
                            buffer.as_mut_ptr() as *mut u8,
                            descriptor.len(),
                        );
                    }
                }
            }
            Ok(size)
        }

        fn open(
            &self,
            file_name: &U16CStr,
            _create_options: u32,
            granted_access: FILE_ACCESS_RIGHTS,
            file_info: &mut OpenFileInfo,
        ) -> FspResult<Self::FileContext> {
            let path = winpath_to_unix(file_name)?;
            let target = self.resolve(&path)?;
            // AN OPEN FOR WRITING IS ANSWERED HERE. Writes reach this driver
            // through the cache, so one refused in the write callback is
            // refused after the application was told it succeeded. Every
            // extent of the file is checked now instead, and a file that
            // cannot be overwritten in place is not opened for writing.
            if granted_access & (FILE_WRITE_DATA.0 | FILE_APPEND_DATA.0) != 0 {
                self.ensure_offered(&target)?;
                if !self
                    .with_mount(|m| m.can_write(&target))
                    .map_err(err_to_status)?
                {
                    return Err(STATUS_ACCESS_DENIED.into());
                }
            }
            if granted_access & DELETE.0 != 0 {
                self.ensure_writable()?;
                if target.tree.is_some() {
                    return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
                }
            }
            let identity = self.with_mount(|m| m.entry_identity(&path)).ok();
            populate_file_info(&target.inode, file_info.as_mut(), self.offered(&target));
            Ok(BtrfsFileContext::new(path, target, identity))
        }

        /// Create an empty file or directory on a `--rw` mount. The
        /// directory bit comes from the attributes or create options, and
        /// the new entry is committed to the image before the handle is
        /// returned.
        fn create(
            &self,
            file_name: &U16CStr,
            create_options: u32,
            _granted_access: FILE_ACCESS_RIGHTS,
            file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
            _security_descriptor: Option<&[c_void]>,
            _allocation_size: u64,
            _extra_buffer: Option<&[u8]>,
            _extra_buffer_is_reparse_point: bool,
            file_info: &mut OpenFileInfo,
        ) -> FspResult<Self::FileContext> {
            self.ensure_writable()?;
            let path = winpath_to_unix(file_name)?;
            // FILE_DIRECTORY_FILE in CreateOptions.
            let dir =
                create_options & 0x1 != 0 || file_attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let mode = if dir { 0o755 } else { 0o644 };
            let (target, identity) = self
                .with_mount_mut(|m| {
                    if dir {
                        m.mkdir(&path, mode)?;
                    } else {
                        m.create(&path, mode)?;
                    }
                    let target = m.resolve(&path)?;
                    let identity = m.entry_identity(&path).ok();
                    Ok::<_, fs_btrfs::Error>((target, identity))
                })
                .map_err(write_err_to_status)?;
            populate_file_info(&target.inode, file_info.as_mut(), self.offered(&target));
            Ok(BtrfsFileContext::new(path, target, identity))
        }

        fn close(&self, _context: Self::FileContext) {}

        fn get_file_info(
            &self,
            context: &Self::FileContext,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            let target = context.lock_target();
            populate_file_info(&target.inode, file_info, self.offered(&target));
            Ok(())
        }

        fn read(
            &self,
            context: &Self::FileContext,
            buffer: &mut [u8],
            offset: u64,
        ) -> FspResult<u32> {
            let target = context.lock_target();
            let inode = &target.inode;
            if inode.is_dir() {
                return Err(STATUS_FILE_IS_A_DIRECTORY.into());
            }
            if !inode.is_regular_file() {
                return Err(STATUS_INVALID_DEVICE_REQUEST.into());
            }
            if offset >= inode.size {
                return Err(STATUS_END_OF_FILE.into());
            }
            // The ranged read: WinFsp asks for a window and this reads
            // exactly that window, so a sequential scan costs the file's
            // size once rather than once per callback. Holes read as zeros.
            let take = (buffer.len() as u64).min(inode.size - offset) as usize;
            let n = self
                .with_mount(|m| m.read_at(&target, offset, &mut buffer[..take]))
                .map_err(err_to_status)?;
            Ok(n as u32)
        }

        fn read_directory(
            &self,
            context: &Self::FileContext,
            _pattern: Option<&U16CStr>,
            marker: DirMarker,
            buffer: &mut [u8],
        ) -> FspResult<u32> {
            let target = context.lock_target();
            if !target.inode.is_dir() {
                return Err(STATUS_NOT_A_DIRECTORY.into());
            }
            let path = context.lock_path().clone();
            let children = self
                .with_mount(|m| m.children(&path))
                .map_err(err_to_status)?;
            // WinFsp resumes a listing after the last name it was given,
            // so the entries go out in one stable order: by name.
            // An entry in the same tree as this directory is writable
            // when the directory's tree is; one that crosses into a
            // subvolume is writable when that subvolume is.
            let dir_writable = self
                .with_mount(|m| m.can_write(&target))
                .map_err(err_to_status)?;
            let mut named: Vec<(String, Inode, bool)> = Vec::with_capacity(children.len());
            for c in children {
                // One representation over Windows's 255-unit limit is
                // skipped so its siblings still list; `btrfs ls` and
                // `Mount::children` still return the entry in full.
                let Ok(shown) = super::windows_listing_name(&c.name) else {
                    continue;
                };
                let writable = if !dir_writable {
                    false
                } else if !c.subvolume {
                    true
                } else {
                    let child_path = super::join(&path, &c.name);
                    self.with_mount(|m| {
                        m.resolve(&child_path)
                            .ok()
                            .map(|t| m.can_write(&t).unwrap_or(false))
                            .unwrap_or(false)
                    })
                };
                named.push((shown, c.inode, writable));
            }
            named.sort_by(|a, b| a.0.cmp(&b.0));

            let resume_after = marker.inner_as_cstr().map(|m| m.to_string_lossy());
            let mut cursor: u32 = 0;
            let mut dir_info: DirInfo<255> = DirInfo::new();
            for (name, inode, tree_writable) in &named {
                if let Some(after) = resume_after.as_deref() {
                    if name.as_str() <= after {
                        continue;
                    }
                }
                dir_info.reset();
                let writable = self.with_mount(|m| m.offers_write(*tree_writable, inode));
                populate_file_info(inode, dir_info.file_info_mut(), writable);
                if dir_info.set_name(name.as_str()).is_err() {
                    return Err(STATUS_OBJECT_NAME_INVALID.into());
                }
                if !dir_info.append_to_buffer(buffer, &mut cursor) {
                    break;
                }
            }
            DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
            Ok(cursor)
        }

        fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> FspResult<()> {
            out_volume_info.total_size = self.totals.0;
            out_volume_info.free_size = self.totals.1;
            out_volume_info.set_volume_label(&self.label);
            Ok(())
        }

        // -----------------------------------------------------------------
        // Writes: overwriting and growing a file, creating entries,
        // truncating, renaming and deleting. Overwriting-on-open stays
        // at the trait's default refusal, because the reader cannot make
        // it.
        // -----------------------------------------------------------------

        fn write(
            &self,
            context: &Self::FileContext,
            buffer: &[u8],
            offset: u64,
            write_to_eof: bool,
            constrained_io: bool,
            file_info: &mut FileInfo,
        ) -> FspResult<u32> {
            self.ensure_writable()?;
            let mut target = context.lock_target();
            if target.inode.is_dir() {
                return Err(STATUS_FILE_IS_A_DIRECTORY.into());
            }
            self.ensure_offered(&target)?;
            let size = target.inode.size;
            // Appending writes at the end of the file.
            let offset = if write_to_eof { size } else { offset };
            let mut len = buffer.len() as u64;
            if constrained_io {
                // Paging I/O never extends a file: clamp to its end, and
                // a page wholly past it writes nothing.
                if offset >= size {
                    populate_file_info(&target.inode, file_info, true);
                    return Ok(0);
                }
                len = len.min(size - offset);
            }
            let n = self
                .with_mount_mut(|m| m.write(&target, offset, &buffer[..len as usize]))
                .map_err(write_err_to_status)?;
            let refreshed = self
                .with_mount(|m| m.refresh_target(&target))
                .map_err(write_err_to_status)?;
            *target = refreshed;
            populate_file_info(&target.inode, file_info, true);
            Ok(n as u32)
        }

        fn rename(
            &self,
            context: &Self::FileContext,
            _file_name: &U16CStr,
            new_file_name: &U16CStr,
            replace_if_exists: bool,
        ) -> FspResult<()> {
            self.ensure_writable()?;
            let new_path = winpath_to_unix(new_file_name)?;
            let mut identity = context.lock_identity();
            let old_identity = identity
                .clone()
                .ok_or_else(|| winfsp::FspError::from(STATUS_INVALID_DEVICE_REQUEST))?;
            let mut target = context.lock_target();
            let (new_identity, refreshed) = self
                .with_mount_mut(|m| {
                    m.rename_identity(&old_identity, &new_path, replace_if_exists)?;
                    let new_identity = m.entry_identity(&new_path)?;
                    let refreshed = m.refresh_target(&target)?;
                    Ok::<_, fs_btrfs::Error>((new_identity, refreshed))
                })
                .map_err(write_err_to_status)?;
            *identity = Some(new_identity);
            *target = refreshed;
            *context.lock_path() = new_path;
            Ok(())
        }

        fn set_delete(
            &self,
            context: &Self::FileContext,
            _file_name: &U16CStr,
            delete_file: bool,
        ) -> FspResult<()> {
            self.ensure_writable()?;
            let identity = context.lock_identity();
            let mut pending = context.lock_delete_pending();
            *pending = false;
            if delete_file {
                let identity = identity
                    .as_ref()
                    .ok_or_else(|| winfsp::FspError::from(STATUS_OBJECT_NAME_NOT_FOUND))?;
                self.with_mount(|m| m.check_delete_identity(identity))
                    .map_err(write_err_to_status)?;
                *pending = true;
            }
            Ok(())
        }

        fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
            if FspCleanupFlags::FspCleanupDelete.is_flagged(flags) {
                let pending = *context.lock_delete_pending();
                if pending {
                    let identity = context.lock_identity().clone();
                    if let Some(identity) = identity {
                        // Cleanup cannot report failure; set_delete already
                        // checked everything it could refuse.
                        let _ = self.with_mount_mut(|m| m.delete_identity(&identity));
                    }
                }
                *context.lock_delete_pending() = false;
            }
        }

        fn set_file_size(
            &self,
            context: &Self::FileContext,
            new_size: u64,
            set_allocation_size: bool,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            let mut target = context.lock_target();
            self.ensure_offered(&target)?;
            // The cache manager asks for allocation at least the current
            // length; that changes nothing on disk. Setting the file size
            // to a new length is a truncate or an extend.
            if set_allocation_size && new_size >= target.inode.size {
                populate_file_info(&target.inode, file_info, true);
                return Ok(());
            }
            if set_allocation_size {
                return Err(STATUS_NOT_SUPPORTED.into());
            }
            if new_size != target.inode.size {
                self.with_mount_mut(|m| m.truncate_target(&target, new_size))
                    .map_err(write_err_to_status)?;
                let refreshed = self
                    .with_mount(|m| m.refresh_target(&target))
                    .map_err(write_err_to_status)?;
                *target = refreshed;
            }
            populate_file_info(&target.inode, file_info, true);
            Ok(())
        }

        fn flush(
            &self,
            context: Option<&Self::FileContext>,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            // Every write is flushed to the device before it returns.
            if let Some(context) = context {
                let target = context.lock_target();
                populate_file_info(&target.inode, file_info, self.offered(&target));
            }
            Ok(())
        }

        fn set_basic_info(
            &self,
            context: &Self::FileContext,
            _file_attributes: u32,
            _creation_time: u64,
            last_access_time: u64,
            last_write_time: u64,
            _last_change_time: u64,
            file_info: &mut FileInfo,
        ) -> FspResult<()> {
            // The access and modification times are written to the inode,
            // and its change time moves to now. Attributes, creation
            // time and an explicit change time have no reader update and
            // are not written; a zero FILETIME means unchanged. A
            // read-only mount or a file not offered for writing is
            // refused before anything is written.
            let mut target = context.lock_target();
            self.ensure_offered(&target)?;
            let atime = filetime_to_unix(last_access_time).map(|t| (t.secs, t.nsec));
            let mtime = filetime_to_unix(last_write_time).map(|t| (t.secs, t.nsec));
            let top_level = target.tree.is_none();
            if atime.is_some() || mtime.is_some() {
                // The reader's inode update writes only the top-level
                // subvolume. A file in a writable non-default subvolume
                // is accepted rather than refused: Windows sets the
                // write time after every write, and a refusal there
                // fails a write that already succeeded.
                if top_level {
                    self.with_mount_mut(|m| m.set_times(&target, atime, mtime))
                        .map_err(write_err_to_status)?;
                }
                let refreshed = self
                    .with_mount(|m| m.refresh_target(&target))
                    .map_err(write_err_to_status)?;
                *target = refreshed;
            }
            populate_file_info(&target.inode, file_info, true);
            Ok(())
        }

        fn set_security(
            &self,
            _context: &Self::FileContext,
            _security_information: u32,
            _modification_descriptor: ModificationDescriptor,
        ) -> FspResult<()> {
            // The per-entry descriptor is derived from the Btrfs uid/gid/mode
            // and POSIX ACL xattr; a Windows DACL has no lossless mapping to
            // those, so a requested change is refused explicitly rather than
            // accepted and silently discarded.
            Err(STATUS_NOT_SUPPORTED.into())
        }
    }

    /// Mount `mount` on `mount_point` (a drive letter such as `X:` or an
    /// empty directory) and block until Ctrl-C. Read-only unless the
    /// mount was opened with [`Mount::open_rw`].
    pub fn run(mount: Mount, mount_point: &str) -> Result<()> {
        preload_winfsp()?;
        let _init = winfsp::winfsp_init().context("WinFsp not installed?")?;

        let sector = mount.fs.superblock().sectorsize.min(4096) as u16;
        let read_only = !mount.is_writable();
        let fsid = mount.fs.superblock().fsid;
        let ctx = BtrfsContext {
            read_only,
            label: mount.label(),
            totals: mount.volume_totals(),
            mount: Mutex::new(mount),
        };

        let mut params = VolumeParams::new();
        params
            .sector_size(sector)
            .sectors_per_allocation_unit(1)
            .max_component_length(255)
            .file_info_timeout(1000)
            .case_sensitive_search(true)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .read_only_volume(read_only)
            .filesystem_name("btrfs")
            // The volume's own, so Windows never takes two volumes for one.
            .volume_serial_number(winfsp_fs_skeleton::translate::volume_serial(&fsid));

        // The locking strategy is named rather than inferred: winfsp-rs
        // carries it as a type parameter, and two impls' methods collide
        // when it is left open (E0034 at the mount() call).
        let mut host = FileSystemHost::<_, FineGuard>::new(params, ctx)
            .map_err(|e| anyhow!("FileSystemHost::new failed: {e}"))?;
        host.mount(mount_point)
            .map_err(|e| anyhow!("mount({mount_point}) failed: {e}"))?;
        host.start()
            .map_err(|e| anyhow!("FileSystemHost::start failed: {e}"))?;

        let mode = if read_only { "RO" } else { "RW, in place" };
        println!("btrfs mounted at {mount_point} ({mode}). Ctrl-C to unmount.");
        let (tx, rx) = std::sync::mpsc::channel();
        ctrlc::set_handler(move || {
            let _ = tx.send(());
        })
        .ok();
        let _ = rx.recv();

        host.stop();
        host.unmount();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        name_from_represented, partition_extent, represented_name, windows_listing_name,
        PartitionDevice, RAW_NAME_PREFIX,
    };
    use fs_core::{BlockDevice, BlockRead};
    use std::io;
    use std::path::Path;
    use std::sync::{Arc, Mutex};
    use winfsp_fs_skeleton::device::BlockSource;

    /// An in-memory block source with a chosen logical sector size,
    /// recording the absolute offsets read and written.
    struct MemSource {
        data: Mutex<Vec<u8>>,
        sector_size: u64,
        read_offsets: Mutex<Vec<u64>>,
        write_offsets: Mutex<Vec<u64>>,
    }

    impl MemSource {
        fn new(data: Vec<u8>, sector_size: u64) -> Arc<Self> {
            Arc::new(Self {
                data: Mutex::new(data),
                sector_size,
                read_offsets: Mutex::new(Vec::new()),
                write_offsets: Mutex::new(Vec::new()),
            })
        }
    }

    impl BlockSource for MemSource {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.read_offsets.lock().unwrap().push(offset);
            let data = self.data.lock().unwrap();
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
            let end = start
                .checked_add(buf.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range too large"))?;
            if end > data.len() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            buf.copy_from_slice(&data[start..end]);
            Ok(())
        }

        fn size(&self) -> u64 {
            self.data.lock().unwrap().len() as u64
        }

        fn sector_size(&self) -> u64 {
            self.sector_size
        }

        fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.write_offsets.lock().unwrap().push(offset);
            let mut data = self.data.lock().unwrap();
            let start = usize::try_from(offset)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
            let end = start
                .checked_add(buf.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range too large"))?;
            if end > data.len() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short write"));
            }
            data[start..end].copy_from_slice(buf);
            Ok(())
        }
    }

    const GPT_LINUX_FS: [u8; 16] = [
        0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D,
        0xE4,
    ];

    fn put_gpt_entry(
        img: &mut [u8],
        sector_size: usize,
        start_lba: u64,
        end_lba: u64,
        entries_lba: u64,
    ) {
        img[510] = 0x55;
        img[511] = 0xAA;
        img[446 + 4] = 0xEE;
        let hdr = sector_size;
        img[hdr..hdr + 8].copy_from_slice(b"EFI PART");
        img[hdr + 12..hdr + 16].copy_from_slice(&92u32.to_le_bytes());
        img[hdr + 72..hdr + 80].copy_from_slice(&entries_lba.to_le_bytes());
        img[hdr + 80..hdr + 84].copy_from_slice(&1u32.to_le_bytes());
        img[hdr + 84..hdr + 88].copy_from_slice(&128u32.to_le_bytes());
        let arr = entries_lba as usize * sector_size;
        img[arr..arr + 16].copy_from_slice(&GPT_LINUX_FS);
        img[arr + 32..arr + 40].copy_from_slice(&start_lba.to_le_bytes());
        img[arr + 40..arr + 48].copy_from_slice(&end_lba.to_le_bytes());
    }

    #[test]
    fn a_4kn_gpt_partition_uses_its_sector_size_for_extent_and_reads_writes() {
        const SECTOR: usize = 4096;
        const START_LBA: u64 = 16;
        const SECTORS: u64 = 8;
        let mut data = vec![0u8; SECTOR * 64];
        put_gpt_entry(
            &mut data,
            SECTOR,
            START_LBA,
            START_LBA + SECTORS - 1,
            2,
        );
        let base = START_LBA * SECTOR as u64;
        let len = SECTORS * SECTOR as u64;
        let marker = b"4kn-marker";
        data[base as usize + 32..base as usize + 32 + marker.len()].copy_from_slice(marker);
        let src = MemSource::new(data, SECTOR as u64);

        let (got_base, got_len, kind) = partition_extent(src.as_ref(), Path::new("4kn.img"), 1)
            .expect("partition extent on a 4Kn GPT");
        assert_eq!(got_base, base, "4Kn partition base must use 4096-byte sectors");
        assert_eq!(got_len, len, "4Kn partition length must use 4096-byte sectors");
        assert_eq!(kind, "GPT:linux");

        let device = PartitionDevice {
            src: src.clone(),
            base: got_base,
            len: got_len,
            writable: true,
        };
        let mut buf = [0u8; 10];
        device
            .read_at(32, &mut buf)
            .expect("read inside the 4Kn partition");
        assert_eq!(&buf, marker);
        assert_eq!(
            *src.read_offsets.lock().unwrap().last().unwrap(),
            base + 32,
            "read_at must add the partition base to the relative offset"
        );

        device
            .write_at(64, b"updated")
            .expect("write inside the 4Kn partition");
        assert_eq!(
            *src.write_offsets.lock().unwrap().last().unwrap(),
            base + 64,
            "write_at must add the partition base to the relative offset"
        );
        let stored = src.data.lock().unwrap();
        assert_eq!(
            &stored[base as usize + 64..base as usize + 71],
            b"updated"
        );
    }

    #[test]
    fn a_gpt_partition_with_an_unrepresentable_lba_is_refused_cleanly() {
        const SECTOR: usize = 4096;
        let mut data = vec![0u8; SECTOR * 4];
        put_gpt_entry(&mut data, SECTOR, u64::MAX - 1, u64::MAX, 2);
        let src = MemSource::new(data, SECTOR as u64);
        let err = partition_extent(src.as_ref(), Path::new("huge-lba.img"), 1)
            .expect_err("a partition offset past u64::MAX bytes must be refused");
        let msg = err.to_string();
        assert!(msg.contains("overflow"), "unexpected error: {msg}");
    }

    #[test]
    fn partition_device_offsets_do_not_overflow_silently() {
        let src = MemSource::new(vec![0u8; 16], 512);
        let device = PartitionDevice {
            src,
            base: u64::MAX - 4,
            len: 16,
            writable: true,
        };
        let mut buf = [0u8; 1];
        assert!(
            device.read_at(8, &mut buf).is_err(),
            "base + offset overflow must be reported on read"
        );
        assert!(
            device.write_at(8, &[1]).is_err(),
            "base + offset overflow must be reported on write"
        );
    }

    #[test]
    fn valid_utf8_names_without_the_prefix_are_unchanged() {
        for name in ["small.txt", "naïve-café.txt", "entry-1.txt"] {
            assert_eq!(represented_name(name.as_bytes()), name);
            assert_eq!(
                name_from_represented(name),
                Some(name.as_bytes().to_vec())
            );
        }
    }

    #[test]
    fn non_utf8_names_round_trip_through_the_representation() {
        for name in [
            b"nonutf-\xff.txt".as_slice(),
            b"\x80",
            b"a\xc3\x28b",
            b"\xf0\x9f\x92",
        ] {
            let shown = represented_name(name);
            assert!(shown.starts_with(RAW_NAME_PREFIX), "{shown}");
            assert!(shown[RAW_NAME_PREFIX.len()..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
            assert_eq!(name_from_represented(&shown).as_deref(), Some(name));
        }
        assert_eq!(
            represented_name(b"nonutf-\xff.txt"),
            "%btrfs-raw-6e6f6e7574662dff2e747874"
        );
    }

    #[test]
    fn valid_utf8_names_starting_with_the_prefix_are_escaped_and_round_trip() {
        let name = b"%btrfs-raw-not-hex.txt";
        let shown = represented_name(name);
        assert_ne!(shown.as_bytes(), name);
        assert_eq!(name_from_represented(&shown).as_deref(), Some(name.as_slice()));
    }

    #[test]
    fn malformed_hex_after_the_prefix_is_refused() {
        for bad in [
            "%btrfs-raw-0",
            "%btrfs-raw-zz",
            "%btrfs-raw-2d2",
            "%btrfs-raw-é",
        ] {
            assert_eq!(name_from_represented(bad), None, "{bad}");
        }
    }

    #[test]
    fn names_unsafe_in_windows_paths_are_escaped_and_round_trip() {
        for name in [
            b"back\\slash.txt".as_slice(),
            b"colon:name.txt",
            b"star*?.txt",
            b"quote\"pipe|.txt",
            b"angle<>.txt",
            b"trail.",
            b"trail ",
            b"CON",
            b"com1.txt",
            b"tab\tname",
        ] {
            let shown = represented_name(name);
            assert!(
                shown.starts_with(RAW_NAME_PREFIX),
                "unsafe name {:?} was not escaped: {shown}",
                String::from_utf8_lossy(name)
            );
            assert!(!shown.contains('\\'), "escaped name still splits on backslash: {shown}");
            assert_eq!(name_from_represented(&shown).as_deref(), Some(name));
        }
    }

    #[test]
    fn allocation_rounding_saturates_without_overflow() {
        assert_eq!(super::allocation_size(0, 0), 0);
        assert_eq!(super::allocation_size(1, 0), 4096);
        assert_eq!(super::allocation_size(4096, 0), 4096);
        let huge = super::allocation_size(u64::MAX, u64::MAX);
        assert_eq!(huge, !4095u64);
        assert_eq!(huge % 4096, 0);
    }

    #[test]
    fn terminal_control_characters_are_escaped() {
        for name in [
            b"\x1b[31mred".as_slice(),
            b"line\r\nbreak",
            b"c1-\xc2\x9b31m",
        ] {
            let shown = represented_name(name);
            assert!(
                shown.starts_with(RAW_NAME_PREFIX),
                "terminal control name {:?} was not escaped: {shown}",
                String::from_utf8_lossy(name)
            );
            assert!(
                !shown.chars().any(char::is_control),
                "escaped name still contains a control character: {shown}"
            );
            assert_eq!(name_from_represented(&shown).as_deref(), Some(name));
        }
    }

    #[test]
    fn a_representation_over_windows_limit_is_an_explicit_error() {
        let fits = vec![0xff; 122];
        assert_eq!(windows_listing_name(&fits).expect("255 UTF-16 units fits").len(), 255);
        let over = vec![0xff; 123];
        let err = windows_listing_name(&over).expect_err("257 UTF-16 units is over the limit");
        assert!(err.contains("257"), "{err}");
        assert!(err.contains("255"), "{err}");
    }
}

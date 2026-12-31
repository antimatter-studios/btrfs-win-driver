//! Low-privilege parser delegation for the opt-in auto-mount path (#68).
//!
//! `BtrfsWatcher` is a long-lived LocalSystem service (option 4 baseline),
//! so the WinFsp launcher-spawned mount helper is also privileged while it
//! opens the raw disk. This module splits that work in two (option 1):
//!
//! - [`run_delegated_mount`] is the helper: it opens the raw disk/image
//!   handle read-only while privileged, creates an empty mount directory
//!   whose DACL lets the restricted parser create the WinFsp mount point,
//!   maps the requested drive letter to that directory with
//!   `DefineDosDeviceW`, and creates a separate parser child with a
//!   restricted token, inheriting only that handle and the standard
//!   streams. The helper itself does not parse any filesystem metadata.
//! - [`run_parser`] is the lower-privilege child: it wraps the inherited
//!   raw-disk handle as a [`BlockSource`], parses partitions and Btrfs
//!   metadata there, then mounts WinFsp on the helper's directory.
//!
//! Non-Windows builds, and builds without the `mount` feature, keep the
//! same public surface and fail with an explanation if delegation is
//! requested.

use anyhow::Result;
use std::path::Path;

#[cfg(all(windows, feature = "mount"))]
pub fn run_delegated_mount(image: &Path, drive: &str, part: Option<usize>) -> Result<()> {
    imp::run_delegated_mount(image, drive, part)
}

#[cfg(not(all(windows, feature = "mount")))]
pub fn run_delegated_mount(_image: &Path, _drive: &str, _part: Option<usize>) -> Result<()> {
    anyhow::bail!(
        "btrfs: delegated low-privilege parsing needs Windows and a build with --features mount"
    )
}

#[cfg(all(windows, feature = "mount"))]
pub fn run_parser(
    handle: u64,
    size: u64,
    sector: u64,
    image: &Path,
    part: Option<usize>,
    drive: &str,
) -> Result<()> {
    imp::run_parser(handle, size, sector, image, part, drive)
}

#[cfg(not(all(windows, feature = "mount")))]
pub fn run_parser(
    _handle: u64,
    _size: u64,
    _sector: u64,
    _image: &Path,
    _part: Option<usize>,
    _drive: &str,
) -> Result<()> {
    anyhow::bail!(
        "btrfs: delegated low-privilege parsing needs Windows and a build with --features mount"
    )
}

#[cfg(all(windows, feature = "mount"))]
mod imp {
    use super::*;
    use anyhow::{anyhow, Context};
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::size_of;
    use std::os::windows::fs::{FileExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use windows::core::{BOOL, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, DuplicateHandle, GetLastError, LocalFree, SetHandleInformation, ERROR_SUCCESS,
        HLOCAL, DUPLICATE_SAME_ACCESS, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        CopySid, CreateRestrictedToken, CreateWellKnownSid, GetLengthSid,
        GetSecurityDescriptorDacl, GetTokenInformation, ACL, DACL_SECURITY_INFORMATION, PSID,
        PSECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_QUERY, TokenGroups, DISABLE_MAX_PRIVILEGE, WinAuthenticatedUserSid,
        WinBuiltinUsersSid, WinWorldSid,
    };
    use windows::Win32::Storage::FileSystem::{
        DefineDosDeviceW, DDD_RAW_TARGET_PATH, DDD_REMOVE_DEFINITION,
    };
    use windows::Win32::System::Ioctl::{
        DISK_GEOMETRY_EX, GET_LENGTH_INFORMATION, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
        IOCTL_DISK_GET_LENGTH_INFO,
    };
    use windows::Win32::System::IO::DeviceIoControl;
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
        InitializeProcThreadAttributeList, OpenProcessToken, UpdateProcThreadAttribute,
        WaitForSingleObject, DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
    };

    use winfsp_fs_skeleton::device::BlockSource;

    use crate::mount::Mount;

    /// The inherited read-only disk handle, adapted to the skeleton's
    /// block-source contract. The helper queried the size and sector
    /// alignment before delegating, so the privileged process never parses
    /// any bytes from the image.
    struct HandleSource {
        file: File,
        size: u64,
        sector: u64,
    }

    impl BlockSource for HandleSource {
        fn size(&self) -> u64 {
            self.size
        }

        fn sector_size(&self) -> u64 {
            if self.sector > 1 {
                self.sector
            } else {
                512
            }
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            if buf.is_empty() {
                return Ok(());
            }
            let end = offset
                .checked_add(buf.len() as u64)
                .filter(|&end| end <= i64::MAX as u64)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} bytes at offset {offset} end past the last file offset", buf.len()),
                    )
                })?;
            if self.sector <= 1 {
                return read_fully(&self.file, offset, buf);
            }
            let sector = self.sector;
            let aligned_offset = offset & !(sector - 1);
            let aligned_end = (end + sector - 1) & !(sector - 1);
            let aligned_len = aligned_end - aligned_offset;
            if aligned_offset == offset && aligned_len == buf.len() as u64 {
                return read_fully(&self.file, offset, buf);
            }
            let mut scratch = vec![0u8; aligned_len as usize];
            read_fully(&self.file, aligned_offset, &mut scratch)?;
            let start = (offset - aligned_offset) as usize;
            buf.copy_from_slice(&scratch[start..start + buf.len()]);
            Ok(())
        }
    }

    fn read_fully(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut total = 0usize;
        while total < buf.len() {
            let n = file.seek_read(&mut buf[total..], offset + total as u64)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
            }
            total += n;
        }
        Ok(())
    }

    /// The handle's byte length and sector alignment (`1` for a regular
    /// file). Uses the same IOCTLs as the skeleton's `FileSource`, but on
    /// the helper's already-open handle, before any image bytes are parsed.
    fn query_geometry(file: &File) -> Result<(u64, u64)> {
        if let Ok(meta) = file.metadata() {
            if meta.len() > 0 {
                return Ok((meta.len(), 1));
            }
        }
        let handle = HANDLE(file.as_raw_handle() as _);
        let mut len_info = GET_LENGTH_INFORMATION::default();
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_GET_LENGTH_INFO,
                None,
                0,
                Some(&mut len_info as *mut _ as *mut _),
                size_of::<GET_LENGTH_INFORMATION>() as u32,
                Some(&mut returned),
                None,
            )
        }
        .context("IOCTL_DISK_GET_LENGTH_INFO")?;
        let mut geom = DISK_GEOMETRY_EX::default();
        let mut returned = 0u32;
        let sector = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                None,
                0,
                Some(&mut geom as *mut _ as *mut _),
                size_of::<DISK_GEOMETRY_EX>() as u32,
                Some(&mut returned),
                None,
            )
        }
        .map(|_| {
            let bps = geom.Geometry.BytesPerSector;
            if bps == 0 || (bps & (bps - 1)) != 0 {
                512
            } else {
                bps as u64
            }
        })
        .unwrap_or(1);
        Ok((len_info.Length as u64, sector))
    }

    pub fn run_delegated_mount(image: &Path, drive: &str, part: Option<usize>) -> Result<()> {
        let file = OpenOptions::new()
            .read(true)
            .share_mode(0x3)
            .open(image)
            .with_context(|| format!("opening {}", image.display()))?;
        let raw = HANDLE(file.as_raw_handle() as _);
        unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
            .context("marking the raw-disk handle inheritable")?;
        let (size, sector) = query_geometry(&file)?;

        // The restricted parser mounts a directory, which needs only write
        // access to that directory rather than Administrator access to the
        // drive-letter namespace. The privileged helper owns the drive letter.
        // ProgramData is traversable by BUILTIN\Users, unlike the user's
        // profile temp directory whose parent ACLs omit the parser's SIDs.
        let mount_root = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        let mount_parent = mount_root.join(format!(
            "btrfs-mount-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir(&mount_parent)
            .with_context(|| format!("creating the mount directory {}", mount_parent.display()))?;
        if let Err(e) = set_mount_directory_acl(&mount_parent) {
            let _ = std::fs::remove_dir_all(&mount_parent);
            return Err(e);
        }
        // WinFsp's directory mount creates the mount-point directory and its
        // junction itself; passing an existing directory fails with
        // STATUS_OBJECT_NAME_COLLISION. The helper grants access to the
        // parent and owns the mapping to the child WinFsp creates.
        let mount_dir = mount_parent.join("mnt");
        if let Err(e) = map_drive_to_directory(drive, &mount_dir) {
            let _ = std::fs::remove_dir_all(&mount_parent);
            return Err(e);
        }
        let mapping = DriveMapping {
            drive: drive.to_string(),
            path: mount_parent.clone(),
        };

        let exe = std::env::current_exe().context("resolving current executable")?;
        let mut args: Vec<String> = vec![
            "mount".to_string(),
            image.display().to_string(),
            "--drive".to_string(),
            mount_dir.display().to_string(),
            "--delegated-handle".to_string(),
            format!("{}", raw.0 as usize),
            "--delegated-size".to_string(),
            size.to_string(),
            "--delegated-sector".to_string(),
            sector.to_string(),
        ];
        if let Some(n) = part {
            args.push("--part".to_string());
            args.push(n.to_string());
        }

        let mut exe_wide = wide(exe.as_os_str());
        let mut command_line = build_command_line(&exe, &args);
        let mut cmd_wide = wide(OsStr::new(&command_line));
        command_line.clear();

        let mut token = HANDLE::default();
        let mut restricted = HANDLE::default();
        let mut std_handles = StdHandles::default();
        let result = (|| -> Result<u32> {
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY,
                    &mut token,
                )
            }
            .context("opening the helper process token")?;

            let mut world = [0u8; SECURITY_MAX_SID_SIZE as usize];
            let mut world_len = world.len() as u32;
            let mut auth = [0u8; SECURITY_MAX_SID_SIZE as usize];
            let mut auth_len = auth.len() as u32;
            unsafe {
                CreateWellKnownSid(
                    WinWorldSid,
                    None,
                    Some(PSID(world.as_mut_ptr().cast())),
                    &mut world_len,
                )
            }
            .context("building the Everyone restricting SID")?;
            unsafe {
                CreateWellKnownSid(
                    WinAuthenticatedUserSid,
                    None,
                    Some(PSID(auth.as_mut_ptr().cast())),
                    &mut auth_len,
                )
            }
            .context("building the Authenticated Users restricting SID")?;
            // Standard-user access: system resources such as the WinFsp
            // registry key and Program Files grant BUILTIN\Users, not
            // Everyone. Without Users in the restricting list the second
            // access check denies them and the parser cannot locate WinFsp.
            let mut users = [0u8; SECURITY_MAX_SID_SIZE as usize];
            let mut users_len = users.len() as u32;
            unsafe {
                CreateWellKnownSid(
                    WinBuiltinUsersSid,
                    None,
                    Some(PSID(users.as_mut_ptr().cast())),
                    &mut users_len,
                )
            }
            .context("building the Builtin Users restricting SID")?;
            // The helper owns the drive-letter mapping and directory mount,
            // so BUILTIN\Administrators stays out of the parser's second
            // access check (#74).
            // A restricted token still needs the logon SID (the keep-alive
            // group beside Everyone) in its restricting list: without it the
            // loader's early DLL initialization exits with
            // STATUS_DLL_INIT_FAILED (0xC0000142) in the child.
            let mut groups_len = 0u32;
            let _ = unsafe {
                GetTokenInformation(token, TokenGroups, None, 0, &mut groups_len)
            };
            if groups_len == 0 {
                return Err(anyhow!("sizing the helper token groups failed"));
            }
            let mut groups_buf = vec![0u8; groups_len as usize];
            unsafe {
                GetTokenInformation(
                    token,
                    TokenGroups,
                    Some(groups_buf.as_mut_ptr() as _),
                    groups_len,
                    &mut groups_len,
                )
            }
            .context("reading the helper token groups")?;
            let group_count = unsafe { *(groups_buf.as_ptr() as *const u32) } as usize;
            // TOKEN_GROUPS is a u32 count followed, at pointer alignment, by
            // SID_AND_ATTRIBUTES entries.
            let group_entries = unsafe {
                groups_buf
                    .as_ptr()
                    .add(size_of::<usize>())
                    .cast::<SID_AND_ATTRIBUTES>()
            };
            let mut logon_sid = Vec::new();
            for i in 0..group_count {
                let entry = unsafe { &*group_entries.add(i) };
                // SE_GROUP_LOGON_ID = 0xC0000000.
                if entry.Attributes & 0xC000_0000 == 0xC000_0000 {
                    let len = unsafe { GetLengthSid(entry.Sid) } as usize;
                    let mut copy = vec![0u8; len];
                    unsafe {
                        CopySid(len as u32, PSID(copy.as_mut_ptr().cast()), entry.Sid)
                    }
                    .context("copying the helper logon SID")?;
                    logon_sid = copy;
                    break;
                }
            }
            if logon_sid.is_empty() {
                return Err(anyhow!("the helper token has no logon SID"));
            }
            let sids = [
                SID_AND_ATTRIBUTES {
                    Sid: PSID(world.as_mut_ptr().cast()),
                    Attributes: 0,
                },
                SID_AND_ATTRIBUTES {
                    Sid: PSID(auth.as_mut_ptr().cast()),
                    Attributes: 0,
                },
                SID_AND_ATTRIBUTES {
                    Sid: PSID(users.as_mut_ptr().cast()),
                    Attributes: 0,
                },
                SID_AND_ATTRIBUTES {
                    Sid: PSID(logon_sid.as_mut_ptr().cast()),
                    Attributes: 0,
                },
            ];
            unsafe {
                CreateRestrictedToken(
                    token,
                    DISABLE_MAX_PRIVILEGE,
                    None,
                    None,
                    Some(&sids),
                    &mut restricted,
                )
            }
            .context("creating the restricted parser token")?;

            std_handles = StdHandles::inherit_current()?;
            let inherit = [
                std_handles.input,
                std_handles.output,
                std_handles.error,
                raw,
            ];
            let mut attr_size = 0usize;
            let _ = unsafe {
                InitializeProcThreadAttributeList(None, 1, None, &mut attr_size)
            };
            if attr_size == 0 {
                return Err(anyhow!("sizing the parser handle-inheritance list failed"));
            }
            let mut attr_words = vec![
                0usize;
                attr_size.div_ceil(size_of::<usize>())
            ];
            let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_words.as_mut_ptr().cast());
            unsafe {
                InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size)
            }
            .context("initializing the parser handle-inheritance list")?;
            let attr_guard = AttributeList(attr_list);
            unsafe {
                UpdateProcThreadAttribute(
                    attr_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    Some(inherit.as_ptr() as _),
                    size_of::<HANDLE>() * inherit.len(),
                    None,
                    None,
                )
            }
            .context("listing the parser's inherited handles")?;
            let mut si = STARTUPINFOEXW::default();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = std_handles.input;
            si.StartupInfo.hStdOutput = std_handles.output;
            si.StartupInfo.hStdError = std_handles.error;
            si.lpAttributeList = attr_list;
            let mut pi = PROCESS_INFORMATION::default();
            // DETACHED_PROCESS, not CREATE_NO_WINDOW: under the restricted
            // token the console-creation path is denied, so a console child
            // exits with STATUS_DLL_INIT_FAILED (0xC0000142) before main.
            // The child only uses the inherited standard handles, so it needs
            // no console at all.
            let started = unsafe {
                CreateProcessAsUserW(
                    Some(restricted),
                    PCWSTR(exe_wide.as_mut_ptr()),
                    Some(PWSTR(cmd_wide.as_mut_ptr())),
                    None,
                    None,
                    true,
                    DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                    None,
                    PCWSTR::null(),
                    &si.StartupInfo as *const STARTUPINFOW,
                    &mut pi,
                )
            };
            drop(attr_guard);
            started.context("starting the restricted parser child")?;

            let wait = unsafe { WaitForSingleObject(pi.hProcess, INFINITE) };
            let mut code = 1u32;
            if wait != WAIT_OBJECT_0 {
                let err = unsafe { GetLastError() };
                let _ = unsafe { CloseHandle(pi.hProcess) };
                let _ = unsafe { CloseHandle(pi.hThread) };
                return Err(anyhow!("waiting for the restricted parser failed: {err:?}"));
            }
            let code_result = unsafe { GetExitCodeProcess(pi.hProcess, &mut code) };
            let _ = unsafe { CloseHandle(pi.hProcess) };
            let _ = unsafe { CloseHandle(pi.hThread) };
            code_result.context("reading the restricted parser exit code")?;
            Ok(code)
        })();

        if token != HANDLE::default() {
            let _ = unsafe { CloseHandle(token) };
        }
        if restricted != HANDLE::default() {
            let _ = unsafe { CloseHandle(restricted) };
        }
        std_handles.close();
        drop(mapping);
        let code = result?;
        if code != 0 {
            anyhow::bail!("restricted parser exited with code {code}");
        }
        Ok(())
    }

    /// A helper-created mount directory and the drive letter mapped to it.
    /// Removing the mapping and directory on drop cleans up both the normal
    /// parser exit and an error before the child starts.
    struct DriveMapping {
        drive: String,
        path: PathBuf,
    }

    impl Drop for DriveMapping {
        fn drop(&mut self) {
            let name = wide(OsStr::new(&self.drive));
            let _ = unsafe {
                DefineDosDeviceW(DDD_REMOVE_DEFINITION, PCWSTR(name.as_ptr()), PCWSTR::null())
            };
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn map_drive_to_directory(drive: &str, dir: &Path) -> Result<()> {
        let name = wide(OsStr::new(drive));
        let mut target = std::ffi::OsString::from("\\??\\");
        target.push(dir.as_os_str());
        let target = wide(&target);
        unsafe {
            DefineDosDeviceW(
                DDD_RAW_TARGET_PATH,
                PCWSTR(name.as_ptr()),
                PCWSTR(target.as_ptr()),
            )
        }
        .with_context(|| format!("mapping {drive} to {}", dir.display()))
    }

    /// Give the mount directory a protected DACL that lets the restricted
    /// parser (Everyone, no Administrators SID in its restricting list)
    /// create the WinFsp reparse point while keeping the directory otherwise
    /// empty and short-lived.
    fn set_mount_directory_acl(dir: &Path) -> Result<()> {
        let sddl = wide(OsStr::new("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;WD)"));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl.as_ptr()),
                1,
                &mut sd,
                None,
            )
        }
        .context("building the mount directory security descriptor")?;
        let mut present = BOOL::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut defaulted = BOOL::default();
        let dacl_result = unsafe {
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)
        };
        if let Err(e) = dacl_result {
            unsafe {
                LocalFree(Some(HLOCAL(sd.0)));
            }
            return Err(e).context("reading the mount directory DACL");
        }
        if !present.as_bool() || dacl.is_null() {
            unsafe {
                LocalFree(Some(HLOCAL(sd.0)));
            }
            return Err(anyhow!("the mount directory security descriptor has no DACL"));
        }
        let path = wide(dir.as_os_str());
        let status = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(path.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl as *const ACL),
                None,
            )
        };
        unsafe {
            LocalFree(Some(HLOCAL(sd.0)));
        }
        if status != ERROR_SUCCESS {
            return Err(anyhow!("setting the mount directory DACL failed: {status:?}"));
        }
        Ok(())
    }

    pub fn run_parser(
        handle: u64,
        size: u64,
        sector: u64,
        image: &Path,
        part: Option<usize>,
        drive: &str,
    ) -> Result<()> {
        let raw = handle as RawHandle;
        let file = unsafe { File::from_raw_handle(raw) };
        let src = Arc::new(HandleSource { file, size, sector });
        let mount = Mount::open_source(src, image, part)
            .with_context(|| format!("opening {}", image.display()))?;
        mount.run(drive)
    }

    struct AttributeList(LPPROC_THREAD_ATTRIBUTE_LIST);

    impl Drop for AttributeList {
        fn drop(&mut self) {
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }

    #[derive(Default)]
    struct StdHandles {
        input: HANDLE,
        output: HANDLE,
        error: HANDLE,
    }

    impl StdHandles {
        fn inherit_current() -> Result<Self> {
            Ok(Self {
                input: duplicate_inheritable(std::io::stdin().as_raw_handle())?,
                output: duplicate_inheritable(std::io::stdout().as_raw_handle())?,
                error: duplicate_inheritable(std::io::stderr().as_raw_handle())?,
            })
        }

        fn close(&mut self) {
            for handle in [self.input, self.output, self.error] {
                if handle != HANDLE::default() {
                    let _ = unsafe { CloseHandle(handle) };
                }
            }
        }
    }

    fn duplicate_inheritable(raw: RawHandle) -> Result<HANDLE> {
        let current = unsafe { GetCurrentProcess() };
        let mut dup = HANDLE::default();
        unsafe {
            DuplicateHandle(
                current,
                HANDLE(raw as _),
                current,
                &mut dup,
                0,
                true,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .context("duplicating a standard stream handle")?;
        Ok(dup)
    }

    fn wide(s: &OsStr) -> Vec<u16> {
        s.to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    }

    fn quote(arg: &str) -> String {
        if !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"') {
            return arg.to_string();
        }
        let mut out = String::from("\"");
        let mut backslashes = 0usize;
        for c in arg.chars() {
            if c == '\\' {
                backslashes += 1;
            } else if c == '"' {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            } else {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
        out.push_str(&"\\".repeat(pairs_before_quote(backslashes)));
        out.push('"');
        out
    }

    fn pairs_before_quote(backslashes: usize) -> usize {
        if backslashes % 2 == 1 {
            backslashes + 1
        } else {
            backslashes
        }
    }

    fn build_command_line(exe: &Path, args: &[String]) -> String {
        let mut s = quote(&exe.display().to_string());
        for arg in args {
            s.push(' ');
            s.push_str(&quote(arg));
        }
        s
    }
}

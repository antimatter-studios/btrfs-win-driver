//! The installer and the mount path keep their security boundaries.
//!
//! These read the installer and source as text, so they run on any host:
//! - the WinFsp launcher class is available only to SYSTEM and administrators;
//! - the mount process preloads WinFsp from its registry installation directory
//!   before initialization, rather than relying on a bare-name DLL search;
//! - Windows is given a security descriptor that limits writes on a mount to
//!   administrators and SYSTEM while every user can read and traverse.

use std::fs;
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    let path = root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// The value of the `Security` registry value in `Product.wxs`.
fn launcher_security(product: &str) -> String {
    let mut lines = product.lines().skip_while(|line| !line.contains("Name=\"Security\""));
    let line = lines.next().expect("Product.wxs has a launcher Security value");
    let rest = if line.contains("Value=") {
        line
    } else {
        lines
            .find(|line| line.contains("Value="))
            .expect("the launcher Security value has a Value attribute")
    };
    let after = rest
        .split_once("Value=\"")
        .expect("the launcher Security value has a Value attribute")
        .1;
    let value = after
        .split_once('"')
        .expect("the launcher Security value is quoted")
        .0;
    value.to_string()
}

#[test]
fn the_launcher_service_class_is_not_open_to_everyone() {
    let product = read("installer/Product.wxs");
    let security = launcher_security(&product);
    assert!(
        !security.contains(";;;WD"),
        "the launcher class still grants Everyone access: {security}"
    );
    assert!(
        security.contains(";;;SY)") && security.contains(";;;BA)"),
        "the launcher class must be available to SYSTEM and administrators: {security}"
    );
    assert!(
        !product.contains("Everyone can Start/Stop/List"),
        "Product.wxs still describes the launcher class as open to Everyone"
    );
}

#[test]
fn the_mount_loads_winfsp_from_its_install_directory_before_init() {
    let source = read("src/mount.rs");
    assert!(
        source.contains("SOFTWARE\\\\WOW6432Node\\\\WinFsp"),
        "the mount does not read WinFsp's installation directory from the registry"
    );
    assert!(
        source.contains("InstallDir"),
        "the mount does not resolve WinFsp's InstallDir value"
    );
    assert!(
        source.contains("LoadLibraryExW"),
        "the mount does not load WinFsp by full path string"
    );
    assert!(
        source.contains("LOAD_LIBRARY_SEARCH_SYSTEM32")
            && source.contains("LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR"),
        "the full-path WinFsp load does not restrict its own dependency search"
    );
    let preload = source
        .find("preload_winfsp()")
        .expect("the mount does not preload WinFsp before initialization");
    let init = source
        .find("winfsp::winfsp_init()")
        .expect("the mount does not initialize WinFsp");
    assert!(
        preload < init,
        "WinFsp must be preloaded before winfsp_init runs"
    );
}

/// The opening tag of the named WiX element, up to its closing `/>`.
fn element<'a>(source: &'a str, name: &str) -> &'a str {
    let open = format!("<{name}");
    let start = source
        .find(&open)
        .unwrap_or_else(|| panic!("no <{name}> element"));
    let rest = &source[start..];
    let end = rest
        .find("/>")
        .unwrap_or_else(|| panic!("<{name}> is not self-closing"));
    &rest[..end]
}

/// The value of an attribute on an element's opening tag.
fn attribute<'a>(element: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let (_, after) = element.split_once(&needle)?;
    Some(after.split_once('"')?.0)
}

/// The auto-mount watcher ran as LocalSystem and started at boot, so a
/// newly inserted disk (or attacker-controlled image) was parsed at SYSTEM
/// integrity without user action (#55). The first fix proposed forcing a
/// low-privilege WinFsp `RunAs`, but WinFsp only offers non-admin accounts
/// that cannot open raw disks. The owner decided auto-mount is triggered
/// locally on demand, like brew: the watcher is opt-in (demand-start and not
/// started during install), while `btrfs mount` and the Mount-Btrfs.ps1
/// shortcuts stay the on-demand paths.
#[test]
fn the_auto_mount_watcher_is_opt_in_and_not_started_by_the_installer() {
    let product = read("installer/Product.wxs");
    let install = element(&product, "ServiceInstall");
    assert_eq!(
        attribute(install, "Name"),
        Some("BtrfsWatcher"),
        "Product.wxs no longer installs the BtrfsWatcher service"
    );
    assert_eq!(
        attribute(install, "Start"),
        Some("demand"),
        "BtrfsWatcher must be demand-start, not auto-start, so inserted disks are not parsed by SYSTEM at boot"
    );

    let control = element(&product, "ServiceControl");
    assert_eq!(
        attribute(control, "Name"),
        Some("BtrfsWatcher"),
        "Product.wxs no longer controls the BtrfsWatcher service"
    );
    let start = attribute(control, "Start");
    assert!(
        !matches!(start, Some(value) if value.contains("install") || value == "both"),
        "the installer starts BtrfsWatcher during install (Start={start:?}), so auto-mount is on by default"
    );

    assert!(
        product.contains("Id=\"MountImgShortcut\"")
            && product.contains("Mount-Btrfs.ps1"),
        "the on-demand Mount as btrfs shortcut is gone"
    );
    let script = read("installer/Mount-Btrfs.ps1");
    assert!(
        script.contains("@('mount', $ImagePath, '--drive', $DriveLetter)")
            && script.contains("& $exePath @args"),
        "Mount-Btrfs.ps1 no longer runs `btrfs mount` on demand"
    );
}

#[test]
fn the_mount_derives_per_entry_security_and_get_security() {
    let source = read("src/mount.rs");
    assert!(
        !source.contains("MOUNT_SECURITY_SDDL"),
        "the mount still uses one constant security descriptor for every entry"
    );
    assert!(
        !source.contains("(A;;GRGX;;;WD)"),
        "the mount still grants every user read and traverse via a constant DACL"
    );
    assert!(
        !source.contains("returned for every path"),
        "the mount still documents one security descriptor for every path"
    );
    assert!(
        source.contains("system.posix_acl_access") || source.contains("POSIX_ACL_ACCESS"),
        "the mount does not read the POSIX ACL xattr"
    );
    assert!(
        source.contains("fn security_sddl_for")
            && source.contains("fn security_sddl_or_fail_closed")
            && source.contains("fn parse_posix_acl"),
        "the mount has no per-inode security policy or fail-closed ACL parser"
    );
    assert!(
        source.contains("fn get_security("),
        "get_security is still the trait default"
    );
    let set_security = source
        .split("fn set_security(")
        .nth(1)
        .expect("set_security exists");
    assert!(
        set_security.contains("STATUS_NOT_SUPPORTED"),
        "set_security still silently accepts and discards the requested descriptor"
    );
    assert!(
        !set_security.contains("No security descriptors are stored"),
        "set_security still documents discard-and-accept"
    );
    assert!(
        source.contains("copy_nonoverlapping"),
        "security descriptor bytes are not copied into the caller's buffer"
    );
}

#[test]
fn the_handle_operations_revalidate_captured_identity() {
    let source = read("src/mount.rs");
    for required in [
        "struct EntryIdentity",
        "fn entry_identity",
        "fn truncate_target",
        "fn check_delete_identity",
        "fn delete_identity",
        "fn rename_identity",
        "fn refresh_target",
        "delete_pending",
    ] {
        assert!(
            source.contains(required),
            "the handle path lacks {required}"
        );
    }
    for forbidden in [
        "m.truncate(&path",
        "m.delete(&path",
        "m.check_delete(&path",
        "m.rename(&old_path",
    ] {
        assert!(
            !source.contains(forbidden),
            "a callback still resolves the target by path via {forbidden}"
        );
    }
    let cleanup = source
        .split("fn cleanup(")
        .nth(1)
        .expect("cleanup exists");
    assert!(
        cleanup.contains("delete_pending") && cleanup.contains("delete_identity"),
        "cleanup does not honour the tracked delete disposition and captured identity"
    );
}

#[test]
fn installer_invokes_powershell_by_its_absolute_system_path() {
    let product = read("installer/Product.wxs");
    let powershell_lines: Vec<&str> = product
        .lines()
        .filter(|line| !line.trim_start().starts_with("<!--"))
        .filter(|line| line.contains("powershell.exe"))
        .collect();
    assert_eq!(
        powershell_lines.len(),
        2,
        "Product.wxs should invoke PowerShell from exactly the context-menu verb and the Start Menu shortcut"
    );
    for line in &powershell_lines {
        assert!(
            line.contains("[WindowsFolder]System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
            "PowerShell is resolved through PATH instead of its full System32 path: {line}"
        );
    }
    let context_command = product
        .lines()
        .find(|line| line.contains("-File &quot;[INSTALLFOLDER]Mount-Btrfs.ps1&quot; &quot;%1&quot;"))
        .expect("Product.wxs has the .img context-menu command");
    assert!(
        context_command.contains("-NoProfile"),
        "the context-menu command does not pass -NoProfile: {context_command}"
    );
    let shortcut_target = product
        .lines()
        .find(|line| line.trim_start().starts_with("Target="))
        .expect("Product.wxs has the Start Menu shortcut target");
    assert!(
        shortcut_target.contains("[WindowsFolder]System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
        "the shortcut target resolves PowerShell through PATH: {shortcut_target}"
    );
    let shortcut_arguments = product
        .lines()
        .find(|line| line.contains("-NoExit") && line.contains("Mount-Btrfs.ps1"))
        .expect("Product.wxs has the Start Menu shortcut arguments");
    assert!(
        shortcut_arguments.contains("-NoProfile"),
        "the shortcut arguments do not pass -NoProfile: {shortcut_arguments}"
    );
    assert!(
        !product.contains("Target=\"powershell.exe\"")
            && !product.contains("Value=\"powershell.exe"),
        "Product.wxs still names bare powershell.exe"
    );
}

#[test]
fn mount_script_does_not_resolve_btrfs_exe_through_path() {
    let script = read("installer/Mount-Btrfs.ps1");
    assert!(
        !script.to_lowercase().contains("get-command"),
        "Mount-Btrfs.ps1 still resolves btrfs.exe through PATH"
    );
    assert!(
        script.contains("[string]$BtrfsExe"),
        "Mount-Btrfs.ps1 has no explicit -BtrfsExe dev override to replace the PATH fallback"
    );
    assert!(
        script.contains("$exeNextToScript = Join-Path $scriptDir 'btrfs.exe'"),
        "Mount-Btrfs.ps1 does not resolve btrfs.exe next to itself"
    );
    assert!(
        script.contains("Write-Error") && script.contains("exit 1"),
        "Mount-Btrfs.ps1 does not fail closed when the bundled btrfs.exe is missing"
    );
}

#[test]
fn persistent_acls_are_not_advertised_when_changes_cannot_be_stored() {
    let source = read("src/mount.rs");
    assert!(
        !source.contains(".persistent_acls(true)"),
        "the mount advertises persistent_acls although set_security refuses to store a DACL"
    );
}

#[test]
fn the_service_gets_an_explicit_restrictive_sddl() {
    let product = read("installer/Product.wxs");
    let service = element(&product, "ServiceInstall");
    assert_eq!(
        attribute(service, "Name"),
        Some("BtrfsWatcher"),
        "Product.wxs no longer installs BtrfsWatcher"
    );
    let sddl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";
    assert!(
        product.contains(sddl),
        "Product.wxs does not set the restrictive service SDDL {sddl}"
    );
    assert!(
        !product.contains("D:P(A;;GA;;;WD)"),
        "Product.wxs still grants Everyone access to a service"
    );
    assert!(
        product.contains("sc.exe sdset BtrfsWatcher"),
        "the installer does not apply the service SDDL with sc.exe sdset"
    );
    assert!(
        product.contains("Id=\"SetBtrfsWatcherServiceSddl\""),
        "Product.wxs has no custom action applying the service SDDL"
    );
    let sequence = product
        .split_once("<InstallExecuteSequence>")
        .expect("Product.wxs has no InstallExecuteSequence for the service SDDL")
        .1;
    let custom = sequence
        .split_once("Action=\"SetBtrfsWatcherServiceSddl\"")
        .expect("the service SDDL custom action is not scheduled")
        .0;
    assert!(
        custom.contains("After=\"InstallServices\""),
        "the service SDDL custom action must run after the service is installed"
    );
}

#[test]
fn the_installer_signer_check_is_anchored_to_the_organization_rdn() {
    let build = read("installer/build.ps1");
    assert!(
        !build.contains("'O=\"?Navimatics'"),
        "build.ps1 still uses the unanchored signer prefix regex"
    );
    let strict = r##"(?:^|,\s*)O="?Navimatics(?=[\s,"]|$)[^,"]*"?(?:,|$)"##;
    assert!(
        build.contains(strict),
        "build.ps1 does not match Navimatics only as the complete O RDN: {strict}"
    );
    assert!(
        build.contains("-notmatch"),
        "build.ps1 does not apply the signer regex"
    );
}

#[test]
fn metadata_rounding_uses_checked_arithmetic() {
    let source = read("src/mount.rs");
    assert!(
        !source.contains(".next_multiple_of(4096)"),
        "untrusted metadata still reaches an unchecked next_multiple_of that panics on overflow"
    );
    assert!(
        source.contains("checked_next_multiple_of(4096)"),
        "the allocation-size rounding does not use checked_next_multiple_of"
    );
}

#[test]
fn cli_write_bounds_stdin_reads() {
    use std::fs::File;
    use std::process::{Command, Stdio};

    let path = std::env::temp_dir().join(format!("btrfs-stdin-bound-{}.bin", std::process::id()));
    let file = File::create(&path).expect("create sparse stdin input");
    file.set_len(64 * 1024 * 1024 + 1).expect("size sparse input");
    drop(file);
    let input = File::open(&path).expect("open sparse stdin input");
    let out = Command::new(env!("CARGO_BIN_EXE_btrfs"))
        .args(["write", "/missing.img", "/x"])
        .stdin(Stdio::from(input))
        .output()
        .expect("run btrfs write");
    let _ = std::fs::remove_file(&path);
    assert!(!out.status.success(), "btrfs write unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&out.stderr).to_lowercase();
    assert!(
        stderr.contains("stdin") && (stderr.contains("limit") || stderr.contains("bound") || stderr.contains("large")),
        "btrfs write did not refuse stdin over its bound before opening the image: {stderr}"
    );
}

/// The opt-in BtrfsWatcher stays a long-lived LocalSystem service (option 4
/// baseline), so its privileged handle/launcher actions stay in that process.
/// The untrusted Btrfs parser then runs in a separate lower-privilege process:
/// the launcher-spawned helper opens the raw disk handle while privileged and
/// delegates it to the restricted parser child (option 1, #68).
#[test]
fn the_launcher_mount_delegates_parsing_to_a_low_privilege_process() {
    let product = read("installer/Product.wxs");
    let command_line = product
        .split_once("Name=\"CommandLine\"")
        .expect("Product.wxs has a launcher CommandLine")
        .1
        .split_once("Value=\"")
        .expect("the launcher CommandLine has a Value")
        .1
        .split_once('"')
        .expect("the launcher CommandLine is quoted")
        .0;
    assert!(
        command_line.contains("--delegate"),
        "the WinFsp.Launcher mount command line does not delegate parsing to the low-privilege parser: {command_line}"
    );

    let source = read("src/lowpriv.rs");
    for required in [
        "CreateRestrictedToken",
        "DISABLE_MAX_PRIVILEGE",
        "CreateWellKnownSid",
        "WinWorldSid",
        "WinBuiltinUsersSid",
        "TokenGroups",
        "CopySid",
        "CreateProcessAsUserW",
        "DETACHED_PROCESS",
        "SetHandleInformation",
        "HANDLE_FLAG_INHERIT",
        "WaitForSingleObject",
        "GetExitCodeProcess",
        "DefineDosDeviceW",
        "SetNamedSecurityInfoW",
    ] {
        assert!(
            source.contains(required),
            "the low-privilege helper lacks {required}"
        );
    }
    assert!(
        !source.contains("WinBuiltinAdministratorsSid"),
        "the restricted parser's second access check still includes BUILTIN\\Administrators (#74)"
    );
    let validation = read("scripts/validate-delegated-mount.ps1");
    assert!(
        validation.contains("S-1-5-32-544")
            && validation.contains("S-1-5-18")
            && validation.contains("parser child restricting SIDs still include"),
        "the Windows runtime validation does not deny the parser Administrators-only access or assert its restricting SIDs exclude S-1-5-32-544"
    );
    assert!(
        !source.contains("Mount::open("),
        "the privileged helper parses Btrfs in-process instead of delegating to the parser child"
    );
    let mount_source = read("src/mount.rs");
    assert!(
        mount_source.contains("pub fn open_source("),
        "Mount has no source-based opener for the inherited raw-disk handle"
    );
    assert!(
        mount_source.contains("struct HandleSource") || read("src/lowpriv.rs").contains("struct HandleSource"),
        "the parser cannot read the inherited raw-disk handle"
    );
    let main = read("src/main.rs");
    assert!(
        main.contains("delegated_handle"),
        "the CLI has no hidden inherited-handle parser mode"
    );
}

#[test]
fn the_watcher_baseline_residual_risk_is_documented() {
    let readme = read("README.md");
    assert!(
        readme.contains("option 4") || readme.contains("Option 4"),
        "README does not record option 4 as the watcher baseline"
    );
    assert!(
        readme.to_lowercase().contains("residual risk"),
        "README does not document the watcher LocalSystem residual risk"
    );
    assert!(
        readme.contains("lower-privilege") || readme.contains("low-privilege"),
        "README does not describe the low-privilege parser process"
    );
    let product = read("installer/Product.wxs");
    let install = element(&product, "ServiceInstall");
    assert_eq!(
        attribute(install, "Account"),
        Some("LocalSystem"),
        "the watcher baseline must remain the opt-in LocalSystem service"
    );
}

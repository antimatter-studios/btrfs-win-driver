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

/// The access-rights field of every allow ACE for `sid` in an SDDL DACL.
fn rights_for<'a>(sddl: &'a str, sid: &str) -> Vec<&'a str> {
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
fn the_mount_reports_a_security_descriptor_that_limits_writes() {
    let source = read("src/mount.rs");
    let sddl = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;WD)";
    assert!(
        source.contains(sddl),
        "the mount does not define the security descriptor {sddl}"
    );
    assert!(
        !source.contains("sz_security_descriptor: 0"),
        "get_security_by_name still reports no security descriptor"
    );
    assert!(
        rights_for(sddl, "WD")
            .iter()
            .all(|rights| !rights.contains('W')
                && !rights.contains('D')
                && *rights != "GA"
                && *rights != "GW"),
        "Everyone is still granted write or delete rights: {sddl}"
    );
    assert_eq!(
        rights_for(sddl, "SY"),
        vec!["GA"],
        "SYSTEM must keep full access"
    );
    assert_eq!(
        rights_for(sddl, "BA"),
        vec!["GA"],
        "administrators must keep full access"
    );
    assert!(
        source.contains("copy_nonoverlapping"),
        "get_security_by_name does not copy the descriptor into the caller's buffer"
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

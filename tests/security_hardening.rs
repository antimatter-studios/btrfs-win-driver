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

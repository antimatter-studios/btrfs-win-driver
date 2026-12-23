//! `chore siblings` reaches every pin the workflows' own checkouts reach.
//!
//! A pin may be a commit that no branch or tag holds any more: a pull
//! request's head stops being on its branch once that is rebased. A clone does
//! not bring such a commit, and the server gives it only when asked for it by
//! name. These checks run the task's own script, read out of `chores.yml`,
//! against local repositories; they need sh and git, but no network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The siblings, and the prefix of each one's pins in `chores.yml`.
const SIBLINGS: [(&str, &str); 5] = [
    ("rust-fs-core", "FS_CORE"),
    ("rust-fs-btrfs", "FS_BTRFS"),
    ("winfsp-fs-skeleton", "SKELETON"),
    ("fs-windows-test-harness", "HARNESS"),
    ("winfsp-rs", "WINFSP_RS"),
];

/// The script of the `siblings` task, as `chores.yml` has it.
fn task() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("chores.yml");
    let text = fs::read_to_string(&path).expect("read chores.yml");
    let script: Vec<&str> = text
        .lines()
        .skip_while(|line| *line != "  siblings:")
        .skip_while(|line| line.trim() != "- |")
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("        "))
        .collect();
    assert!(!script.is_empty(), "chores.yml has no siblings script");
    script.join("\n")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", said(&out));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn said(out: &Output) -> String {
    let text = [out.stdout.as_slice(), out.stderr.as_slice()].concat();
    String::from_utf8_lossy(&text).into_owned()
}

struct Family {
    dir: PathBuf,
    /// The commit tagged `v1`, which `main` also holds.
    tagged: String,
    /// A commit that was on a branch until the branch was rebased.
    orphan: String,
}

/// One published repository that stands in for every sibling, and an empty
/// place to check them out in.
fn family(name: &str) -> Family {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("siblings-{name}"));
    let _ = fs::remove_dir_all(&dir);
    let published = dir.join("published");
    fs::create_dir_all(&published).expect("create the published repository");
    fs::create_dir_all(dir.join("work/driver")).expect("create the driver's directory");
    git(&published, &["init", "--quiet"]);
    git(&published, &["checkout", "--quiet", "-b", "main"]);
    // As GitHub does: any commit it still has can be asked for by name.
    git(
        &published,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    git(
        &published,
        &["commit", "--quiet", "--allow-empty", "-m", "first"],
    );
    git(&published, &["tag", "v1"]);
    let tagged = git(&published, &["rev-parse", "HEAD"]);
    git(&published, &["checkout", "--quiet", "-b", "feature"]);
    git(
        &published,
        &["commit", "--quiet", "--allow-empty", "-m", "pinned"],
    );
    let orphan = git(&published, &["rev-parse", "HEAD"]);
    git(
        &published,
        &[
            "commit",
            "--quiet",
            "--amend",
            "--allow-empty",
            "-m",
            "rebased",
        ],
    );
    git(&published, &["checkout", "--quiet", "main"]);
    assert_eq!(
        git(&published, &["for-each-ref", "--contains", &orphan]),
        "",
        "the pinned commit is still on a branch or tag, so this proves nothing"
    );
    Family {
        dir,
        tagged,
        orphan,
    }
}

/// Runs the task with every sibling pinned to `pin`.
fn siblings(family: &Family, pin: &str) -> Output {
    let url = format!("file://{}", family.dir.join("published").display());
    let mut script = task();
    for (_, prefix) in SIBLINGS {
        script = script
            .replace(&format!("{{{{.{prefix}_URL}}}}"), &url)
            .replace(&format!("{{{{.{prefix}_REF}}}}"), pin);
    }
    assert!(!script.contains("{{"), "a pin was not filled in:\n{script}");
    Command::new("sh")
        .args(["-c", &script])
        .current_dir(family.dir.join("work/driver"))
        .output()
        .expect("run sh")
}

fn assert_all_at(family: &Family, commit: &str, out: &Output) {
    assert!(out.status.success(), "chore siblings failed: {}", said(out));
    for (name, _) in SIBLINGS {
        let head = git(&family.dir.join("work").join(name), &["rev-parse", "HEAD"]);
        assert_eq!(head, commit, "{name} is not at its pin: {}", said(out));
    }
}

#[test]
fn a_new_checkout_reaches_a_commit_no_branch_holds() {
    let family = family("new");
    let out = siblings(&family, &family.orphan);
    assert_all_at(&family, &family.orphan, &out);
}

#[test]
fn an_existing_checkout_moves_to_a_commit_no_branch_holds() {
    let family = family("existing");
    let out = siblings(&family, "v1");
    assert_all_at(&family, &family.tagged, &out);
    let out = siblings(&family, &family.orphan);
    assert_all_at(&family, &family.orphan, &out);
}

#[test]
fn a_tag_is_still_a_pin() {
    let family = family("tag");
    for _ in 0..2 {
        let out = siblings(&family, "v1");
        assert_all_at(&family, &family.tagged, &out);
    }
}

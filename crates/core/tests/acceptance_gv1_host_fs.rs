//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 1):
//! the host file system helpers behind design D3.
//!
//! - 3.1: the platform identity is the owner of a file it creates in
//!   `data_dir`; the probe file never stays behind (also not on repeated
//!   calls), and a missing / unusable directory is an error, never a guess;
//! - 3.2: private directories are created `0700` at every level;
//! - 3.3: tightening an existing directory never follows a symlink, never
//!   touches files or directories of another owner, and only removes
//!   group / other bits.

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use agents_core::host_fs::{
    HostIdentity, MakePrivate, PRIVATE_DIR_MODE, create_private_dir_all, make_private,
    process_identity,
};

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().mode() & 0o7777
}

fn chmod(p: &Path, m: u32) {
    fs::set_permissions(p, Permissions::from_mode(m)).unwrap();
}

fn my_uid(dir: &Path) -> u32 {
    let probe = dir.join("acc-owner-probe");
    fs::write(&probe, "x").unwrap();
    let uid = fs::metadata(&probe).unwrap().uid();
    fs::remove_file(&probe).unwrap();
    uid
}

#[test]
fn private_mode_is_0700() {
    assert_eq!(PRIVATE_DIR_MODE, 0o700);
}

#[test]
fn identity_matches_files_this_process_creates_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mine");
    fs::write(&file, "x").unwrap();
    let meta = fs::metadata(&file).unwrap();
    fs::remove_file(&file).unwrap();

    for _ in 0..3 {
        let id = process_identity(dir.path()).unwrap();
        assert_eq!(
            id,
            HostIdentity {
                uid: meta.uid(),
                gid: meta.gid()
            }
        );
    }
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no probe file may remain in data_dir"
    );
}

#[test]
fn identity_of_an_unusable_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(process_identity(&dir.path().join("missing")).is_err());
    let file = dir.path().join("plain-file");
    fs::write(&file, "x").unwrap();
    assert!(process_identity(&file).is_err());
}

/// A read-only directory cannot hold the probe: an error, not a fallback
/// identity (skipped as root, who can write anyway).
#[test]
fn identity_in_a_read_only_directory_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let ro = dir.path().join("ro");
    fs::create_dir(&ro).unwrap();
    chmod(&ro, 0o500);
    if my_uid(dir.path()) != 0 {
        assert!(process_identity(&ro).is_err());
    }
    chmod(&ro, 0o700);
    assert_eq!(fs::read_dir(&ro).unwrap().count(), 0);
}

#[test]
fn identity_parse_rejects_anything_but_numeric_uid_gid() {
    assert_eq!(
        HostIdentity::parse("1000:1000"),
        Some(HostIdentity {
            uid: 1000,
            gid: 1000
        })
    );
    for bad in [
        "",
        ":",
        "root",
        "root:root",
        "1000",
        "1000:",
        ":1000",
        "1000:1000:1",
        "-1:0",
        "1.5:2",
        "0x10:1",
        "4294967296:1",
    ] {
        assert_eq!(HostIdentity::parse(bad), None, "{bad:?}");
    }
    assert!(HostIdentity::parse("0:1000").unwrap().is_root());
    assert!(!HostIdentity::parse("1000:0").unwrap().is_root());
}

#[test]
fn every_created_level_is_0700_and_existing_parents_are_not_changed() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("existing");
    fs::create_dir(&parent).unwrap();
    chmod(&parent, 0o755);
    let leaf = parent.join("tenants/t/agents/a/workspace");
    create_private_dir_all(&leaf).unwrap();
    for p in leaf.ancestors().take(5) {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
    // Only directories it created are affected.
    assert_eq!(mode(&parent), 0o755);
    create_private_dir_all(&leaf).unwrap();
    assert_eq!(mode(&leaf), 0o700);
}

#[test]
fn group_or_other_bits_of_any_kind_are_removed() {
    let root = tempfile::tempdir().unwrap();
    let uid = my_uid(root.path());
    for m in [0o777, 0o755, 0o750, 0o705, 0o701, 0o710, 0o770, 0o1777] {
        let d = root.path().join(format!("d{m:o}"));
        fs::create_dir(&d).unwrap();
        chmod(&d, m);
        assert_eq!(
            make_private(&d, uid).unwrap(),
            MakePrivate::Changed,
            "{m:o}"
        );
        assert_eq!(mode(&d) & 0o777, 0o700, "{m:o}");
    }
    // Already private (possibly stricter than 0700): left as is.
    for m in [0o700, 0o500] {
        let d = root.path().join(format!("p{m:o}"));
        fs::create_dir(&d).unwrap();
        chmod(&d, m);
        assert_eq!(
            make_private(&d, uid).unwrap(),
            MakePrivate::AlreadyPrivate,
            "{m:o}"
        );
        assert_eq!(mode(&d), m, "{m:o}");
        chmod(&d, 0o700);
    }
}

#[test]
fn symlinks_to_directories_and_files_are_never_followed() {
    let root = tempfile::tempdir().unwrap();
    let uid = my_uid(root.path());
    let target_dir = root.path().join("outside-dir");
    fs::create_dir(&target_dir).unwrap();
    chmod(&target_dir, 0o777);
    let target_file = root.path().join("outside-file");
    fs::write(&target_file, "secret").unwrap();
    chmod(&target_file, 0o666);

    let link_dir = root.path().join("link-dir");
    let link_file = root.path().join("link-file");
    let dangling = root.path().join("dangling");
    symlink(&target_dir, &link_dir).unwrap();
    symlink(&target_file, &link_file).unwrap();
    symlink(root.path().join("nowhere"), &dangling).unwrap();

    for l in [&link_dir, &link_file, &dangling] {
        assert_eq!(
            make_private(l, uid).unwrap(),
            MakePrivate::NotADirectory,
            "{}",
            l.display()
        );
        assert!(fs::symlink_metadata(l).unwrap().file_type().is_symlink());
    }
    assert_eq!(mode(&target_dir), 0o777);
    assert_eq!(mode(&target_file), 0o666);
    assert!(!root.path().join("nowhere").exists());
}

#[test]
fn a_directory_owned_by_someone_else_is_not_touched() {
    let root = tempfile::tempdir().unwrap();
    let uid = my_uid(root.path());
    let d = root.path().join("d");
    fs::create_dir(&d).unwrap();
    chmod(&d, 0o777);
    for other in [uid.wrapping_add(1), uid.wrapping_sub(1), 0, 65534] {
        if other == uid {
            continue;
        }
        assert_eq!(
            make_private(&d, other).unwrap(),
            MakePrivate::ForeignOwner,
            "{other}"
        );
        assert_eq!(mode(&d), 0o777);
    }
}

#[test]
fn files_and_missing_paths_are_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let uid = my_uid(root.path());
    let f = root.path().join("f");
    fs::write(&f, "x").unwrap();
    chmod(&f, 0o777);
    assert_eq!(make_private(&f, uid).unwrap(), MakePrivate::NotADirectory);
    assert_eq!(mode(&f), 0o777);
    let missing = root.path().join("missing");
    assert_eq!(
        make_private(&missing, uid).unwrap(),
        MakePrivate::NotADirectory
    );
    assert!(!missing.exists());
}

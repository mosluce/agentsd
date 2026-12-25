//! Host file system helpers for the platform's private directories
//! (gvisor-sandbox design D3).
//!
//! Tenant data on the host (`<data_dir>/tenants/...`) must only be readable
//! and writable by the platform's own user. These helpers create such
//! directories with mode `0700`, find out which uid/gid the platform runs as
//! without `unsafe` or extra crates, and tighten the mode of an existing
//! directory without following symlinks.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

/// Mode of every platform-private directory.
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// A numeric host identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostIdentity {
    pub uid: u32,
    pub gid: u32,
}

impl HostIdentity {
    pub fn is_root(self) -> bool {
        self.uid == 0
    }

    /// Parse `uid:gid` (both numeric). `u32::MAX` is refused for either
    /// part: to `chown` it means "leave unchanged", so it is not a usable
    /// identity.
    pub fn parse(s: &str) -> Option<Self> {
        let (uid, gid) = s.split_once(':')?;
        let uid: u32 = uid.trim().parse().ok()?;
        let gid: u32 = gid.trim().parse().ok()?;
        if uid == u32::MAX || gid == u32::MAX {
            return None;
        }
        Some(Self { uid, gid })
    }
}

impl std::fmt::Display for HostIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.uid, self.gid)
    }
}

/// The effective uid/gid of this process, read from the owner of a file it
/// creates in `dir` (a new file is owned by the creating process's effective
/// uid, and by its effective gid unless `dir` is setgid or on a file system
/// with BSD group semantics, in which case the directory's group is what new
/// files get anyway). The probe file is removed again.
pub fn process_identity(dir: &Path) -> io::Result<HostIdentity> {
    let name = format!(".identity-probe-{}", uuid::Uuid::new_v4().simple());
    let path = dir.join(name);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let meta = file.metadata();
    drop(file);
    let removed = fs::remove_file(&path);
    let meta = meta?;
    removed?;
    Ok(HostIdentity {
        uid: meta.uid(),
        gid: meta.gid(),
    })
}

/// `create_dir_all` where every directory created is mode `0700` (subject to
/// the umask, which can only remove bits). Existing directories are left as
/// they are; see [`make_private`].
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(path)
}

/// What [`make_private`] did with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MakePrivate {
    /// The mode was changed to `0700`.
    Changed,
    /// The directory already had no group / other permission bits.
    AlreadyPrivate,
    /// Not touched: the path is a symlink, not a directory, or missing.
    NotADirectory,
    /// Not touched: the directory is owned by another uid.
    ForeignOwner,
}

/// Set an existing directory's mode to `0700` if it grants any permission to
/// group or others, but only if it is a real directory (never a symlink or
/// what a symlink points to) owned by `owner`.
///
/// Race-free with respect to the path being swapped for a symlink: the
/// directory is opened, the opened file is checked to be the same inode the
/// `lstat` saw, and the mode is changed through the open file (`fchmod`).
pub fn make_private(path: &Path, owner: u32) -> io::Result<MakePrivate> {
    let before = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(MakePrivate::NotADirectory),
        Err(e) => return Err(e),
    };
    if !before.file_type().is_dir() {
        return Ok(MakePrivate::NotADirectory);
    }
    if before.uid() != owner {
        return Ok(MakePrivate::ForeignOwner);
    }
    let dir = match File::open(path) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && before.mode() & 0o400 == 0 => {
            // The owner itself lacks read permission (e.g. mode 0377), so the
            // directory cannot be opened for `fchmod`. Fall back to a path
            // based chmod, re-checking right before that the path is still
            // the same platform-owned directory. The tenant layout levels
            // this is used for live in directories only the platform can
            // write, so the path cannot be swapped by a sandbox.
            return chmod_unreadable_owned_dir(path, &before, owner);
        }
        Err(e) => return Err(e),
    };
    let meta = dir.metadata()?;
    if meta.dev() != before.dev() || meta.ino() != before.ino() || !meta.is_dir() {
        // Replaced between lstat and open: leave whatever it is now alone.
        return Ok(MakePrivate::NotADirectory);
    }
    if meta.uid() != owner {
        return Ok(MakePrivate::ForeignOwner);
    }
    if meta.mode() & 0o077 == 0 {
        return Ok(MakePrivate::AlreadyPrivate);
    }
    dir.set_permissions(Permissions::from_mode(PRIVATE_DIR_MODE))?;
    Ok(MakePrivate::Changed)
}

fn chmod_unreadable_owned_dir(
    path: &Path,
    before: &fs::Metadata,
    owner: u32,
) -> io::Result<MakePrivate> {
    let again = fs::symlink_metadata(path)?;
    if !again.file_type().is_dir() || again.dev() != before.dev() || again.ino() != before.ino() {
        return Ok(MakePrivate::NotADirectory);
    }
    if again.uid() != owner {
        return Ok(MakePrivate::ForeignOwner);
    }
    fs::set_permissions(path, Permissions::from_mode(PRIVATE_DIR_MODE))?;
    Ok(MakePrivate::Changed)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    #[test]
    fn identity_is_the_owner_of_new_files_and_the_probe_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let id = process_identity(dir.path()).unwrap();
        let meta = fs::metadata(dir.path()).unwrap();
        // The test process created the temp dir itself.
        assert_eq!(id.uid, meta.uid());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn identity_probe_fails_on_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(process_identity(&dir.path().join("missing")).is_err());
    }

    #[test]
    fn parse_and_display() {
        let id = HostIdentity::parse("1000:1001").unwrap();
        assert_eq!(
            id,
            HostIdentity {
                uid: 1000,
                gid: 1001
            }
        );
        assert_eq!(id.to_string(), "1000:1001");
        assert!(!id.is_root());
        assert!(HostIdentity::parse("0:0").unwrap().is_root());
        for bad in ["agent", "1000", "1000:", ":1", "a:b", "-1:2"] {
            assert_eq!(HostIdentity::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn private_dirs_are_created_0700_at_every_level() {
        let root = tempfile::tempdir().unwrap();
        let leaf = root.path().join("a/b/c");
        create_private_dir_all(&leaf).unwrap();
        for p in ["a", "a/b", "a/b/c"] {
            assert_eq!(mode(&root.path().join(p)), 0o700, "{p}");
        }
        // Idempotent.
        create_private_dir_all(&leaf).unwrap();
    }

    #[test]
    fn make_private_tightens_only_owned_real_directories() {
        let root = tempfile::tempdir().unwrap();
        let uid = fs::metadata(root.path()).unwrap().uid();
        let open = root.path().join("open");
        fs::create_dir(&open).unwrap();
        fs::set_permissions(&open, Permissions::from_mode(0o777)).unwrap();
        assert_eq!(make_private(&open, uid).unwrap(), MakePrivate::Changed);
        assert_eq!(mode(&open), 0o700);
        assert_eq!(
            make_private(&open, uid).unwrap(),
            MakePrivate::AlreadyPrivate
        );

        // Another owner (as seen by the caller): untouched.
        fs::set_permissions(&open, Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            make_private(&open, uid.wrapping_add(1)).unwrap(),
            MakePrivate::ForeignOwner
        );
        assert_eq!(mode(&open), 0o755);

        // A symlink to a directory: neither the link nor its target change.
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o777)).unwrap();
        let link = root.path().join("link");
        symlink(&target, &link).unwrap();
        assert_eq!(
            make_private(&link, uid).unwrap(),
            MakePrivate::NotADirectory
        );
        assert_eq!(mode(&target), 0o777);

        // Files and missing paths.
        let file = root.path().join("f");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            make_private(&file, uid).unwrap(),
            MakePrivate::NotADirectory
        );
        assert_eq!(mode(&file), 0o666);
        assert_eq!(
            make_private(&root.path().join("missing"), uid).unwrap(),
            MakePrivate::NotADirectory
        );
    }
}

//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 2),
//! task 3.3 / spec "主機上的其他使用者": after the startup convergence no
//! level of the tenant layout (`tenants`, `<tenant>`, `agents`, `<agent>`,
//! `workspace`) owned by the platform grants any access to group or others,
//! whatever odd mode an earlier version or an operator left on it:
//!
//! - world-writable directories with the sticky or setgid bit;
//! - directories that are open to others but not readable by their owner
//!   (the walk cannot open them for reading, yet they must still be closed);
//! - special files (FIFOs) in the layout do not hang or break the walk, and
//!   are left as they are.

use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use agents_tenancy::converge_tenant_permissions;

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().mode() & 0o7777
}

fn chmod(p: &Path, m: u32) {
    fs::set_permissions(p, Permissions::from_mode(m)).unwrap();
}

struct Layout {
    _root: tempfile::TempDir,
    data: PathBuf,
    uid: u32,
}

fn layout() -> Layout {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    fs::create_dir(&data).unwrap();
    chmod(&data, 0o700);
    let uid = fs::metadata(&data).unwrap().uid();
    Layout {
        _root: root,
        data,
        uid,
    }
}

/// Creates `tenants/<t>/agents/<a>/workspace` with every level `0700`.
fn agent(data: &Path, t: &str, a: &str) -> PathBuf {
    let ws = data
        .join("tenants")
        .join(t)
        .join("agents")
        .join(a)
        .join("workspace");
    fs::create_dir_all(&ws).unwrap();
    for p in ws.ancestors().take(5) {
        chmod(p, 0o700);
    }
    ws
}

/// Restores owner rwx below `dir` so the temp dir can be removed.
fn restore(dir: &Path) {
    let _ = Command::new("chmod")
        .args(["-R", "u+rwx"])
        .arg(dir)
        .status();
}

/// World-writable directories with special bits (sticky `/tmp`-style,
/// setgid) at every level end up exactly `0700`.
#[test]
fn world_writable_dirs_with_special_bits_become_0700() {
    let l = layout();
    let ws = agent(&l.data, "t", "a");
    let levels: Vec<PathBuf> = ws.ancestors().take(5).map(Path::to_path_buf).collect();
    for (p, m) in levels.iter().zip([0o1777, 0o2777, 0o3777, 0o2775, 0o1755]) {
        chmod(p, m);
    }

    let report = converge_tenant_permissions(&l.data, l.uid);

    for p in &levels {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
    assert_eq!(report.errors, 0, "{report:?}");
}

/// A workspace that grants access to others but not read access to its
/// owner must still end up private: the convergence must not depend on
/// opening it for reading to change its mode (the platform owns it, so a
/// `chmod` succeeds). Rare in practice, but such a directory is exactly
/// what spec "主機上的其他使用者" forbids, and the walk only logs an error.
#[test]
fn open_dirs_unreadable_by_their_owner_are_still_closed() {
    let l = layout();
    let ws_a = agent(&l.data, "t", "a");
    let ws_b = agent(&l.data, "t", "b");
    // Owner: write + search, no read. Others: everything.
    chmod(&ws_a, 0o377);
    chmod(&ws_b, 0o333);

    let report = converge_tenant_permissions(&l.data, l.uid);
    let (ma, mb) = (mode(&ws_a), mode(&ws_b));
    restore(&l.data);

    assert_eq!(ma & 0o077, 0, "workspace a left at {ma:o} ({report:?})");
    assert_eq!(mb & 0o077, 0, "workspace b left at {mb:o} ({report:?})");
}

/// A FIFO where a tenant, agent or workspace directory is expected must not
/// block startup (it is never opened) and is left unchanged; the real
/// directories next to it are still converged.
#[test]
fn fifos_in_the_layout_do_not_hang_and_are_left_alone() {
    let l = layout();
    let ws = agent(&l.data, "t", "a");
    for p in ws.ancestors().take(5) {
        chmod(p, 0o755);
    }
    let tenants = l.data.join("tenants");
    fs::create_dir(tenants.join("t/agents/a2")).unwrap();
    let fifos = [
        tenants.join("fifo-tenant"),
        tenants.join("t/agents/fifo-agent"),
        tenants.join("t/agents/a2/workspace"),
    ];
    for f in &fifos {
        let ok = Command::new("mkfifo")
            .arg("-m")
            .arg("666")
            .arg(f)
            .status()
            .unwrap();
        assert!(ok.success());
    }

    let (tx, rx) = mpsc::channel();
    let (data, uid) = (l.data.clone(), l.uid);
    std::thread::spawn(move || {
        let _ = tx.send(converge_tenant_permissions(&data, uid));
    });
    let report = rx
        .recv_timeout(Duration::from_secs(20))
        .expect("convergence must not block on a FIFO");

    for f in &fifos {
        assert!(
            fs::symlink_metadata(f).unwrap().file_type().is_fifo(),
            "{}",
            f.display()
        );
        assert_eq!(mode(f) & 0o777, 0o666, "{}", f.display());
    }
    for p in ws.ancestors().take(5) {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
    assert_eq!(report.errors, 0, "{report:?}");
}

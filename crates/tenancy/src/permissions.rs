//! Converging the mode of existing tenant directories to `0700`
//! (gvisor-sandbox design D3, task 3.3).
//!
//! Earlier versions made each workspace `0777` (so a container running as a
//! different uid could write it) and created the levels above it with the
//! default `0755`. At startup the platform tightens every directory of the
//! layout
//!
//! ```text
//! <data_dir>/tenants
//! <data_dir>/tenants/<tenant>
//! <data_dir>/tenants/<tenant>/agents
//! <data_dir>/tenants/<tenant>/agents/<agent>
//! <data_dir>/tenants/<tenant>/agents/<agent>/workspace
//! ```
//!
//! to `0700`. The walk never follows a symlink, only touches and descends
//! into directories owned by the platform's uid, and never enters a
//! workspace (its contents belong to the agent). A platform running as root
//! also tightens a workspace it handed to the container user (only the
//! workspace directory itself; its parents are root-owned and `0700`).

use std::io;
use std::path::Path;

use agents_core::host_fs::{MakePrivate, make_private};

/// What [`converge_tenant_permissions`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConvergeReport {
    /// Directories whose mode was changed to `0700`.
    pub changed: usize,
    /// Directories skipped because another uid owns them.
    pub foreign: usize,
    /// Paths that could not be inspected or changed (logged).
    pub errors: usize,
}

/// Tighten the tenant directories under `data_dir` owned by `owner` (the
/// platform's uid) to `0700`; see the module documentation. A missing
/// `tenants` directory is fine.
pub fn converge_tenant_permissions(data_dir: &Path, owner: u32) -> ConvergeReport {
    let mut report = ConvergeReport::default();
    let tenants = data_dir.join("tenants");
    if !visit(&tenants, owner, &mut report) {
        return report;
    }
    for tenant in children(&tenants, &mut report) {
        if !visit(&tenant, owner, &mut report) {
            continue;
        }
        let agents = tenant.join("agents");
        if !visit(&agents, owner, &mut report) {
            continue;
        }
        for agent in children(&agents, &mut report) {
            if visit(&agent, owner, &mut report) {
                // A platform running as root hands each workspace to the
                // (non-root) container user, so a foreign workspace owner is
                // expected there and not reported. Root may still tighten it.
                let workspace = agent.join("workspace");
                let ws_owner = if owner == 0 {
                    workspace_owner(&workspace).unwrap_or(owner)
                } else {
                    owner
                };
                visit_level(&workspace, ws_owner, false, &mut report);
            }
        }
    }
    report
}

/// The uid owning `path` itself (a symlink is not followed).
fn workspace_owner(path: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.uid())
}

/// Tighten one directory; true if it is a real directory owned by `owner`
/// (and so may be descended into).
fn visit(path: &Path, owner: u32, report: &mut ConvergeReport) -> bool {
    visit_level(path, owner, true, report)
}

/// [`visit`], reporting a directory of another owner only if
/// `report_foreign`.
fn visit_level(path: &Path, owner: u32, report_foreign: bool, report: &mut ConvergeReport) -> bool {
    match make_private(path, owner) {
        Ok(MakePrivate::ForeignOwner) if !report_foreign => {
            tracing::debug!(dir = %path.display(), "directory owned by the container user; mode left unchanged");
            false
        }
        Ok(MakePrivate::Changed) => {
            tracing::info!(dir = %path.display(), "tightened directory mode to 0700");
            report.changed += 1;
            true
        }
        Ok(MakePrivate::AlreadyPrivate) => true,
        Ok(MakePrivate::NotADirectory) => false,
        Ok(MakePrivate::ForeignOwner) => {
            tracing::warn!(dir = %path.display(), "directory is owned by another user; mode left unchanged");
            report.foreign += 1;
            false
        }
        Err(e) => {
            tracing::warn!(dir = %path.display(), error = %e, "cannot tighten directory mode");
            report.errors += 1;
            false
        }
    }
}

/// Entries of a directory already checked by [`visit`]. Entries are passed
/// on as paths; [`visit`] decides (without following symlinks) whether each
/// is a directory.
fn children(dir: &Path, report: &mut ConvergeReport) -> Vec<std::path::PathBuf> {
    let read = || -> io::Result<Vec<_>> {
        std::fs::read_dir(dir)?
            .map(|e| e.map(|e| e.path()))
            .collect()
    };
    match read() {
        Ok(paths) => paths,
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "cannot list directory");
            report.errors += 1;
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;

    use super::*;

    fn mode(p: &Path) -> u32 {
        fs::symlink_metadata(p).unwrap().mode() & 0o7777
    }

    fn mkdir(p: &Path, m: u32) {
        fs::create_dir_all(p).unwrap();
        fs::set_permissions(p, Permissions::from_mode(m)).unwrap();
    }

    struct Layout {
        _root: tempfile::TempDir,
        data: PathBuf,
        outside: PathBuf,
        uid: u32,
    }

    fn layout() -> Layout {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let outside = root.path().join("outside");
        mkdir(&data, 0o700);
        mkdir(&outside, 0o777);
        let uid = fs::metadata(&data).unwrap().uid();
        Layout {
            _root: root,
            data,
            outside,
            uid,
        }
    }

    #[test]
    fn old_layout_is_tightened_and_workspace_contents_are_not() {
        let l = layout();
        let ws = l.data.join("tenants/t1/agents/a1/workspace");
        mkdir(&l.data.join("tenants"), 0o755);
        mkdir(&l.data.join("tenants/t1"), 0o755);
        mkdir(&l.data.join("tenants/t1/agents"), 0o755);
        mkdir(&l.data.join("tenants/t1/agents/a1"), 0o755);
        mkdir(&ws, 0o777);
        let inner = ws.join("project");
        mkdir(&inner, 0o777);
        let second = l.data.join("tenants/t2/agents/a2/workspace");
        mkdir(&second, 0o777);

        let report = converge_tenant_permissions(&l.data, l.uid);

        for p in [
            "tenants",
            "tenants/t1",
            "tenants/t1/agents",
            "tenants/t1/agents/a1",
            "tenants/t1/agents/a1/workspace",
            "tenants/t2",
            "tenants/t2/agents",
            "tenants/t2/agents/a2",
            "tenants/t2/agents/a2/workspace",
        ] {
            assert_eq!(mode(&l.data.join(p)), 0o700, "{p}");
        }
        // The agent's own files keep their mode.
        assert_eq!(mode(&inner), 0o777);
        assert_eq!(report.errors, 0);
        assert_eq!(report.changed, 9);

        // Second pass: nothing left to do.
        assert_eq!(
            converge_tenant_permissions(&l.data, l.uid),
            ConvergeReport::default()
        );
    }

    #[test]
    fn symlinks_are_never_followed() {
        let l = layout();
        let secret = l.outside.join("secret");
        mkdir(&secret, 0o777);
        mkdir(&l.data.join("tenants/t1/agents"), 0o755);
        // A tenant, an agent and a workspace that are symlinks out of
        // data_dir.
        symlink(&l.outside, l.data.join("tenants/t-link")).unwrap();
        symlink(&l.outside, l.data.join("tenants/t1/agents/a-link")).unwrap();
        mkdir(&l.data.join("tenants/t1/agents/a2"), 0o755);
        symlink(&secret, l.data.join("tenants/t1/agents/a2/workspace")).unwrap();
        // `agents` of another tenant is a symlink too.
        mkdir(&l.data.join("tenants/t3"), 0o755);
        symlink(&l.outside, l.data.join("tenants/t3/agents")).unwrap();

        let report = converge_tenant_permissions(&l.data, l.uid);

        assert_eq!(mode(&l.outside), 0o777);
        assert_eq!(mode(&secret), 0o777);
        assert_eq!(report.errors, 0);
        assert_eq!(mode(&l.data.join("tenants/t1/agents/a2")), 0o700);
        assert_eq!(mode(&l.data.join("tenants/t3")), 0o700);
    }

    #[test]
    fn a_symlinked_tenants_dir_is_left_alone() {
        let l = layout();
        mkdir(&l.outside.join("t/agents/a/workspace"), 0o777);
        symlink(&l.outside, l.data.join("tenants")).unwrap();
        let report = converge_tenant_permissions(&l.data, l.uid);
        assert_eq!(report, ConvergeReport::default());
        assert_eq!(mode(&l.outside), 0o777);
        assert_eq!(mode(&l.outside.join("t/agents/a/workspace")), 0o777);
    }

    #[test]
    fn directories_of_other_owners_are_skipped_and_not_entered() {
        let l = layout();
        let ws = l.data.join("tenants/t1/agents/a1/workspace");
        mkdir(&ws, 0o777);
        mkdir(&l.data.join("tenants"), 0o755);
        // Pretend the platform runs as another uid: nothing is ours.
        let report = converge_tenant_permissions(&l.data, l.uid.wrapping_add(1));
        assert_eq!(report.foreign, 1);
        assert_eq!(report.changed, 0);
        assert_eq!(mode(&l.data.join("tenants")), 0o755);
        assert_eq!(mode(&ws), 0o777);
    }

    #[test]
    fn missing_tenants_dir_is_fine() {
        let l = layout();
        assert_eq!(
            converge_tenant_permissions(&l.data, l.uid),
            ConvergeReport::default()
        );
    }
}

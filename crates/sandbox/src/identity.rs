//! Which host identity a tool container runs as, and preparing the
//! workspace for it (gvisor-sandbox design D3).
//!
//! The workspace and the directories above it are mode `0700`, owned by the
//! platform's user, so no other host user can access them. The container
//! process must still be able to write `/workspace`:
//!
//! - normally it runs as the platform's own uid:gid, which owns the
//!   workspace;
//! - when the platform runs as root, containers never run as uid 0: they run
//!   as [`SandboxConfig::user`] (default `1000:1000`) and the workspace
//!   directory itself is `chown`ed to that identity.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use agents_core::host_fs::{self, HostIdentity};

use crate::SandboxConfig;

/// The identity tool containers run as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerUser {
    /// `uid:gid` passed to the engine (container `User`, every exec).
    pub identity: HostIdentity,
    /// The platform runs as root: the workspace directory is `chown`ed to
    /// [`Self::identity`] before the container starts.
    pub chown_workspace: bool,
}

impl ContainerUser {
    /// `uid:gid` as the engine expects it.
    pub fn user_spec(&self) -> String {
        self.identity.to_string()
    }
}

/// Decide the container user from the platform's identity (`process`) and
/// [`SandboxConfig::user`] (used only when the platform is root).
pub(crate) fn choose(process: HostIdentity, configured: &str) -> Result<ContainerUser, String> {
    if !process.is_root() {
        return Ok(ContainerUser {
            identity: process,
            chown_workspace: false,
        });
    }
    let identity = HostIdentity::parse(configured).ok_or_else(|| {
        format!(
            "sandbox user {configured:?} must be a numeric uid:gid when the platform runs as root"
        )
    })?;
    if identity.is_root() || identity.gid == 0 {
        return Err("the sandbox user must not be root (uid and gid must not be 0)".to_owned());
    }
    Ok(ContainerUser {
        identity,
        chown_workspace: true,
    })
}

/// Find the platform's identity with a probe file in `config.data_dir`
/// (created `0700` if missing) and [`choose`] the container user.
pub(crate) fn resolve(config: &SandboxConfig) -> Result<ContainerUser, String> {
    let dir = &config.data_dir;
    let io = |e: io::Error| {
        format!(
            "cannot determine the platform user in {}: {e}",
            dir.display()
        )
    };
    host_fs::create_private_dir_all(dir).map_err(io)?;
    let process = host_fs::process_identity(dir).map_err(io)?;
    choose(process, &config.user)
}

/// The host's local account database, checked by
/// [`host_account_warning`].
pub const HOST_PASSWD: &str = "/etc/passwd";

/// Whether `passwd` (in `/etc/passwd` format: `name:password:uid:...`) has
/// an account with `uid`. Malformed lines are skipped.
/// Works on bytes: other fields (e.g. a Latin-1 GECOS name) need not be
/// valid UTF-8.
fn passwd_has_uid(passwd: &[u8], uid: u32) -> bool {
    passwd.split(|&b| b == b'\n').any(|line| {
        let line = line.trim_ascii_start();
        !line.starts_with(b"#")
            && line
                .split(|&b| b == b':')
                .nth(2)
                .and_then(|v| std::str::from_utf8(v).ok())
                .and_then(|v| v.parse::<u32>().ok())
                == Some(uid)
    })
}

/// Startup warning for root mode: the container user (configured
/// `[sandbox] container_user`) is the uid of an existing account in the
/// host's `passwd` file (normally [`HOST_PASSWD`]). Agent processes and the
/// workspace files run as / belong to that uid on the host, so it must be a
/// dedicated uid that no host account uses. The warning names the uid
/// only, no other account data. `None` when the platform does not run as
/// root, the uid has no account there, or the file cannot be read (accounts
/// from other sources, e.g. LDAP, are not checked).
pub fn host_account_warning(user: &ContainerUser, passwd: &Path) -> Option<String> {
    if !user.chown_workspace {
        return None;
    }
    let uid = user.identity.uid;
    let content = std::fs::read(passwd).ok()?;
    passwd_has_uid(&content, uid).then(|| {
        format!(
            "WARNING: [sandbox] container_user uid {uid} is the uid of an existing account in {}: \
             agent processes and workspace files run as that account on the host. Use a \
             dedicated uid that no host account uses.",
            passwd.display()
        )
    })
}

/// Create the workspace (every missing level `0700`), hand it to the
/// container user if needed, and return its canonical path for the bind
/// mount.
pub(crate) fn prepare_workspace(dir: &Path, user: ContainerUser) -> Result<PathBuf, String> {
    let io = |e: io::Error| format!("workspace {}: {e}", dir.display());
    host_fs::create_private_dir_all(dir).map_err(io)?;
    if user.chown_workspace {
        // `lchown`: if the path were a symlink, only the link changes, never
        // what it points to.
        let meta = std::fs::symlink_metadata(dir).map_err(io)?;
        let HostIdentity { uid, gid } = user.identity;
        if meta.uid() != uid || meta.gid() != gid {
            std::os::unix::fs::lchown(dir, Some(uid), Some(gid)).map_err(io)?;
        }
    }
    // The agent owns its workspace and may have opened it up (`chmod 777
    // /workspace`); close it again before every run. `make_private` never
    // follows a symlink and leaves directories of other owners alone.
    host_fs::make_private(dir, user.identity.uid).map_err(io)?;
    std::fs::canonicalize(dir).map_err(io)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const ROOT: HostIdentity = HostIdentity { uid: 0, gid: 0 };

    #[test]
    fn non_root_platform_runs_containers_as_itself() {
        let me = HostIdentity { uid: 501, gid: 20 };
        assert_eq!(
            choose(me, "1000:1000").unwrap(),
            ContainerUser {
                identity: me,
                chown_workspace: false
            }
        );
        // The configured user does not matter, even when invalid.
        assert_eq!(choose(me, "agent").unwrap().identity, me);
        assert_eq!(choose(me, "0:0").unwrap().user_spec(), "501:20");
    }

    #[test]
    fn root_platform_uses_the_configured_non_root_user() {
        let u = choose(ROOT, "1000:1000").unwrap();
        assert_eq!(u.user_spec(), "1000:1000");
        assert!(u.chown_workspace);
        let u = choose(ROOT, "2000:3000").unwrap();
        assert_eq!(
            u.identity,
            HostIdentity {
                uid: 2000,
                gid: 3000
            }
        );
    }

    #[test]
    fn root_platform_refuses_root_or_symbolic_users() {
        assert!(
            choose(ROOT, "0:0")
                .unwrap_err()
                .contains("must not be root")
        );
        assert!(choose(ROOT, "0:1000").is_err());
        assert!(
            choose(ROOT, "1000:0")
                .unwrap_err()
                .contains("must not be root")
        );
        assert!(choose(ROOT, "agent").unwrap_err().contains("numeric"));
        assert!(choose(ROOT, "").is_err());
    }

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\n\
        # comment:x:1000:1000\n\
        broken line\n\
        alice:x:1000:1000:Alice Example,,,:/home/alice:/bin/bash\n\
        svc:x:999:999::/nonexistent:/usr/sbin/nologin\n";

    #[test]
    fn passwd_lookup_matches_the_uid_field_only() {
        assert!(passwd_has_uid(PASSWD.as_bytes(), 1000));
        assert!(passwd_has_uid(PASSWD.as_bytes(), 999));
        assert!(passwd_has_uid(PASSWD.as_bytes(), 0));
        // 1000 also appears as a gid and in a comment; 4242 nowhere.
        assert!(!passwd_has_uid(b"bob:x:1001:1000::/:/bin/sh\n", 1000));
        assert!(!passwd_has_uid(b"# x:x:1000:1000\n", 1000));
        assert!(!passwd_has_uid(PASSWD.as_bytes(), 4242));
        assert!(!passwd_has_uid(b"", 1000));
        // A non-UTF-8 byte in another account's line hides nothing.
        assert!(passwd_has_uid(
            b"jos\xe9:x:1001:1001:Jos\xe9:/home/jose:/bin/sh\nalice:x:1000:1000::/:/bin/sh\n",
            1000
        ));
    }

    #[test]
    fn root_mode_warns_when_the_container_uid_has_a_host_account() {
        let dir = tempfile::tempdir().unwrap();
        let passwd = dir.path().join("passwd");
        std::fs::write(&passwd, PASSWD).unwrap();
        let root_mode = |spec| choose(ROOT, spec).unwrap();

        let warning = host_account_warning(&root_mode("1000:1000"), &passwd).unwrap();
        assert!(warning.contains("uid 1000"), "{warning}");
        assert!(warning.contains("dedicated uid"), "{warning}");
        // Only the uid: no account name, GECOS, home or shell.
        for leaked in ["alice", "Alice", "/home/alice", "/bin/bash"] {
            assert!(!warning.contains(leaked), "{warning}");
        }

        // A dedicated uid, a non-root platform, an unreadable file: silent.
        assert_eq!(host_account_warning(&root_mode("4242:4242"), &passwd), None);
        let me = choose(
            HostIdentity {
                uid: 1000,
                gid: 1000,
            },
            "",
        )
        .unwrap();
        assert_eq!(host_account_warning(&me, &passwd), None);
        let missing = dir.path().join("missing");
        assert_eq!(
            host_account_warning(&root_mode("1000:1000"), &missing),
            None
        );
    }

    #[test]
    fn resolve_uses_the_owner_of_a_probe_file() {
        let data = tempfile::tempdir().unwrap();
        let config = SandboxConfig::new("img", data.path().join("data"));
        let user = resolve(&config).unwrap();
        let owner = std::fs::metadata(data.path()).unwrap().uid();
        if owner == 0 {
            assert_eq!(user.user_spec(), crate::DEFAULT_USER);
        } else {
            assert_eq!(user.identity.uid, owner);
            assert!(!user.chown_workspace);
        }
        // data_dir was created private, and the probe file is gone.
        let meta = std::fs::metadata(&config.data_dir).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::read_dir(&config.data_dir).unwrap().count(), 0);
    }

    #[test]
    fn workspace_is_created_private_and_canonical() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("tenants/t/agents/a/workspace");
        let me = resolve(&SandboxConfig::new("img", data.path())).unwrap();
        let path = prepare_workspace(&dir, me).unwrap();
        assert_eq!(path, std::fs::canonicalize(&dir).unwrap());
        for p in dir.ancestors().take(5) {
            let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", p.display());
        }
    }

    /// The agent may have opened its workspace up; the next prepare closes
    /// it again.
    #[test]
    fn prepare_closes_a_workspace_the_agent_opened_up() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("t/agents/a/workspace");
        let me = host_fs::process_identity(data.path()).unwrap();
        let user = ContainerUser {
            identity: me,
            chown_workspace: false,
        };
        prepare_workspace(&dir, user).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        prepare_workspace(&dir, user).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// Changing ownership needs root; as any other user, asking to chown a
    /// directory to a foreign uid must fail rather than silently leave the
    /// workspace unwritable for the container.
    #[test]
    fn chown_to_a_foreign_user_is_attempted() {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("ws");
        let owner = std::fs::metadata(data.path()).unwrap().uid();
        let target = HostIdentity {
            uid: 4242,
            gid: 4242,
        };
        let user = ContainerUser {
            identity: target,
            chown_workspace: true,
        };
        let result = prepare_workspace(&dir, user);
        if owner == 0 {
            result.unwrap();
            let meta = std::fs::metadata(&dir).unwrap();
            assert_eq!((meta.uid(), meta.gid()), (4242, 4242));
        } else {
            assert!(result.is_err());
        }
    }
}

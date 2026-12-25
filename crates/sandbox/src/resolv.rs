//! DNS for egress sandboxes under gVisor.
//!
//! On a user-defined bridge network Docker writes `nameserver 127.0.0.11`
//! (its embedded resolver) into the container's `/etc/resolv.conf` and
//! reaches it through NAT rules and a socket in the container's network
//! namespace. gVisor (`runsc --network=sandbox`) runs its own network stack
//! inside the sandbox, which sees neither, so every lookup fails. The
//! platform therefore writes a resolver file naming reachable DNS servers
//! and mounts it read-only over `/etc/resolv.conf` of egress sandboxes
//! ([`crate::spec::mount_resolv_conf`]):
//!
//! - the servers of `[sandbox] dns` when set (any runtime);
//! - otherwise, under gVisor, the host's resolvers: the `nameserver` lines of
//!   `/etc/resolv.conf`, or of `/run/systemd/resolve/resolv.conf` when the
//!   former only names a local stub (systemd-resolved's `127.0.0.53`).
//!   Loopback, link-local and IPv6 servers are dropped (unreachable from the
//!   sandbox; the bridge has no IPv6). If nothing is left, Docker's own
//!   fallback (`8.8.8.8`, `8.8.4.4`) is used with a warning.
//!
//! Under runc without `[sandbox] dns`, nothing changes: Docker's embedded
//! resolver works there.

use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::SandboxConfig;
use crate::spec::is_gvisor;

/// Host files listing the host's resolvers, in order of preference.
pub(crate) const HOST_RESOLV_FILES: [&str; 2] =
    ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"];
/// Used when the host names no usable resolver (Docker's default too).
pub(crate) const FALLBACK_SERVERS: [IpAddr; 2] = [
    IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
    IpAddr::V4(Ipv4Addr::new(8, 8, 4, 4)),
];

/// Whether egress sandboxes get the platform's resolver file.
pub(crate) fn needed(config: &SandboxConfig) -> bool {
    !config.dns.is_empty() || is_gvisor(&config.runtime)
}

/// Where the resolver file is written.
pub(crate) fn path(config: &SandboxConfig) -> PathBuf {
    config.data_dir.join("sandbox").join("resolv.conf")
}

/// The `nameserver` entries of a resolv.conf a sandbox can use (IPv4, not
/// loopback, link-local or unspecified).
pub(crate) fn usable_nameservers(resolv_conf: &str) -> Vec<IpAddr> {
    resolv_conf
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next() == Some("nameserver")).then(|| words.next())?
        })
        .filter_map(|addr| addr.parse::<IpAddr>().ok())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !(v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()),
            IpAddr::V6(_) => false,
        })
        .collect()
}

/// The servers for the resolver file: configured ones, else the first host
/// file with usable entries (`read` returns a file's contents), else
/// [`FALLBACK_SERVERS`]. The flag tells whether the fallback was used.
pub(crate) fn choose_servers(
    configured: &[IpAddr],
    read: impl Fn(&str) -> Option<String>,
) -> (Vec<IpAddr>, bool) {
    if !configured.is_empty() {
        return (configured.to_vec(), false);
    }
    HOST_RESOLV_FILES
        .iter()
        .filter_map(|f| read(f))
        .map(|text| usable_nameservers(&text))
        .find(|servers| !servers.is_empty())
        .map_or_else(|| (FALLBACK_SERVERS.to_vec(), true), |s| (s, false))
}

/// Contents of the resolver file.
pub(crate) fn render(servers: &[IpAddr]) -> String {
    let mut out = String::from(
        "# Written by agents-hosting for egress tool sandboxes (see docs/sandbox.md).\n",
    );
    for s in servers {
        out.push_str(&format!("nameserver {s}\n"));
    }
    out
}

/// Write the resolver file for `config` (mode `0644`: it holds no secret and
/// the container user must read it) atomically and return its path.
pub(crate) fn write(config: &SandboxConfig) -> Result<PathBuf, String> {
    let (servers, fallback) = choose_servers(&config.dns, |f| std::fs::read_to_string(f).ok());
    if fallback {
        tracing::warn!(
            servers = ?servers,
            "no usable DNS server on the host for egress sandboxes; using Docker's fallback \
             (set [sandbox] dns to choose)"
        );
    } else {
        tracing::info!(servers = ?servers, "DNS servers of egress sandboxes");
    }
    let path = path(config);
    write_atomic(&path, &render(&servers))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(path)
}

fn write_atomic(path: &Path, contents: &str) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    agents_core::host_fs::create_private_dir_all(dir)?;
    let tmp = dir.join(format!(".resolv.conf.{}", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        // The umask may have removed read bits.
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn needed_under_gvisor_or_when_configured() {
        let mut c = SandboxConfig::new("img", "/d");
        c.runtime = "runsc".into();
        assert!(needed(&c));
        c.runtime = "runc".into();
        assert!(!needed(&c));
        c.dns = vec![ip("1.1.1.1")];
        assert!(needed(&c));
    }

    #[test]
    fn keeps_only_reachable_ipv4_servers() {
        let text = "# comment\nsearch example.com\nnameserver 127.0.0.53\n\
                    nameserver 192.168.5.2\nnameserver ::1\nnameserver 2001:db8::1\n\
                    nameserver 169.254.1.1\nnameserver 0.0.0.0\nnameserver bogus\n\
                    options edns0\n nameserver 10.0.0.2\nnameserver\n";
        assert_eq!(
            usable_nameservers(text),
            vec![ip("192.168.5.2"), ip("10.0.0.2")]
        );
    }

    #[test]
    fn configured_servers_win_then_host_files_then_fallback() {
        let files = |stub: &'static str, resolved: &'static str| {
            move |f: &str| match f {
                "/etc/resolv.conf" => Some(stub.to_owned()),
                "/run/systemd/resolve/resolv.conf" => Some(resolved.to_owned()),
                _ => None,
            }
        };
        // Configured servers are taken as they are (IPv6 included).
        let configured = [ip("9.9.9.9"), ip("2620:fe::fe")];
        assert_eq!(
            choose_servers(&configured, files("", "")),
            (configured.to_vec(), false)
        );
        // systemd-resolved stub: fall through to the real upstreams.
        assert_eq!(
            choose_servers(
                &[],
                files("nameserver 127.0.0.53\n", "nameserver 192.168.5.2\n")
            ),
            (vec![ip("192.168.5.2")], false)
        );
        // A usable /etc/resolv.conf is preferred.
        assert_eq!(
            choose_servers(&[], files("nameserver 10.1.1.1\n", "nameserver 10.2.2.2\n")),
            (vec![ip("10.1.1.1")], false)
        );
        // Nothing usable: Docker's fallback, flagged.
        assert_eq!(
            choose_servers(&[], files("nameserver 127.0.0.53\n", "")),
            (FALLBACK_SERVERS.to_vec(), true)
        );
        assert_eq!(
            choose_servers(&[], |_| None),
            (FALLBACK_SERVERS.to_vec(), true)
        );
    }

    #[test]
    fn written_file_is_world_readable_and_replaced_atomically() {
        let data = tempfile::tempdir().unwrap();
        let mut c = SandboxConfig::new("img", data.path());
        c.dns = vec![ip("1.1.1.1"), ip("8.8.8.8")];
        let p = write(&c).unwrap();
        assert_eq!(p, data.path().join("sandbox/resolv.conf"));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.ends_with("nameserver 1.1.1.1\nnameserver 8.8.8.8\n"),
            "{text}"
        );
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let dir_mode = std::fs::metadata(p.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        c.dns = vec![ip("9.9.9.9")];
        write(&c).unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().contains("9.9.9.9"));
        // No temporary files are left behind.
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
    }
}

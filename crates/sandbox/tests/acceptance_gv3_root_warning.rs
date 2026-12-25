//! gvisor-sandbox task 4.5(b) acceptance (independent tester, round 1):
//! in root mode, a `[sandbox] container_user` whose uid belongs to an
//! existing host account is warned about at startup, naming the uid and no
//! other account data; the docs say the uid must be dedicated.
//!
//! Black-box: only `agents_sandbox::host_account_warning` with fake passwd
//! files, and the docs.

use std::path::{Path, PathBuf};

use agents_core::host_fs::HostIdentity;
use agents_sandbox::{ContainerUser, HOST_PASSWD, host_account_warning};

fn root_mode(uid: u32, gid: u32) -> ContainerUser {
    ContainerUser {
        identity: HostIdentity { uid, gid },
        chown_workspace: true,
    }
}

fn passwd(dir: &tempfile::TempDir, content: &[u8]) -> PathBuf {
    let path = dir.path().join("passwd");
    std::fs::write(&path, content).unwrap();
    path
}

/// The warning for `uid` against a passwd file with `content`.
fn warning(content: &[u8], uid: u32) -> Option<String> {
    let dir = tempfile::tempdir().unwrap();
    let path = passwd(&dir, content);
    host_account_warning(&root_mode(uid, uid), &path)
}

const SECRET_HASH: &str = "$6$rounds=5000$saltsalt$hashhashhashhash";

#[test]
fn the_host_production_path_is_etc_passwd() {
    assert_eq!(HOST_PASSWD, "/etc/passwd");
}

#[test]
fn an_existing_account_is_warned_about_with_the_uid_only() {
    let content = format!(
        "root:x:0:0:root:/root:/bin/bash\n\
         carol:{SECRET_HASH}:1000:1000:Carol Q. Example,Room 7,555-0100:/home/carol:/usr/bin/zsh\n"
    );
    let w = warning(content.as_bytes(), 1000).expect("a warning for uid 1000");
    assert!(w.contains("1000"), "{w}");
    for leaked in [
        "carol",
        "Carol",
        "Room 7",
        "555-0100",
        "/home/carol",
        "/usr/bin/zsh",
        SECRET_HASH,
        "saltsalt",
        "root:",
    ] {
        assert!(!w.contains(leaked), "warning leaks {leaked:?}: {w}");
    }
}

#[test]
fn only_the_uid_field_counts() {
    // Same number as gid, as part of a longer uid, in GECOS, home or shell.
    let content = b"g:x:2000:1000::/:/bin/sh\n\
        long:x:10000:10000::/:/bin/sh\n\
        short:x:100:100::/:/bin/sh\n\
        gecos:x:3000:3000:uid 1000:/home/1000:/bin/1000\n";
    assert_eq!(warning(content, 1000), None);
    assert!(warning(content, 10000).is_some());
    assert!(warning(content, 100).is_some());
}

#[test]
fn file_format_variants_are_still_recognised() {
    // CRLF line endings, no trailing newline, the account at the very end
    // of a large file.
    assert!(warning(b"a:x:1000:1000::/home/a:/bin/sh\r\n", 1000).is_some());
    assert!(warning(b"a:x:1000:1000::/home/a:/bin/sh", 1000).is_some());
    let mut big = String::new();
    for i in 0..20_000 {
        big.push_str(&format!("u{i}:x:{}:100::/:/bin/sh\n", 100_000 + i));
    }
    big.push_str("last:x:4242:4242::/:/bin/sh\n");
    assert!(warning(big.as_bytes(), 4242).is_some());
    assert_eq!(warning(big.as_bytes(), 4243), None);
}

/// A host whose passwd file has a non-UTF-8 byte in some other account's
/// GECOS field (legacy Latin-1 names): the account with the container uid
/// is still found.
#[test]
fn a_non_utf8_byte_elsewhere_does_not_hide_the_account() {
    let mut content = b"jos\xe9:x:1001:1001:Jos\xe9 Garc\xeda:/home/jose:/bin/sh\n".to_vec();
    content.extend_from_slice(b"dave:x:1000:1000::/home/dave:/bin/sh\n");
    let w = warning(&content, 1000).expect("a warning for uid 1000");
    assert!(!w.contains("dave"), "{w}");
}

#[test]
fn a_dedicated_uid_or_a_non_root_platform_is_silent() {
    let content = b"root:x:0:0::/root:/bin/sh\nalice:x:1000:1000::/home/alice:/bin/sh\n";
    assert_eq!(warning(content, 64000), None);
    // Not root: containers run as the platform's own user; nothing to warn.
    let dir = tempfile::tempdir().unwrap();
    let path = passwd(&dir, content);
    let own = ContainerUser {
        identity: HostIdentity {
            uid: 1000,
            gid: 1000,
        },
        chown_workspace: false,
    };
    assert_eq!(host_account_warning(&own, &path), None);
}

#[test]
fn an_unreadable_passwd_does_not_fail() {
    let dir = tempfile::tempdir().unwrap();
    let user = root_mode(1000, 1000);
    assert_eq!(
        host_account_warning(&user, &dir.path().join("missing")),
        None
    );
    assert_eq!(host_account_warning(&user, dir.path()), None);
    assert_eq!(host_account_warning(&user, Path::new("")), None);
}

fn doc(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

/// Both docs say that `container_user` must be a dedicated uid that no
/// host account uses, and that a WARN is logged otherwise.
#[test]
fn docs_require_a_dedicated_container_uid() {
    for name in ["sandbox.md", "deployment.md"] {
        let text = doc(name);
        let para = text
            .split("\n\n")
            .find(|p| p.contains("container_user") && p.contains("專屬"))
            .unwrap_or_else(|| panic!("{name}: no paragraph on a dedicated container_user"));
        assert!(para.contains("uid"), "{name}: {para}");
        assert!(para.contains("帳號"), "{name}: {para}");
        assert!(para.contains("WARN"), "{name}: {para}");
    }
}

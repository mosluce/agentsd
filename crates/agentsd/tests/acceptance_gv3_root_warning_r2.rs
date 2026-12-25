//! gvisor-sandbox task 4.5(b) acceptance (independent tester, round 2),
//! end to end through the daemon's startup step
//! (`agentsd::app::prepare_sandbox`) with the real `/etc/passwd`: in root
//! mode a `[sandbox] container_user` whose uid belongs to a host account is
//! logged once at WARN, naming the uid and no other account data; a
//! dedicated uid, or a platform that does not run as root, logs no such
//! warning.
//!
//! The root-mode tests run only as root (skipped otherwise). Build as a
//! normal user and run the binary under sudo, e.g. in the Lima VM:
//!
//! ```sh
//! cargo test -p agentsd --test acceptance_gv3_root_warning_r2 --no-run
//! sudo AGENTS_TEST_RUNTIME=runsc <binary> --nocapture
//! ```

use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};

use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};

const TOOL_IMAGE: &str = "agents-tools:dev";
/// Phrase of the container-user warning (any wording must name the
/// configured setting).
const SETTING: &str = "container_user";

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Logs {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

struct Cleanup {
    instance: String,
    network: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let out = std::process::Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.instance),
            ])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "-f", id])
                    .output();
            }
        }
        let _ = std::process::Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

/// True when no Docker engine answers (CI points `DOCKER_HOST` at a missing
/// socket), so the test returns early; panics instead when
/// `AGENTS_TEST_REQUIRE_DOCKER=1` (set by `scripts/test-linux.sh`).
fn skip_without_docker() -> bool {
    let up = std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if up {
        return false;
    }
    assert!(
        std::env::var("AGENTS_TEST_REQUIRE_DOCKER").as_deref() != Ok("1"),
        "no Docker engine reachable but AGENTS_TEST_REQUIRE_DOCKER=1"
    );
    eprintln!("SKIPPED: no Docker engine reachable");
    true
}

fn running_as_root() -> bool {
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe");
    std::fs::write(&probe, b"").unwrap();
    std::fs::metadata(&probe).unwrap().uid() == 0
}

/// Run the daemon's sandbox startup step with `[sandbox] container_user =
/// user` and return everything it logged.
async fn startup_logs(user: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let instance = format!("gv3w{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let mut config = SandboxConfig::new(TOOL_IMAGE, dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.instance = instance.clone();
    config.network = format!("agents-gv3w-{instance}");
    config.user = user.to_owned();
    let _cleanup = Cleanup {
        instance,
        network: config.network.clone(),
    };
    let sandbox = DockerToolSandbox::connect(config).unwrap();

    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let guard = tracing::subscriber::set_default(subscriber);
    // A second live dispatcher keeps callsites first hit on other threads
    // from being cached as uninteresting.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    agentsd::app::prepare_sandbox(&sandbox).await;
    drop(guard);
    let text = logs.text();
    eprintln!("--- startup logs (container_user = {user}) ---\n{text}---");
    text
}

/// The lines of `logs` that warn about the container user being a host
/// account's uid.
fn host_account_warnings(logs: &str) -> Vec<&str> {
    logs.lines()
        .filter(|l| l.contains(SETTING) && (l.contains("account") || l.contains("passwd")))
        .collect()
}

/// `line` names `uid` as a whole number.
fn names_uid(line: &str, uid: u32) -> bool {
    let needle = uid.to_string();
    line.match_indices(&needle).any(|(i, _)| {
        let before = line[..i].chars().next_back();
        let after = line[i + needle.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

struct Account {
    name: String,
    uid: u32,
    gid: u32,
    other: Vec<String>,
}

/// Host accounts with a usable container uid (not 0, not the chown
/// sentinel), longest name first so the leak check is meaningful.
fn host_accounts() -> Vec<Account> {
    let passwd = std::fs::read("/etc/passwd").unwrap();
    let mut accounts: Vec<Account> = String::from_utf8_lossy(&passwd)
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let uid = f.get(2)?.parse::<u32>().ok()?;
            let gid = f.get(3)?.parse::<u32>().ok()?;
            (uid != 0 && gid != 0 && uid != u32::MAX && gid != u32::MAX).then(|| Account {
                name: f[0].to_owned(),
                uid,
                gid,
                other: f[4..]
                    .iter()
                    .filter(|s| s.len() >= 4)
                    .map(|s| (*s).to_owned())
                    .collect(),
            })
        })
        .filter(|a| a.name.len() >= 4)
        .collect();
    accounts.sort_by_key(|a| std::cmp::Reverse(a.name.len()));
    accounts
}

fn unused_uid() -> u32 {
    let passwd = String::from_utf8_lossy(&std::fs::read("/etc/passwd").unwrap()).into_owned();
    let used: Vec<u32> = passwd
        .lines()
        .filter_map(|l| l.split(':').nth(2)?.parse().ok())
        .collect();
    (61_000..65_000).find(|u| !used.contains(u)).unwrap()
}

/// Not root: tool containers run as the platform's own user (which has a
/// host account, naturally): no host-account warning, even when
/// `container_user` happens to name that same uid.
#[tokio::test]
async fn a_non_root_platform_logs_no_host_account_warning() {
    if skip_without_docker() {
        return;
    }
    if running_as_root() {
        eprintln!("skipping: runs as root");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let me = agents_core::host_fs::process_identity(dir.path()).unwrap();
    for user in [format!("{}:{}", me.uid, me.gid), "1000:1000".to_owned()] {
        let logs = startup_logs(&user).await;
        assert!(
            host_account_warnings(&logs).is_empty(),
            "non-root platform warned: {logs}"
        );
    }
}

/// Root mode, `container_user` = the uid of an existing host account: one
/// WARN line naming that uid, with none of the account's other data.
#[tokio::test]
async fn root_mode_warns_once_about_a_host_account_uid_naming_only_the_uid() {
    if skip_without_docker() {
        return;
    }
    if !running_as_root() {
        eprintln!("skipping: needs root (run the test binary under sudo)");
        return;
    }
    let accounts = host_accounts();
    assert!(!accounts.is_empty(), "no usable host account");
    // The account with the longest name, and one with a different gid in
    // the config (the uid alone decides).
    for (account, gid) in [
        (&accounts[0], accounts[0].gid),
        (&accounts[0], unused_uid()),
        (accounts.last().unwrap(), accounts.last().unwrap().gid),
    ] {
        let logs = startup_logs(&format!("{}:{gid}", account.uid)).await;
        let warnings = host_account_warnings(&logs);
        assert_eq!(warnings.len(), 1, "uid {}: {logs}", account.uid);
        let line = warnings[0];
        assert!(line.contains("WARN"), "not at WARN level: {line}");
        assert!(names_uid(line, account.uid), "uid not named: {line}");
        assert!(
            !line.contains(&format!(":{}:", account.uid)),
            "raw passwd line: {line}"
        );
        assert!(!line.contains(&account.name), "account name leaked: {line}");
        for other in &account.other {
            assert!(!line.contains(other.as_str()), "{other:?} leaked: {line}");
        }
    }
}

/// Root mode with a dedicated uid that no host account uses: no
/// host-account warning (the root-mode notice itself is still logged).
#[tokio::test]
async fn root_mode_with_a_dedicated_uid_does_not_warn() {
    if skip_without_docker() {
        return;
    }
    if !running_as_root() {
        eprintln!("skipping: needs root (run the test binary under sudo)");
        return;
    }
    let uid = unused_uid();
    let logs = startup_logs(&format!("{uid}:{uid}")).await;
    assert!(
        host_account_warnings(&logs).is_empty(),
        "dedicated uid {uid} warned: {logs}"
    );
    assert!(logs.contains("runs as root"), "{logs}");
}

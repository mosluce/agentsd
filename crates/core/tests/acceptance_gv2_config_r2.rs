//! gvisor-sandbox design D3 acceptance (independent tester, round 2):
//! `[sandbox] container_user`, the uid:gid tool containers run as when the
//! platform runs as root.
//!
//! - every spelling of root (`0`, `00`, `+0`, padded) is refused;
//! - `4294967295` (`(uid_t)-1` / `(gid_t)-1`) is refused: to `chown` it
//!   means "leave unchanged", so handing the workspace to it would silently
//!   leave the workspace root-owned (and it is not a valid identity);
//! - a normal non-root identity is accepted;
//! - `dns` entries must be IP addresses (no host names, no ports).

use agents_core::config::Config;

fn base() -> String {
    r#"
data_dir = "/srv/gv2-data"
public_url = "https://agents.example.com"

[runtime_image]
image = "registry.example.com/tools:1"

[console]
client_id = "client"
support_url = "https://support.example.com"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#
    .to_owned()
}

fn with_user(user: &str) -> Result<Config, String> {
    Config::parse(&format!(
        "{}\n[sandbox]\ncontainer_user = {user:?}\n",
        base()
    ))
}

#[test]
fn every_spelling_of_root_is_refused() {
    for root in [
        "0:0", "00:00", "+0:+0", " 0 : 0 ", "0:1000", "1000:0", "000:5",
    ] {
        let err = with_user(root).expect_err(root);
        assert!(err.contains("container_user"), "{root}: {err}");
    }
}

#[test]
fn the_chown_sentinel_is_refused() {
    for bad in [
        "4294967295:1000",
        "1000:4294967295",
        "4294967295:4294967295",
    ] {
        let err = with_user(bad).expect_err(bad);
        assert!(err.contains("container_user"), "{bad}: {err}");
    }
    // Out of range for a uid at all.
    let err = with_user("4294967296:1000").unwrap_err();
    assert!(err.contains("container_user"), "{err}");
}

#[test]
fn ordinary_identities_are_accepted() {
    for good in ["1000:1000", "2001:2002", "65534:65534", "1:1"] {
        let cfg = with_user(good).unwrap_or_else(|e| panic!("{good}: {e}"));
        assert_eq!(cfg.sandbox.container_user.trim(), good);
    }
}

#[test]
fn dns_entries_must_be_addresses() {
    for bad in ["\"1.1.1.1:53\"", "\"dns.google\"", "\"\"", "53"] {
        let err = Config::parse(&format!("{}\n[sandbox]\ndns = [{bad}]\n", base())).expect_err(bad);
        assert!(err.contains("dns"), "{bad}: {err}");
    }
}

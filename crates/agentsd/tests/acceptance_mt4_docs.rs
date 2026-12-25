//! Multi-tenancy wave 4 acceptance (independent tester), task 8.3 and 2.2:
//! documentation and the absence of the single-tenant bot token.
//!
//! - `DISCORD_BOT_TOKEN` never configures a tenant's bot: it is read only by
//!   the core configuration for the platform shared bot (shared-discord-bot
//!   D8), and the docs mention it only as removed or for the shared bot;
//! - `docs/deployment.md` covers the console OAuth app and redirect URI,
//!   `DISCORD_CLIENT_SECRET`, issuing invites with the CLI and the
//!   data-incompatible upgrade (migration 0003);
//! - `README.md` explains the operator vs tenant roles;
//! - every `agentsd …` command quoted anywhere in `README.md` or `docs/`
//!   (code blocks and inline code) is accepted by the CLI's argument parser,
//!   with placeholders replaced by real values. `agentsd run` is covered by
//!   the binary tests.

use std::path::{Path, PathBuf};
use std::process::Command;

use agents_store::Store;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap()
}

fn files_under(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            files_under(&p, ext, out);
        } else if p.extension().is_some_and(|x| x == ext) {
            out.push(p);
        }
    }
}

fn docs() -> Vec<PathBuf> {
    let mut v = vec![root().join("README.md")];
    files_under(&root().join("docs"), "md", &mut v);
    v
}

// ------------------------------------------------------------ bot token

/// Tenant bots never come from `DISCORD_BOT_TOKEN`. Since
/// shared-discord-bot (design D8) the variable holds the platform shared
/// bot's token, read in exactly one place: `SharedBotSettings` in the core
/// configuration (everything else uses its constant).
#[test]
fn discord_bot_token_is_read_only_for_the_shared_bot() {
    let mut files = Vec::new();
    files_under(&root().join("crates"), "rs", &mut files);
    let readers: Vec<_> = files
        .iter()
        .filter(|p| p.components().any(|c| c.as_os_str() == "src"))
        .filter(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .contains("\"DISCORD_BOT_TOKEN\"")
        })
        .collect();
    assert_eq!(
        readers,
        vec![&root().join("crates/core/src/config.rs")],
        "{readers:?}"
    );
    // The example configuration mentions it only next to `[shared_bot]`.
    let example = read("agents.example.toml");
    if let Some(at) = example.find("DISCORD_BOT_TOKEN") {
        let shared = example.find("[shared_bot]").expect("[shared_bot] example");
        assert!(
            at.abs_diff(shared) < 400,
            "DISCORD_BOT_TOKEN outside [shared_bot]"
        );
    }
}

#[test]
fn docs_mention_discord_bot_token_only_as_removed_or_for_the_shared_bot() {
    for path in docs() {
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.lines().filter(|l| l.contains("DISCORD_BOT_TOKEN")) {
            assert!(
                [
                    "不再",
                    "不使用",
                    "移除",
                    "no longer",
                    "remove",
                    "共用",
                    "shared"
                ]
                .iter()
                .any(|w| line.contains(w)),
                "{}: stale DISCORD_BOT_TOKEN instruction: {line}",
                path.display()
            );
            assert!(
                !line.contains("DISCORD_BOT_TOKEN="),
                "{}: {line}",
                path.display()
            );
        }
    }
}

#[test]
fn docs_never_configure_the_removed_blocks() {
    // Inside code blocks (configuration examples) the removed blocks must
    // not appear at all.
    for path in docs() {
        let text = std::fs::read_to_string(&path).unwrap();
        let mut in_code = false;
        for line in text.lines() {
            if line.trim_start().starts_with("```") {
                in_code = !in_code;
                continue;
            }
            if in_code {
                let t = line.trim();
                assert!(
                    !t.starts_with("[[agent]]")
                        && !t.starts_with("[discord]")
                        && !t.starts_with("allowed_guilds")
                        && !t.starts_with("admin_user_ids"),
                    "{}: {line}",
                    path.display()
                );
            }
        }
    }
}

// ------------------------------------------------------------ content

#[test]
fn deployment_doc_covers_the_multi_tenant_setup() {
    let d = read("docs/deployment.md");
    for needle in [
        "DISCORD_CLIENT_SECRET",
        "/console/auth/callback",
        "invite create",
        "0003",
        "[console]",
        "client_id",
    ] {
        assert!(d.contains(needle), "docs/deployment.md lacks `{needle}`");
    }
    // The upgrade note says the old data is wiped.
    let note = d
        .lines()
        .find(|l| l.contains("0003"))
        .unwrap_or_default()
        .to_owned();
    assert!(
        ["刪除", "清除", "wipe"].iter().any(|w| note.contains(w)),
        "{note}"
    );
}

#[test]
fn readme_explains_operator_and_tenant_roles() {
    let r = read("README.md");
    assert!(r.contains("營運者"), "operator role");
    assert!(r.contains("租戶"), "tenant role");
    assert!(r.contains("/console"), "web console");
    assert!(r.contains("agentsd invite create"));
    assert!(!r.contains("DISCORD_BOT_TOKEN"));
}

// ------------------------------------------------------------ commands

/// Every `agentsd …` command quoted in `text`: code-block lines and inline
/// code spans. Returns the arguments after `agentsd`.
fn quoted_commands(text: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut in_code = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            candidates.push(line.split(" #").next().unwrap_or("").trim().to_owned());
        } else {
            // Inline code spans.
            for (i, span) in line.split('`').enumerate() {
                if i % 2 == 1 {
                    candidates.push(span.trim().to_owned());
                }
            }
        }
    }
    let mut out = Vec::new();
    for c in candidates {
        let rest = if let Some(r) = c.strip_prefix("cargo run -p agentsd -- ") {
            r
        } else if let Some(r) = c.strip_prefix("agentsd ") {
            r
        } else {
            continue;
        };
        // Grammar summaries, not commands.
        // A bare subcommand name in prose (`agentsd usage`) names the
        // command rather than showing an invocation.
        if rest.contains('|') || rest.contains('…') || rest.split_whitespace().count() < 2 {
            continue;
        }
        out.push(rest.trim().to_owned());
    }
    out
}

fn substitute(args: &str, tenant: &str, today: &str) -> Vec<String> {
    // Optional parts in brackets are dropped.
    let mut s = String::new();
    let mut depth = 0;
    for ch in args.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth -= 1,
            _ if depth == 0 => s.push(ch),
            _ => {}
        }
    }
    let mut v: Vec<String> = s
        .split_whitespace()
        .map(|a| match a {
            "<tenant-id>" | "<id>" => tenant.to_owned(),
            "YYYY-MM-DD" | "<今天>" => today.to_owned(),
            other => other.to_owned(),
        })
        .collect();
    if v.first().map(String::as_str) == Some("--config") {
        v.drain(..2);
    }
    v
}

#[tokio::test]
async fn every_quoted_agentsd_command_is_accepted_by_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(
        &cfg,
        format!(
            "data_dir = \"{}\"\npublic_url = \"https://agents.example.com\"\n\
             [runtime_image]\nimage = \"agents-tools:dev\"\n[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n",
            data.display()
        ),
    )
    .unwrap();
    let store = Store::open(data.join("agents.db")).await.unwrap();
    let tenant = store
        .operator()
        .create_tenant("acme", "u1")
        .await
        .unwrap()
        .id
        .to_string();
    drop(store);
    let today = chrono::Utc::now().date_naive().to_string();

    let mut problems = Vec::new();
    let mut checked = 0;
    for path in docs() {
        let text = std::fs::read_to_string(&path).unwrap();
        for cmd in quoted_commands(&text) {
            let args = substitute(&cmd, &tenant, &today);
            if args.first().map(String::as_str) == Some("run") {
                continue;
            }
            checked += 1;
            let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
                .arg("--config")
                .arg(&cfg)
                .args(&args)
                .env_remove("AGENTS_CONFIG")
                .output()
                .unwrap();
            // Exit code 2 is the argument parser rejecting the command.
            if out.status.code() == Some(2) {
                let rel = path
                    .strip_prefix(root())
                    .unwrap_or(&path)
                    .display()
                    .to_string();
                let err = String::from_utf8_lossy(&out.stderr);
                problems.push(format!(
                    "{rel}: `agentsd {cmd}` is rejected by the CLI: {}",
                    err.lines().next().unwrap_or("")
                ));
            }
        }
    }
    assert!(checked >= 10, "found only {checked} quoted commands");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

//! Multi-tenancy 8.3: every operator command shown in `README.md`,
//! `docs/deployment.md` and `docs/configuration.md` actually runs.
//!
//! Each `agentsd …` line of a shell code block (also `cargo run -p agentsd
//! -- …`) is run against a fresh database, with placeholders replaced by a
//! real tenant and agent. `agentsd run` itself is covered by the startup
//! tests and the assembly tests.

use std::path::Path;
use std::process::Command;

use agents_core::AgentId;
use agents_store::{AgentDefinition, IdentityKind, IdentityProfile, Store};

/// Identities of the documented `agentsd account` commands.
const DISCORD_USER: &str = "100000000000000001";
const LINE_USER: &str = "U11111111111111111111111111111111";

const DOCS: &[&str] = &["README.md", "docs/deployment.md", "docs/configuration.md"];

/// The argument lists of the documented `agentsd` commands of `text`.
fn documented_commands(text: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut in_shell = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_shell = !in_shell && (trimmed == "```sh" || trimmed == "```bash");
            continue;
        }
        if !in_shell {
            continue;
        }
        let command = trimmed.split(" #").next().unwrap_or("").trim();
        let rest = if let Some(r) = command.strip_prefix("cargo run -p agentsd -- ") {
            r
        } else if let Some(r) = command.strip_prefix("agentsd ") {
            r
        } else {
            continue;
        };
        let mut args: Vec<String> = rest.split_whitespace().map(str::to_owned).collect();
        if args.first().map(String::as_str) == Some("--config") {
            args.drain(..2);
        }
        out.push(args);
    }
    out
}

#[tokio::test]
async fn documented_operator_commands_run() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("agents.toml");
    std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let store = Store::open(dir.path().join("data").join("agents.db"))
        .await
        .unwrap();
    let tenant = store
        .operator()
        .create_tenant("docs", "owner-1")
        .await
        .unwrap()
        .id;
    store
        .tenant(tenant)
        .create_agent(AgentDefinition {
            slug: AgentId::new("ops").unwrap(),
            name: "Ops".into(),
            model: "claude-opus-5-5".into(),
            effort: Default::default(),
            network: Default::default(),
            instructions: String::new(),
            connectors: vec![],
            resources: None,
            disabled: false,
        })
        .await
        .unwrap();
    // A console account with both sign-in methods (`agentsd account`).
    let now = chrono::Utc::now();
    let person = store
        .accounts()
        .sign_in(
            &IdentityProfile {
                kind: IdentityKind::Discord,
                ext_id: DISCORD_USER.into(),
                display_name: "Mei".into(),
                username: "mei".into(),
            },
            now,
        )
        .await
        .unwrap()
        .person;
    store
        .accounts()
        .bind_identity(
            &person,
            &IdentityProfile {
                kind: IdentityKind::Line,
                ext_id: LINE_USER.into(),
                display_name: "Mei".into(),
                username: String::new(),
            },
            now,
        )
        .await
        .unwrap();
    // `agentsd operator grant` needs two-step verification on.
    let key = agents_store::MasterKey::from_bytes(&[1u8; 32]).unwrap();
    let secret = store.mfa().start_setup(&key, &person, now).await.unwrap();
    let code =
        agents_store::mfa::totp::code_at(&secret, agents_store::mfa::totp::step_of(now)).unwrap();
    store
        .mfa()
        .confirm_setup(&key, &person, &code, None, now)
        .await
        .unwrap();
    drop(store);

    let mut ran = 0;
    for doc in DOCS {
        let text = std::fs::read_to_string(root.join(doc)).unwrap();
        for args in documented_commands(&text) {
            match args.first().map(String::as_str) {
                // Long-running; covered elsewhere.
                Some("run") | None => continue,
                // Call Discord with the shared bot's token; run against a
                // mock Discord in `shared_bot_cli.rs`.
                Some("admin") if args.get(1).is_some_and(|a| a.starts_with("shared-")) => continue,
                Some(
                    "invite" | "tenant" | "billing" | "usage" | "admin" | "account" | "operator",
                ) => {}
                Some(other) => panic!("{doc} documents `agentsd {other}`, which does not exist"),
            }
            let args: Vec<String> = args
                .into_iter()
                .map(|a| {
                    a.replace("<tenant-id>", &tenant.to_string())
                        .replace("<discord-user-id>", DISCORD_USER)
                        .replace("<U…>", LINE_USER)
                })
                .collect();
            assert!(
                !args.iter().any(|a| a.contains('<')),
                "{doc}: unknown placeholder in {args:?}"
            );
            let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
                .arg("--config")
                .arg(&config)
                .args(&args)
                .env_remove("AGENTS_CONFIG")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{doc}: `agentsd {}` failed:\n{}{}",
                args.join(" "),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            ran += 1;
        }
    }
    // invite, tenant list / suspend / resume / set-quota / set-concurrency,
    // usage with and without --agent.
    assert!(ran >= 8, "only {ran} documented commands found");
}

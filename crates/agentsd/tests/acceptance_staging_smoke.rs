//! staging-e2e-session 5.3: the staging smoke check against an assembled
//! platform with a scripted model — every scenario passes, and a broken
//! agent makes the right scenario fail.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod acc_mt5;

use std::time::Duration;

use acc_mt5::*;
use agents_agent_loop::testing::text_response;
use agents_core::AgentId;
use agentsd::staging_smoke::{SMOKE_AGENT, SmokeConfig, run};

fn var(out: &str, key: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key} in {out}"))
        .to_owned()
}

async fn smoke_setup() -> (Daemon, SmokeConfig) {
    let d = Daemon::start_with(Opts {
        chat: true,
        testing_sessions: true,
        ..Opts::default()
    })
    .await;
    let mut text = std::fs::read_to_string(&d.config_path).unwrap();
    text.push_str("\n[testing]\ncli_sessions = true\n");
    std::fs::write(&d.config_path, text).unwrap();
    let ws = var(&d.cli(&["testing", "setup"]), "E2E_WORKSPACE");
    let cookie = |who: &str| {
        var(
            &d.cli(&["testing", "session", "--as", who]),
            &agentsd::testing_cli::cookie_var(who),
        )
    };
    let cfg = SmokeConfig {
        base: d.console.clone(),
        origin: ORIGIN.to_owned(),
        workspace: ws,
        owner_cookie: cookie("t_e2e_owner"),
        admin_cookie: cookie("t_e2e_admin"),
        outsider_cookie: cookie("t_e2e_outsider"),
        timeout: Duration::from_secs(10),
        quiet_wait: Duration::from_millis(500),
    };
    (d, cfg)
}

fn report(outcomes: &[agentsd::staging_smoke::Outcome]) -> String {
    outcomes
        .iter()
        .map(|o| o.line())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn every_scenario_passes() {
    let (d, cfg) = smoke_setup().await;
    // The direct message and the mention each get one reply.
    d.provider.push_response(text_response("hello from e2e"));
    d.provider.push_response(text_response("hi all"));
    let outcomes = run(cfg.clone()).await.unwrap();
    assert!(outcomes.iter().all(|o| o.passed()), "{}", report(&outcomes));
    assert_eq!(outcomes.len(), 8, "{}", report(&outcomes));
    // No `[github]` here: its scenario is skipped (github-connector 8.2).
    assert!(
        outcomes
            .iter()
            .any(|o| o.name == "github: not configured (skipped)"),
        "{}",
        report(&outcomes)
    );
    // Exactly two runs: the unmentioned message started none.
    assert_eq!(d.provider.request_count(), 2);
    // Running again reuses the agent.
    d.provider.push_response(text_response("again"));
    d.provider.push_response(text_response("again"));
    let again = run(cfg).await.unwrap();
    assert!(again.iter().all(|o| o.passed()), "{}", report(&again));
}

#[tokio::test]
async fn a_disabled_agent_fails_the_reply_scenarios() {
    let (d, cfg) = smoke_setup().await;
    d.provider.push_response(text_response("one"));
    d.provider.push_response(text_response("two"));
    assert!(run(cfg.clone()).await.unwrap().iter().all(|o| o.passed()));
    let ws: agents_core::TenantId = cfg.workspace.parse().unwrap();
    let spec = d
        .asm
        .directory
        .by_slug(ws, &AgentId::new(SMOKE_AGENT).unwrap())
        .unwrap();
    d.asm
        .directory
        .set_disabled(ws, spec.key, true)
        .await
        .unwrap();
    let outcomes = run(cfg).await.unwrap();
    let failed: Vec<_> = outcomes
        .iter()
        .filter(|o| !o.passed())
        .map(|o| o.name)
        .collect();
    assert!(
        failed.contains(&"direct message is answered"),
        "{}",
        report(&outcomes)
    );
    let line = outcomes
        .iter()
        .find(|o| o.name == "direct message is answered")
        .unwrap()
        .line();
    assert!(line.contains("disabled"), "{line}");
}

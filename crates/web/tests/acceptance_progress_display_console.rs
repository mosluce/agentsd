//! Blind acceptance tests: discord-progress-feedback, agent-management
//! "Agent 的進度顯示設定" (修改後生效 / 無效的值 / 其他租戶的 Agent) and
//! design D7 (advanced tab field, short create page without it).

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_core::{ProgressDisplay, TenantId};
use axum::http::StatusCode;

const ALL: [&str; 4] = ["off", "delete", "collapse", "keep"];

fn url(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}")
}

async fn stored(h: &H, ws: TenantId, slug: &str) -> ProgressDisplay {
    let spec = h.agent(ws, slug).unwrap();
    h.store
        .tenant(ws)
        .progress_display(spec.key)
        .await
        .unwrap()
        .unwrap()
}

/// The `<input ...>` radio tag for `v`.
fn radio(body: &str, v: &str) -> String {
    let needle = format!("name=\"progress_display\" value=\"{v}\"");
    let at = body
        .find(&needle)
        .unwrap_or_else(|| panic!("no radio for {v}"));
    let end = body[at..].find('>').unwrap() + at;
    body[at..end].to_owned()
}

fn checked_values(body: &str) -> Vec<&'static str> {
    ALL.iter()
        .copied()
        .filter(|v| radio(body, v).contains("checked"))
        .collect()
}

/// A world with Alice's workspace and agents `writer` and `keeper`.
async fn world() -> (H, B, TenantId) {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    for (n, s) in [("Writer", "writer"), ("Keeper", "keeper")] {
        let r = make_agent(&mut b, ws, n, s).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }
    (h, b, ws)
}

async fn post_advanced(b: &mut B, ws: TenantId, slug: &str, value: &str) -> R {
    let u = url(ws, slug);
    let csrf = b.get(&format!("{u}/advanced")).await.csrf();
    b.post(
        &u,
        &csrf,
        &[("section", "advanced"), ("progress_display", value)],
    )
    .await
}

#[tokio::test]
async fn advanced_tab_shows_four_options_default_delete() {
    let (h, mut b, ws) = world().await;
    let p = b.get(&format!("{}/advanced", url(ws, "writer"))).await;
    assert_eq!(p.status, StatusCode::OK);
    for v in ALL {
        radio(&p.body, v);
    }
    assert_eq!(checked_values(&p.body), ["delete"]);
    assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Delete);
}

#[tokio::test]
async fn setting_keep_persists_and_leaves_other_values_and_agents() {
    let (h, mut b, ws) = world().await;
    let before = h.agent(ws, "writer").unwrap();
    let r = post_advanced(&mut b, ws, "writer", "keep").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Keep);
    assert_eq!(stored(&h, ws, "keeper").await, ProgressDisplay::Delete);

    let after = h.agent(ws, "writer").unwrap();
    assert_eq!(after.name, before.name);
    assert_eq!(after.model, before.model);
    assert_eq!(after.effort, before.effort);
    assert_eq!(after.connectors, before.connectors);
    assert_eq!(after.instructions, before.instructions);
    let t = h.store.tenant(ws);
    assert_eq!(
        t.schedule_tools_enabled(after.key).await.unwrap(),
        t.schedule_tools_enabled(before.key).await.unwrap()
    );

    let p = b.get(&format!("{}/advanced", url(ws, "writer"))).await;
    assert_eq!(checked_values(&p.body), ["keep"]);
    let p = b.get(&format!("{}/advanced", url(ws, "keeper"))).await;
    assert_eq!(checked_values(&p.body), ["delete"]);
}

#[tokio::test]
async fn every_valid_value_round_trips() {
    let (h, mut b, ws) = world().await;
    for (v, want) in [
        ("off", ProgressDisplay::Off),
        ("collapse", ProgressDisplay::Collapse),
        ("keep", ProgressDisplay::Keep),
        ("delete", ProgressDisplay::Delete),
    ] {
        let r = post_advanced(&mut b, ws, "writer", v).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{v}: {}", r.body);
        assert_eq!(stored(&h, ws, "writer").await, want);
        let p = b.get(&format!("{}/advanced", url(ws, "writer"))).await;
        assert_eq!(checked_values(&p.body), [v]);
    }
}

#[tokio::test]
async fn settings_and_tools_sections_leave_progress_display_unchanged() {
    let (h, mut b, ws) = world().await;
    assert_eq!(
        post_advanced(&mut b, ws, "writer", "collapse").await.status,
        StatusCode::SEE_OTHER
    );
    let u = url(ws, "writer");

    // settings section without the field, with edited values
    let csrf = b.get(&u).await.csrf();
    let mut f = agent_form("Writer Renamed", "writer", MODEL_B);
    f.push(("section", "settings"));
    let r = b.post(&u, &csrf, &f).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let spec = h.agent(ws, "writer").unwrap();
    assert_eq!(spec.name, "Writer Renamed");
    assert_eq!(spec.model, MODEL_B);
    assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Collapse);

    // tools section without the field
    let csrf = b.get(&format!("{u}/tools")).await.csrf();
    let mut f = agent_form("Writer Renamed", "writer", MODEL_B);
    f.push(("section", "tools"));
    f.push(("connectors", "gdrive"));
    let r = b.post(&u, &csrf, &f).await;
    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        r.status
    );
    assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Collapse);
}

#[tokio::test]
async fn invalid_values_are_rejected_and_unchanged() {
    let (h, mut b, ws) = world().await;
    assert_eq!(
        post_advanced(&mut b, ws, "writer", "keep").await.status,
        StatusCode::SEE_OTHER
    );
    let long = "k".repeat(5000);
    for bad in ["on", "", "Delete", "KEEP", " keep", long.as_str()] {
        let r = post_advanced(&mut b, ws, "writer", bad).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "value {:?}: {}",
            &bad[..bad.len().min(20)],
            r.body
        );
        assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Keep);
    }
    // the page still shows the stored value
    let p = b.get(&format!("{}/advanced", url(ws, "writer"))).await;
    assert_eq!(checked_values(&p.body), ["keep"]);
}

#[tokio::test]
async fn post_without_csrf_is_rejected() {
    let (h, mut b, ws) = world().await;
    let u = url(ws, "writer");
    let r = b
        .post_with(
            &u,
            &[("section", "advanced"), ("progress_display", "keep")],
            &[(axum::http::header::ORIGIN, ORIGIN)],
        )
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    let r = b
        .post(
            &u,
            "wrong-token",
            &[("section", "advanced"), ("progress_display", "keep")],
        )
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Delete);
}

#[tokio::test]
async fn other_tenants_agent_is_404_and_unchanged() {
    let (h, mut b, ws) = world().await;
    let ws2 = h.ws("Elsewhere", CAROL).await;
    let mut carol = h.login(CAROL, "Carol").await;
    let r = make_agent(&mut carol, ws2, "Writer", "writer").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Alice posts against Carol's workspace URL
    let csrf = b
        .get(&format!("{}/advanced", url(ws, "writer")))
        .await
        .csrf();
    let r = b
        .post(
            &url(ws2, "writer"),
            &csrf,
            &[("section", "advanced"), ("progress_display", "keep")],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(stored(&h, ws2, "writer").await, ProgressDisplay::Delete);
    assert_eq!(stored(&h, ws, "writer").await, ProgressDisplay::Delete);

    // and cannot read the foreign advanced tab
    let g = b.get(&format!("{}/advanced", url(ws2, "writer"))).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn short_create_page_has_no_field_and_new_agent_is_delete() {
    let (h, mut b, ws) = world().await;
    let p = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(!p.body.contains("progress_display"));
    let r = make_agent(&mut b, ws, "Third", "third").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(stored(&h, ws, "third").await, ProgressDisplay::Delete);
}

/// Text nodes that look like a bare Fluent key (a missing translation is
/// rendered as its key).
fn bare_keys(body: &str) -> Vec<String> {
    let mut out = vec![];
    for seg in body.split('>').skip(1) {
        let text = seg.split('<').next().unwrap().trim();
        if !text.is_empty()
            && text.contains('-')
            && text
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && ["agents-", "common-", "nav-", "console-"]
                .iter()
                .any(|p| text.starts_with(p))
        {
            out.push(text.to_owned());
        }
    }
    out
}

#[tokio::test]
async fn advanced_tab_renders_in_all_locales_without_missing_keys() {
    let (_h, mut b, ws) = world().await;
    let path = format!("{}/advanced", url(ws, "writer"));
    let mut seen = vec![];
    for lang in ["en", "ja", "zh-Hant"] {
        b.accept_language = Some(lang.to_owned());
        let p = b.get(&path).await;
        assert_eq!(p.status, StatusCode::OK);
        assert_eq!(p.html_lang(), lang);
        assert!(
            bare_keys(&p.body).is_empty(),
            "{lang}: {:?}",
            bare_keys(&p.body)
        );
        assert_eq!(checked_values(&p.body), ["delete"]);
        seen.push(p.body);
    }
    // the three locales are actually different pages
    assert_ne!(seen[0], seen[1]);
    assert_ne!(seen[0], seen[2]);
}

//! Blind acceptance tests: owner-dm-agent web-console scenarios.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_core::TenantId;
use axum::http::StatusCode;

struct W {
    h: H,
    ws: TenantId,
    a: B,
}

async fn world() -> W {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    for (n, s) in [("Writer", "writer"), ("Keeper", "keeper")] {
        let r = make_agent(&mut a, ws, n, s).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }
    W { h, ws, a }
}

fn page(ws: TenantId) -> String {
    format!("/console/w/{ws}/settings")
}
fn post_path(ws: TenantId) -> String {
    format!("/console/w/{ws}/settings/default-agent")
}
async fn current(w: &W) -> Option<agents_core::AgentKey> {
    w.h.store.tenant(w.ws).default_agent().await.unwrap()
}

#[tokio::test]
async fn owner_sets_then_clears() {
    let mut w = world().await;
    let writer = w.h.agent(w.ws, "writer").unwrap();
    let r =
        w.a.submit(&page(w.ws), &post_path(w.ws), &[("agent", "writer")])
            .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().ends_with("/settings#default-agent"),
        "{}",
        r.location()
    );
    assert_eq!(current(&w).await, Some(writer.key));
    let p = w.a.get(&page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(p.body.contains("id=\"default-agent\""));
    assert!(p.body.contains("Default agent saved."), "flash");
    assert!(p.body.contains("Writer"));
    assert!(p.body.contains("id=\"default-agent-select\""));
    assert!(!p.body.contains("default-agent-owner-only"));
    let sel = p.body.find("value=\"writer\"").expect("writer option");
    let tag_end = p.body[sel..].find('>').unwrap();
    assert!(
        p.body[sel..sel + tag_end].contains("selected"),
        "{}",
        &p.body[sel..sel + tag_end]
    );
    assert!(p.body.contains("value=\"keeper\""));

    let r =
        w.a.submit(&page(w.ws), &post_path(w.ws), &[("agent", "")])
            .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(current(&w).await, None);
    let p = w.a.get(&page(w.ws)).await;
    assert!(p.body.contains("Default agent cleared."));
    assert!(p.body.contains("Not set"));
}

#[tokio::test]
async fn whitespace_clears() {
    let mut w = world().await;
    let k = w.h.agent(w.ws, "keeper").unwrap().key;
    w.h.store
        .tenant(w.ws)
        .set_default_agent(Some(k))
        .await
        .unwrap();
    let r =
        w.a.submit(&page(w.ws), &post_path(w.ws), &[("agent", "  ")])
            .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(current(&w).await, None);
}

#[tokio::test]
async fn disabled_agent_labelled() {
    let mut w = world().await;
    let edit = format!("/console/w/{}/agents/keeper", w.ws);
    let r = w.a.submit(&edit, &format!("{edit}/disable"), &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let p = w.a.get(&page(w.ws)).await;
    assert!(p.body.contains("Keeper (disabled)"), "{}", p.body);
}

#[tokio::test]
async fn admin_sees_value_without_controls_and_post_rejected() {
    let w = world().await;
    let k = w.h.agent(w.ws, "writer").unwrap().key;
    w.h.store
        .tenant(w.ws)
        .set_default_agent(Some(k))
        .await
        .unwrap();
    w.h.add_admin(w.ws, BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let p = bob.get(&page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(p.body.contains("id=\"default-agent\""));
    assert!(p.body.contains("Writer"));
    assert!(!p.body.contains("default-agent-select"));
    assert!(!p.body.contains("settings/default-agent"));
    // timezone-admin-editable: the read-only state says why.
    let hint = &p.body[p
        .body
        .find("id=\"default-agent-owner-only\"")
        .expect("owner-only hint")..];
    assert!(hint[..hint.find("</p>").unwrap()].contains("Only workspace owners can do this."));
    let csrf = p.csrf();
    let r = bob
        .post(&post_path(w.ws), &csrf, &[("agent", "keeper")])
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.body.contains("Only workspace owners can do this."));
    assert_eq!(current(&w).await, Some(k));
    let r = bob.post(&post_path(w.ws), &csrf, &[("agent", "")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(current(&w).await, Some(k));
}

#[tokio::test]
async fn unknown_and_foreign_agents_rejected() {
    let mut w = world().await;
    let k = w.h.agent(w.ws, "writer").unwrap().key;
    w.h.store
        .tenant(w.ws)
        .set_default_agent(Some(k))
        .await
        .unwrap();
    let ws2 = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let r = make_agent(&mut bob, ws2, "Foreign", "foreign").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // Auto-default of the first agent; clear it so the check below is about rejection.
    w.h.store.tenant(ws2).set_default_agent(None).await.unwrap();
    for slug in ["foreign", "nope"] {
        let r =
            w.a.submit(&page(w.ws), &post_path(w.ws), &[("agent", slug)])
                .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{slug}: {}", r.body);
        assert!(r.location().ends_with("/settings#default-agent"));
        assert_eq!(current(&w).await, Some(k), "{slug}");
        let p = w.a.get(&page(w.ws)).await;
        assert!(
            p.body
                .contains("That agent does not exist in this workspace.")
        );
        assert!(!p.body.contains("value=\"foreign\""));
    }
    assert_eq!(w.h.store.tenant(ws2).default_agent().await.unwrap(), None);
}

#[tokio::test]
async fn csrf_failure_changes_nothing() {
    let mut w = world().await;
    let k = w.h.agent(w.ws, "writer").unwrap().key;
    w.h.store
        .tenant(w.ws)
        .set_default_agent(Some(k))
        .await
        .unwrap();
    let _ = w.a.get(&page(w.ws)).await;
    let r =
        w.a.post(&post_path(w.ws), "bogus", &[("agent", "keeper")])
            .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    let r =
        w.a.post_with(
            &post_path(w.ws),
            &[("agent", "")],
            &[(axum::http::header::ORIGIN, ORIGIN)],
        )
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert_eq!(current(&w).await, Some(k));
}

#[tokio::test]
async fn renders_in_all_languages() {
    let mut w = world().await;
    for (accept, title, none) in [
        ("en", "Default agent", "Not set"),
        ("zh-TW", "預設 Agent", "不設定"),
        ("ja", "デフォルト Agent", "未設定"),
    ] {
        w.a.accept_language = Some(accept.into());
        let p = w.a.get(&page(w.ws)).await;
        assert_eq!(p.status, StatusCode::OK);
        assert!(p.body.contains(title), "{accept}");
        assert!(p.body.contains(none), "{accept}");
        assert!(!p.body.contains("settings-dm-"), "{accept}: raw key leaked");
    }
}

#[tokio::test]
async fn search_finds_dm_setting() {
    let mut w = world().await;
    for q in ["%E7%A7%81%E8%A8%8A", "DM", "direct+message"] {
        let p = w.a.get(&format!("/console/w/{}/search?q={q}", w.ws)).await;
        assert_eq!(p.status, StatusCode::OK);
        assert!(
            p.body.contains("/settings#default-agent"),
            "q={q}: {}",
            p.body
        );
    }
}

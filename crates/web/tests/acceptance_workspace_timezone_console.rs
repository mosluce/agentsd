//! workspace-timezone: the workspace time zone on the console settings page
//! (web-console "管理租戶設定", design D6).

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
    let a = h.login(ALICE, "Alice").await;
    W { h, ws, a }
}

fn page(ws: TenantId) -> String {
    format!("/console/w/{ws}/settings")
}
fn post_path(ws: TenantId) -> String {
    format!("/console/w/{ws}/settings/timezone")
}
async fn current(w: &W) -> Option<String> {
    w.h.store
        .tenant(w.ws)
        .info()
        .await
        .unwrap()
        .unwrap()
        .timezone
}

/// The `<option>` tag for `value` in the time zone select.
fn option_tag<'a>(body: &'a str, value: &str) -> &'a str {
    let select = &body[body.find("id=\"timezone-select\"").expect("select")..];
    let at = select
        .find(&format!("<option value=\"{value}\""))
        .expect("option");
    let tag = &select[at..];
    &tag[..tag.find('>').unwrap()]
}

#[tokio::test]
async fn owner_sets_then_clears() {
    let mut w = world().await;
    let p = w.a.get(&page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(p.body.contains("id=\"timezone\""));
    assert!(p.body.contains("Not set (UTC)"));
    assert!(option_tag(&p.body, "").contains("selected"));
    assert_eq!(current(&w).await, None);

    let r =
        w.a.submit(
            &page(w.ws),
            &post_path(w.ws),
            &[("timezone", "Asia/Taipei")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().ends_with("/settings#timezone"),
        "{}",
        r.location()
    );
    assert_eq!(current(&w).await.as_deref(), Some("Asia/Taipei"));
    let p = w.a.get(&page(w.ws)).await;
    assert!(p.body.contains("Time zone saved."), "flash");
    assert!(option_tag(&p.body, "Asia/Taipei").contains("selected"));
    assert!(!option_tag(&p.body, "").contains("selected"));

    let r =
        w.a.submit(&page(w.ws), &post_path(w.ws), &[("timezone", "")])
            .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(current(&w).await, None);
    let p = w.a.get(&page(w.ws)).await;
    assert!(p.body.contains("Time zone cleared; UTC is used."));
    assert!(p.body.contains("Not set (UTC)"));
}

#[tokio::test]
async fn invalid_zone_is_a_field_error() {
    let mut w = world().await;
    w.h.store
        .tenant(w.ws)
        .set_timezone(Some("Asia/Tokyo"))
        .await
        .unwrap();
    let r =
        w.a.submit(
            &page(w.ws),
            &post_path(w.ws),
            &[("timezone", "Taipei/Standard")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.body.contains("id=\"timezone-error\""), "{}", r.body);
    assert!(r.body.contains("Taipei/Standard"), "{}", r.body);
    assert_eq!(current(&w).await.as_deref(), Some("Asia/Tokyo"));
}

/// timezone-admin-editable: admins set and clear the zone like owners.
#[tokio::test]
async fn admin_sets_then_clears() {
    let w = world().await;
    w.h.store
        .tenant(w.ws)
        .set_timezone(Some("Asia/Taipei"))
        .await
        .unwrap();
    w.h.add_admin(w.ws, BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let p = bob.get(&page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(option_tag(&p.body, "Asia/Taipei").contains("selected"));
    assert!(p.body.contains("settings/timezone"));

    let r = bob
        .submit(&page(w.ws), &post_path(w.ws), &[("timezone", "Asia/Tokyo")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(current(&w).await.as_deref(), Some("Asia/Tokyo"));
    let p = bob.get(&page(w.ws)).await;
    assert!(p.body.contains("Time zone saved."), "flash");

    let r = bob
        .submit(&page(w.ws), &post_path(w.ws), &[("timezone", "")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(current(&w).await, None);

    let r = bob
        .submit(
            &page(w.ws),
            &post_path(w.ws),
            &[("timezone", "Taipei/Standard")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(current(&w).await, None);
}

#[tokio::test]
async fn non_member_post_rejected() {
    let w = world().await;
    // Bob owns another workspace, so he holds a valid session and token.
    let own = w.h.ws("Bobco", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let csrf = bob.get(&page(own)).await.csrf();
    let r = bob
        .post(&post_path(w.ws), &csrf, &[("timezone", "Asia/Tokyo")])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    assert_eq!(current(&w).await, None);
}

#[tokio::test]
async fn csrf_failure_changes_nothing() {
    let mut w = world().await;
    let _ = w.a.get(&page(w.ws)).await;
    let r =
        w.a.post(&post_path(w.ws), "bogus", &[("timezone", "Asia/Taipei")])
            .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert_eq!(current(&w).await, None);
}

#[tokio::test]
async fn renders_in_all_languages() {
    let mut w = world().await;
    for (accept, title, none) in [
        ("en", "Time zone", "Not set (UTC)"),
        ("zh-TW", "時區", "未設定（UTC）"),
        ("ja", "タイムゾーン", "未設定（UTC）"),
    ] {
        w.a.accept_language = Some(accept.into());
        let p = w.a.get(&page(w.ws)).await;
        assert_eq!(p.status, StatusCode::OK);
        assert!(p.body.contains(title), "{accept}");
        assert!(p.body.contains(none), "{accept}");
        assert!(!p.body.contains("settings-tz-"), "{accept}: raw key leaked");
    }
}

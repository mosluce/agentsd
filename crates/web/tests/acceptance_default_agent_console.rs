//! Blind acceptance: web-console 預設 Agent (auto default, text).

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use axum::http::StatusCode;

#[tokio::test]
async fn first_agent_created_in_console_becomes_default_second_does_not() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    assert_eq!(h.store.tenant(ws).default_agent().await.unwrap(), None);
    let r = make_agent(&mut a, ws, "Writer", "writer").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let w = h.agent(ws, "writer").unwrap();
    assert_eq!(
        h.store.tenant(ws).default_agent().await.unwrap(),
        Some(w.key)
    );
    let r = make_agent(&mut a, ws, "Keeper", "keeper").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        h.store.tenant(ws).default_agent().await.unwrap(),
        Some(w.key)
    );
}

#[tokio::test]
async fn settings_text_says_default_agent_and_channels_still_need_binding() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    let r = make_agent(&mut a, ws, "Writer", "writer").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    for (lang, title) in [
        ("en", "Default agent"),
        ("zh-TW", "預設 Agent"),
        ("ja", "デフォルト Agent"),
    ] {
        a.accept_language = Some(lang.into());
        let p = a.get(&format!("/console/w/{ws}/settings")).await;
        assert_eq!(p.status, StatusCode::OK);
        assert!(p.body.contains(title), "{lang}");
        assert!(
            p.body.contains("/agent bind"),
            "{lang}: channel binding note"
        );
        assert!(p.body.contains("id=\"default-agent\""), "{lang}");
    }
}

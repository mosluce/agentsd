//! Tasks 3.1–3.4: mock smoke test, `/calendar connect` OAuth flow (signed
//! link, state cookie, PKCE, calendar.app.created only), connecting without
//! creating any calendar (gcal-multi-calendar D2), and disconnect without
//! revocation.

mod common;

use std::time::{SystemTime, UNIX_EPOCH};

use agents_connector_gcal::{CALENDAR_APP_CREATED_SCOPE, CONNECTOR_ID, CalendarError};
use agents_store::SecretString;
use agents_web::LinkPayload;
use agents_web::signed_link;
use axum::http::{StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use sha2::{Digest, Sha256};
use url::Url;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn signed(agent_id: &str, purpose: &str, expires_at: u64, key: &str) -> String {
    let payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of(agent_id),
        discord_user_id: "discord-user-1".into(),
        purpose: purpose.into(),
        expires_at,
        return_to: None,
    };
    signed_link::sign(&payload, key.as_bytes())
}

fn connect_url(token: &str) -> String {
    let mut u = Url::parse("https://agents.example.com/calendar/connect").unwrap();
    u.query_pairs_mut().append_pair("t", token);
    u.to_string()
}

async fn has_credential(h: &Harness, id: &str) -> bool {
    h.agent_store(id)
        .await
        .has_calendar_credential()
        .await
        .unwrap()
}

fn assert_no_secret(h: &Harness, text: &str) {
    for s in h.mock.all_secrets() {
        assert!(!text.contains(&s), "secret leaked: {text}");
    }
}

// ---- 3.1 ------------------------------------------------------------------

#[tokio::test]
async fn mock_smoke_records_requests_and_serves_calendar_api() {
    let (mock, url) = start_mock().await;
    let http = reqwest::Client::new();
    // Token endpoint.
    let resp = http
        .post(url.join("token").unwrap())
        .header("content-type", "application/x-www-form-urlencoded")
        .body(
            url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs([
                    ("grant_type", "authorization_code"),
                    ("code", "smoke"),
                    ("code_verifier", "v"),
                    ("client_id", CLIENT_ID),
                    ("client_secret", CLIENT_SECRET),
                ])
                .finish(),
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let tok: serde_json::Value = resp.json().await.unwrap();
    let access = tok["access_token"].as_str().unwrap().to_owned();
    assert_eq!(tok["scope"], CALENDAR_APP_CREATED_SCOPE);
    assert_eq!(tok["refresh_token"], refresh_for("smoke"));

    // Calendars insert/get, events insert/list/patch/delete.
    let api = url.join("calendar/v3/").unwrap();
    let cal: serde_json::Value = http
        .post(api.join("calendars").unwrap())
        .bearer_auth(&access)
        .json(&serde_json::json!({ "summary": "S", "timeZone": "UTC" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cal_id = cal["id"].as_str().unwrap().to_owned();
    let mut cal_url = api.clone();
    cal_url
        .path_segments_mut()
        .unwrap()
        .pop_if_empty()
        .extend(["calendars", &cal_id]);
    let got = http
        .get(cal_url.clone())
        .bearer_auth(&access)
        .send()
        .await
        .unwrap();
    assert_eq!(got.status(), 200);
    let mut events = cal_url.clone();
    events.path_segments_mut().unwrap().push("events");
    let ev: serde_json::Value = http
        .post(events.clone())
        .bearer_auth(&access)
        .json(&serde_json::json!({ "summary": "Pay bill" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let eid = ev["id"].as_str().unwrap().to_owned();
    let mut one = events.clone();
    one.path_segments_mut().unwrap().push(&eid);
    let patched = http
        .patch(one.clone())
        .bearer_auth(&access)
        .json(&serde_json::json!({ "location": "Home" }))
        .send()
        .await
        .unwrap();
    assert_eq!(patched.status(), 200);
    let list: serde_json::Value = http
        .get(events.clone())
        .bearer_auth(&access)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["items"][0]["summary"], "Pay bill");
    assert_eq!(list["items"][0]["location"], "Home");
    let del = http.delete(one).bearer_auth(&access).send().await.unwrap();
    assert_eq!(del.status(), 204);

    // Unauthenticated calls are rejected.
    let unauth = http.get(cal_url).send().await.unwrap();
    assert_eq!(unauth.status(), 401);

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 8);
    assert_eq!(mock.calendar_inserts().len(), 1);
    let secrets = mock.all_secrets();
    assert!(secrets.contains(&access));
    assert!(secrets.contains(&refresh_for("smoke")));
    assert!(secrets.contains(&CLIENT_SECRET.to_owned()));
}

#[tokio::test]
async fn tools_are_platform_tools_and_connector_id() {
    let h = Harness::start().await;
    assert_eq!(CONNECTOR_ID, "gcal");
    assert_eq!(
        CALENDAR_APP_CREATED_SCOPE,
        "https://www.googleapis.com/auth/calendar.app.created"
    );
    for t in h.gcal.tools() {
        assert!(!t.uses_sandbox());
    }
}

// ---- 3.2 ------------------------------------------------------------------

#[tokio::test]
async fn connect_link_is_signed_time_limited_and_bound_to_agent() {
    let h = Harness::start().await;
    let before = now_secs();
    let link = h.connect_link("agent-a").await;
    assert!(
        link.as_str()
            .starts_with("https://agents.example.com/calendar/connect?t=")
    );
    let token = query(&link, "t").unwrap();
    let payload = signed_link::verify(&token, LINK_KEY.as_bytes(), SystemTime::now()).unwrap();
    assert_eq!(payload.agent_key, key_of("agent-a"));
    assert_eq!(payload.tenant_id, agents_core::testing::TEST_TENANT_ID);
    assert_eq!(payload.discord_user_id, "discord-user-1");
    assert_eq!(payload.purpose, "gcal-connect");
    assert!((before + 600..=before + 602).contains(&payload.expires_at));

    let err = h
        .gcal
        .service()
        .connect_link(&spec("not-enabled"), "u")
        .await
        .unwrap_err();
    assert!(matches!(err, CalendarError::NotEnabled(_)), "{err}");

    // Enabled in the spec, but no such agent in the store.
    let mut ghost = spec("ghost");
    ghost.connectors = vec![CONNECTOR_ID.into()];
    let err = h
        .gcal
        .service()
        .connect_link(&ghost, "u")
        .await
        .unwrap_err();
    assert!(matches!(err, CalendarError::NotFound(_)), "{err}");
}

#[tokio::test]
async fn authorize_url_requests_only_calendar_app_created_with_pkce() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;

    assert_eq!(
        authorize.as_str().split('?').next().unwrap(),
        h.mock_url.join("authorize").unwrap().as_str()
    );
    // Exactly one scope parameter holding exactly one scope.
    assert_eq!(all_query(&authorize, "scope"), [CALENDAR_APP_CREATED_SCOPE]);
    assert!(query(&authorize, "include_granted_scopes").is_none());
    assert_eq!(query(&authorize, "client_id").unwrap(), CLIENT_ID);
    assert_eq!(query(&authorize, "response_type").unwrap(), "code");
    assert_eq!(query(&authorize, "access_type").unwrap(), "offline");
    assert_eq!(query(&authorize, "prompt").unwrap(), "consent");
    assert_eq!(query(&authorize, "code_challenge_method").unwrap(), "S256");
    assert_eq!(
        query(&authorize, "redirect_uri").unwrap(),
        "https://agents.example.com/calendar/callback"
    );
    let challenge = query(&authorize, "code_challenge").unwrap();
    assert_eq!(challenge.len(), 43);
    let state = query(&authorize, "state").unwrap();
    assert!(state.len() >= 43);
    assert!(!state.contains("agent-a"));
    assert!(cookie.starts_with("gcal_oauth_state="));
    assert_eq!(cookie, format!("gcal_oauth_state={state}"));
    assert!(!authorize.as_str().contains(CLIENT_SECRET));

    // The code exchange sends the verifier matching the challenge.
    let resp = h
        .get(
            Harness::callback_url(&state, "code-a").as_str(),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let exchange = h.mock.token_requests("authorization_code");
    assert_eq!(exchange.len(), 1);
    let form = exchange[0].form();
    let verifier = &form["code_verifier"];
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        challenge
    );
    assert_eq!(
        form["redirect_uri"],
        "https://agents.example.com/calendar/callback"
    );
    assert_eq!(form["code"], "code-a");
    assert!(!authorize.as_str().contains(verifier.as_str()));
}

#[tokio::test]
async fn connect_response_sets_cookie_attributes_and_headers() {
    let h = Harness::start().await;
    let link = h.connect_link("agent-b").await;
    let resp = h.get(link.as_str(), None).await;
    assert!(resp.status().is_redirection());
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    for attr in [
        "Path=/calendar",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
        "Max-Age=600",
    ] {
        assert!(set_cookie.contains(attr), "{set_cookie}");
    }
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
}

#[tokio::test]
async fn expired_tampered_or_wrong_purpose_links_are_rejected() {
    let h = Harness::start().await;
    let expired = signed("agent-a", "gcal-connect", now_secs() - 1, LINK_KEY);
    let wrong_key = signed("agent-a", "gcal-connect", now_secs() + 600, "other-key");
    let drive_link = signed("agent-a", "gdrive-connect", now_secs() + 600, LINK_KEY);
    let valid = query(&h.connect_link("agent-a").await, "t").unwrap();
    // Flip one character in the signed payload.
    let mut tampered: Vec<char> = valid.chars().collect();
    tampered[3] = if tampered[3] == 'A' { 'B' } else { 'A' };
    let tampered: String = tampered.into_iter().collect();
    // A link for an agent without the gcal connector.
    let not_enabled = signed("agent-z", "gcal-connect", now_secs() + 600, LINK_KEY);

    for (name, token) in [
        ("expired", expired),
        ("wrong key", wrong_key),
        ("drive purpose", drive_link),
        ("tampered", tampered),
        ("empty", String::new()),
        ("garbage", "not-a-token".into()),
        ("not enabled", not_enabled),
    ] {
        let resp = h.get(&connect_url(&token), None).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{name}");
        assert!(resp.headers().get(header::SET_COOKIE).is_none(), "{name}");
        assert!(resp.headers().get(header::LOCATION).is_none(), "{name}");
        let body = body_string(resp).await;
        assert!(body.contains("Google services"), "{name}: {body}");
    }
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn state_mismatch_or_missing_cookie_is_rejected() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();

    // No cookie.
    let resp = h
        .get(Harness::callback_url(&state, "code-a").as_str(), None)
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // Cookie of another flow.
    let resp = h
        .get(
            Harness::callback_url(&state, "code-a").as_str(),
            Some("gcal_oauth_state=other"),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // Matching cookie but unknown state.
    let resp = h
        .get(
            Harness::callback_url("forged", "code-a").as_str(),
            Some("gcal_oauth_state=forged"),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // Drive's state cookie does not count.
    let resp = h
        .get(
            Harness::callback_url(&state, "code-a").as_str(),
            Some(&format!("gdrive_oauth_state={state}")),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(h.mock.token_requests("authorization_code").is_empty());
    assert!(!has_credential(&h, "agent-a").await);

    // The genuine flow still works once, and only once.
    let resp = h
        .get(
            Harness::callback_url(&state, "code-a").as_str(),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = h
        .get(
            Harness::callback_url(&state, "code-a").as_str(),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(h.mock.token_requests("authorization_code").len(), 1);
}

#[tokio::test]
async fn insufficient_scope_is_rejected() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "noscope-1").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body = body_string(resp).await;
    assert!(body.contains("Google services"), "{body}");
    assert!(!has_credential(&h, "agent-a").await);
    assert!(h.mock.calendar_requests().is_empty());
    assert!(h.calendars_of("agent-a").await.is_empty());
}

#[tokio::test]
async fn extra_granted_scope_is_accepted() {
    let h = Harness::start().await;
    h.connect_ok("agent-b", "widescope-1").await;
    assert!(has_credential(&h, "agent-b").await);
}

#[tokio::test]
async fn missing_refresh_token_is_rejected() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "norefresh-1").await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert!(!has_credential(&h, "agent-a").await);
    assert!(h.mock.calendar_requests().is_empty());
}

#[tokio::test]
async fn rejected_code_exchange_stores_nothing() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "bad-code").await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert!(!has_credential(&h, "agent-a").await);
}

#[tokio::test]
async fn user_cancelling_at_google_stores_nothing() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let mut cb = Url::parse("https://agents.example.com/calendar/callback").unwrap();
    cb.query_pairs_mut()
        .append_pair("state", &state)
        .append_pair("error", "access_denied");
    let resp = h.get(cb.as_str(), Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_string(resp).await;
    assert!(body.contains("not connected"), "{body}");
    assert!(h.mock.requests().is_empty());
    assert!(!has_credential(&h, "agent-a").await);
}

#[tokio::test]
async fn connector_disabled_before_callback_is_rejected() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-c").await;
    let state = query(&authorize, "state").unwrap();
    // An admin disables the connector while the user is at Google.
    let mut s = spec("agent-c");
    s.connectors.clear();
    agents_store::testing::register_test_agents(&h.store, &[s])
        .await
        .unwrap();
    let resp = h
        .get(
            Harness::callback_url(&state, "code-c").as_str(),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(h.mock.requests().is_empty());
    assert!(!has_credential(&h, "agent-c").await);
}

#[tokio::test]
async fn callback_saves_encrypted_credential_and_caches_access_token() {
    let h = Harness::start().await;
    let page = h.connect_ok("agent-a", "code-a").await;
    assert_no_secret(&h, &page);

    let store = h.agent_store("agent-a").await;
    let cred = store
        .calendar_credential(&master_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cred.refresh_token.expose(), refresh_for("code-a"));
    // Only one token request and no Calendar request at all.
    assert_eq!(
        h.mock
            .requests()
            .iter()
            .filter(|r| r.path.ends_with("/token"))
            .count(),
        1
    );
    assert!(h.mock.calendar_requests().is_empty());
    // The access token of the exchange is cached and used afterwards.
    let cal = h.record_calendar("agent-a", "Plans").await;
    h.gcal
        .service()
        .rename(&spec("agent-a"), &cal, "Plans 2")
        .await
        .unwrap();
    let patch = &h.mock.calendar_requests()[0];
    assert_eq!(patch.auth.as_deref(), Some("Bearer ya29.ACCESS-1"));
    assert_eq!(h.mock.token_requests("refresh_token").len(), 0);
    // The credential belongs to agent-a only.
    assert!(!has_credential(&h, "agent-b").await);
}

#[tokio::test]
async fn done_page_escapes_html_and_sets_headers() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "code-a").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(resp.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    // The state cookie is cleared.
    let cleared = resp.headers().get_all(header::SET_COOKIE).iter().any(|v| {
        v.to_str()
            .unwrap()
            .starts_with("gcal_oauth_state=; Max-Age=0")
    });
    assert!(cleared);
    let body = body_string(resp).await;
    assert!(!body.contains("<A>"), "{body}");
    assert!(body.contains("Helper &lt;A&gt; &amp; Co"), "{body}");
}

// ---- 3.3 (gcal-multi-calendar 2.1: connecting creates no calendar) --------

#[tokio::test]
async fn first_connect_creates_no_calendar() {
    let h = Harness::start().await;
    let page = h.connect_ok("agent-a", "code-a").await;

    assert!(h.mock.calendar_requests().is_empty(), "no Calendar request");
    assert!(h.mock.calendars().is_empty(), "no calendar at Google");
    assert!(h.calendars_of("agent-a").await.is_empty());
    assert!(has_credential(&h, "agent-a").await);

    assert!(page.contains("Google Calendar connected"), "{page}");
    assert!(page.contains("Helper &lt;A&gt; &amp; Co"), "{page}");
    assert!(page.contains("creates its own calendars"), "{page}");
    assert!(
        page.contains("close this page") && !page.contains("Discord"),
        "{page}"
    );
}

#[tokio::test]
async fn reconnect_keeps_existing_calendars() {
    let mut h = Harness::start().await;
    h.connect_ok("agent-a", "code-a").await;
    let first = h.record_calendar("agent-a", "行程").await;
    let second = h.record_calendar("agent-a", "專案 X").await;
    let before = h.calendars_of("agent-a").await;
    h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    h.restart();
    h.mock.clear_requests();

    h.connect_ok("agent-a", "code-a2").await;
    assert!(h.mock.calendar_requests().is_empty(), "no Calendar request");
    assert_eq!(h.calendars_of("agent-a").await, before);
    assert_eq!(h.mock.calendars().len(), 2);
    assert!(h.mock.calendar(&first).is_some() && h.mock.calendar(&second).is_some());
    // The new credential replaced the old one.
    let cred = h
        .agent_store("agent-a")
        .await
        .calendar_credential(&master_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cred.refresh_token.expose(), refresh_for("code-a2"));
}

#[tokio::test]
async fn calendar_api_outage_does_not_affect_connecting() {
    let h = Harness::start().await;
    h.mock.state().calendar_api_fails = true;
    h.connect_ok("agent-a", "code-a").await;
    assert!(has_credential(&h, "agent-a").await);
    assert!(h.mock.calendar_requests().is_empty());
}

// ---- 3.4 ------------------------------------------------------------------

#[tokio::test]
async fn disconnect_deletes_credential_without_revoking_and_keeps_calendar() {
    let h = Harness::start().await;
    h.connect_ok("agent-a", "code-a").await;
    let cal_id = h.record_calendar("agent-a", "行程").await;
    let cal = h.calendars_of("agent-a").await;
    // agent-a also has a Drive credential (same Google account).
    let drive_token = SecretString::new(refresh_for("code-a"));
    h.agent_store("agent-a")
        .await
        .save_drive_credential(&master_key(), &drive_token, &[DRIVE_FILE_SCOPE.to_owned()])
        .await
        .unwrap();

    let out = h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    assert!(out.had_credential);

    assert!(h.mock.revoke_requests().is_empty(), "no revoke request");
    assert!(h.mock.state().revoked.is_empty());
    assert!(!has_credential(&h, "agent-a").await);
    // The calendar records and the calendar itself are kept.
    assert_eq!(h.calendars_of("agent-a").await, cal);
    assert!(h.mock.calendar(&cal_id).is_some());
    let status = h.gcal.service().status(&spec("agent-a")).await.unwrap();
    assert!(!status.connected);
    assert_eq!(status.calendars.len(), 1);
    assert_eq!(status.calendars[0].calendar_id, cal_id);
    // Drive's credential of the same agent is unaffected.
    let store = h.agent_store("agent-a").await;
    assert!(store.has_drive_credential().await.unwrap());
    let drive = store
        .drive_credential(&master_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(drive.refresh_token.expose(), refresh_for("code-a"));

    // A second disconnect reports that nothing was stored.
    let again = h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    assert!(!again.had_credential);
    assert!(h.mock.revoke_requests().is_empty());
}

#[tokio::test]
async fn disconnect_of_unknown_or_unconnected_agent() {
    let h = Harness::start().await;
    let out = h.gcal.service().disconnect(&spec("agent-b")).await.unwrap();
    assert!(!out.had_credential);
    let out = h.gcal.service().disconnect(&spec("ghost")).await.unwrap();
    assert!(!out.had_credential);
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn disconnect_only_affects_that_agent() {
    let h = Harness::start().await;
    h.connect_ok("agent-a", "code-a").await;
    h.connect_ok("agent-b", "code-b").await;
    h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    assert!(!has_credential(&h, "agent-a").await);
    assert!(has_credential(&h, "agent-b").await);
}

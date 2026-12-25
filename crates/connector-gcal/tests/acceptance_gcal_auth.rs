//! Black-box acceptance tests for the Google Calendar authorization flow
//! (spec `google-calendar-connector`: 以最小權限授權 Calendar, 從 Discord 發起
//! Calendar 授權, 授權不建立日曆 (gcal-multi-calendar), 撤銷 Calendar 授權;
//! design D2/D3/D5).
//!
//! Written against the public API of `agents-connector-gcal` and the Google
//! mock in `tests/common` only.

mod common;

use std::time::{Duration, SystemTime};

use agents_connector_gcal::{CALENDAR_APP_CREATED_SCOPE, CalendarError};
use agents_core::{AgentKey, TenantId};
use agents_store::SecretString;
use agents_web::{LinkPayload, signed_link};
use axum::http::{StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use sha2::{Digest, Sha256};
use url::Url;

const OTHER_TENANT: TenantId = TenantId::from_u128(0x0000_0000_0000_4000_8000_0000_0000_00ff);

/// Scopes the spec forbids (anything reaching existing calendars/events).
const FORBIDDEN_SCOPES: [&str; 6] = [
    "https://www.googleapis.com/auth/calendar",
    "https://www.googleapis.com/auth/calendar.events",
    "https://www.googleapis.com/auth/calendar.readonly",
    "https://www.googleapis.com/auth/calendar.calendarlist.readonly",
    "https://www.googleapis.com/auth/calendar.calendarlist",
    "https://www.googleapis.com/auth/calendar.settings.readonly",
];

/// Everything one HTTP response exposes to the browser.
#[derive(Debug)]
struct Seen {
    status: StatusCode,
    location: Option<String>,
    set_cookie: Vec<String>,
    body: String,
}

impl Seen {
    async fn of(resp: Response) -> Self {
        let status = resp.status();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_owned());
        let set_cookie = resp
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        let body = body_string(resp).await;
        Self {
            status,
            location,
            set_cookie,
            body,
        }
    }

    /// The whole text a browser (or log of it) gets to see.
    fn exposed(&self) -> String {
        format!(
            "{}\n{}\n{}",
            self.location.clone().unwrap_or_default(),
            self.set_cookie.join("\n"),
            self.body
        )
    }

    fn started_oauth(&self) -> bool {
        self.status.is_redirection()
            || self
                .location
                .as_deref()
                .is_some_and(|l| l.contains("authorize"))
    }
}

fn spec_in(tenant: TenantId, id: &str, connectors: &[&str]) -> agents_core::AgentSpec {
    let mut s = agents_core::testing::agent_spec(id);
    s.tenant_id = tenant;
    s.key = AgentKey::derive(tenant, &s.id);
    s.name = display_name(id);
    s.connectors = connectors.iter().map(|c| (*c).to_owned()).collect();
    s
}

async fn register(h: &Harness, spec: &agents_core::AgentSpec) {
    agents_store::testing::register_test_agents(&h.store, std::slice::from_ref(spec))
        .await
        .unwrap();
}

fn connect_url_with_token(token: &str) -> String {
    let mut u = Url::parse(PUBLIC_URL)
        .unwrap()
        .join("/calendar/connect")
        .unwrap();
    u.query_pairs_mut().append_pair("t", token);
    u.to_string()
}

fn sign_link(
    tenant: TenantId,
    key: AgentKey,
    purpose: &str,
    now: SystemTime,
    ttl: Duration,
) -> String {
    let payload = LinkPayload::new(tenant, key, "discord-user-1", purpose, now, ttl);
    signed_link::sign(&payload, LINK_KEY.as_bytes())
}

async fn stored_refresh(h: &Harness, id: &str) -> Option<String> {
    h.agent_store(id)
        .await
        .calendar_credential(&master_key())
        .await
        .unwrap()
        .map(|c| c.refresh_token.expose().to_owned())
}

/// Opening an invalid link must not start OAuth: no redirect to Google, no
/// state cookie, no request to Google.
async fn assert_link_rejected(h: &Harness, url: &str, what: &str) {
    let before = h.mock.requests().len();
    let seen = Seen::of(h.get(url, None).await).await;
    assert!(
        seen.status.is_client_error(),
        "{what}: expected 4xx, got {} ({})",
        seen.status,
        seen.body
    );
    assert!(!seen.started_oauth(), "{what}: OAuth started: {seen:?}");
    assert!(
        seen.set_cookie
            .iter()
            .all(|c| !c.contains("gcal_oauth_state")
                || c.contains("Max-Age=0")
                || c.to_ascii_lowercase().contains("max-age=0")),
        "{what}: state cookie issued: {:?}",
        seen.set_cookie
    );
    assert!(!seen.body.contains("accounts.google"), "{what}");
    assert_eq!(
        h.mock.requests().len(),
        before,
        "{what}: Google was contacted"
    );
}

// ---------------------------------------------------------------------------
// 以最小權限授權 Calendar
// ---------------------------------------------------------------------------

#[tokio::test]
async fn authorize_url_requests_only_calendar_app_created() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;

    // Points at Google's authorize endpoint (the mock).
    assert!(
        authorize.as_str().starts_with(h.mock_url.as_str()),
        "{authorize}"
    );
    assert!(authorize.path().ends_with("/authorize"), "{authorize}");

    // Exactly one scope parameter, holding exactly calendar.app.created.
    let scopes = all_query(&authorize, "scope");
    assert_eq!(scopes.len(), 1, "{authorize}");
    let parts: Vec<&str> = scopes[0].split_whitespace().collect();
    assert_eq!(parts, vec![CALENDAR_APP_CREATED_SCOPE], "{authorize}");
    for bad in FORBIDDEN_SCOPES {
        assert!(!parts.contains(&bad), "forbidden scope {bad}");
    }
    assert!(!scopes[0].contains("drive"), "{authorize}");

    // Separate grant: never merges with Drive's grant.
    assert!(
        query(&authorize, "include_granted_scopes").is_none(),
        "{authorize}"
    );

    // A proper OAuth code+PKCE request bound to the calendar callback.
    assert_eq!(query(&authorize, "response_type").as_deref(), Some("code"));
    assert_eq!(query(&authorize, "client_id").as_deref(), Some(CLIENT_ID));
    assert_eq!(
        query(&authorize, "redirect_uri").as_deref(),
        Some(format!("{PUBLIC_URL}/calendar/callback").as_str())
    );
    assert_eq!(
        query(&authorize, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert!(query(&authorize, "code_challenge").is_some());
    assert_eq!(
        query(&authorize, "access_type").as_deref(),
        Some("offline"),
        "a refresh token is required"
    );
    let state = query(&authorize, "state").expect("state");
    assert!(state.len() >= 16, "state too guessable: {state}");

    // The state cookie is the one named in the design and is not script-
    // or plain-HTTP-readable.
    assert!(cookie.starts_with("gcal_oauth_state="), "{cookie}");
    // No client secret in the authorize URL.
    assert!(!authorize.as_str().contains(CLIENT_SECRET));
}

#[tokio::test]
async fn state_cookie_is_httponly_and_secure() {
    let h = Harness::start().await;
    let link = h.connect_link("agent-a").await;
    let seen = Seen::of(h.get(link.as_str(), None).await).await;
    assert!(seen.status.is_redirection());
    let c = seen
        .set_cookie
        .iter()
        .find(|c| c.starts_with("gcal_oauth_state="))
        .expect("state cookie");
    let lc = c.to_ascii_lowercase();
    assert!(lc.contains("httponly"), "{c}");
    assert!(lc.contains("secure"), "{c}");
}

#[tokio::test]
async fn pkce_verifier_matches_challenge_and_is_sent_only_to_google() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-b").await;
    let challenge = query(&authorize, "code_challenge").unwrap();
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            Harness::callback_url(&state, "pkce1").as_str(),
            Some(&cookie),
        )
        .await;
    let seen = Seen::of(resp).await;
    assert_eq!(seen.status, StatusCode::OK, "{}", seen.body);

    let exchanges = h.mock.token_requests("authorization_code");
    assert_eq!(exchanges.len(), 1);
    let form = exchanges[0].form();
    let verifier = form.get("code_verifier").expect("code_verifier").clone();
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(digest, challenge);
    assert_eq!(
        form.get("redirect_uri").map(String::as_str),
        Some(format!("{PUBLIC_URL}/calendar/callback").as_str())
    );
    assert!(!seen.exposed().contains(&verifier));
    assert!(!authorize.as_str().contains(&verifier));
}

// ---------------------------------------------------------------------------
// 從 Discord 發起 Calendar 授權
// ---------------------------------------------------------------------------

#[tokio::test]
async fn connect_link_is_bound_to_the_agent() {
    let h = Harness::start().await;
    let link = h.connect_link("agent-b").await;
    assert!(
        link.as_str()
            .starts_with(&format!("{PUBLIC_URL}/calendar/connect"))
    );
    assert!(!link.as_str().contains(CLIENT_SECRET));
    assert!(!link.as_str().contains(LINK_KEY));

    let (authorize, cookie) = {
        let resp = h.get(link.as_str(), None).await;
        assert!(resp.status().is_redirection());
        let a = Url::parse(location(&resp)).unwrap();
        let c = resp
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        (a, c)
    };
    let state = query(&authorize, "state").unwrap();
    h.connect_ok_with(&state, &cookie, "bound1").await;

    assert_eq!(
        stored_refresh(&h, "agent-b").await,
        Some(refresh_for("bound1"))
    );
    assert_eq!(stored_refresh(&h, "agent-a").await, None);
    assert_eq!(stored_refresh(&h, "agent-c").await, None);
    // Connecting never creates a calendar (gcal-multi-calendar D2).
    assert!(
        h.agent_store("agent-b")
            .await
            .default_calendar()
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        h.agent_store("agent-a")
            .await
            .default_calendar()
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn connect_link_requires_enabled_connector() {
    let h = Harness::start().await;
    // A registered agent without the gcal connector.
    let s = spec_in(agents_core::testing::TEST_TENANT_ID, "agent-plain", &[]);
    register(&h, &s).await;
    let err = h
        .gcal
        .service()
        .connect_link(&s, "discord-user-1")
        .await
        .unwrap_err();
    assert!(matches!(err, CalendarError::NotEnabled(_)), "{err:?}");
}

#[tokio::test]
async fn expired_link_is_rejected_without_starting_oauth() {
    let h = Harness::start().await;
    let past = SystemTime::now() - Duration::from_secs(3600);
    let token = sign_link(
        agents_core::testing::TEST_TENANT_ID,
        key_of("agent-a"),
        "gcal-connect",
        past,
        agents_connector_gcal::GcalSettings::DEFAULT_LINK_TTL,
    );
    assert_link_rejected(&h, &connect_url_with_token(&token), "expired").await;
}

#[tokio::test]
async fn tampered_links_are_rejected_without_starting_oauth() {
    let h = Harness::start().await;
    let good = h.connect_link("agent-a").await;
    let token = query(&good, "t").unwrap();
    let (body, tag) = token.split_once('.').unwrap();

    // 1. Flip a character of the signature.
    let mut tag_bytes = tag.as_bytes().to_vec();
    tag_bytes[0] = if tag_bytes[0] == b'A' { b'B' } else { b'A' };
    let bad_tag = format!("{body}.{}", String::from_utf8(tag_bytes).unwrap());
    assert_link_rejected(&h, &connect_url_with_token(&bad_tag), "bad signature").await;

    // 2. Swap the payload for another agent's, keeping the old signature.
    let forged_payload = LinkPayload::new(
        agents_core::testing::TEST_TENANT_ID,
        key_of("agent-b"),
        "discord-user-1",
        "gcal-connect",
        SystemTime::now(),
        Duration::from_secs(600),
    );
    let forged_body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged_payload).unwrap());
    assert_link_rejected(
        &h,
        &connect_url_with_token(&format!("{forged_body}.{tag}")),
        "swapped payload",
    )
    .await;

    // 3. Signed with the wrong key.
    let wrong = signed_link::sign(&forged_payload, b"not-the-platform-key");
    assert_link_rejected(&h, &connect_url_with_token(&wrong), "wrong key").await;

    // 4. Garbage / missing token.
    assert_link_rejected(&h, &connect_url_with_token("garbage"), "garbage").await;
    assert_link_rejected(&h, "/calendar/connect", "missing token").await;

    // 5. A valid signature for another flow (Drive) is not a calendar link.
    let drive = sign_link(
        agents_core::testing::TEST_TENANT_ID,
        key_of("agent-a"),
        "gdrive-connect",
        SystemTime::now(),
        Duration::from_secs(600),
    );
    assert_link_rejected(&h, &connect_url_with_token(&drive), "drive purpose").await;

    // Nothing was stored.
    for id in GCAL_AGENTS {
        assert_eq!(stored_refresh(&h, id).await, None);
    }
}

#[tokio::test]
async fn link_for_agent_key_of_another_tenant_is_rejected() {
    let h = Harness::start().await;
    // Validly signed, but claims agent-a's key belongs to another tenant.
    let other = spec_in(OTHER_TENANT, "agent-x", &["gcal"]);
    register(&h, &other).await;
    let token = sign_link(
        OTHER_TENANT,
        key_of("agent-a"),
        "gcal-connect",
        SystemTime::now(),
        Duration::from_secs(600),
    );
    assert_link_rejected(&h, &connect_url_with_token(&token), "cross-tenant key").await;
    // And a key that exists nowhere.
    let token = sign_link(
        agents_core::testing::TEST_TENANT_ID,
        key_of("agent-nonexistent"),
        "gcal-connect",
        SystemTime::now(),
        Duration::from_secs(600),
    );
    assert_link_rejected(&h, &connect_url_with_token(&token), "unknown agent").await;
}

// ---------------------------------------------------------------------------
// Callback hardening
// ---------------------------------------------------------------------------

#[tokio::test]
async fn state_cookie_mismatch_is_rejected() {
    let h = Harness::start().await;
    let (auth_a, _cookie_a) = h.start_connect("agent-a").await;
    let (auth_b, cookie_b) = h.start_connect("agent-b").await;
    let state_a = query(&auth_a, "state").unwrap();
    let state_b = query(&auth_b, "state").unwrap();
    assert_ne!(state_a, state_b);

    // Attacker's state with victim's cookie (login CSRF), no cookie, a
    // forged cookie, an unknown state with a matching forged cookie.
    let cases: Vec<(String, Option<String>, &str)> = vec![
        (state_a.clone(), Some(cookie_b.clone()), "cross cookie"),
        (state_a.clone(), None, "no cookie"),
        (
            state_a.clone(),
            Some("gcal_oauth_state=forged".to_owned()),
            "forged cookie",
        ),
        (
            "forged-state".to_owned(),
            Some("gcal_oauth_state=forged-state".to_owned()),
            "unknown state",
        ),
    ];
    for (state, cookie, what) in cases {
        let resp = h
            .get(
                Harness::callback_url(&state, "csrf1").as_str(),
                cookie.as_deref(),
            )
            .await;
        let seen = Seen::of(resp).await;
        assert!(
            seen.status.is_client_error(),
            "{what}: {} {}",
            seen.status,
            seen.body
        );
    }
    assert!(
        h.mock.token_requests("authorization_code").is_empty(),
        "code exchanged despite state mismatch"
    );
    assert!(h.mock.calendar_inserts().is_empty());
    for id in GCAL_AGENTS {
        assert_eq!(stored_refresh(&h, id).await, None, "{id}");
    }

    // The genuine flows still work afterwards.
    h.connect_ok_with(&state_b, &cookie_b, "ok-b").await;
    assert_eq!(
        stored_refresh(&h, "agent-b").await,
        Some(refresh_for("ok-b"))
    );
}

#[tokio::test]
async fn state_cannot_be_replayed() {
    let h = Harness::start().await;
    let (auth, cookie) = h.start_connect("agent-a").await;
    let state = query(&auth, "state").unwrap();
    h.connect_ok_with(&state, &cookie, "first").await;

    let resp = h
        .get(
            Harness::callback_url(&state, "second").as_str(),
            Some(&cookie),
        )
        .await;
    assert!(resp.status().is_client_error(), "{}", resp.status());
    assert_eq!(
        stored_refresh(&h, "agent-a").await,
        Some(refresh_for("first"))
    );
    assert_eq!(h.mock.token_requests("authorization_code").len(), 1);
}

#[tokio::test]
async fn user_denied_consent_is_rejected_without_exchange() {
    let h = Harness::start().await;
    let (auth, cookie) = h.start_connect("agent-a").await;
    let state = query(&auth, "state").unwrap();
    let mut cb = Url::parse(PUBLIC_URL)
        .unwrap()
        .join("/calendar/callback")
        .unwrap();
    cb.query_pairs_mut()
        .append_pair("state", &state)
        .append_pair("error", "access_denied");
    let seen = Seen::of(h.get(cb.as_str(), Some(&cookie)).await).await;
    // An informational "cancelled" page (200, as Drive does) or a 4xx are
    // both fine; what matters is that nothing is exchanged or stored.
    assert!(
        seen.status == StatusCode::OK || seen.status.is_client_error(),
        "{} {}",
        seen.status,
        seen.body
    );
    assert!(!seen.status.is_redirection(), "{seen:?}");
    assert!(h.mock.calendar_inserts().is_empty());
    assert!(h.mock.token_requests("authorization_code").is_empty());
    assert_eq!(stored_refresh(&h, "agent-a").await, None);
}

#[tokio::test]
async fn missing_calendar_scope_is_rejected() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "noscope1").await;
    let seen = Seen::of(resp).await;
    assert_ne!(seen.status, StatusCode::OK, "{}", seen.body);
    assert!(!seen.status.is_success(), "{}", seen.body);
    assert_eq!(stored_refresh(&h, "agent-a").await, None);
    assert!(h.mock.calendar_inserts().is_empty());
    assert!(
        h.agent_store("agent-a")
            .await
            .default_calendar()
            .await
            .unwrap()
            .is_none()
    );
    for s in h.mock.all_secrets() {
        assert!(!seen.exposed().contains(&s), "leaked {s}");
    }
}

#[tokio::test]
async fn missing_refresh_token_is_rejected() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "norefresh1").await;
    let seen = Seen::of(resp).await;
    assert!(!seen.status.is_success(), "{}", seen.body);
    assert!(
        !h.agent_store("agent-a")
            .await
            .has_calendar_credential()
            .await
            .unwrap()
    );
    assert!(h.mock.calendar_inserts().is_empty());
    for s in h.mock.all_secrets() {
        assert!(!seen.exposed().contains(&s), "leaked {s}");
    }
}

#[tokio::test]
async fn failed_code_exchange_is_rejected() {
    let h = Harness::start().await;
    let resp = h.connect("agent-a", "bad-code").await;
    let seen = Seen::of(resp).await;
    assert!(!seen.status.is_success(), "{}", seen.body);
    assert_eq!(stored_refresh(&h, "agent-a").await, None);
}

#[tokio::test]
async fn connector_disabled_before_callback_is_rejected() {
    let h = Harness::start().await;
    let (auth, cookie) = h.start_connect("agent-c").await;
    let state = query(&auth, "state").unwrap();

    // Meanwhile an admin turns the connector off in the console.
    let s = spec_in(agents_core::testing::TEST_TENANT_ID, "agent-c", &[]);
    register(&h, &s).await;

    let resp = h
        .get(
            Harness::callback_url(&state, "late1").as_str(),
            Some(&cookie),
        )
        .await;
    let seen = Seen::of(resp).await;
    assert!(!seen.status.is_success(), "{} {}", seen.status, seen.body);
    assert!(
        !seen.status.is_server_error(),
        "{} {}",
        seen.status,
        seen.body
    );
    assert!(
        !h.agent_store("agent-c")
            .await
            .has_calendar_credential()
            .await
            .unwrap()
    );
    assert!(h.mock.calendar_inserts().is_empty());
    for s in h.mock.all_secrets() {
        assert!(!seen.exposed().contains(&s), "leaked {s}");
    }
}

// ---------------------------------------------------------------------------
// 授權不建立日曆 (gcal-multi-calendar D2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn first_connect_creates_no_calendar() {
    let h = Harness::start().await;
    let page = h.connect_ok("agent-a", "first1").await;

    // No calendar is created at Google, nothing is recorded.
    assert!(h.mock.calendar_inserts().is_empty());
    assert!(h.mock.calendar_requests().is_empty());
    assert!(h.mock.state().calendars.is_empty());
    assert!(h.calendars_of("agent-a").await.is_empty());

    // The done page (a link without a console page to return to) says the
    // agent creates its own calendars, HTML-escaped, never mentions Discord.
    assert!(page.contains("Helper &lt;A&gt; &amp; Co"), "{page}");
    assert!(!page.contains("<A>"), "unescaped agent name: {page}");
    assert!(page.contains("creates its own calendars"), "{page}");
    assert!(
        page.contains("close this page") && !page.to_lowercase().contains("discord"),
        "{page}"
    );
    assert_eq!(
        stored_refresh(&h, "agent-a").await,
        Some(refresh_for("first1"))
    );
}

#[tokio::test]
async fn reconnect_with_same_account_keeps_both_calendars() {
    let h = Harness::start().await;
    h.connect_ok("agent-b", "one").await;
    let first = h.record_calendar("agent-b", "行程").await;
    let second = h.record_calendar("agent-b", "專案 X").await;
    h.mock
        .add_event(&first, serde_json::json!({"summary": "keep me"}));
    let before = h.calendars_of("agent-b").await;

    h.gcal.service().disconnect(&spec("agent-b")).await.unwrap();
    h.mock.clear_requests();

    h.connect_ok("agent-b", "two").await;
    assert!(h.mock.calendar_requests().is_empty(), "no Calendar request");
    assert_eq!(h.calendars_of("agent-b").await, before);
    assert_eq!(h.mock.state().calendars.len(), 2);
    assert!(h.mock.calendar(&second).is_some());
    assert_eq!(h.mock.calendar(&first).unwrap().events.len(), 1);
    assert_eq!(
        stored_refresh(&h, "agent-b").await,
        Some(refresh_for("two"))
    );
}

#[tokio::test]
async fn reconnect_without_disconnect_creates_nothing_either() {
    let h = Harness::start().await;
    h.connect_ok("agent-b", "one").await;
    h.connect_ok("agent-b", "again").await;
    assert!(h.mock.calendar_requests().is_empty());
    assert_eq!(
        stored_refresh(&h, "agent-b").await,
        Some(refresh_for("again"))
    );
}

// ---------------------------------------------------------------------------
// 撤銷 Calendar 授權
// ---------------------------------------------------------------------------

#[tokio::test]
async fn disconnect_deletes_credential_keeps_calendar_and_never_revokes() {
    let h = Harness::start().await;
    // agent-a also has Drive.
    let drive_token = SecretString::new("1//DRIVE-REFRESH-a");
    h.agent_store("agent-a")
        .await
        .save_drive_credential(&master_key(), &drive_token, &[DRIVE_FILE_SCOPE.to_owned()])
        .await
        .unwrap();

    h.connect_ok("agent-a", "cal1").await;
    h.connect_ok("agent-b", "cal2").await;
    h.record_calendar("agent-a", "行程").await;
    h.record_calendar("agent-a", "專案 X").await;
    let cals = h.calendars_of("agent-a").await;
    let cal = cals[0].clone();

    let out = h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    assert!(out.had_credential);

    let store = h.agent_store("agent-a").await;
    assert!(!store.has_calendar_credential().await.unwrap());
    assert!(
        store
            .calendar_credential(&master_key())
            .await
            .unwrap()
            .is_none()
    );
    // Both calendar records kept and listed, calendars still at Google.
    assert_eq!(store.agent_calendars().await.unwrap(), cals);
    assert_eq!(store.default_calendar().await.unwrap(), Some(cal.clone()));
    assert!(
        cals.iter()
            .all(|c| h.mock.calendar(&c.calendar_id).is_some())
    );
    assert_eq!(
        h.gcal
            .service()
            .status(&spec("agent-a"))
            .await
            .unwrap()
            .calendars
            .len(),
        2
    );
    // Google's revoke endpoint was never called.
    assert!(
        h.mock.revoke_requests().is_empty(),
        "{:?}",
        h.mock.revoke_requests()
    );
    // The issued grant is still alive at Google.
    assert!(!h.mock.state().revoked.contains(&refresh_for("cal1")));
    // Drive is untouched.
    let drive = store
        .drive_credential(&master_key())
        .await
        .unwrap()
        .expect("drive kept");
    assert_eq!(drive.refresh_token.expose(), drive_token.expose());
    // Other agents are untouched.
    assert_eq!(
        stored_refresh(&h, "agent-b").await,
        Some(refresh_for("cal2"))
    );
    // The Drive token never went anywhere near Google during this.
    assert!(
        h.mock
            .requests()
            .iter()
            .all(|r| !r.body.contains("DRIVE-REFRESH"))
    );

    // Idempotent.
    let again = h.gcal.service().disconnect(&spec("agent-a")).await.unwrap();
    assert!(!again.had_credential);
    assert!(h.mock.revoke_requests().is_empty());
}

#[tokio::test]
async fn disconnect_without_credential_is_harmless() {
    let h = Harness::start().await;
    let out = h.gcal.service().disconnect(&spec("agent-c")).await.unwrap();
    assert!(!out.had_credential);
    assert!(h.mock.requests().is_empty());
}

// ---------------------------------------------------------------------------
// Tenant / agent isolation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn credentials_are_isolated_by_tenant_and_agent() {
    let h = Harness::start().await;
    // Same slug as agent-a, in another tenant, with gcal enabled.
    let twin = spec_in(OTHER_TENANT, "agent-a", &["gcal"]);
    register(&h, &twin).await;
    assert_ne!(twin.key, key_of("agent-a"));

    h.connect_ok("agent-a", "tenant1").await;

    // The twin in the other tenant has nothing.
    let twin_store = h.store.tenant(OTHER_TENANT).agent(twin.key).await.unwrap();
    assert!(!twin_store.has_calendar_credential().await.unwrap());
    assert!(twin_store.default_calendar().await.unwrap().is_none());

    // The twin connects through its own link; each keeps its own token.
    let link = h
        .gcal
        .service()
        .connect_link(&twin, "discord-user-9")
        .await
        .unwrap();
    let resp = h.get(link.as_str(), None).await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let auth = Url::parse(location(&resp)).unwrap();
    let cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let state = query(&auth, "state").unwrap();
    h.connect_ok_with(&state, &cookie, "tenant2").await;

    let twin_cred = twin_store
        .calendar_credential(&master_key())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(twin_cred.refresh_token.expose(), refresh_for("tenant2"));
    assert_eq!(
        stored_refresh(&h, "agent-a").await,
        Some(refresh_for("tenant1"))
    );
    // Calendar records are per agent too.
    h.record_calendar("agent-a", "行程").await;
    assert!(twin_store.default_calendar().await.unwrap().is_none());
    assert!(twin_store.agent_calendars().await.unwrap().is_empty());

    // Disconnecting with a spec that names agent-a's key under the other
    // tenant must not touch agent-a.
    let mut confused = spec("agent-a");
    confused.tenant_id = OTHER_TENANT;
    let _ = h.gcal.service().disconnect(&confused).await;
    assert_eq!(
        stored_refresh(&h, "agent-a").await,
        Some(refresh_for("tenant1"))
    );

    // Disconnecting the twin leaves agent-a connected, and vice versa.
    h.gcal.service().disconnect(&twin).await.unwrap();
    assert!(!twin_store.has_calendar_credential().await.unwrap());
    assert_eq!(
        stored_refresh(&h, "agent-a").await,
        Some(refresh_for("tenant1"))
    );
}

#[tokio::test]
async fn connect_link_for_spec_with_mismatched_tenant_is_refused() {
    let h = Harness::start().await;
    // agent-a's key claimed under a tenant it does not belong to.
    let mut confused = spec("agent-a");
    confused.tenant_id = OTHER_TENANT;
    let res = h
        .gcal
        .service()
        .connect_link(&confused, "discord-user-1")
        .await;
    assert!(res.is_err(), "{res:?}");
}

// ---------------------------------------------------------------------------
// No secret in any browser-visible response
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_secret_in_any_http_response() {
    let h = Harness::start().await;
    let mut seen: Vec<Seen> = Vec::new();

    // Successful flow (first connect + reuse), failing flows, invalid links.
    for (id, code) in [
        ("agent-a", "leak1"),
        ("agent-a", "leak2"),
        ("agent-b", "noscope-leak"),
        ("agent-b", "norefresh-leak"),
        ("agent-c", "bad-leak"),
        ("agent-c", "leak3"),
    ] {
        let link = h.connect_link(id).await;
        let start = Seen::of(h.get(link.as_str(), None).await).await;
        let auth = Url::parse(start.location.as_deref().unwrap()).unwrap();
        let cookie = start
            .set_cookie
            .iter()
            .find(|c| c.starts_with("gcal_oauth_state="))
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let state = query(&auth, "state").unwrap();
        seen.push(start);
        let cb = Seen::of(
            h.get(Harness::callback_url(&state, code).as_str(), Some(&cookie))
                .await,
        )
        .await;
        seen.push(cb);
        // Replay and mismatch pages too.
        seen.push(
            Seen::of(
                h.get(Harness::callback_url(&state, code).as_str(), Some(&cookie))
                    .await,
            )
            .await,
        );
    }
    seen.push(Seen::of(h.get(&connect_url_with_token("x.y"), None).await).await);

    let mut secrets = h.mock.all_secrets();
    secrets.push(LINK_KEY.to_owned());
    secrets.push(master_key_b64());
    for r in h.mock.token_requests("authorization_code") {
        if let Some(v) = r.form().get("code_verifier") {
            secrets.push(v.clone());
        }
    }
    assert!(
        secrets.iter().any(|s| s.starts_with("ya29.")),
        "{secrets:?}"
    );
    assert!(secrets.iter().any(|s| s.starts_with("1//REFRESH-")));

    for s in &seen {
        let text = s.exposed();
        for secret in &secrets {
            assert!(
                !text.contains(secret.as_str()),
                "secret {secret:?} exposed in response {s:?}"
            );
        }
        // The only Location ever sent is Google's authorize endpoint.
        if let Some(loc) = &s.location {
            assert!(loc.starts_with(h.mock_url.as_str()), "{loc}");
        }
    }
}

// ---------------------------------------------------------------------------
// Harness extension
// ---------------------------------------------------------------------------

trait HarnessExt {
    async fn connect_ok_with(&self, state: &str, cookie: &str, code: &str) -> String;
}

impl HarnessExt for Harness {
    async fn connect_ok_with(&self, state: &str, cookie: &str, code: &str) -> String {
        let resp = self
            .get(Harness::callback_url(state, code).as_str(), Some(cookie))
            .await;
        let status = resp.status();
        let body = body_string(resp).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

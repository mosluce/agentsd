//! security-hardening 5.1–5.3, 5.5 and 6.1: the console's security events
//! (one row per action, with tenant, actor, subject, detail and client IP;
//! no secrets) and the owner-only security log page.

use std::net::IpAddr;
use std::time::Duration as StdDuration;

use agents_store::{
    EventDetail, GoogleService, LoginFailure, MemberRoleName, NewSecurityEvent, SecurityEvent,
    SecurityEventFilter, SecurityEventKind,
};

use super::*;
use crate::edge::ClientIp;

const IP: &str = "203.0.113.7";
const GUILD_ID: &str = "123456789012345678";
const ROLE_ID: &str = "223456789012345678";

fn ip() -> IpAddr {
    IP.parse().unwrap()
}

/// A harness recording security events, with Drive and Calendar.
async fn harness() -> Harness {
    Harness::build_with(
        None,
        true,
        true,
        // The all-actions test posts more than the default burst of 20.
        agents_core::config::RateLimitsConfig {
            console_write_burst: 40,
            ..Default::default()
        },
        true,
    )
    .await
}

/// A browser whose requests come from `ip` (as the edge layer would
/// resolve it).
fn browser_from(h: &Harness, ip: IpAddr) -> Browser {
    let router = h.router.clone().layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(ClientIp(ip));
            next.run(req).await
        },
    ));
    Browser {
        router,
        cookies: BTreeMap::new(),
        accept_language: None,
    }
}

/// Signs `b` in as `user_id` with the OAuth `code`.
async fn login_with_code(h: &Harness, b: &mut Browser, user_id: &str, name: &str, code: &str) {
    let (_, state) = b.start_login().await;
    h.discord
        .users
        .lock()
        .unwrap()
        .insert(code.to_owned(), (user_id.to_owned(), name.to_owned()));
    let resp = b
        .get(&format!("/console/auth/callback?code={code}&state={state}"))
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
}

async fn all_events(h: &Harness) -> Vec<SecurityEvent> {
    h.store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(10_000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

/// Waits until `n` events are stored (writes run in the background), then
/// a little longer to catch extra ones.
async fn wait_for(h: &Harness, n: usize) -> Vec<SecurityEvent> {
    for _ in 0..200 {
        if all_events(h).await.len() >= n {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    all_events(h).await
}

fn of_kind(events: &[SecurityEvent], kind: SecurityEventKind) -> Vec<&SecurityEvent> {
    events.iter().filter(|e| e.kind == kind).collect()
}

fn one(events: &[SecurityEvent], kind: SecurityEventKind) -> &SecurityEvent {
    let found = of_kind(events, kind);
    assert_eq!(found.len(), 1, "{kind:?}: {events:#?}");
    found[0]
}

fn detail(f: impl FnOnce(&mut EventDetail)) -> EventDetail {
    let mut d = EventDetail::default();
    f(&mut d);
    d
}

/// Every column of `e` as text, for the secret scan.
fn columns(e: &SecurityEvent) -> String {
    format!(
        "{} {} {} {:?} {:?} {:?} {:?} {:?}",
        e.id,
        e.at,
        e.kind.as_str(),
        e.tenant.map(|t| t.to_string()),
        e.actor_user_id,
        e.subject,
        e.client_ip.map(|i| i.to_string()),
        e.detail
    )
}

#[tokio::test]
async fn console_actions_record_one_event_each_without_secrets() {
    let h = harness().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = browser_from(&h, ip());
    let mut secrets: Vec<String> = vec![CLIENT_SECRET.to_owned()];

    // 5.1 sign-in.
    let code = "code-owner-Kp3xVq9Lm2Rt7Wz";
    login_with_code(&h, &mut b, OWNER, "Mei", code).await;
    secrets.push(code.to_owned());
    secrets.push(format!("access-{code}"));
    secrets.push(b.session_cookie().unwrap());
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    secrets.push(csrf.clone());

    // 5.2 bot.
    let token = bot_token("Sx9q");
    secrets.push(token.clone());
    h.discord_bot(&token, "300000000000000001", "helper", true);
    let r = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Members: add, promote, remove.
    let r = b
        .post(
            &format!("/console/w/{ws}/members"),
            &csrf,
            &[("user_id", ADMIN)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = b
        .post(
            &format!("/console/w/{ws}/members/{ADMIN}/role"),
            &csrf,
            &[("role", "owner")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = b
        .post(
            &format!("/console/w/{ws}/members/{ADMIN}/remove"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Servers and roles.
    let r = b
        .post(
            &format!("/console/w/{ws}/servers"),
            &csrf,
            &[("guild_id", GUILD_ID)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = b
        .post(
            &format!("/console/w/{ws}/roles"),
            &csrf,
            &[("guild_id", GUILD_ID), ("role_id", ROLE_ID)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = b
        .post(
            &format!("/console/w/{ws}/roles/{ROLE_ID}/remove"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = b
        .post(
            &format!("/console/w/{ws}/servers/{GUILD_ID}/remove"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // 5.3 Google disconnect (connections happen in the connectors).
    let r = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &agent_fields("Writer", "writer", "claude-sonnet-5-5"),
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let spec = h
        .directory
        .by_slug(ws, &agents_core::AgentId::new("writer").unwrap())
        .unwrap();
    {
        let google = h.google.as_deref().unwrap();
        let mut s = google.state.lock().unwrap();
        s.drive_connected.insert(spec.key, true);
        s.calendar_connected.insert(spec.key, true);
        s.calendars.insert(
            spec.key,
            vec![super::google_tab::entry(
                "work@group.calendar.google.com",
                "行程",
                true,
            )],
        );
    }
    for service in ["drive", "calendar"] {
        let r = b
            .post(
                &format!("/console/w/{ws}/agents/writer/google/{service}/disconnect"),
                &csrf,
                &[],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }
    // Disconnecting again changes nothing and records nothing.
    let r = b
        .post(
            &format!("/console/w/{ws}/agents/writer/google/drive/disconnect"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Removing a calendar from the agent is logged (gcal-multi-calendar D7);
    // an unknown calendar is a 404 and records nothing.
    let r = b
        .post(
            &format!("/console/w/{ws}/agents/writer/google/calendar/nope%40example.com/remove"),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    let r = b
        .post(
            &format!(
                "/console/w/{ws}/agents/writer/google/calendar/work%40group.calendar.google.com/remove"
            ),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    let r = b
        .post(&format!("/console/w/{ws}/bot/remove"), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Invite lockout (no tenant).
    let new_csrf = b.get("/console/workspaces/new").await.csrf();
    for i in 0..agents_store::INVITE_MAX_FAILURES {
        let wrong = format!("wrong-invite-code-{i}");
        secrets.push(wrong.clone());
        b.post(
            "/console/workspaces",
            &new_csrf,
            &[("code", &wrong), ("name", "Second")],
        )
        .await;
    }

    // 5.1 sign-out.
    let r = b.post("/console/logout", &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // 5.1 failed sign-ins: forged state, other browser, expired, Discord
    // error.
    let mut c = browser_from(&h, ip());
    c.get("/console/login").await;
    secrets.push(c.cookies[security::PRE_COOKIE].clone());
    c.get("/console/auth/callback?code=forged-code-1&state=forged-state-1")
        .await;
    secrets.push("forged-code-1".into());
    let (_, state) = c.start_login().await;
    secrets.push(state.clone());
    let mut other = browser_from(&h, ip());
    other.get("/console/login").await;
    other
        .get(&format!(
            "/console/auth/callback?code=stolen-code-2&state={state}"
        ))
        .await;
    secrets.push("stolen-code-2".into());
    let (_, state) = c.start_login().await;
    h.clock.advance(Duration::minutes(11));
    c.get(&format!(
        "/console/auth/callback?code=late-code-3&state={state}"
    ))
    .await;
    secrets.push("late-code-3".into());
    let (_, state) = c.start_login().await;
    c.get(&format!(
        "/console/auth/callback?error=access_denied&state={state}"
    ))
    .await;

    let events = wait_for(&h, 18).await;
    let me = Some(OWNER.to_owned());

    let e = one(&events, SecurityEventKind::LoginSucceeded);
    assert_eq!((e.tenant, &e.actor_user_id), (None, &me));
    assert_eq!(e.client_ip, Some(ip()));
    assert_eq!(e.subject, None);

    let failed = of_kind(&events, SecurityEventKind::LoginFailed);
    let mut reasons: Vec<_> = failed
        .iter()
        .map(|e| {
            assert_eq!((e.tenant, &e.actor_user_id), (None, &None));
            assert_eq!(e.client_ip, Some(ip()));
            e.detail.login_failure.unwrap()
        })
        .collect();
    reasons.sort_by_key(|r| r.as_str());
    assert_eq!(
        reasons,
        vec![
            LoginFailure::Expired,
            LoginFailure::OAuthError,
            LoginFailure::OtherBrowser,
            LoginFailure::StateInvalid,
        ]
    );

    let e = one(&events, SecurityEventKind::Logout);
    assert_eq!((e.tenant, &e.actor_user_id), (None, &me));
    assert_eq!(e.client_ip, Some(ip()));

    let tenant_event = |kind, subject: Option<&str>, d: EventDetail| {
        let e = one(&events, kind);
        assert_eq!(e.tenant, Some(ws), "{kind:?}");
        assert_eq!(e.actor_user_id, me, "{kind:?}");
        assert_eq!(e.client_ip, Some(ip()), "{kind:?}");
        assert_eq!(e.subject.as_deref(), subject, "{kind:?}");
        assert_eq!(e.detail, d, "{kind:?}");
    };
    // The application id, never the token.
    let app_id = "900000000000000001";
    tenant_event(
        SecurityEventKind::BotRegistered,
        Some(app_id),
        EventDetail::default(),
    );
    tenant_event(
        SecurityEventKind::BotRemoved,
        Some(app_id),
        EventDetail::default(),
    );
    tenant_event(
        SecurityEventKind::MemberAdded,
        Some(ADMIN),
        detail(|d| d.role = Some(MemberRoleName::Admin)),
    );
    tenant_event(
        SecurityEventKind::MemberRoleChanged,
        Some(ADMIN),
        detail(|d| d.role = Some(MemberRoleName::Owner)),
    );
    tenant_event(
        SecurityEventKind::MemberRemoved,
        Some(ADMIN),
        EventDetail::default(),
    );
    tenant_event(
        SecurityEventKind::GuildAdded,
        Some(GUILD_ID),
        EventDetail::default(),
    );
    tenant_event(
        SecurityEventKind::GuildRemoved,
        Some(GUILD_ID),
        EventDetail::default(),
    );
    let role_subject = format!("{GUILD_ID}/{ROLE_ID}");
    tenant_event(
        SecurityEventKind::AdminRoleAdded,
        Some(&role_subject),
        EventDetail::default(),
    );
    tenant_event(
        SecurityEventKind::AdminRoleRemoved,
        Some(&role_subject),
        EventDetail::default(),
    );
    let disconnected = of_kind(&events, SecurityEventKind::GoogleDisconnected);
    assert_eq!(disconnected.len(), 2, "{disconnected:#?}");
    for service in [GoogleService::Drive, GoogleService::Calendar] {
        let e = disconnected
            .iter()
            .find(|e| e.detail.google_service == Some(service))
            .unwrap();
        assert_eq!((e.tenant, &e.actor_user_id), (Some(ws), &me));
        assert_eq!(e.client_ip, Some(ip()));
        assert_eq!(e.detail.agent.as_deref(), Some("writer"));
        assert_eq!(e.subject, None);
    }

    // The calendar id is not in the event; the agent and service are.
    let e = one(&events, SecurityEventKind::GoogleCalendarRemoved);
    assert_eq!((e.tenant, &e.actor_user_id), (Some(ws), &me));
    assert_eq!(e.client_ip, Some(ip()));
    assert_eq!(e.detail.google_service, Some(GoogleService::Calendar));
    assert_eq!(e.detail.agent.as_deref(), Some("writer"));
    assert_eq!(e.subject, None);

    let e = one(&events, SecurityEventKind::InviteLocked);
    assert_eq!((e.tenant, &e.actor_user_id), (None, &me));
    assert_eq!(e.client_ip, Some(ip()));

    // Nothing else was recorded.
    assert_eq!(events.len(), 19, "{events:#?}");

    // 5.5: no secret appears in any column of any row.
    for e in &events {
        let text = columns(e);
        for s in &secrets {
            assert!(!text.contains(s.as_str()), "{s} in {text}");
        }
    }
}

#[tokio::test]
async fn no_events_without_a_security_log() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/members")).await.csrf();
    b.post(
        &format!("/console/w/{ws}/members"),
        &csrf,
        &[("user_id", ADMIN)],
    )
    .await;
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    assert!(all_events(&h).await.is_empty());
}

#[tokio::test]
async fn failed_actions_record_nothing() {
    let h = harness().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/members")).await.csrf();
    // Duplicate member, invalid guild id, a rejected bot token.
    b.post(
        &format!("/console/w/{ws}/members"),
        &csrf,
        &[("user_id", ADMIN)],
    )
    .await;
    b.post(
        &format!("/console/w/{ws}/servers"),
        &csrf,
        &[("guild_id", "nope")],
    )
    .await;
    b.post(
        &format!("/console/w/{ws}/bot"),
        &csrf,
        &[("token", &bot_token("Nope"))],
    )
    .await;
    // An admin cannot add members.
    let mut a = h.signed_in(ADMIN, "Ken").await;
    let acsrf = a.get(&format!("/console/w/{ws}/members")).await.csrf();
    let r = a
        .post(
            &format!("/console/w/{ws}/members"),
            &acsrf,
            &[("user_id", OTHER)],
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let events = wait_for(&h, 2).await;
    // Only the two sign-ins.
    assert_eq!(
        events.iter().map(|e| e.kind).collect::<Vec<_>>(),
        vec![SecurityEventKind::LoginSucceeded; 2],
        "{events:#?}"
    );
}

// ----- 6.1 the security log page ------------------------------------------------

fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

async fn record(h: &Harness, event: NewSecurityEvent, when: &str) {
    h.store
        .security_events()
        .record(&event, at(when))
        .await
        .unwrap();
}

fn security_url(ws: TenantId) -> String {
    format!("/console/w/{ws}/security")
}

#[tokio::test]
async fn owner_sees_the_tenant_events_newest_first() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other_ws = h.workspace("Other", OTHER).await;
    h.store
        .tenant(other_ws)
        .add_member(OWNER, TenantRole::Admin)
        .await
        .unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    // Ken signed in once, so his name is known; ADMIN2 never did.
    h.signed_in(ADMIN, "Ken Wu").await;
    let unknown = "100000000000000009";

    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GuildAdded)
            .tenant(ws)
            .actor(ADMIN)
            .subject(GUILD_ID)
            .ip(Some(ip())),
        "2026-11-01T08:00:00Z",
    )
    .await;
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GoogleConnected)
            .tenant(ws)
            .actor(unknown)
            .detail(detail(|d| {
                d.google_service = Some(GoogleService::Calendar);
                d.agent = Some("writer".into());
            })),
        "2026-11-03T09:30:15Z",
    )
    .await;
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::BotRemoved)
            .tenant(ws)
            .subject("900000000000000777"),
        "2026-11-02T10:00:00Z",
    )
    .await;
    // Another tenant's row and a tenant-less row.
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GuildRemoved)
            .tenant(other_ws)
            .actor(OTHER)
            .subject("999999999999999991"),
        "2026-11-04T00:00:00Z",
    )
    .await;
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::LoginFailed)
            .ip(Some("198.51.100.99".parse().unwrap()))
            .detail(detail(|d| d.login_failure = Some(LoginFailure::OAuthError))),
        "2026-11-04T00:00:01Z",
    )
    .await;

    let tr = Tr::new(Lang::En);
    let page = b.get(&security_url(ws)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let body = &page.body;
    // Newest first.
    let pos = |text: &str| {
        body.find(&esc(text))
            .unwrap_or_else(|| panic!("{text} missing"))
    };
    let connected = pos(&tr.t("security-kind-google-connected"));
    let removed = pos(&tr.t("security-kind-bot-removed"));
    let added = pos(&tr.t("security-kind-guild-added"));
    assert!(connected < removed && removed < added);
    assert!(has(body, "2026-11-03 09:30:15"));
    // Actor names resolve; unknown ids show as ids; none shows a dash.
    assert!(has(body, "Ken Wu"));
    assert!(body.contains(unknown));
    assert!(body.contains('—'));
    // Subject, detail and IP.
    assert!(body.contains(GUILD_ID));
    assert!(body.contains("900000000000000777"));
    assert!(body.contains("writer"));
    assert!(has(body, &tr.t("security-service-calendar")));
    assert!(body.contains(IP));
    // Not another tenant's, nor tenant-less rows.
    assert!(!body.contains("999999999999999991"));
    assert!(!has(body, &tr.t("security-kind-guild-removed")));
    assert!(!body.contains("198.51.100.99"));
    assert!(!has(body, &tr.t("security-kind-login-failed")));
    // The owner's nav has the entry.
    assert!(body.contains(&format!("href=\"{}\"", security_url(ws))));

    // In the other workspace OWNER is only an admin: refused.
    let r = b.get(&security_url(other_ws)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn admin_is_refused_and_has_no_nav_entry() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    record(
        &h,
        NewSecurityEvent::new(SecurityEventKind::GuildAdded)
            .tenant(ws)
            .actor(OWNER)
            .subject(GUILD_ID)
            .ip(Some(ip())),
        "2026-11-01T08:00:00Z",
    )
    .await;
    let mut a = h.signed_in(ADMIN, "Ken").await;
    let tr = Tr::new(Lang::En);
    let r = a.get(&security_url(ws)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert!(has(&r.body, &tr.t("common-error-owner-only")));
    assert!(!r.body.contains(GUILD_ID));
    assert!(!r.body.contains(IP));
    assert!(!r.body.contains("id=\"security-events\""));
    let members = a.get(&format!("/console/w/{ws}/members")).await;
    assert!(!members.body.contains(&security_url(ws)));
    assert!(!has(&members.body, &tr.t("nav-security")));
    // The owner has the entry on every workspace page.
    let mut o = h.signed_in(OWNER, "Mei").await;
    for suffix in ["", "/members", "/settings"] {
        let p = o.get(&format!("/console/w/{ws}{suffix}")).await;
        assert!(p.body.contains(&security_url(ws)), "{suffix}");
    }
}

#[tokio::test]
async fn empty_state_and_translations() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    for lang in [Lang::En, Lang::Ja, Lang::ZhHant] {
        b.cookies.insert("lang".into(), lang.code().into());
        let tr = Tr::new(lang);
        let r = b.get(&security_url(ws)).await;
        assert_eq!(r.status, StatusCode::OK);
        assert!(has(&r.body, &tr.t("security-title")), "{lang:?}");
        assert!(has(&r.body, &tr.t("security-empty")), "{lang:?}");
        assert!(!r.body.contains("id=\"security-events\""));
        // Every kind label is translated (not the message id).
        for k in SecurityEventKind::ALL {
            let key = super::super::security_log::kind_key(k);
            assert_ne!(tr.t(key), key, "{lang:?} {key}");
        }
    }
}

#[tokio::test]
async fn page_shows_at_most_200_events() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    for i in 0..205 {
        record(
            &h,
            NewSecurityEvent::new(SecurityEventKind::GuildAdded)
                .tenant(ws)
                .subject(format!("5000000000000{i:05}")),
            &format!("2026-11-01T00:{:02}:{:02}Z", i / 60, i % 60),
        )
        .await;
    }
    let mut b = h.signed_in(OWNER, "Mei").await;
    let r = b.get(&security_url(ws)).await;
    assert_eq!(r.body.matches("<tr><th scope=\"row\"").count(), 200);
    // The oldest five are cut.
    assert!(r.body.contains("500000000000000204"));
    assert!(!r.body.contains("500000000000000004"));
}

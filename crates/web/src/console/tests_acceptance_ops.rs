//! Acceptance (console-operator-tools): the console scenarios of
//! `openspec/changes/console-operator-tools/specs/` — platform-operators,
//! console-two-factor「營運者不能停用」and security-audit-log「owner 看到營運者
//! 加購」— through the console's HTTP interface.

#[allow(unused_imports)]
use super::*;

use std::time::Duration as StdDuration;

use agents_core::{AgentKey, RunId};
use agents_store::mfa::totp;
use agents_store::usage::UsageRecord;
use agents_store::{
    ConfirmSetup, CredentialSource, PersonId, SecurityEvent, SecurityEventFilter,
    SecurityEventKind, TenantEventKind, UsageMeta,
};

fn key() -> MasterKey {
    MasterKey::from_bytes(&[9u8; 32]).unwrap()
}

/// A harness on the wall clock (usage is recorded at the real time) that
/// records security events.
async fn harness() -> Harness {
    let h = Harness::build_with(
        None,
        false,
        false,
        agents_core::config::RateLimitsConfig::default(),
        true,
    )
    .await;
    h.clock.set(Utc::now());
    h
}

async fn events(h: &Harness, kind: SecurityEventKind) -> Vec<SecurityEvent> {
    tokio::time::sleep(StdDuration::from_millis(150)).await;
    h.store
        .security_events()
        .query(&SecurityEventFilter {
            kind: Some(kind),
            limit: Some(1000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

fn code_now(h: &Harness, secret: &SecretString) -> String {
    totp::code_at(secret, totp::step_of(h.clock.now())).unwrap()
}

/// `user` with 2FA on, signed in through the second step; returns the
/// browser and the TOTP secret. Moves the clock past the confirmation code.
async fn with_2fa(h: &Harness, user: &str, name: &str) -> (Browser, SecretString) {
    // The person exists after a first sign-in.
    h.signed_in(user, name).await;
    let person = PersonId::from_stored(user);
    let secret = h
        .store
        .mfa()
        .start_setup(&key(), &person, h.clock.now())
        .await
        .unwrap();
    let out = h
        .store
        .mfa()
        .confirm_setup(&key(), &person, &code_now(h, &secret), None, h.clock.now())
        .await
        .unwrap();
    assert!(matches!(out, ConfirmSetup::Enabled { .. }));
    h.clock.advance(Duration::seconds(30));
    let mut b = h.browser();
    let resp = b.login(h, user, name).await;
    assert_eq!(resp.location(), "/console/2fa");
    let page = b.get("/console/2fa").await;
    let resp = b
        .post(
            "/console/2fa",
            &page.csrf(),
            &[("code", &code_now(h, &secret))],
        )
        .await;
    assert_eq!(resp.location(), "/console", "{}", resp.body);
    h.clock.advance(Duration::seconds(30));
    (b, secret)
}

/// An operator (2FA on, role granted) signed in.
async fn operator(h: &Harness) -> (Browser, SecretString) {
    let (b, secret) = with_2fa(h, ADMIN, "Ops Ken").await;
    h.store
        .operators()
        .grant(&PersonId::from_stored(ADMIN), h.clock.now())
        .await
        .unwrap();
    (b, secret)
}

fn usage(cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: AgentKey::random(),
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "claude-sonnet-5-5".into(),
        input_tokens: 10,
        output_tokens: 10,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

const OPS_PATHS: [&str; 2] = ["/console/ops", "/console/ops/invites"];

// ----- 營運區只對營運者開放 ---------------------------------------------------------

/// 一般使用者開啟營運區.
#[tokio::test]
async fn non_operators_get_the_ordinary_404() {
    let h = harness().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let missing = owner.get("/console/no-such-page").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    for path in OPS_PATHS
        .iter()
        .map(|p| (*p).to_owned())
        .chain([format!("/console/ops/tenants/{ws}/topup")])
    {
        let resp = owner.get(&path).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(resp.body, missing.body, "{path}: same as a missing page");
    }
    let page = owner.get("/console/account").await;
    assert!(!page.body.contains("data-ops-link"));
    let resp = owner
        .post("/console/ops/invites", &page.csrf(), &[("expiry", "7d")])
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert!(h.store.operator().list_invites().await.unwrap().is_empty());

    // 2FA on but no role: still 404.
    let (mut twofa, _) = with_2fa(&h, OTHER, "Ann").await;
    assert_eq!(
        twofa.get("/console/ops").await.status,
        StatusCode::NOT_FOUND
    );
}

/// 開通營運者 (console side) / 撤銷營運者 / 2FA removed behind the store.
#[tokio::test]
async fn the_role_and_2fa_are_checked_on_every_request() {
    let h = harness().await;
    let (mut b, _) = operator(&h).await;
    let page = b.get("/console/account").await;
    assert!(page.body.contains("data-ops-link"), "account menu entry");
    assert_eq!(b.get("/console/ops").await.status, StatusCode::OK);

    h.store
        .operators()
        .revoke(&PersonId::from_stored(ADMIN))
        .await
        .unwrap();
    assert_eq!(b.get("/console/ops").await.status, StatusCode::NOT_FOUND);
    let page = b.get("/console/account").await;
    assert_eq!(page.status, StatusCode::OK, "the rest of the console works");
    assert!(!page.body.contains("data-ops-link"));

    // Role back, 2FA gone behind the store's back: refused.
    h.store
        .operators()
        .grant(&PersonId::from_stored(ADMIN), h.clock.now())
        .await
        .unwrap();
    assert_eq!(b.get("/console/ops").await.status, StatusCode::OK);
    agents_store::testing::drop_totp_row(&h.store, ADMIN)
        .await
        .unwrap();
    assert_eq!(b.get("/console/ops").await.status, StatusCode::NOT_FOUND);
}

/// 營運者不能進入租戶.
#[tokio::test]
async fn an_operator_does_not_enter_workspaces() {
    let h = harness().await;
    let ws = h.workspace("Acme", OWNER).await;
    let (mut b, _) = operator(&h).await;
    let mut stranger = h.signed_in(OTHER, "Ann").await;
    let theirs = stranger.get(&format!("/console/w/{ws}/")).await;
    let ours = b.get(&format!("/console/w/{ws}/")).await;
    assert_eq!(ours.status, theirs.status);
    assert!(!has(&ours.body, "Acme"));
    let list = b.get("/console/ops").await;
    assert!(has(&list.body, "Acme"));
    assert!(!list.body.contains(&format!("/console/w/{ws}")));
}

// ----- 租戶列表 -------------------------------------------------------------------

/// 查看租戶列表 / 自帶 Key 的用量不計入.
#[tokio::test]
async fn the_tenant_list_shows_platform_spend_status_and_balance() {
    let h = harness().await;
    let a = h.workspace("Acme", OWNER).await;
    let b_ws = h.workspace("Byok Ltd", OTHER).await;
    h.store
        .tenant(a)
        .record_usage(&usage(1_500_000))
        .await
        .unwrap();
    let tenant_key = UsageMeta {
        source: CredentialSource::Tenant,
        priced: true,
    };
    h.store
        .tenant(a)
        .record_usage_with(&usage(7_000_000), tenant_key)
        .await
        .unwrap();
    h.store
        .tenant(b_ws)
        .record_usage_with(&usage(4_000_000), tenant_key)
        .await
        .unwrap();
    h.store.operator().suspend(b_ws).await.unwrap();
    h.store
        .operator()
        .add_quota_entry(a, 10_000_000, "order 1")
        .await
        .unwrap();

    let (mut b, _) = operator(&h).await;
    let page = b.get("/console/ops").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // billing-accounts: one row per billing account, expandable to the
    // workspaces it pays for.
    let row = |marker: String| -> String {
        let s = page.body.find(&marker).unwrap();
        let rest = &page.body[s..];
        rest[..rest.find("</tr>").unwrap()].to_owned()
    };
    let payer = |t: TenantId| {
        let h = &h;
        async move { h.store.operator().payer_account(t).await.unwrap().unwrap() }
    };
    let (acct_a, acct_b) = (payer(a).await, payer(b_ws).await);
    assert_ne!(acct_a, acct_b, "different owners, different accounts");
    let acme_acct = row(format!("data-account=\"{acct_a}\""));
    assert!(
        acme_acct.contains("$1.50 / "),
        "only platform spend: {acme_acct}"
    );
    assert!(acme_acct.contains("$10.00"), "top-up balance: {acme_acct}");
    let acme = row(format!("data-tenant=\"{a}\""));
    assert!(acme.contains("data-status=\"active\""), "{acme}");
    assert!(acme.contains("$1.50"), "{acme}");
    let byok_acct = row(format!("data-account=\"{acct_b}\""));
    assert!(byok_acct.contains("$0.00 / "), "{byok_acct}");
    let byok = row(format!("data-tenant=\"{b_ws}\""));
    assert!(byok.contains("data-status=\"suspended\""), "{byok}");
    assert!(has(&byok, "Suspended"));

    // Searching by workspace name keeps only (and expands) its payer.
    let found = b.get("/console/ops?q=byok").await;
    assert_eq!(found.status, StatusCode::OK);
    assert!(found.body.contains(&format!("data-account=\"{acct_b}\"")));
    assert!(!found.body.contains(&format!("data-account=\"{acct_a}\"")));
    assert!(found.body.contains("<details open>"), "expanded");
}

// ----- 邀請碼 ---------------------------------------------------------------------

/// 產生邀請碼 / 邀請碼被使用後 / 邀請碼無法再次查看 / 邀請碼不進紀錄.
#[tokio::test]
async fn invites_are_shown_once_and_their_use_is_listed() {
    let h = harness().await;
    let (mut b, _) = operator(&h).await;
    let page = b.get("/console/ops/invites").await;
    assert_eq!(page.status, StatusCode::OK);
    let resp = b
        .post(
            "/console/ops/invites",
            &page.csrf(),
            &[("expiry", "7d"), ("note", "給 A 公司")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    assert_eq!(resp.headers[header::CACHE_CONTROL], "no-store");
    let marker = "data-invite-code>";
    let start = resp.body.find(marker).unwrap() + marker.len();
    let code = resp.body[start..start + resp.body[start..].find('<').unwrap()].to_owned();
    assert_eq!(code.len(), 43);
    let invites = h.store.operator().list_invites().await.unwrap();
    assert_eq!(invites.len(), 1);
    let id = invites[0].id;
    assert_eq!(invites[0].created_by.as_deref(), Some(ADMIN));
    assert_eq!(invites[0].note.as_deref(), Some("給 A 公司"));
    let expires = invites[0].expires_at.unwrap();
    assert!(
        (expires - (h.clock.now() + Duration::days(7)))
            .num_seconds()
            .abs()
            < 5
    );
    assert!(
        resp.body
            .contains(&format!("data-invite=\"{id}\" data-state=\"unused\""))
    );
    assert!(has(&resp.body, "Ops Ken"), "creator name");

    // Not shown again.
    let again = b.get("/console/ops/invites").await;
    assert!(!again.body.contains("data-invite-code"));
    assert!(!again.body.contains(&code));
    assert!(has(&again.body, "給 A 公司"));

    // Used: who and which workspace.
    h.signed_in(OTHER, "Ann").await;
    h.store
        .operator()
        .redeem_invite(&code, "Acme", OTHER)
        .await
        .unwrap();
    let used = b.get("/console/ops/invites").await;
    assert!(
        used.body
            .contains(&format!("data-invite=\"{id}\" data-state=\"used\""))
    );
    assert!(has(&used.body, "Ann"));
    assert!(used.body.contains("data-invite-tenant>Acme<"));

    let created = events(&h, SecurityEventKind::InviteCreated).await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(created[0].subject, Some(id.to_string()));
    assert!(!format!("{created:?}").contains(&code));

    // A note that is too long is refused; nothing created.
    let long = "x".repeat(101);
    let resp = b
        .post(
            "/console/ops/invites",
            &again.csrf(),
            &[("expiry", "7d"), ("note", &long)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(h.store.operator().list_invites().await.unwrap().len(), 1);
}

// ----- 加購 -----------------------------------------------------------------------

/// 加購 / 驗證碼錯誤 / 金額不合法 / owner 看到營運者加購.
#[tokio::test]
async fn top_ups_need_a_fresh_code_and_take_effect() {
    let h = harness().await;
    let a = h.workspace("Acme", OWNER).await;
    let (mut b, secret) = operator(&h).await;
    // billing-accounts: top-ups go to the paying account; the tenant URL
    // redirects there.
    let account = h.store.operator().payer_account(a).await.unwrap().unwrap();
    let path = format!("/console/ops/accounts/{account}/topup");
    let old = b.get(&format!("/console/ops/tenants/{a}/topup")).await;
    assert_eq!(old.status, StatusCode::SEE_OTHER);
    let page = b.get(&path).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    // 金額不合法.
    for bad in ["0", "-5", "abc"] {
        let resp = b
            .post(
                &path,
                &page.csrf(),
                &[
                    ("amount", bad),
                    ("note", "x"),
                    ("code", &code_now(&h, &secret)),
                ],
            )
            .await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert!(has(&resp.body, "greater than 0"), "{bad}");
    }
    // 驗證碼錯誤.
    let resp = b
        .post(
            &path,
            &page.csrf(),
            &[("amount", "10"), ("note", "order 1"), ("code", "000000")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &Tr::new(Lang::En).t("mfa-error-wrong")));
    assert!(h.store.tenant(a).quota_ledger().await.unwrap().is_empty());
    assert_eq!(events(&h, SecurityEventKind::MfaFailed).await.len(), 1);

    // 加購.
    let before = h.store.operator().latest_event_id().await.unwrap();
    let resp = b
        .post(
            &path,
            &page.csrf(),
            &[
                ("amount", "10"),
                ("note", "order 1"),
                ("code", &code_now(&h, &secret)),
            ],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), path);
    let ledger = h.store.tenant(a).quota_ledger().await.unwrap();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].amount_micros, 10_000_000);
    assert_eq!(ledger[0].note.as_deref(), Some("order 1"));
    // The running platform is told (QuotaChanged), like a CLI top-up.
    let changes = h.store.operator().events_after(before, 10).await.unwrap();
    assert!(
        changes
            .iter()
            .any(|e| e.kind == TenantEventKind::QuotaChanged)
    );
    let page = b.get(&path).await;
    assert!(has(&page.body, "Added $10.00 to “Acme”"), "{}", page.body);
    assert!(page.body.contains("data-ledger"));
    assert!(has(&page.body, "order 1"));

    let topups = events(&h, SecurityEventKind::QuotaTopup).await;
    assert_eq!(topups.len(), 1);
    assert_eq!(topups[0].tenant, Some(a));
    assert_eq!(topups[0].actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(topups[0].subject, Some(ledger[0].id.to_string()));
    assert!(!format!("{topups:?}").contains("order 1"));

    // The owner sees the platform did it, not who.
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let log = owner.get(&format!("/console/w/{a}/security")).await;
    assert_eq!(log.status, StatusCode::OK);
    assert!(has(&log.body, "Top-up by the platform"));
    assert!(has(&log.body, "Platform operator"));
    assert!(!has(&log.body, "Ops Ken"));
    assert!(!log.body.contains(ADMIN));

    // An unknown workspace is a 404.
    let resp = b
        .get(&format!(
            "/console/ops/tenants/{}/topup",
            TenantId::random()
        ))
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
}

// ----- console-two-factor「營運者不能停用」 -------------------------------------------

#[tokio::test]
async fn an_operator_cannot_turn_2fa_off() {
    let h = harness().await;
    let (mut b, secret) = operator(&h).await;
    let page = b.get("/console/account").await;
    let resp = b
        .post(
            "/console/account/2fa/disable",
            &page.csrf(),
            &[("code", &code_now(&h, &secret))],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get("/console/account").await;
    assert!(page.body.contains("data-mfa-state=\"on\""));
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t("account-mfa-error-operator")
    ));
    assert!(
        h.store
            .mfa()
            .is_enabled(&PersonId::from_stored(ADMIN))
            .await
            .unwrap()
    );
}

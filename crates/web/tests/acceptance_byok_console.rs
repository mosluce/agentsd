//! HTTP tests of the BYOK console pages (tenant-byok-providers tasks
//! 5.1-5.3): model API keys in settings, the per-tenant model select and
//! the usage page with two credential sources.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_core::TenantId;
use agents_store::{CredentialSource, KeyProvider, MasterKey, UsageMeta};
use agents_web::console::{Lang, Tr};
use axum::http::{StatusCode, header};

const OPENAI_KEY: &str = "sk-test-FAKE-0123456789abcdef";
const ANTHROPIC_KEY: &str = "sk-ant-test-FAKE-0123456789abcdefWXYZ";
const OPENAI_MODEL: &str = "gpt-6.1-sol";

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn master() -> MasterKey {
    MasterKey::from_bytes(&[3u8; 32]).unwrap()
}

fn settings(ws: TenantId) -> String {
    format!("/console/w/{ws}/settings")
}

fn key_path(ws: TenantId, provider: &str) -> String {
    format!("/console/w/{ws}/settings/model-keys/{provider}")
}

async fn register(b: &mut B, ws: TenantId, provider: &str, key: &str) -> R {
    b.submit(&settings(ws), &key_path(ws, provider), &[("key", key)])
        .await
}

fn no_full_key(b: &B, extra: &[&R], keys: &[&str]) {
    let mut bodies = b.all_bodies();
    for r in extra {
        bodies.push(r.body.clone());
        bodies.push(format!("{:?}", r.headers));
    }
    for body in bodies {
        for k in keys {
            assert!(!body.contains(k), "a response contains a full key");
        }
    }
}

#[tokio::test]
async fn register_shows_hint_and_never_the_key() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;

    let page = b.get(&settings(ws)).await;
    assert!(shows(&page.body, &en().t("settings-key-none")));

    // Pasted with surrounding whitespace: trimmed before validation and storage.
    let padded = format!("  {OPENAI_KEY}\n ");
    let r = register(&mut b, ws, "openai", &padded).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(!r.location().contains("FAKE"));
    let stored = h
        .store
        .tenant(ws)
        .model_key_secret(&master(), KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.key.expose(), OPENAI_KEY);

    let page = b.get(&settings(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    let hint = h
        .store
        .tenant(ws)
        .model_key(KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap()
        .hint;
    assert!(page.body.contains(&hint));
    assert!(page.body.contains("Alice"));
    assert!(shows(&page.body, &en().t("settings-key-status-valid")));
    assert!(shows(
        &page.body,
        &en().t1("settings-key-flash-saved", "provider", "OpenAI")
    ));
    no_full_key(&b, &[&r, &page], &[OPENAI_KEY, "0123456789abcdef"]);
}

#[tokio::test]
async fn rejected_key_is_422_and_keeps_the_existing_key() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY).await;
    let before = h
        .store
        .tenant(ws)
        .model_key(KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();

    let bad = "sk-test-FAKE-BAD-0123456789abcdef";
    let r = register(&mut b, ws, "openai", bad).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("the provider rejected the key"));
    assert!(!r.body.contains(bad));

    let down = "sk-test-FAKE-DOWN-0123456789abcdef";
    let r2 = register(&mut b, ws, "openai", down).await;
    assert_eq!(r2.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r2.body.contains("HTTP 503"));
    assert!(!r2.body.contains(down));

    let empty = register(&mut b, ws, "anthropic", "   ").await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);

    let after = h
        .store
        .tenant(ws)
        .model_key(KeyProvider::OpenAi)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before, after);
    assert!(
        h.store
            .tenant(ws)
            .model_key(KeyProvider::Anthropic)
            .await
            .unwrap()
            .is_none()
    );
    no_full_key(&b, &[&r, &r2], &[OPENAI_KEY, bad, down]);
}

#[tokio::test]
async fn replacing_a_key_bumps_the_version() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    register(&mut b, ws, "anthropic", ANTHROPIC_KEY).await;
    let second = "sk-ant-test-FAKE-fedcba9876543210ABCD";
    let r = register(&mut b, ws, "anthropic", second).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let info = h
        .store
        .tenant(ws)
        .model_key(KeyProvider::Anthropic)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.version, 2);
    let page = b.get(&settings(ws)).await;
    assert!(page.body.contains("…ABCD"));
    assert!(!page.body.contains("WXYZ"));
    no_full_key(&b, &[&r], &[ANTHROPIC_KEY, second]);
}

#[tokio::test]
async fn key_forms_need_csrf_and_post() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    // No CSRF token.
    let r = b
        .post_with(
            &key_path(ws, "openai"),
            &[("key", OPENAI_KEY)],
            &[(header::ORIGIN, ORIGIN)],
        )
        .await;
    assert!(
        r.status == StatusCode::BAD_REQUEST || r.status == StatusCode::FORBIDDEN,
        "{}",
        r.status
    );
    // Wrong CSRF token.
    let r = b
        .post(
            &key_path(ws, "openai"),
            "not-the-token",
            &[("key", OPENAI_KEY)],
        )
        .await;
    assert!(r.status.is_client_error());
    assert!(
        h.store
            .tenant(ws)
            .model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_none()
    );

    register(&mut b, ws, "openai", OPENAI_KEY).await;
    let rm = format!("{}/remove", key_path(ws, "openai"));
    let r = b.post_with(&rm, &[], &[(header::ORIGIN, ORIGIN)]).await;
    assert!(r.status.is_client_error());
    // Registering is POST only: a GET of the register URL is not a page.
    let r = b.get(&key_path(ws, "openai")).await;
    assert_ne!(r.status, StatusCode::OK);
    assert!(
        h.store
            .tenant(ws)
            .model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn other_workspaces_and_unknown_providers_get_404() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut alice = h.login(ALICE, "Alice").await;
    register(&mut alice, ws, "openai", OPENAI_KEY).await;
    let mut bob = h.login(BOB, "Bob").await;
    let _other = h.ws("Bobs", BOB).await;

    let r = register(&mut bob, ws, "openai", "sk-test-FAKE-bob-0123456789").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = bob.get(&format!("{}/remove", key_path(ws, "openai"))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let csrf = bob.get("/console/workspaces").await.csrf();
    let r = bob
        .post(&format!("{}/remove", key_path(ws, "openai")), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(
        h.store
            .tenant(ws)
            .model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_some()
    );

    // Unknown provider in a workspace the user belongs to.
    let r = register(&mut alice, ws, "gemini", OPENAI_KEY).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn model_select_follows_the_workspace_keys() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let new_page = format!("/console/w/{ws}/agents/new");
    let agents = format!("/console/w/{ws}/agents");

    // No key at all (platform-fixed-model): the platform model only, no
    // other Claude model, no OpenAI group.
    let r = b.get(&new_page).await;
    assert!(r.body.contains(&format!("value=\"{MODEL_B}\"")));
    assert!(!r.body.contains(&format!("value=\"{MODEL_A}\"")));
    assert!(!r.body.contains(OPENAI_MODEL));
    assert!(!r.body.contains("optgroup label=\"OpenAI\""));
    // Saving it is a 422 that says which key is needed.
    let r = b
        .submit(&new_page, &agents, &agent_form("G", "gee", OPENAI_MODEL))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("OpenAI API key"));
    assert!(h.agent(ws, "gee").is_none());
    // A model that is not in the catalog at all.
    let r = b
        .submit(&new_page, &agents, &agent_form("G", "gee", "gpt-1-unknown"))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // An OpenAI key adds the OpenAI group (labelled as workspace key) and
    // keeps the platform model; the other Claude models stay out.
    register(&mut b, ws, "openai", OPENAI_KEY).await;
    let r = b.get(&new_page).await;
    assert!(r.body.contains(&format!("value=\"{MODEL_B}\"")));
    assert!(!r.body.contains(&format!("value=\"{MODEL_A}\"")));
    assert!(r.body.contains("optgroup label=\"OpenAI\""));
    assert!(r.body.contains(&format!("value=\"{OPENAI_MODEL}\"")));
    assert!(shows(
        &r.body,
        &en().t1("agents-model-workspace-key", "model", OPENAI_MODEL)
    ));
    // Another workspace is unaffected.
    let other = h.ws("Rival", BOB).await;
    let mut c = h.login(BOB, "Bob").await;
    let r = c.get(&format!("/console/w/{other}/agents/new")).await;
    assert!(!r.body.contains(OPENAI_MODEL));

    let r = b
        .submit(&new_page, &agents, &agent_form("G", "gee", OPENAI_MODEL))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(h.agent(ws, "gee").unwrap().model, OPENAI_MODEL);

    // An Anthropic key opens every Claude model, labelled as workspace key.
    register(&mut b, ws, "anthropic", ANTHROPIC_KEY).await;
    let r = b.get(&new_page).await;
    assert!(r.body.contains("optgroup label=\"Claude\""));
    assert!(r.body.contains(&format!("value=\"{MODEL_A}\"")));
    assert!(shows(
        &r.body,
        &en().t1("agents-model-workspace-key", "model", MODEL_A)
    ));
}

#[tokio::test]
async fn removing_a_needed_key_lists_agents_and_flags_them() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY).await;
    register(&mut b, ws, "anthropic", ANTHROPIC_KEY).await;
    let new_page = format!("/console/w/{ws}/agents/new");
    let agents = format!("/console/w/{ws}/agents");
    b.submit(
        &new_page,
        &agents,
        &agent_form("Gee Agent", "gee", OPENAI_MODEL),
    )
    .await;
    b.submit(
        &new_page,
        &agents,
        &agent_form("Claude Agent", "cee", MODEL_A),
    )
    .await;

    // OpenAI: the GPT agent runs with that key, so it is listed.
    let page = b.get(&format!("{}/remove", key_path(ws, "openai"))).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("<li>Gee Agent "));
    assert!(!page.body.contains("<li>Claude Agent "));
    // The confirmation says they switch to the platform model.
    assert!(shows(
        &page.body,
        &en().t("settings-key-remove-consequence-1")
    ));
    // Anthropic: the Claude agent runs with that key, so it is listed too
    // (platform-fixed-model: every key-backed agent is affected).
    let page2 = b
        .get(&format!("{}/remove", key_path(ws, "anthropic")))
        .await;
    assert!(!page2.body.contains("<li>Gee Agent "));
    assert!(page2.body.contains("<li>Claude Agent "));
    no_full_key(&b, &[], &[OPENAI_KEY, ANTHROPIC_KEY]);

    let r = b
        .post(
            &format!("{}/remove", key_path(ws, "openai")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(
        h.store
            .tenant(ws)
            .model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
            .is_none()
    );
    // Nothing is flagged: the GPT agent now runs on the platform model, and
    // its edit page says the saved model applies once a key is registered.
    let list = b.get(&agents).await;
    assert!(!shows(&list.body, &en().t("agents-status-key-invalid")));
    let edit = b.get(&format!("/console/w/{ws}/agents/gee")).await;
    assert!(shows(
        &edit.body,
        &en().t2(
            "agents-model-stored-pending",
            "model",
            OPENAI_MODEL,
            "provider",
            "OpenAI"
        )
    ));
    let ok = b.get(&format!("/console/w/{ws}/agents/cee")).await;
    assert!(!shows(
        &ok.body,
        &en().t2(
            "agents-model-stored-pending",
            "model",
            MODEL_A,
            "provider",
            "Anthropic"
        )
    ));
}

#[tokio::test]
async fn invalid_key_status_is_shown_with_the_reason() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY).await;
    h.store
        .tenant(ws)
        .set_model_key_status(
            KeyProvider::OpenAi,
            1,
            agents_store::KeyStatus::Invalid,
            Some("the provider rejected the key"),
        )
        .await
        .unwrap();
    let page = b.get(&settings(ws)).await;
    assert!(shows(&page.body, &en().t("settings-key-status-invalid")));
    assert!(page.body.contains("the provider rejected the key"));
}

fn usage_rec(key: agents_core::AgentKey, cost: u64, input: u64) -> agents_store::UsageRecord {
    agents_store::UsageRecord {
        agent_key: key,
        conversation_id: None,
        run_id: agents_core::RunId::new(),
        provider: "anthropic".into(),
        model: MODEL_B.into(),
        input_tokens: input,
        output_tokens: 5,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

#[tokio::test]
async fn usage_separates_platform_and_workspace_key() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    make_agent(&mut b, ws, "Alpha Agent", "alpha").await;
    let key = h.agent(ws, "alpha").unwrap().key;
    h.clock.set(chrono::Utc::now());
    h.store
        .operator()
        .set_monthly_quota(ws, Some(20_000_000))
        .await
        .unwrap();
    let ts = h.store.tenant(ws);
    // $5.00 on the platform, a legacy estimated $30.00 with the workspace's
    // key (over the quota if it were counted), and one more call with the key.
    ts.record_usage_with(&usage_rec(key, 5_000_000, 111), UsageMeta::default())
        .await
        .unwrap();
    ts.record_usage_with(
        &usage_rec(key, 30_000_000, 222),
        UsageMeta {
            source: CredentialSource::Tenant,
            priced: true,
        },
    )
    .await
    .unwrap();
    ts.record_usage_with(
        &usage_rec(key, 0, 333),
        UsageMeta {
            source: CredentialSource::Tenant,
            priced: false,
        },
    )
    .await
    .unwrap();

    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("id=\"usage-platform\""));
    assert!(r.body.contains("id=\"usage-workspace\""));
    assert!(shows(&r.body, &en().t("usage-workspace-title")));
    assert!(r.body.contains("$5.00"));
    // The workspace-key section has calls and tokens only, never a cost,
    // not even a historical estimate (platform-fixed-model D4).
    assert!(!r.body.contains("$30.00"));
    // Quota ratio from the platform cost only: $5 of $20 = 25 %, not exhausted.
    assert!(shows(
        &r.body,
        &en().n("usage-quota-percent", "percent", 25u64)
    ));
    assert!(!r.body.contains("alert--danger"));
    assert!(shows(&r.body, &en().t("usage-quota-platform-only")));
    // The overview agrees: the workspace key's cost is not a quota alert.
    let o = b.get(&format!("/console/w/{ws}")).await;
    assert!(!shows(&o.body, &en().t("alert-quota-exhausted-title")));
}

#[tokio::test]
async fn usage_without_workspace_key_shows_only_platform() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(r.body.contains("id=\"usage-platform\""));
    assert!(!r.body.contains("id=\"usage-workspace\""));
}

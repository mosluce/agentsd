//! Blind acceptance tests: line-shared-oa web-console scenarios
//! ("管理 LINE 群組", "owner 連結 LINE 帳號", "設定指引包含 LINE") and
//! usage-metering "LINE push 用量查詢", driven through the public console
//! router with a fake shared LINE OA.

mod acceptance_mt3_common;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use acceptance_mt3_common::{
    ALICE, B, BOB, Bots, CLIENT_SECRET, FakeKeyValidator, MODEL_B, ORIGIN, R, SESSION_COOKIE, Sink,
    make_agent, rand_suffix, shows,
};
use agents_channel_discord::BotRegistrar;
use agents_core::config::TenantsConfig;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId, TenantRole};
use agents_store::{
    GroupRedeem, LinePushReason, LineTargetKind, MasterKey, NewLinePush, SecretString, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::console::{
    Clock, ConsoleDeps, DiscordOAuth, LineConsole, ModelFamily, ModelOption, ModelPrice, router,
};
use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};

const OA_NAME: &str = "Hoshi Assist";
const FRIEND_URL: &str = "https://line.me/R/ti/p/@917xkqzb";
const GROUP_A: &str = "C0a1b2c3d4e5f60718293a4b5c6d7e8f9";
const GROUP_B: &str = "C1111222233334444555566667777aaaa";

// ----- fakes -----------------------------------------------------------------

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

struct FakeLine {
    limits: Mutex<(u32, u32)>,
    wakes: AtomicUsize,
}

impl LineConsole for FakeLine {
    fn oa_name(&self) -> String {
        OA_NAME.into()
    }
    fn add_friend_url(&self) -> String {
        FRIEND_URL.into()
    }
    fn group_limits(&self) -> (u32, u32) {
        *self.limits.lock().unwrap()
    }
    fn wake_departures(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

/// Mock Discord OAuth: code → (user id, display name).
#[derive(Clone, Default)]
struct Discord(Arc<Mutex<HashMap<String, (String, String)>>>);

async fn d_token(
    axum::extract::State(d): axum::extract::State<Discord>,
    body: String,
) -> axum::response::Response {
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let code = form.get("code").cloned().unwrap_or_default();
    if !d.0.lock().unwrap().contains_key(&code) {
        return (StatusCode::BAD_REQUEST, "{\"error\":\"invalid_grant\"}").into_response();
    }
    axum::Json(serde_json::json!({
        "access_token": format!("lt-access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": format!("lt-refresh-{code}"),
        "scope": "identify",
    }))
    .into_response()
}

async fn d_me(
    axum::extract::State(d): axum::extract::State<Discord>,
    h: HeaderMap,
) -> axum::response::Response {
    let auth = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(code) = auth.strip_prefix("Bearer lt-access-") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match d.0.lock().unwrap().get(code) {
        Some((id, name)) => axum::Json(serde_json::json!({
            "id": id, "username": name.to_lowercase(), "global_name": name,
        }))
        .into_response(),
        None => StatusCode::UNAUTHORIZED.into_response(),
    }
}

async fn spawn_discord(d: Discord) -> String {
    let app = Router::new()
        .route("/oauth2/token", axum::routing::post(d_token))
        .route("/users/@me", axum::routing::get(d_me))
        .with_state(d);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l, app).await.unwrap();
    });
    format!("http://{addr}")
}

// ----- harness ---------------------------------------------------------------

struct H {
    router: Router,
    store: Store,
    directory: Arc<AgentDirectory>,
    discord: Discord,
    line: Option<Arc<FakeLine>>,
    now: DateTime<Utc>,
    _data: tempfile::TempDir,
}

impl H {
    async fn new() -> Self {
        Self::build(true).await
    }

    async fn build(with_line: bool) -> Self {
        let store = Store::open_in_memory().await.unwrap();
        let data = tempfile::tempdir().unwrap();
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: data.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        );
        let discord = Discord::default();
        let api = spawn_discord(discord.clone()).await;
        let now = Utc::now();
        let clock = Arc::new(FixedClock(now));
        let scheduler = agents_web::console::standalone::scheduler(
            store.clone(),
            directory.clone(),
            clock.clone(),
            agents_scheduler::SchedulerSettings::default(),
        );
        let mut oauth = DiscordOAuth::new("lt-client-id", SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[7u8; 32]).unwrap())
                .with_api_base(api);
        let line = with_line.then(|| {
            Arc::new(FakeLine {
                limits: Mutex::new((50, 5)),
                wakes: AtomicUsize::new(0),
            })
        });
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth,
            line_login: None,
            support_url: None,
            tenants: TenantsConfig {
                max_resources: ResourceLimits {
                    cpus: 2.0,
                    memory_mb: 2048,
                    pids: 512,
                },
                ..TenantsConfig::default()
            },
            models: vec![ModelOption {
                id: MODEL_B.into(),
                family: ModelFamily::Claude,
                platform_price: Some(ModelPrice {
                    input_per_mtok_micros: 3_000_000,
                    output_per_mtok_micros: 15_000_000,
                }),
            }],
            platform: agents_core::PlatformModel {
                model: MODEL_B.into(),
                effort: agents_core::agent::Effort::Medium,
            },
            master_key: MasterKey::from_bytes(&[7u8; 32]).unwrap(),
            key_validator: Arc::new(FakeKeyValidator),
            gdrive_enabled: false,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: None,
            line: line.clone().map(|l| l as Arc<dyn LineConsole>),
            directory: directory.clone(),
            bot_status: Arc::new(Bots::default()),
            registrar: Arc::new(registrar),
            events: Arc::new(Sink::default()),
            clock,
            egress: Arc::new(acceptance_mt3_common::SwitchEgress::default()),
            scheduler,
            rate_limits: agents_core::config::RateLimitsConfig {
                console_write_burst: 10_000,
                ..Default::default()
            },
            security_log: None,
            testing_sessions: false,
            chat: None,
        };
        Self {
            router: router(deps),
            store,
            directory,
            discord,
            line,
            now,
            _data: data,
        }
    }

    fn fake(&self) -> &FakeLine {
        self.line.as_ref().unwrap()
    }

    fn wakes(&self) -> usize {
        self.fake().wakes.load(Ordering::SeqCst)
    }

    fn set_limits(&self, total: u32, per_tenant: u32) {
        *self.fake().limits.lock().unwrap() = (total, per_tenant);
    }

    async fn login(&self, user: &str, name: &str) -> B {
        let mut b = B {
            router: self.router.clone(),
            cookies: BTreeMap::new(),
            accept_language: None,
            bodies: Arc::new(Mutex::new(Vec::new())),
        };
        let state = b.begin_login().await;
        let code = format!("lt-code-{user}-{}", rand_suffix());
        self.discord
            .0
            .lock()
            .unwrap()
            .insert(code.clone(), (user.into(), name.into()));
        let r = b
            .get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login failed: {}", r.body);
        assert!(b.cookies.contains_key(SESSION_COOKIE), "no session cookie");
        b
    }

    async fn ws(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    async fn add_admin(&self, ws: TenantId, user: &str) {
        self.store
            .tenant(ws)
            .add_member(user, TenantRole::Admin)
            .await
            .unwrap();
    }

    fn agent(&self, ws: TenantId, slug: &str) -> AgentSpec {
        self.directory
            .by_slug(ws, &AgentId::new(slug).unwrap())
            .unwrap()
    }

    /// Redeems `code` in group `gid` as the LINE side would.
    async fn claim(&self, code: &str, gid: &str, name: &str) -> GroupRedeem {
        let (total, per) = self.fake().group_limits();
        self.store
            .operator()
            .redeem_group_code(code, gid, name, total, per, self.now)
            .await
            .unwrap()
    }

    async fn binding_slug(&self, ws: TenantId, gid: &str) -> Option<String> {
        self.store
            .tenant(ws)
            .channel_binding("line", gid)
            .await
            .unwrap()
            .map(|b| b.agent_slug.to_string())
    }
}

fn line_page(ws: TenantId) -> String {
    format!("/console/w/{ws}/line")
}

/// GETs the redirect target of `r` (when it is one) and returns the page.
async fn follow(b: &mut B, r: R) -> R {
    if r.status.is_redirection() {
        let loc = r.location();
        let path = loc.split('#').next().unwrap().to_owned();
        b.get(&path).await
    } else {
        r
    }
}

/// The code inside the first `data-line-code` element after `from` (byte
/// offset), if any.
fn code_after(body: &str, from: usize) -> Option<String> {
    let rest = &body[from..];
    let i = rest.find("data-line-code")?;
    let s = rest[i..].find('>')? + i + 1;
    let e = rest[s..].find('<')? + s;
    Some(rest[s..e].trim().to_owned())
}

fn claim_code_of(body: &str) -> Option<String> {
    let from = body.find("id=\"claim\"")?;
    let end = body.find("id=\"groups\"").unwrap_or(body.len());
    code_after(body, from).filter(|c| body.find(c.as_str()).is_some_and(|p| p < end))
}

fn link_code_of(body: &str) -> Option<String> {
    let from = body.find("id=\"link\"")?;
    code_after(body, from)
}

fn is_code(c: &str) -> bool {
    let n = agents_store::normalize_line_code(c);
    n.is_some() && c.len() == 9 && c.as_bytes()[4] == b'-'
}

/// Generates a claim code from the LINE page as `b`; returns the page
/// showing it.
async fn gen_claim(b: &mut B, ws: TenantId) -> (String, R) {
    let r = b
        .submit(
            &line_page(ws),
            &format!("/console/w/{ws}/line/claim-code"),
            &[],
        )
        .await;
    assert!(
        r.status == StatusCode::OK || r.status.is_redirection(),
        "claim-code: {} {}",
        r.status,
        r.body
    );
    let p = follow(b, r).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.body);
    let code = claim_code_of(&p.body).unwrap_or_else(|| panic!("no claim code: {}", p.body));
    (code, p)
}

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

/// A world with GROUP_A claimed by Acme (named "Family Chat").
async fn world_with_group() -> W {
    let mut w = world().await;
    let (code, _) = gen_claim(&mut w.a, w.ws).await;
    let r = w.h.claim(&code, GROUP_A, "Family Chat").await;
    assert_eq!(r, GroupRedeem::Claimed { tenant: w.ws });
    w
}

// ----- 管理 LINE 群組 ----------------------------------------------------------

#[tokio::test]
async fn claim_code_shown_once_with_expiry_and_friend_link() {
    let mut w = world().await;
    let p = w.a.get(&line_page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.body);
    assert!(p.body.contains(OA_NAME), "OA name on page");
    assert!(p.body.contains("line/claim-code"), "claim button form");
    assert!(shows(&p.body, "Generate claim code"));
    assert!(p.body.contains("No LINE groups yet"));

    let (code, p) = gen_claim(&mut w.a, w.ws).await;
    assert!(is_code(&code), "code format XXXX-XXXX: {code}");
    assert!(shows(&p.body, "Valid for 10 minutes"), "expiry: {}", p.body);
    assert!(p.body.contains(FRIEND_URL), "add-friend link");
    assert!(shows(&p.body, &format!("Add {OA_NAME} as a friend")));
    assert!(
        shows(
            &p.body,
            "In the group, mention the official account and post the code"
        ),
        "instructions"
    );
    assert!(
        p.body.contains(&format!("@{OA_NAME} {code}")),
        "mention + code example"
    );
    // Live update poll is present while the code is shown.
    assert!(p.body.contains("line/groups.json"));

    // Shown only once: a reload no longer shows it.
    let again = w.a.get(&line_page(w.ws)).await;
    assert_eq!(again.status, StatusCode::OK);
    assert!(!again.body.contains(&code), "code shown again on reload");

    // The code is stored and works once (the plaintext was the real code).
    assert_eq!(
        w.h.claim(&code, GROUP_A, "Family Chat").await,
        GroupRedeem::Claimed { tenant: w.ws }
    );
}

#[tokio::test]
async fn admin_can_generate_claim_code() {
    let w = world().await;
    w.h.add_admin(w.ws, BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let (code, _) = gen_claim(&mut bob, w.ws).await;
    assert!(is_code(&code));
}

#[tokio::test]
async fn capacity_reached_hides_code_button() {
    let mut w = world().await;
    // Platform full: another tenant holds the only slot.
    w.h.set_limits(1, 5);
    let other = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let (code, _) = gen_claim(&mut bob, other).await;
    assert_eq!(
        w.h.claim(&code, GROUP_B, "Bob Group").await,
        GroupRedeem::Claimed { tenant: other }
    );
    let p = w.a.get(&line_page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(p.body.contains("data-line-capacity"), "{}", p.body);
    assert!(!p.body.contains("line/claim-code"), "button still offered");
    assert!(shows(&p.body, "The official account is full"));
    assert!(!p.body.contains("Bob Group"), "other tenant's group leaked");

    // A forged POST does not hand out a code either.
    let csrf = p.csrf();
    let r =
        w.a.post(&format!("/console/w/{}/line/claim-code", w.ws), &csrf, &[])
            .await;
    let p = follow(&mut w.a, r).await;
    assert!(claim_code_of(&p.body).is_none(), "code issued at capacity");
}

#[tokio::test]
async fn tenant_limit_hides_code_button() {
    let mut w = world_with_group().await;
    w.h.set_limits(50, 1);
    let p = w.a.get(&line_page(w.ws)).await;
    assert!(p.body.contains("data-line-capacity"), "{}", p.body);
    assert!(!p.body.contains("line/claim-code"));
    assert!(shows(&p.body, "Group limit reached"));
}

#[tokio::test]
async fn claimed_group_listed() {
    let mut w = world_with_group().await;
    let p = w.a.get(&line_page(w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(p.body.contains("Family Chat"), "{}", p.body);
    assert!(p.body.contains("data-line-group"), "group row");
    assert!(!p.body.contains("No LINE groups yet"));
    assert!(shows(&p.body, "Not connected"));
    // The claim is in the store for this tenant.
    let claims = w.h.store.tenant(w.ws).line_group_claims().await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].claimed_by, ALICE);
}

#[tokio::test]
async fn bind_unbind_and_foreign_agent_rejected() {
    let mut w = world_with_group().await;
    let page = line_page(w.ws);
    let path = format!("/console/w/{}/line/groups/{GROUP_A}/agent", w.ws);

    let r = w.a.submit(&page, &path, &[("agent", "writer")]).await;
    assert!(
        r.status.is_redirection() || r.status == StatusCode::OK,
        "{} {}",
        r.status,
        r.body
    );
    assert_eq!(
        w.h.binding_slug(w.ws, GROUP_A).await.as_deref(),
        Some("writer")
    );
    let p = follow(&mut w.a, r).await;
    assert!(
        shows(&p.body, "Family Chat is now answered by Writer"),
        "{}",
        p.body
    );
    let sel = p.body.find("value=\"writer\"").expect("writer option");
    let end = p.body[sel..].find('>').unwrap();
    assert!(p.body[sel..sel + end].contains("selected"));

    // Change to another agent.
    let r = w.a.submit(&page, &path, &[("agent", "keeper")]).await;
    assert!(!r.status.is_server_error());
    assert_eq!(
        w.h.binding_slug(w.ws, GROUP_A).await.as_deref(),
        Some("keeper")
    );

    // Another workspace's agent (and an unknown one) is rejected.
    let other = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let r = make_agent(&mut bob, other, "Foreign", "foreign").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    for slug in ["foreign", "nope"] {
        let r = w.a.submit(&page, &path, &[("agent", slug)]).await;
        assert!(!r.status.is_server_error(), "{slug}: {}", r.status);
        assert_eq!(
            w.h.binding_slug(w.ws, GROUP_A).await.as_deref(),
            Some("keeper"),
            "{slug}"
        );
        let p = follow(&mut w.a, r).await;
        assert!(
            shows(&p.body, "Choose an enabled agent of this workspace"),
            "{slug}: {}",
            p.body
        );
        assert!(!p.body.contains("value=\"foreign\""));
    }
    assert!(
        w.h.store
            .tenant(other)
            .channel_binding("line", GROUP_A)
            .await
            .unwrap()
            .is_none()
    );

    // Another workspace cannot bind this workspace's group.
    let bob_page = line_page(other);
    let r = bob
        .submit(
            &bob_page,
            &format!("/console/w/{other}/line/groups/{GROUP_A}/agent"),
            &[("agent", "foreign")],
        )
        .await;
    assert!(!r.status.is_server_error());
    assert!(
        w.h.store
            .tenant(other)
            .channel_binding("line", GROUP_A)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        w.h.binding_slug(w.ws, GROUP_A).await.as_deref(),
        Some("keeper")
    );

    // Unbind.
    let r = w.a.submit(&page, &path, &[("agent", "")]).await;
    assert!(!r.status.is_server_error());
    assert_eq!(w.h.binding_slug(w.ws, GROUP_A).await, None);
    let p = follow(&mut w.a, r).await;
    assert!(
        shows(&p.body, "Family Chat is no longer connected to an agent"),
        "{}",
        p.body
    );
}

#[tokio::test]
async fn release_requires_post_with_csrf_and_does_not_wake_departures() {
    let mut w = world_with_group().await;
    let rel = format!("/console/w/{}/line/groups/{GROUP_A}/release", w.ws);

    // GET shows a confirmation and changes nothing.
    let p = w.a.get(&rel).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.body);
    assert!(shows(&p.body, "Release Family Chat?"), "{}", p.body);
    assert!(shows(&p.body, "Release group"));
    assert_eq!(
        w.h.store
            .tenant(w.ws)
            .line_group_claims()
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(w.h.wakes(), 0);
    let csrf = p.csrf();

    // Bad CSRF / foreign origin are refused.
    let r = w.a.post(&rel, "bogus", &[]).await;
    assert!(r.status.is_client_error(), "{}", r.status);
    let r =
        w.a.post_with(
            &rel,
            &[("csrf", csrf.as_str())],
            &[(header::ORIGIN, "https://evil.test")],
        )
        .await;
    assert!(r.status.is_client_error(), "{}", r.status);
    let r = w.a.post_with(&rel, &[], &[(header::ORIGIN, ORIGIN)]).await;
    assert!(r.status.is_client_error(), "{}", r.status);
    assert_eq!(
        w.h.store
            .tenant(w.ws)
            .line_group_claims()
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(w.h.wakes(), 0);

    // Another workspace cannot release it.
    let other = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let bp = bob.get(&line_page(other)).await;
    let r = bob
        .post(
            &format!("/console/w/{other}/line/groups/{GROUP_A}/release"),
            &bp.csrf(),
            &[],
        )
        .await;
    assert!(!r.status.is_server_error());
    assert_eq!(
        w.h.store
            .tenant(w.ws)
            .line_group_claims()
            .await
            .unwrap()
            .len(),
        1
    );

    // Proper POST releases the claim; the OA stays in the group.
    let r = w.a.post(&rel, &csrf, &[]).await;
    assert!(
        r.status.is_redirection() || r.status == StatusCode::OK,
        "{} {}",
        r.status,
        r.body
    );
    assert!(
        w.h.store
            .tenant(w.ws)
            .line_group_claims()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(w.h.wakes(), 0, "release must not wake departures");
    let pending =
        w.h.store
            .operator()
            .pending_line_departures()
            .await
            .unwrap();
    assert!(pending.is_empty(), "{pending:?}");
    let p = follow(&mut w.a, r).await;
    assert!(shows(&p.body, "The LINE group was released"), "{}", p.body);
    assert!(!p.body.contains("Family Chat"));
}

// ----- LINE 1:1 comes from the account's LINE identity (console-line-login) ------

#[tokio::test]
async fn line_page_has_no_link_codes_and_the_old_routes_are_gone() {
    let w = world_with_group().await;
    w.h.add_admin(w.ws, BOB).await;
    let alice = w.h.login(ALICE, "Alice").await;
    let bob = w.h.login(BOB, "Bob").await;
    for mut who in [alice, bob] {
        let p = who.get(&line_page(w.ws)).await;
        assert_eq!(p.status, StatusCode::OK, "{}", p.body);
        // Group management is unchanged.
        assert!(p.body.contains("Family Chat"));
        // No link codes any more; the 1:1 block points to the account page.
        assert!(!p.body.contains("line/link-code"));
        assert!(link_code_of(&p.body).is_none());
        assert!(p.body.contains("href=\"/console/account\""));
        let csrf = p.csrf();
        for r in [
            who.post(&format!("/console/w/{}/line/link-code", w.ws), &csrf, &[])
                .await,
            who.post(&format!("/console/w/{}/line/unlink", w.ws), &csrf, &[])
                .await,
            who.get(&format!("/console/w/{}/line/unlink", w.ws)).await,
        ] {
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
        }
    }
}

// ----- 設定指引包含 LINE ------------------------------------------------------

#[tokio::test]
async fn setup_complete_via_line_path_only() {
    let h = H::new().await;
    let ws = h.ws("LineOnly", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    let setup = format!("/console/w/{ws}/setup");

    let p = a.get(&setup).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.body);
    assert!(p.body.contains("data-setup-line"), "LINE path missing");
    assert!(shows(&p.body, "Or use LINE"));
    assert!(shows(&p.body, "Add a LINE group"));
    assert!(shows(&p.body, "Connect the group to an agent"));
    assert!(!shows(&p.body, "Setup complete"));

    let (code, _) = gen_claim(&mut a, ws).await;
    assert_eq!(
        h.claim(&code, GROUP_A, "Ops").await,
        GroupRedeem::Claimed { tenant: ws }
    );
    let r = make_agent(&mut a, ws, "Writer", "writer").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let p = a.get(&setup).await;
    assert!(!shows(&p.body, "Setup complete"), "complete before binding");

    let r = a
        .submit(
            &line_page(ws),
            &format!("/console/w/{ws}/line/groups/{GROUP_A}/agent"),
            &[("agent", "writer")],
        )
        .await;
    assert!(!r.status.is_server_error());
    assert_eq!(h.binding_slug(ws, GROUP_A).await.as_deref(), Some("writer"));
    let p = a.get(&setup).await;
    assert!(shows(&p.body, "Setup complete"), "{}", p.body);
}

#[tokio::test]
async fn setup_has_no_line_path_without_line() {
    let h = H::build(false).await;
    let ws = h.ws("NoLine", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    let p = a.get(&format!("/console/w/{ws}/setup")).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(!p.body.contains("data-setup-line"));
}

// ----- LINE push 用量查詢 -----------------------------------------------------

fn push(
    agent: Option<agents_core::AgentKey>,
    kind: LineTargetKind,
    msgs: u8,
    members: Option<u32>,
    at: DateTime<Utc>,
) -> NewLinePush {
    NewLinePush {
        agent_key: agent,
        target_kind: kind,
        reason: LinePushReason::RunTimeout,
        message_objects: msgs,
        group_members: members,
        at,
    }
}

fn has_num(body: &str, n: u64) -> bool {
    body.contains(&format!(">{n}<"))
}

#[tokio::test]
async fn usage_shows_own_push_numbers_only() {
    let mut w = world().await;
    let now = w.h.now;
    let writer = w.h.agent(w.ws, "writer").key;
    let ts = w.h.store.tenant(w.ws);
    // Writer: 2 pushes, 3+2 = 5 messages, 3*7 + 2*1 = 23 recipients.
    ts.record_line_push(&push(Some(writer), LineTargetKind::Group, 3, Some(7), now))
        .await
        .unwrap();
    ts.record_line_push(&push(Some(writer), LineTargetKind::User, 2, None, now))
        .await
        .unwrap();
    // System: 1 push, 1 message, 1 recipient.
    let mut sys = push(None, LineTargetKind::Group, 1, None, now);
    sys.reason = LinePushReason::System;
    ts.record_line_push(&sys).await.unwrap();

    let other = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let r = make_agent(&mut bob, other, "Zephyrine", "zephyrine").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let zk = w.h.agent(other, "zephyrine").key;
    for _ in 0..4 {
        w.h.store
            .tenant(other)
            .record_line_push(&push(Some(zk), LineTargetKind::Group, 5, Some(97), now))
            .await
            .unwrap();
    }

    let p = w.a.get(&format!("/console/w/{}/usage", w.ws)).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.body);
    let start = p.body.find("id=\"push-usage\"").expect("push usage block");
    let end = p.body[start..]
        .find("</section>")
        .map_or(p.body.len(), |e| start + e);
    let block = &p.body[start..end];
    assert!(shows(block, "LINE push messages"));
    assert!(block.contains("Writer"), "{block}");
    assert!(shows(block, "System"), "{block}");
    // Writer row.
    for n in [2, 5, 23] {
        assert!(has_num(block, n), "{n} missing: {block}");
    }
    // Total: 3 pushes, 6 messages, 24 recipients.
    for n in [3, 6, 24] {
        assert!(has_num(block, n), "total {n} missing: {block}");
    }
    // No other tenant's data.
    assert!(!block.contains("Zephyrine") && !block.contains("zephyrine"));
    for n in ["20", "485", "1,940", "1940"] {
        assert!(
            !block.contains(&format!(">{n}<")),
            "other tenant number {n}: {block}"
        );
    }
    assert!(!p.body.contains("Zephyrine"));

    // Bob's usage page shows only his tenant.
    let p = bob.get(&format!("/console/w/{other}/usage")).await;
    assert_eq!(p.status, StatusCode::OK);
    let start = p.body.find("id=\"push-usage\"").expect("push usage block");
    let block = &p.body[start..];
    assert!(block.contains(">1,940<"), "{block}");
    assert!(!block.contains("Writer"));
}

#[tokio::test]
async fn usage_empty_month_and_no_block_without_line() {
    let mut w = world().await;
    let p = w.a.get(&format!("/console/w/{}/usage", w.ws)).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(p.body.contains("id=\"push-usage\""));
    assert!(shows(&p.body, "No push messages in"), "{}", p.body);

    let h = H::build(false).await;
    let ws = h.ws("NoLine", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    let p = a.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(!p.body.contains("id=\"push-usage\""));
}

// ----- availability and access ------------------------------------------------

#[tokio::test]
async fn without_line_no_page_and_no_nav() {
    let h = H::build(false).await;
    let ws = h.ws("NoLine", ALICE).await;
    let mut a = h.login(ALICE, "Alice").await;
    let p = a.get(&line_page(ws)).await;
    assert_ne!(p.status, StatusCode::OK, "LINE page reachable: {}", p.body);
    assert!(!p.status.is_server_error());
    let p = a.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(
        !p.body.contains(&format!("href=\"/console/w/{ws}/line\"")),
        "LINE nav item without LINE"
    );
    // POSTs are not served either.
    let csrf = p.csrf();
    let r = a
        .post(&format!("/console/w/{ws}/line/claim-code"), &csrf, &[])
        .await;
    assert!(
        !r.status.is_success() && !r.status.is_redirection(),
        "{}",
        r.status
    );
    let r = a
        .post(&format!("/console/w/{ws}/line/link-code"), &csrf, &[])
        .await;
    assert!(
        !r.status.is_success() && !r.status.is_redirection(),
        "{}",
        r.status
    );

    // With LINE the nav item is there.
    let w = world().await;
    let mut a = w.a;
    let p = a.get(&format!("/console/w/{}/usage", w.ws)).await;
    assert!(
        p.body
            .contains(&format!("href=\"/console/w/{}/line\"", w.ws)),
        "no LINE nav item"
    );
}

#[tokio::test]
async fn non_member_cannot_see_other_workspace_line_page() {
    let w = world_with_group().await;
    let _other = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    for path in [
        line_page(w.ws),
        format!("/console/w/{}/line/groups.json", w.ws),
        format!("/console/w/{}/line/groups/{GROUP_A}/release", w.ws),
        format!("/console/w/{}/line/unlink", w.ws),
    ] {
        let p = bob.get(&path).await;
        assert!(
            p.status == StatusCode::NOT_FOUND || p.status == StatusCode::FORBIDDEN,
            "{path}: {}",
            p.status
        );
        assert!(!p.body.contains("Family Chat"), "{path}: group leaked");
    }
    // Non-member POST to claim-code does not create a code for Acme.
    let bp = bob.get("/console/workspaces").await;
    let csrf = bp.csrf();
    let r = bob
        .post(&format!("/console/w/{}/line/claim-code", w.ws), &csrf, &[])
        .await;
    assert!(
        r.status == StatusCode::NOT_FOUND || r.status == StatusCode::FORBIDDEN,
        "{}",
        r.status
    );
}

#[tokio::test]
async fn groups_json_reflects_claims() {
    let mut w = world().await;
    let j = format!("/console/w/{}/line/groups.json", w.ws);
    let r0 = w.a.get(&j).await;
    assert_eq!(r0.status, StatusCode::OK, "{}", r0.body);
    let (code, _) = gen_claim(&mut w.a, w.ws).await;
    w.h.claim(&code, GROUP_A, "Family Chat").await;
    let r1 = w.a.get(&j).await;
    assert_eq!(r1.status, StatusCode::OK);
    assert_ne!(r0.body, r1.body, "groups.json unchanged after a claim");
}

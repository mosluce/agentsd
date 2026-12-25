//! The console's LINE features (line-shared-oa tasks 8.1-8.4): the LINE
//! page (claim codes, groups, agent binding, release, owner account link),
//! the setup guide's LINE path and the usage page's push block.
//!
//! The shared harness of `tests.rs` always runs without a LINE OA, so this
//! module builds its own console with a fake [`LineConsole`] and signs in by
//! creating sessions directly in the store.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agents_channel_discord::{BotConnectionState, BotRegistrar, BotStatusView};
use agents_core::agent::Effort;
use agents_core::config::TenantsConfig;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId, TenantRole};
use agents_store::{
    GroupRedeem, LineCodeKind, LinePushReason, LineTargetKind, MasterKey, NewLinePush,
    SecretString, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, Duration, Utc};
use tower::ServiceExt;

use super::i18n::{Lang, Tr};
use super::*;

const ORIGIN: &str = "https://console.test";
const OWNER: &str = "100000000000000001";
const ADMIN: &str = "100000000000000002";
const OTHER_OWNER: &str = "100000000000000009";
const GROUP: &str = "C0123456789abcdef0123456789abcdef";
const GROUP2: &str = "Cfedcba9876543210fedcba9876543210";

// ----- fakes ------------------------------------------------------------------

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
        "Agents OA".into()
    }

    fn add_friend_url(&self) -> String {
        "https://line.me/R/ti/p/@agents-oa".into()
    }

    fn basic_id(&self) -> Option<String> {
        Some("@agents-oa".into())
    }

    fn group_limits(&self) -> (u32, u32) {
        *self.limits.lock().unwrap()
    }

    fn wake_departures(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

struct NoBots;

impl BotStatusSource for NoBots {
    fn status(&self, _tenant: TenantId) -> BotStatusView {
        BotStatusView {
            state: BotConnectionState::NotRegistered,
            guilds: vec![],
            last_close: None,
            connected_at: None,
        }
    }
}

struct NullSink;

#[async_trait]
impl TenantEventSink for NullSink {
    async fn emit(&self, _event: ConsoleEvent) -> Result<(), StoreError> {
        Ok(())
    }
}

struct NoEgress;

impl agents_core::sandbox::EgressStatusSource for NoEgress {
    fn egress_status(&self) -> agents_core::sandbox::EgressStatus {
        agents_core::sandbox::EgressStatus::default()
    }
}

struct AnyKey;

#[async_trait]
impl ModelKeyValidator for AnyKey {
    async fn validate(&self, _provider: agents_store::KeyProvider, _key: &str) -> KeyValidation {
        KeyValidation::Valid
    }
}

// ----- harness ----------------------------------------------------------------

struct H {
    router: Router,
    store: Store,
    directory: Arc<AgentDirectory>,
    line: Arc<FakeLine>,
    now: DateTime<Utc>,
    _dir: tempfile::TempDir,
}

impl H {
    /// A console with the shared LINE OA (`max_groups` 100, 10 per tenant).
    async fn new() -> Self {
        Self::build(true).await
    }

    /// A console whose platform runs no LINE OA.
    async fn without_line() -> Self {
        Self::build(false).await
    }

    async fn build(with_line: bool) -> Self {
        let store = Store::open_in_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let directory = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: dir.path().to_path_buf(),
                    default_resources: ResourceLimits::default(),
                },
            )
            .await
            .unwrap(),
        );
        let now: DateTime<Utc> = "2026-11-10T09:00:00Z".parse().unwrap();
        let clock = Arc::new(FixedClock(now));
        let line = Arc::new(FakeLine {
            limits: Mutex::new((100, 10)),
            wakes: AtomicUsize::new(0),
        });
        let scheduler = standalone::scheduler(
            store.clone(),
            directory.clone(),
            clock.clone(),
            agents_scheduler::SchedulerSettings::default(),
        );
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[7u8; 32]).unwrap())
                .with_api_base("http://127.0.0.1:9");
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth: DiscordOAuth::new("client-1", SecretString::new("client-secret")),
            line_login: None,
            support_url: None,
            tenants: TenantsConfig::default(),
            models: vec![ModelOption {
                id: "claude-sonnet-5-5".into(),
                family: ModelFamily::Claude,
                platform_price: Some(ModelPrice {
                    input_per_mtok_micros: 3_000_000,
                    output_per_mtok_micros: 15_000_000,
                }),
            }],
            platform: agents_core::PlatformModel {
                model: "claude-sonnet-5-5".into(),
                effort: agents_core::agent::Effort::Medium,
            },
            master_key: MasterKey::from_bytes(&[9u8; 32]).unwrap(),
            key_validator: Arc::new(AnyKey),
            gdrive_enabled: false,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: None,
            line: with_line.then(|| line.clone() as Arc<dyn LineConsole>),
            directory: directory.clone(),
            bot_status: Arc::new(NoBots),
            registrar: Arc::new(registrar),
            events: Arc::new(NullSink),
            clock,
            egress: Arc::new(NoEgress),
            scheduler,
            rate_limits: agents_core::config::RateLimitsConfig::default(),
            security_log: Some(agents_store::SecurityLog::new(&store)),
            testing_sessions: false,
            chat: None,
        };
        Self {
            router: router(deps),
            store,
            directory,
            line,
            now,
            _dir: dir,
        }
    }

    async fn workspace(&self, name: &str, owner: &str) -> TenantId {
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

    async fn agent(&self, ws: TenantId, slug: &str, name: &str, disabled: bool) -> AgentSpec {
        self.directory
            .create(
                ws,
                agents_store::AgentDefinition {
                    slug: AgentId::new(slug).unwrap(),
                    name: name.into(),
                    model: "claude-sonnet-5-5".into(),
                    effort: Effort::High,
                    network: NetworkMode::None,
                    instructions: String::new(),
                    connectors: vec![],
                    resources: None,
                    disabled,
                },
            )
            .await
            .unwrap()
    }

    /// Claims `group` for `ws` the way the LINE side does: a code created
    /// by `by` and redeemed in the group.
    async fn claim(&self, ws: TenantId, by: &str, group: &str, name: &str) {
        let code = self
            .store
            .tenant(ws)
            .create_line_code(LineCodeKind::Group, by, self.now)
            .await
            .unwrap();
        let r = self
            .store
            .operator()
            .redeem_group_code(&code.code, group, name, 100, 10, self.now)
            .await
            .unwrap();
        assert!(matches!(r, GroupRedeem::Claimed { .. }), "{r:?}");
    }

    async fn binding(&self, ws: TenantId, group: &str) -> Option<String> {
        self.store
            .tenant(ws)
            .channel_binding("line", group)
            .await
            .unwrap()
            .map(|b| b.agent_slug.to_string())
    }

    /// A browser signed in as `user` (session created in the store).
    async fn signed_in(&self, user: &str) -> B {
        let id = security::random_token();
        let csrf = security::random_token();
        self.store
            .console()
            .create_session(
                &security::sha256(id.as_bytes()),
                user,
                &csrf,
                self.now,
                self.now + Duration::days(7),
            )
            .await
            .unwrap();
        B {
            router: self.router.clone(),
            cookie: format!("{}={id}", security::SESSION_COOKIE),
            csrf,
        }
    }
}

struct Resp {
    status: StatusCode,
    location: String,
    body: String,
}

struct B {
    router: Router,
    cookie: String,
    csrf: String,
}

impl B {
    async fn send(&self, req: Request<Body>) -> Resp {
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        Resp {
            status,
            location,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(&self, path: &str) -> Resp {
        let req = Request::builder()
            .uri(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::ACCEPT_LANGUAGE, "en")
            .body(Body::empty())
            .unwrap();
        self.send(req).await
    }

    /// POST from the console's origin with `csrf` (`None`: no token).
    async fn post_with(&self, path: &str, csrf: Option<&str>, fields: &[(&str, &str)]) -> Resp {
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        if let Some(c) = csrf {
            ser.append_pair("csrf", c);
        }
        ser.extend_pairs(fields);
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::COOKIE, &self.cookie)
            .header(header::ACCEPT_LANGUAGE, "en")
            .header(header::ORIGIN, ORIGIN)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(ser.finish()))
            .unwrap();
        self.send(req).await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        let csrf = self.csrf.clone();
        self.post_with(path, Some(&csrf), fields).await
    }
}

fn en() -> Tr {
    Tr::new(Lang::En)
}

/// Askama's HTML escaping.
fn esc(text: &str) -> String {
    text.replace('&', "&#38;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
        .replace('<', "&#60;")
        .replace('>', "&#62;")
}

fn has(body: &str, text: &str) -> bool {
    body.contains(&esc(text))
}

/// The one-time code shown on a page (`XXXX-XXXX`).
fn shown_code(body: &str) -> String {
    let marker = "data-line-code>";
    let start = body.find(marker).expect("page shows a code") + marker.len();
    let end = body[start..].find('<').unwrap();
    body[start..start + end].to_owned()
}

// ----- 管理 LINE 群組 ---------------------------------------------------------

#[tokio::test]
async fn generating_a_claim_code_shows_code_expiry_link_and_steps() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER).await;
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(has(&page.body, &en().t("line-claim-button")));
    assert!(page.body.contains("https://line.me/R/ti/p/@agents-oa"));
    // The id is shown too: on a computer the link only shows a QR code.
    assert!(page.body.contains("data-line-id"), "{}", page.body);
    assert!(page.body.contains("@agents-oa</span>") || page.body.contains("ID @agents-oa"));
    assert!(
        !page.body.contains("data-line-code"),
        "no code before asking"
    );

    let resp = b
        .post(&format!("/console/w/{ws}/line/claim-code"), &[])
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let code = shown_code(&resp.body);
    assert_eq!(code.len(), 9, "{code}");
    assert_eq!(&code[4..5], "-");
    // Expiry 10 minutes from now, the add-friend link and the steps.
    assert!(has(
        &resp.body,
        &en().t1("line-code-expires", "time", "2026-11-10 09:10 UTC")
    ));
    assert!(resp.body.contains("https://line.me/R/ti/p/@agents-oa"));
    assert!(has(&resp.body, &en().t("line-claim-step-2")));
    assert!(resp.body.contains(&format!("@Agents OA {code}")));
    // The code is usable once in a group, for this workspace.
    let r = h
        .store
        .operator()
        .redeem_group_code(&code, GROUP, "Family", 100, 10, h.now)
        .await
        .unwrap();
    assert_eq!(r, GroupRedeem::Claimed { tenant: ws });
    // Shown once: the page itself does not show it again.
    let again = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(!again.body.contains(&code));
}

#[tokio::test]
async fn admins_can_generate_claim_codes() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_admin(ws, ADMIN).await;
    let b = h.signed_in(ADMIN).await;
    let resp = b
        .post(&format!("/console/w/{ws}/line/claim-code"), &[])
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    shown_code(&resp.body);
}

#[tokio::test]
async fn claim_code_is_hidden_when_the_oa_is_full() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Other", OTHER_OWNER).await;
    h.claim(other, OTHER_OWNER, GROUP2, "Elsewhere").await;
    *h.line.limits.lock().unwrap() = (1, 10);
    let b = h.signed_in(OWNER).await;
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(&page.body, &en().t("line-capacity-title")));
    assert!(!page.body.contains("/line/claim-code"));
    // Another workspace's group is not listed.
    assert!(!page.body.contains("Elsewhere"));
    // Posting anyway creates no code.
    let resp = b
        .post(&format!("/console/w/{ws}/line/claim-code"), &[])
        .await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
    assert!(!resp.body.contains("data-line-code"));
}

#[tokio::test]
async fn binding_a_group_to_an_agent_and_changing_and_unbinding_it() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.agent(ws, "writer", "Writer", false).await;
    h.agent(ws, "helper", "Helper", false).await;
    h.agent(ws, "old", "Old one", true).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OWNER).await;
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(page.body.contains("Family"));
    let claimed = h
        .store
        .tenant(ws)
        .line_group_claim(GROUP)
        .await
        .unwrap()
        .unwrap()
        .claimed_at;
    assert!(page.body.contains(&view::date(claimed)), "claimed at");
    // Only enabled agents are offered.
    assert!(page.body.contains("value=\"writer\""));
    assert!(page.body.contains("value=\"helper\""));
    assert!(!page.body.contains("value=\"old\""));

    let path = format!("/console/w/{ws}/line/groups/{GROUP}/agent");
    let resp = b.post(&path, &[("agent", "writer")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location, format!("/console/w/{ws}/line"));
    assert_eq!(h.binding(ws, GROUP).await.as_deref(), Some("writer"));
    // The same binding the Discord `/agent bind` uses: by the agent's key.
    let binding = h
        .store
        .tenant(ws)
        .channel_binding("line", GROUP)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(binding.bound_by, OWNER);
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(
        &page.body,
        &en().t2("line-flash-bound", "group", "Family", "agent", "Writer")
    ));
    assert!(page.body.contains("value=\"writer\" selected"));

    // Change, then unbind.
    b.post(&path, &[("agent", "helper")]).await;
    assert_eq!(h.binding(ws, GROUP).await.as_deref(), Some("helper"));
    let resp = b.post(&path, &[("agent", "")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(h.binding(ws, GROUP).await, None);

    // A disabled agent cannot be chosen.
    let resp = b.post(&path, &[("agent", "old")]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(h.binding(ws, GROUP).await, None);
}

#[tokio::test]
async fn an_agent_of_another_workspace_is_rejected() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Other", OTHER_OWNER).await;
    h.agent(ws, "writer", "Writer", false).await;
    let foreign = h.agent(other, "spy", "Spy", false).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OWNER).await;
    let path = format!("/console/w/{ws}/line/groups/{GROUP}/agent");
    b.post(&path, &[("agent", "writer")]).await;
    for value in ["spy", &foreign.key.to_string(), "no such agent"] {
        let resp = b.post(&path, &[("agent", value)]).await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY, "{value}");
        assert!(has(&resp.body, &en().t("line-error-agent-unknown")));
        assert_eq!(h.binding(ws, GROUP).await.as_deref(), Some("writer"));
    }
    assert_eq!(
        h.store
            .tenant(other)
            .channel_binding("line", GROUP)
            .await
            .unwrap(),
        None
    );
    // Another workspace's group can't be bound from here either.
    h.claim(other, OTHER_OWNER, GROUP2, "Their group").await;
    let resp = b
        .post(
            &format!("/console/w/{ws}/line/groups/{GROUP2}/agent"),
            &[("agent", "writer")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(h.binding(ws, GROUP2).await, None);
}

#[tokio::test]
async fn claimed_group_appears_without_manual_reload() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER).await;
    let resp = b
        .post(&format!("/console/w/{ws}/line/claim-code"), &[])
        .await;
    let code = shown_code(&resp.body);
    // The page polls the group count while the code is shown, and goes
    // back to the LINE page (a GET) when it changes.
    assert!(resp.body.contains(&format!(
        "data-line-poll=\"/console/w/{ws}/line/groups.json\" data-count=\"0\" data-href=\"/console/w/{ws}/line\""
    )));
    assert!(
        resp.body
            .contains("<script src=\"/console/static/line.js?v=")
    );
    let poll = b.get(&format!("/console/w/{ws}/line/groups.json")).await;
    assert_eq!(poll.status, StatusCode::OK);
    assert_eq!(poll.body, r#"{"count":0}"#);
    h.store
        .operator()
        .redeem_group_code(&code, GROUP, "Family", 100, 10, h.now)
        .await
        .unwrap();
    let poll = b.get(&format!("/console/w/{ws}/line/groups.json")).await;
    assert_eq!(poll.body, r#"{"count":1}"#);
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(page.body.contains("Family"));
    // Without a code on the page, nothing polls.
    assert!(!page.body.contains("data-line-poll"));
    // The script is served.
    let js = b.get("/console/static/line.js").await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(js.body.contains("data-line-poll"));
}

#[tokio::test]
async fn releasing_a_group_needs_confirmation_and_does_not_wake_departures() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.agent(ws, "writer", "Writer", false).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OWNER).await;
    b.post(
        &format!("/console/w/{ws}/line/groups/{GROUP}/agent"),
        &[("agent", "writer")],
    )
    .await;
    let path = format!("/console/w/{ws}/line/groups/{GROUP}/release");
    let confirm = b.get(&path).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(has(
        &confirm.body,
        &en().t1("line-release-title", "name", "Family")
    ));
    assert!(confirm.body.contains(&format!("action=\"{path}\"")));
    // Viewing the confirmation changes nothing.
    assert!(
        h.store
            .tenant(ws)
            .line_group_claim(GROUP)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(h.line.wakes.load(Ordering::SeqCst), 0);

    let resp = b.post(&path, &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(
        h.store
            .tenant(ws)
            .line_group_claim(GROUP)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(h.line.wakes.load(Ordering::SeqCst), 0, "OA stays in group");
    assert!(
        h.store
            .operator()
            .pending_line_departures()
            .await
            .unwrap()
            .is_empty()
    );
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(&page.body, &en().t("line-flash-released")));
    assert!(!page.body.contains(GROUP));
    // Releasing again (or another workspace's group) is a 404.
    let resp = b.post(&path, &[]).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(h.line.wakes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn another_workspaces_group_cannot_be_released() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Other", OTHER_OWNER).await;
    h.claim(other, OTHER_OWNER, GROUP, "Theirs").await;
    let b = h.signed_in(OWNER).await;
    let path = format!("/console/w/{ws}/line/groups/{GROUP}/release");
    assert_eq!(b.get(&path).await.status, StatusCode::NOT_FOUND);
    assert_eq!(b.post(&path, &[]).await.status, StatusCode::NOT_FOUND);
    assert!(
        h.store
            .tenant(other)
            .line_group_claim(GROUP)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(h.line.wakes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn every_line_post_requires_the_csrf_token() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.agent(ws, "writer", "Writer", false).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OWNER).await;
    let posts = [
        (format!("/console/w/{ws}/line/claim-code"), vec![]),
        (
            format!("/console/w/{ws}/line/groups/{GROUP}/agent"),
            vec![("agent", "writer")],
        ),
        (
            format!("/console/w/{ws}/line/groups/{GROUP}/release"),
            vec![],
        ),
        (format!("/console/w/{ws}/line/link-code"), vec![]),
        (format!("/console/w/{ws}/line/unlink"), vec![]),
        (
            format!("/console/w/{ws}/line/keyword"),
            vec![("keyword", "小花")],
        ),
    ];
    for (path, fields) in &posts {
        for csrf in [None, Some("forged-token")] {
            let resp = b.post_with(path, csrf, fields).await;
            assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{path} {csrf:?}");
        }
    }
    assert_eq!(h.binding(ws, GROUP).await, None);
    assert!(
        h.store
            .tenant(ws)
            .line_group_claim(GROUP)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(h.line.wakes.load(Ordering::SeqCst), 0);
    assert_eq!(
        h.store.tenant(ws).line_trigger_keyword().await.unwrap(),
        None
    );
}

#[tokio::test]
async fn line_posts_are_rate_limited_per_session() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER).await;
    let path = format!("/console/w/{ws}/line/claim-code");
    let mut limited = false;
    for _ in 0..200 {
        if b.post(&path, &[]).await.status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
    }
    assert!(limited, "the per-session limit applies to LINE posts");
}

// ----- LINE 1:1 comes from the account's LINE identity (console-line-login) -----

#[tokio::test]
async fn line_page_shows_the_accounts_line_identity_and_no_link_codes() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let accounts = h.store.accounts();
    let owner = accounts
        .upsert_discord_person(OWNER, "Mei", "mei", h.now)
        .await
        .unwrap();
    let b = h.signed_in(OWNER).await;
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("data-line-unbound"));
    assert!(page.body.contains("href=\"/console/account\""));
    assert!(!page.body.contains("/line/link-code"));
    assert!(!page.body.contains("data-line-code"));

    // Bound on the account page: the LINE page says so, by name only.
    accounts
        .bind_identity(
            &owner,
            &agents_store::IdentityProfile {
                kind: agents_store::IdentityKind::Line,
                ext_id: "U0123456789abcdef0123456789abcdef".into(),
                display_name: "Mei on LINE".into(),
                username: String::new(),
            },
            h.now,
        )
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(page.body.contains("data-line-bound"));
    assert!(has(
        &page.body,
        &en().t1("line-direct-bound", "name", "Mei on LINE")
    ));
    assert!(
        !page.body.contains("U0123456789abcdef0123456789abcdef"),
        "no LINE user id"
    );
}

#[tokio::test]
async fn retired_link_code_routes_are_gone_for_owners_and_admins() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_admin(ws, ADMIN).await;
    for who in [OWNER, ADMIN] {
        let b = h.signed_in(who).await;
        let page = b.get(&format!("/console/w/{ws}/line")).await;
        assert_eq!(page.status, StatusCode::OK);
        // Group management is unchanged for both roles.
        assert!(has(&page.body, &en().t("line-claim-button")));
        assert!(!page.body.contains("/line/link-code"), "{who}");
        for resp in [
            b.post(&format!("/console/w/{ws}/line/link-code"), &[])
                .await,
            b.post(&format!("/console/w/{ws}/line/unlink"), &[]).await,
            b.get(&format!("/console/w/{ws}/line/unlink")).await,
        ] {
            assert_eq!(resp.status, StatusCode::NOT_FOUND, "{who}: {}", resp.body);
            assert!(!resp.body.contains("data-line-code"));
        }
    }
}

// ----- 設定指引 -------------------------------------------------------------------

#[tokio::test]
async fn setup_is_complete_for_a_line_only_workspace() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER).await;
    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert_eq!(setup.status, StatusCode::OK);
    assert!(has(&setup.body, &en().t("setup-line-title")));
    assert!(has(&setup.body, &en().t("setup-step-line-claim")));
    assert!(
        setup
            .body
            .contains(&format!("href=\"/console/w/{ws}/line#claim\""))
    );
    assert!(!has(&setup.body, &en().t("setup-complete-title")));

    h.claim(ws, OWNER, GROUP, "Family").await;
    h.agent(ws, "writer", "Writer", false).await;
    let progress = b.get(&format!("/console/w/{ws}/setup/progress")).await;
    let before: serde_json::Value = serde_json::from_str(&progress.body).unwrap();
    b.post(
        &format!("/console/w/{ws}/line/groups/{GROUP}/agent"),
        &[("agent", "writer")],
    )
    .await;
    // Progress counts the LINE path's steps too.
    let progress = b.get(&format!("/console/w/{ws}/setup/progress")).await;
    let after: serde_json::Value = serde_json::from_str(&progress.body).unwrap();
    assert_eq!(after["done"], before["done"].as_u64().unwrap() + 1);

    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(&setup.body, &en().t("setup-complete-title")));
    // The overview has no checklist and the navigation no setup entry.
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(
        !overview
            .body
            .contains(&format!("href=\"/console/w/{ws}/setup\""))
    );
    assert!(
        overview
            .body
            .contains(&format!("href=\"/console/w/{ws}/line\""))
    );
}

#[tokio::test]
async fn a_claimed_but_unbound_group_does_not_complete_setup() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    h.agent(ws, "writer", "Writer", false).await;
    let b = h.signed_in(OWNER).await;
    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(!has(&setup.body, &en().t("setup-complete-title")));
    assert!(
        setup
            .body
            .contains(&format!("href=\"/console/w/{ws}/line#groups\""))
    );
}

// ----- 用量 -----------------------------------------------------------------------

#[tokio::test]
async fn usage_page_shows_this_months_line_pushes_of_this_workspace_only() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Other", OTHER_OWNER).await;
    h.add_admin(ws, ADMIN).await;
    let writer = h.agent(ws, "writer", "Writer", false).await;
    let spy = h.agent(other, "spy", "Spy agent", false).await;
    let push =
        |agent: Option<agents_core::AgentKey>, n: u8, members: Option<u32>, at| NewLinePush {
            agent_key: agent,
            target_kind: if members.is_some() {
                LineTargetKind::Group
            } else {
                LineTargetKind::User
            },
            reason: LinePushReason::RunTimeout,
            message_objects: n,
            group_members: members,
            at,
        };
    let ts = h.store.tenant(ws);
    ts.record_line_push(&push(Some(writer.key), 2, Some(5), h.now))
        .await
        .unwrap();
    ts.record_line_push(&push(Some(writer.key), 1, None, h.now))
        .await
        .unwrap();
    ts.record_line_push(&push(None, 1, Some(3), h.now))
        .await
        .unwrap();
    // Last month: not in this month's block.
    ts.record_line_push(&push(
        Some(writer.key),
        5,
        Some(100),
        "2026-10-20T00:00:00Z".parse().unwrap(),
    ))
    .await
    .unwrap();
    // Another workspace's pushes.
    h.store
        .tenant(other)
        .record_line_push(&push(Some(spy.key), 4, Some(77), h.now))
        .await
        .unwrap();

    let b = h.signed_in(ADMIN).await;
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(page.status, StatusCode::OK);
    let block = &page.body[page.body.find("id=\"push-usage\"").expect("LINE block")..];
    let block = &block[..block.find("</section>").unwrap()];
    // Writer: 2 pushes, 3 messages, 2×5 + 1 = 11 recipients.
    let row = |name: &str| {
        let start = block.find(name).unwrap_or_else(|| panic!("{name}"));
        let end = block[start..].find("</tr>").unwrap();
        block[start..start + end].to_owned()
    };
    let w = row("Writer");
    assert!(
        w.contains(">2<") && w.contains(">3<") && w.contains(">11<"),
        "{w}"
    );
    let s = row(&en().t("line-usage-system"));
    assert!(s.contains(">1<") && s.contains(">3<"), "{s}");
    // Totals: 3 pushes, 4 messages, 14 recipients.
    let t = row(&en().t("usage-total"));
    assert!(
        t.contains(">3<") && t.contains(">4<") && t.contains(">14<"),
        "{t}"
    );
    assert!(!block.contains("Spy agent"));
    assert!(!block.contains(">77<") && !block.contains("308"));
    assert!(!block.contains(">500<"));
}

// ----- 未啟用 LINE -----------------------------------------------------------------

#[tokio::test]
async fn everything_line_is_hidden_without_the_line_oa() {
    let h = H::without_line().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.agent(ws, "writer", "Writer", false).await;
    let b = h.signed_in(OWNER).await;
    for path in [
        format!("/console/w/{ws}/line"),
        format!("/console/w/{ws}/line/groups.json"),
        format!("/console/w/{ws}/line/unlink"),
        format!("/console/w/{ws}/line/groups/{GROUP}/release"),
        format!("/console/w/{ws}/line/groups/{GROUP}/skill-edits"),
    ] {
        assert_eq!(b.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
    for (path, fields) in [
        (format!("/console/w/{ws}/line/claim-code"), vec![]),
        (format!("/console/w/{ws}/line/link-code"), vec![]),
        (format!("/console/w/{ws}/line/unlink"), vec![]),
        (
            format!("/console/w/{ws}/line/keyword"),
            vec![("keyword", "小花")],
        ),
        (
            format!("/console/w/{ws}/line/groups/{GROUP}/agent"),
            vec![("agent", "writer")],
        ),
        (
            format!("/console/w/{ws}/line/groups/{GROUP}/release"),
            vec![],
        ),
    ] {
        assert_eq!(
            b.post(&path, &fields).await.status,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(!overview.body.contains(&format!("/console/w/{ws}/line")));
    assert!(!has(&overview.body, &en().t("setup-line-title")));
    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(!has(&setup.body, &en().t("setup-line-title")));
    let usage = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(!usage.body.contains("push-usage"));
    assert!(!has(&usage.body, &en().t("line-usage-title")));
}

#[tokio::test]
async fn line_pages_are_for_members_only() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OTHER_OWNER).await;
    assert_eq!(
        b.get(&format!("/console/w/{ws}/line")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        b.get(&format!("/console/w/{ws}/line/groups.json"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let resp = b
        .post(&format!("/console/w/{ws}/line/groups/{GROUP}/release"), &[])
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert!(
        h.store
            .tenant(ws)
            .line_group_claim(GROUP)
            .await
            .unwrap()
            .is_some()
    );
    // Navigation shows LINE to members when the OA runs.
    let owner = h.signed_in(OWNER).await;
    let page = owner.get(&format!("/console/w/{ws}/line")).await;
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/line\""))
    );
}

// ----- 群組觸發關鍵字設定 (line-group-keyword-trigger) -----------------------

async fn keyword_of(h: &H, ws: TenantId) -> Option<String> {
    h.store.tenant(ws).line_trigger_keyword().await.unwrap()
}

#[tokio::test]
async fn page_shows_the_default_keyword_until_one_is_set() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER).await;
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(has(&page.body, &en().t("line-keyword-title")));
    assert!(has(
        &page.body,
        &en().t1("line-keyword-current-default", "keyword", "oma")
    ));
    assert!(page.body.contains("data-line-keyword=\"oma\""));
    assert!(
        page.body
            .contains(&format!("action=\"/console/w/{ws}/line/keyword\""))
    );
    // No reset button while on the default.
    assert!(!page.body.contains("data-line-keyword-reset"));
}

#[tokio::test]
async fn custom_keyword_is_saved_shown_and_reset() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_admin(ws, ADMIN).await;
    let b = h.signed_in(ADMIN).await;
    let path = format!("/console/w/{ws}/line/keyword");
    let resp = b.post(&path, &[("keyword", " 小花 ")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location, format!("/console/w/{ws}/line"));
    assert_eq!(keyword_of(&h, ws).await.as_deref(), Some("小花"));
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(
        &page.body,
        &en().t1("line-flash-keyword", "keyword", "小花")
    ));
    assert!(has(
        &page.body,
        &en().t1("line-keyword-current", "keyword", "小花")
    ));
    assert!(page.body.contains("value=\"小花\""));
    assert!(page.body.contains("data-line-keyword-reset"));

    // Empty (the reset button) or blank: back to the default.
    let resp = b.post(&path, &[("keyword", "   ")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(keyword_of(&h, ws).await, None);
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(&page.body, &en().t("line-flash-keyword-default")));
    assert!(page.body.contains("data-line-keyword=\"oma\""));
}

#[tokio::test]
async fn invalid_keywords_are_refused_and_change_nothing() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .set_line_trigger_keyword(Some("bot"), OWNER, h.now)
        .await
        .unwrap()
        .unwrap();
    let b = h.signed_in(OWNER).await;
    let path = format!("/console/w/{ws}/line/keyword");
    let long = "a".repeat(17);
    for (input, key) in [
        ("hey bot", "line-error-keyword-space"),
        ("@bot", "line-error-keyword-prefix"),
        ("/bot", "line-error-keyword-prefix"),
        (long.as_str(), "line-error-keyword-long"),
    ] {
        let resp = b.post(&path, &[("keyword", input)]).await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY, "{input}");
        assert!(has(&resp.body, &en().t(key)), "{input}: {}", resp.body);
        // The refused input is shown again, marked invalid.
        assert!(
            resp.body.contains(&format!("value=\"{}\"", esc(input))),
            "{input}"
        );
        assert!(resp.body.contains("aria-invalid=\"true\""));
        assert_eq!(keyword_of(&h, ws).await.as_deref(), Some("bot"), "{input}");
    }
}

#[tokio::test]
async fn non_members_cannot_set_the_keyword() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OTHER_OWNER).await;
    let resp = b
        .post(
            &format!("/console/w/{ws}/line/keyword"),
            &[("keyword", "小花")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(keyword_of(&h, ws).await, None);
}

#[tokio::test]
async fn claim_steps_show_the_oma_alternative() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER).await;
    let resp = b
        .post(&format!("/console/w/{ws}/line/claim-code"), &[])
        .await;
    let code = shown_code(&resp.body);
    assert!(has(&resp.body, &en().t("line-claim-step-2-keyword")));
    assert!(
        resp.body
            .contains(&format!("data-line-claim-keyword>oma {code}<"))
    );
}

#[test]
fn every_line_key_exists_in_every_locale() {
    let mut keys = std::collections::BTreeSet::new();
    for dir in ["templates/console", "src/console"] {
        let path = format!("{}/{dir}", env!("CARGO_MANIFEST_DIR"));
        for entry in std::fs::read_dir(path).unwrap() {
            let p = entry.unwrap().path();
            if !p.is_file() {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            for part in src.split('"').skip(1).step_by(2) {
                if (part.starts_with("line-") || part == "nav-line")
                    && part
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                    && !part.ends_with('-')
                {
                    keys.insert(part.to_owned());
                }
            }
        }
    }
    // Element ids and data hooks, not message keys.
    for not_key in ["line-push-h", "line-code"] {
        keys.remove(not_key);
    }
    assert!(keys.len() > 30, "found {} keys", keys.len());
    for lang in ["en", "zh-Hant", "ja"] {
        let src = std::fs::read_to_string(format!(
            "{}/locales/{lang}/console.ftl",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        for k in &keys {
            assert!(
                src.lines().any(|l| l.starts_with(&format!("{k} ="))),
                "{k} missing in {lang}"
            );
        }
    }
}

// ----- line-group-skill-edit-mode 4.1-4.2: skill edit mode ---------------------

fn mode_path(ws: TenantId, group: &str) -> String {
    format!("/console/w/{ws}/line/groups/{group}/skill-edits")
}

async fn mode_of(h: &H, ws: TenantId, group: &str) -> Option<agents_store::SkillEditMode> {
    h.store
        .tenant(ws)
        .line_group_skill_edits(group)
        .await
        .unwrap()
}

#[tokio::test]
async fn admin_enables_auto_through_the_confirmation_and_owner_switches_back() {
    use agents_store::SkillEditMode::{Auto, OwnerOnly};
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_admin(ws, ADMIN).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let admin = h.signed_in(ADMIN).await;
    let page = admin.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(&page.body, &en().t("line-mode-owner-only")));
    assert!(
        page.body
            .contains(&format!("href=\"{}\"", mode_path(ws, GROUP)))
    );

    // Without confirm=1 the POST goes to the confirmation page.
    let resp = admin.post(&mode_path(ws, GROUP), &[("mode", "auto")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location, mode_path(ws, GROUP));
    assert_eq!(mode_of(&h, ws, GROUP).await, Some(OwnerOnly));
    let confirm = admin.get(&mode_path(ws, GROUP)).await;
    assert_eq!(confirm.status, StatusCode::OK, "{}", confirm.body);
    assert!(has(
        &confirm.body,
        &en().t1("line-skill-edits-title", "name", "Family")
    ));
    assert!(has(
        &confirm.body,
        &en().t("line-skill-edits-consequence-1")
    ));
    assert!(has(
        &confirm.body,
        &en().t("line-skill-edits-consequence-2")
    ));
    // Cancelling is a plain link back; nothing changed.
    assert!(
        confirm
            .body
            .contains(&format!("href=\"/console/w/{ws}/line\""))
    );
    assert_eq!(mode_of(&h, ws, GROUP).await, Some(OwnerOnly));

    let resp = admin
        .post(&mode_path(ws, GROUP), &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location, format!("/console/w/{ws}/line"));
    assert_eq!(mode_of(&h, ws, GROUP).await, Some(Auto));
    let page = admin.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(&page.body, &en().t("line-mode-auto")));

    // Back to owner_only: immediate, no confirmation.
    let owner = h.signed_in(OWNER).await;
    let resp = owner
        .post(&mode_path(ws, GROUP), &[("mode", "owner_only")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location, format!("/console/w/{ws}/line"));
    assert_eq!(mode_of(&h, ws, GROUP).await, Some(OwnerOnly));
}

#[tokio::test]
async fn another_workspaces_group_mode_cannot_be_read_or_changed() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Other", OTHER_OWNER).await;
    h.claim(other, OTHER_OWNER, GROUP, "Theirs").await;
    let b = h.signed_in(OWNER).await;
    assert_eq!(
        b.get(&mode_path(ws, GROUP)).await.status,
        StatusCode::NOT_FOUND
    );
    for fields in [
        vec![("mode", "auto"), ("confirm", "1")],
        vec![("mode", "owner_only")],
    ] {
        let resp = b.post(&mode_path(ws, GROUP), &fields).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(
        mode_of(&h, other, GROUP).await,
        Some(agents_store::SkillEditMode::OwnerOnly)
    );
    // A non-member of the workspace cannot reach it at all.
    let stranger = h.signed_in(OTHER_OWNER).await;
    let resp = stranger
        .post(&mode_path(ws, GROUP), &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn skill_edit_mode_post_needs_csrf_and_a_known_mode() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OWNER).await;
    let fields = [("mode", "auto"), ("confirm", "1")];
    let resp = b.post_with(&mode_path(ws, GROUP), None, &fields).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let resp = b
        .post_with(&mode_path(ws, GROUP), Some("wrong"), &fields)
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    let resp = b
        .post(
            &mode_path(ws, GROUP),
            &[("mode", "everyone"), ("confirm", "1")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        mode_of(&h, ws, GROUP).await,
        Some(agents_store::SkillEditMode::OwnerOnly)
    );
}

#[tokio::test]
async fn skill_edit_mode_shows_a_note_when_the_agent_switch_is_off() {
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let spec = h.agent(ws, "writer", "Writer", false).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let b = h.signed_in(OWNER).await;
    b.post(
        &format!("/console/w/{ws}/line/groups/{GROUP}/agent"),
        &[("agent", "writer")],
    )
    .await;
    let note = en().t("line-mode-chat-off");
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(!has(&page.body, &note), "switch is on by default");
    h.store
        .tenant(ws)
        .set_chat_skill_edits_enabled(spec.key, false)
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}/line")).await;
    assert!(has(&page.body, &note), "{}", page.body);
    // The mode is still switchable.
    let resp = b
        .post(&mode_path(ws, GROUP), &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        mode_of(&h, ws, GROUP).await,
        Some(agents_store::SkillEditMode::Auto)
    );
}

#[tokio::test]
async fn switching_the_mode_records_a_security_event_with_the_client_ip() {
    use agents_store::{SecurityEventFilter, SecurityEventKind, SkillEditMode};
    let h = H::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    h.add_admin(ws, ADMIN).await;
    h.claim(ws, OWNER, GROUP, "Family").await;
    let admin = h.signed_in(ADMIN).await;
    let ip: std::net::IpAddr = "203.0.113.9".parse().unwrap();
    let router = h.router.clone().layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(crate::edge::ClientIp(ip));
            next.run(req).await
        },
    ));
    let browser = B {
        router,
        cookie: admin.cookie.clone(),
        csrf: admin.csrf.clone(),
    };
    let resp = browser
        .post(&mode_path(ws, GROUP), &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let mut found = None;
    for _ in 0..200 {
        let events = h
            .store
            .security_events()
            .query(&SecurityEventFilter {
                limit: Some(100),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap();
        found = events
            .into_iter()
            .find(|e| e.kind == SecurityEventKind::LineGroupSkillEditsChanged);
        if found.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let e = found.expect("a mode change event");
    assert_eq!(e.actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.subject.as_deref(), Some("Family"));
    assert_eq!(e.detail.skill_edits, Some(SkillEditMode::Auto));
    assert_eq!(e.client_ip, Some(ip));
}

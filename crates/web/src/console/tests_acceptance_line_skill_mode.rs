//! Blind acceptance tests for line-group-skill-edit-mode in the console
//! (web-console「管理 LINE 群組」, line-channel「群組的技能修改模式」,
//! security-audit-log「切換群組技能修改模式」), written from the spec deltas
//! only. The fakes and harness follow `tests_line.rs` (a console with a fake
//! LINE OA, sessions created directly in the store).

use std::net::IpAddr;
use std::sync::Arc;

use agents_channel_discord::{BotConnectionState, BotRegistrar, BotStatusView};
use agents_core::agent::Effort;
use agents_core::config::TenantsConfig;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentSpec, ResourceLimits, TenantId, TenantRole};
use agents_store::{
    GroupRedeem, LineCodeKind, MasterKey, SecretString, SecurityEvent, SecurityEventFilter,
    SecurityEventKind, SkillEditMode, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, Duration, Utc};
use tower::ServiceExt;

use crate::console::i18n::{Lang, Tr};
use crate::console::*;
use crate::edge::ClientIp;

const ORIGIN: &str = "https://console.test";
const OWNER: &str = "100000000000000001";
const ADMIN: &str = "100000000000000002";
const OTHER_OWNER: &str = "100000000000000009";
const GROUP: &str = "C0123456789abcdef0123456789abcdef";
const GROUP_B: &str = "Cfedcba9876543210fedcba9876543210";
const IP: &str = "198.51.100.77";

// ----- fakes ------------------------------------------------------------------

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

struct FakeLine;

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
        (100, 10)
    }
    fn wake_departures(&self) {}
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
    now: DateTime<Utc>,
    _dir: tempfile::TempDir,
}

impl H {
    async fn new() -> Self {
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
            line: Some(Arc::new(FakeLine) as Arc<dyn LineConsole>),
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

    async fn agent(&self, ws: TenantId, slug: &str) -> AgentSpec {
        self.directory
            .create(
                ws,
                agents_store::AgentDefinition {
                    slug: AgentId::new(slug).unwrap(),
                    name: format!("Agent {slug}"),
                    model: "claude-sonnet-5-5".into(),
                    effort: Effort::High,
                    network: NetworkMode::None,
                    instructions: String::new(),
                    connectors: vec![],
                    resources: None,
                    disabled: false,
                },
            )
            .await
            .unwrap()
    }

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

    async fn mode(&self, ws: TenantId, group: &str) -> Option<SkillEditMode> {
        self.store
            .tenant(ws)
            .line_group_skill_edits(group)
            .await
            .unwrap()
    }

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
        let ip: IpAddr = IP.parse().unwrap();
        let router = self.router.clone().layer(axum::middleware::from_fn(
            move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
                req.extensions_mut().insert(ClientIp(ip));
                next.run(req).await
            },
        ));
        B {
            router,
            cookie: format!("{}={id}", security::SESSION_COOKIE),
            csrf,
        }
    }

    async fn mode_events(&self, at_least: usize) -> Vec<SecurityEvent> {
        let mut found = Vec::new();
        for _ in 0..100 {
            found = self
                .store
                .security_events()
                .query(&SecurityEventFilter {
                    limit: Some(100),
                    ..SecurityEventFilter::default()
                })
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == SecurityEventKind::LineGroupSkillEditsChanged)
                .collect();
            if found.len() >= at_least {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        found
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

fn mode_path(ws: TenantId, group: &str) -> String {
    format!("/console/w/{ws}/line/groups/{group}/skill-edits")
}

/// The table row of `group` on the LINE page.
fn row<'a>(body: &'a str, group: &str) -> &'a str {
    let marker = format!("data-line-group=\"{group}\"");
    let start = body.find(&marker).expect("group row");
    let end = body[start..]
        .find("</tr>")
        .map_or(body.len(), |e| start + e);
    &body[start..end]
}

/// A workspace A (owner + admin) holding GROUP ("Family"), and a workspace B
/// holding GROUP_B.
async fn setup() -> (H, TenantId, TenantId) {
    let h = H::new().await;
    let a = h.workspace("Acme", OWNER).await;
    h.add_admin(a, ADMIN).await;
    let b = h.workspace("Other", OTHER_OWNER).await;
    h.claim(a, OWNER, GROUP, "Family").await;
    h.claim(b, OTHER_OWNER, GROUP_B, "B-Secret-Group").await;
    (h, a, b)
}

// ----- 群組清單顯示模式；預設 owner_only ---------------------------------------

#[tokio::test]
async fn group_list_shows_owner_only_by_default_for_owner_and_admin() {
    let (h, a, _) = setup().await;
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));
    for user in [OWNER, ADMIN] {
        let b = h.signed_in(user).await;
        let page = b.get(&format!("/console/w/{a}/line")).await;
        assert_eq!(page.status, StatusCode::OK, "{user}: {}", page.body);
        assert!(has(&page.body, &en().t("line-col-skill-edits")));
        let r = row(&page.body, GROUP);
        assert!(has(r, &en().t("line-mode-owner-only")), "{r}");
        assert!(!has(r, &en().t("line-mode-auto")), "{r}");
        assert!(r.contains(&mode_path(a, GROUP)), "toggle offered: {r}");
    }
}

// ----- 切換到群組成員皆可：需要確認 ---------------------------------------------

#[tokio::test]
async fn switching_to_auto_needs_confirmation_then_applies() {
    let (h, a, _) = setup().await;
    let b = h.signed_in(ADMIN).await;
    let path = mode_path(a, GROUP);
    // The confirmation page explains the consequences; viewing changes nothing.
    let confirm = b.get(&path).await;
    assert_eq!(confirm.status, StatusCode::OK, "{}", confirm.body);
    for key in [
        "line-skill-edits-consequence-1",
        "line-skill-edits-consequence-2",
    ] {
        assert!(has(&confirm.body, &en().t(key)), "{key}: {}", confirm.body);
    }
    let c1 = en().t("line-skill-edits-consequence-1").to_lowercase();
    assert!(c1.contains("anyone") && c1.contains("link"), "{c1}");
    assert!(
        en().t("line-skill-edits-consequence-2")
            .to_lowercase()
            .contains("all"),
    );
    assert!(confirm.body.contains("Family"));
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));

    // A POST for auto without the confirmation does not switch.
    let resp = b.post(&path, &[("mode", "auto")]).await;
    assert_ne!(resp.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        h.mode(a, GROUP).await,
        Some(SkillEditMode::OwnerOnly),
        "no confirm, no change ({:?} {})",
        resp.status,
        resp.location
    );

    // Confirmed: auto, and the row shows the new mode.
    let resp = b.post(&path, &[("mode", "auto"), ("confirm", "1")]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::Auto));
    let page = b.get(&format!("/console/w/{a}/line")).await;
    let r = row(&page.body, GROUP);
    assert!(has(r, &en().t("line-mode-auto")), "{r}");
}

#[tokio::test]
async fn cancelling_the_confirmation_keeps_owner_only() {
    let (h, a, _) = setup().await;
    let b = h.signed_in(OWNER).await;
    let confirm = b.get(&mode_path(a, GROUP)).await;
    assert_eq!(confirm.status, StatusCode::OK);
    // Cancel is a link back to the LINE page (no write).
    let cancel = esc(&en().t("common-cancel"));
    let at = confirm.body.find(&cancel).expect("cancel control");
    let before = &confirm.body[..at];
    let href = before.rfind("href=\"").expect("cancel is a link");
    let link = &before[href + 6..];
    let link = &link[..link.find('"').unwrap()];
    assert!(link.ends_with(&format!("/console/w/{a}/line")), "{link}");
    let back = b.get(link).await;
    assert_eq!(back.status, StatusCode::OK);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));
    assert!(h.mode_events(0).await.is_empty());
}

#[tokio::test]
async fn owner_switches_back_without_confirmation() {
    let (h, a, _) = setup().await;
    h.store
        .tenant(a)
        .set_line_group_skill_edits(GROUP, SkillEditMode::Auto)
        .await
        .unwrap();
    let b = h.signed_in(OWNER).await;
    let page = b.get(&format!("/console/w/{a}/line")).await;
    assert!(has(row(&page.body, GROUP), &en().t("line-mode-auto")));
    let resp = b
        .post(&mode_path(a, GROUP), &[("mode", "owner_only")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));
}

#[tokio::test]
async fn owner_can_also_switch_to_auto() {
    let (h, a, _) = setup().await;
    let b = h.signed_in(OWNER).await;
    let resp = b
        .post(&mode_path(a, GROUP), &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::Auto));
}

// ----- 404 for other tenants -----------------------------------------------------

#[tokio::test]
async fn non_member_gets_404_and_mode_is_unchanged() {
    let (h, a, _) = setup().await;
    let outsider = h.signed_in(OTHER_OWNER).await;
    let path = mode_path(a, GROUP);
    let g = outsider.get(&path).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    let p = outsider
        .post(&path, &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(p.status, StatusCode::NOT_FOUND);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));
    // The LINE page itself is not visible either.
    let page = outsider.get(&format!("/console/w/{a}/line")).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    assert!(!page.body.contains("Family"));
}

#[tokio::test]
async fn admin_cannot_switch_another_workspaces_group() {
    let (h, a, b_ws) = setup().await;
    let admin = h.signed_in(ADMIN).await;
    let path = mode_path(a, GROUP_B);
    let g = admin.get(&path).await;
    assert_eq!(g.status, StatusCode::NOT_FOUND);
    assert!(!g.body.contains("B-Secret-Group"));
    for fields in [
        vec![("mode", "auto"), ("confirm", "1")],
        vec![("mode", "owner_only")],
    ] {
        let p = admin.post(&path, &fields).await;
        assert_eq!(p.status, StatusCode::NOT_FOUND, "{fields:?}");
    }
    assert_eq!(h.mode(b_ws, GROUP_B).await, Some(SkillEditMode::OwnerOnly));
    assert!(h.mode_events(0).await.is_empty());
}

#[tokio::test]
async fn switching_requires_the_csrf_token() {
    let (h, a, _) = setup().await;
    let b = h.signed_in(ADMIN).await;
    for csrf in [None, Some("forged-token")] {
        let resp = b
            .post_with(
                &mode_path(a, GROUP),
                csrf,
                &[("mode", "auto"), ("confirm", "1")],
            )
            .await;
        assert!(resp.status.is_client_error(), "{csrf:?}: {:?}", resp.status);
    }
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));
}

#[tokio::test]
async fn unknown_mode_value_changes_nothing() {
    let (h, a, _) = setup().await;
    let b = h.signed_in(ADMIN).await;
    let resp = b
        .post(
            &mode_path(a, GROUP),
            &[("mode", "everyone"), ("confirm", "1")],
        )
        .await;
    assert_ne!(resp.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::OwnerOnly));
}

// ----- security log --------------------------------------------------------------

#[tokio::test]
async fn every_switch_writes_a_security_event() {
    let (h, a, _) = setup().await;
    let admin = h.signed_in(ADMIN).await;
    let owner = h.signed_in(OWNER).await;
    let path = mode_path(a, GROUP);
    admin
        .post(&path, &[("mode", "auto"), ("confirm", "1")])
        .await;
    owner.post(&path, &[("mode", "owner_only")]).await;
    let evs = h.mode_events(2).await;
    assert_eq!(evs.len(), 2, "{evs:?}");
    let ip: IpAddr = IP.parse().unwrap();
    // Newest first.
    let (back, to_auto) = (&evs[0], &evs[1]);
    assert_eq!(to_auto.actor_user_id.as_deref(), Some(ADMIN));
    assert_eq!(to_auto.tenant, Some(a));
    assert_eq!(to_auto.subject.as_deref(), Some("Family"));
    assert_eq!(to_auto.detail.skill_edits, Some(SkillEditMode::Auto));
    assert_eq!(to_auto.client_ip, Some(ip));
    assert_eq!(back.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(back.detail.skill_edits, Some(SkillEditMode::OwnerOnly));
    assert_eq!(back.subject.as_deref(), Some("Family"));
    assert_eq!(back.client_ip, Some(ip));
}

// ----- Agent 總開關關閉時的提示 -----------------------------------------------------

#[tokio::test]
async fn row_notes_when_the_bound_agent_disallows_chat_changes_and_still_toggles() {
    let (h, a, _) = setup().await;
    let agent = h.agent(a, "helper").await;
    h.store
        .tenant(a)
        .bind_channel("line", GROUP, agent.key, OWNER)
        .await
        .unwrap();
    let b = h.signed_in(ADMIN).await;
    let note = en().t("line-mode-chat-off");
    let page = b.get(&format!("/console/w/{a}/line")).await;
    assert!(!has(row(&page.body, GROUP), &note), "switch on: no note");
    h.store
        .tenant(a)
        .set_chat_skill_edits_enabled(agent.key, false)
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{a}/line")).await;
    assert!(
        has(row(&page.body, GROUP), &note),
        "{}",
        row(&page.body, GROUP)
    );
    let resp = b
        .post(&mode_path(a, GROUP), &[("mode", "auto"), ("confirm", "1")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(h.mode(a, GROUP).await, Some(SkillEditMode::Auto));
}

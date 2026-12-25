//! Blind acceptance tests (gdrive-share-link), written from the spec deltas
//! google-drive-connector and security-audit-log plus design D1/D3/D5/D6/D7:
//!
//! - the chat tool `gdrive_set_link_sharing` (members and LINE guests are
//!   both allowed; the security record's actor is the member user id or
//!   `line:<id>`, with the file id and channel kind, never message text;
//!   no record on error);
//! - default sharing on create writes no security record;
//! - the console "Google 服務" tab: the link-sharing toggle (CSRF, persisted,
//!   `drive_link_sharing_default_changed` with the client IP) and the
//!   「已公開」 badge on shared rows only.

#[path = "../../connector-gdrive/tests/common/mod.rs"]
mod gdrive;

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_discord::{BotConnectionState, BotRegistrar, BotStatusView};
use agents_core::channel::InboundRoute;
use agents_core::config::TenantsConfig;
use agents_core::sandbox::FixedEgressStatus;
use agents_core::testing::TEST_TENANT_ID;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::{ResourceLimits, RunId, TenantId, TenantRole};
use agents_store::testing::TestTenantExt as _;
use agents_store::{
    DriveFileSource, MasterKey, SecretString, SecurityEvent, SecurityEventFilter,
    SecurityEventKind, SecurityLog, Store, StoreError,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::console::{
    BotStatusSource, Clock, ConsoleDeps, ConsoleEvent, DiscordOAuth, ModelFamily, ModelOption,
    ModelPrice, TenantEventSink, router,
};
use agentsd::drive_sharing_tools::DriveSharingTooling;
use agentsd::google_console::ConsoleGoogle;
use agentsd::schedule_tools::ChatOrigin;
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::IntoResponse;
use chrono::{DateTime, Utc};
use gdrive::{Harness, agent, key_of, spec};
use serde_json::{Value, json};
use tower::ServiceExt;

const MEMBER: &str = "300000000000000001";
const LINKED_MEMBER: &str = "300000000000000002";
const LINE_LINKED: &str = "Ulinked0001";
const LINE_GUEST: &str = "Uguest0001";
const GROUP: &str = "C0000000000000000000000000000acc1";
const SECRET_MSG: &str = "TOPSECRET-ACC 請把那張圖改成私人";

// ----- chat-tool rig -----------------------------------------------------------

fn origin(requester: &str, kind: &str) -> ChatOrigin {
    let line = kind == "line";
    ChatOrigin {
        requester: requester.into(),
        channel_kind: kind.into(),
        guild_id: (!line).then(|| "guild-acc".into()),
        channel_id: if line {
            GROUP.into()
        } else {
            "chan-acc".into()
        },
        thread_id: if line {
            GROUP.into()
        } else {
            "thread-acc".into()
        },
        route: InboundRoute::Bound,
        requester_name: Some("someone".into()),
        source_excerpt: Some(SECRET_MSG.into()),
    }
}

fn discord_member() -> ChatOrigin {
    origin(MEMBER, "discord")
}

fn line_guest() -> ChatOrigin {
    origin(&format!("line:{LINE_GUEST}"), "line")
}

fn line_linked_member() -> ChatOrigin {
    origin(&format!("line:{LINE_LINKED}"), "line")
}

struct Rig {
    h: Harness,
    tooling: DriveSharingTooling,
    fake: FakeToolSandbox,
}

impl Rig {
    async fn new() -> Self {
        let h = Harness::start().await;
        let tenant = h.store.tenant(TEST_TENANT_ID);
        tenant.add_member(MEMBER, TenantRole::Admin).await.unwrap();
        tenant
            .add_member(LINKED_MEMBER, TenantRole::Owner)
            .await
            .unwrap();
        // Link LINE_LINKED to LINKED_MEMBER.
        let _now = Utc::now();
        agents_store::testing::bind_line(&h.store, LINKED_MEMBER, LINE_LINKED, "Linked").await;
        h.gdrive.set_security_log(SecurityLog::new(&h.store));
        h.connect("agent-a", "code-acc").await;
        let tooling = DriveSharingTooling::new(h.gdrive.connector(), h.store.clone());
        Self {
            h,
            tooling,
            fake: FakeToolSandbox::new(),
        }
    }

    async fn call(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
        let spec = spec("agent-a");
        let lazy = LazySandbox::new(
            Arc::new(self.fake.clone()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: 100_000,
        };
        tool.call(&ctx, input).await.unwrap()
    }

    async fn set(&self, o: &ChatOrigin, file_id: &str, shared: bool) -> ToolOutput {
        let tool = self.tooling.tool(o);
        self.call(
            tool.as_ref(),
            json!({ "file_id": file_id, "shared": shared }),
        )
        .await
    }

    async fn create(&self, name: &str) -> Value {
        let tools = self.h.gdrive.tools();
        let tool = tools
            .iter()
            .find(|t| t.name() == "gdrive_create_file")
            .expect("gdrive_create_file");
        let out = self
            .call(tool.as_ref(), json!({ "name": name, "content": "hello" }))
            .await;
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        v["created"].clone()
    }

    async fn create_id(&self, name: &str) -> String {
        self.create(name).await["id"].as_str().unwrap().to_owned()
    }

    async fn link_shared(&self, id: &str) -> bool {
        self.h
            .store
            .drive_file(&agent("agent-a"), id)
            .await
            .unwrap()
            .expect("in the allow-list")
            .link_shared
    }

    async fn sharing_events(&self) -> Vec<SecurityEvent> {
        let mut v: Vec<_> = all_events(&self.h.store)
            .await
            .into_iter()
            .filter(|e| is_sharing_kind(e.kind))
            .collect();
        v.sort_by_key(|e| e.id);
        v
    }
}

fn is_sharing_kind(k: SecurityEventKind) -> bool {
    matches!(
        k,
        SecurityEventKind::DriveFileLinkShared
            | SecurityEventKind::DriveFileLinkUnshared
            | SecurityEventKind::DriveLinkSharingDefaultChanged
    )
}

async fn all_events(store: &Store) -> Vec<SecurityEvent> {
    store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(1000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

/// Lets background security-log writes land.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

fn parse(out: &ToolOutput) -> Value {
    // An error result may carry text before the JSON; take the JSON part.
    let s = out.content.as_str();
    serde_json::from_str(s).unwrap_or_else(|_| {
        let start = s.find('{').unwrap_or_else(|| panic!("no JSON in {s}"));
        let end = s.rfind('}').unwrap();
        serde_json::from_str(&s[start..=end]).unwrap_or_else(|e| panic!("{e}: {s}"))
    })
}

// ----- chat tool ---------------------------------------------------------------

/// Spec "公開與取消公開檔案" / "透過聊天取消公開檔案": a Discord member
/// unshares and shares again; Google gets exactly the D1 requests; the
/// result carries id, link and sharing; each change is recorded with the
/// member's user id, tenant, agent, file id and channel kind.
#[tokio::test]
async fn member_unshares_and_shares_with_records() {
    let rig = Rig::new().await;
    let id = rig.create_id("report.txt").await;
    assert!(rig.h.mock.link_shared(&id), "default sharing on");
    rig.h.mock.clear_requests();

    let out = rig.set(&discord_member(), &id, false).await;
    assert!(!out.is_error, "{}", out.content);
    let v = parse(&out);
    assert_eq!(v["id"], json!(id));
    assert_eq!(v["sharing"], json!("private"));
    assert_eq!(
        v["link"],
        json!(format!("https://drive.google.com/file/d/{id}/view"))
    );
    assert!(
        v["sharing_note"].as_str().is_some_and(|n| !n.is_empty()),
        "private result explains who can open the link: {v}"
    );
    assert!(!rig.h.mock.link_shared(&id));
    assert!(!rig.link_shared(&id).await);

    let out = rig.set(&discord_member(), &id, true).await;
    assert!(!out.is_error, "{}", out.content);
    let v = parse(&out);
    assert_eq!(v["sharing"], json!("anyone_with_link"));
    assert!(v.get("sharing_note").is_none(), "{v}");
    assert!(rig.h.mock.link_shared(&id));
    assert!(rig.link_shared(&id).await);

    // D1 requests: DELETE .../permissions/anyoneWithLink, then POST anyone/reader
    // without discovery.
    let reqs = rig.h.mock.permission_requests();
    assert_eq!(reqs.len(), 2, "{reqs:?}");
    assert_eq!(reqs[0].method, "DELETE");
    assert!(
        reqs[0]
            .path
            .ends_with(&format!("/files/{id}/permissions/anyoneWithLink")),
        "{}",
        reqs[0].path
    );
    assert_eq!(reqs[1].method, "POST");
    let body: Value = serde_json::from_str(&reqs[1].body).unwrap();
    assert_eq!(body["type"], json!("anyone"));
    assert_eq!(body["role"], json!("reader"));
    assert_eq!(body["allowFileDiscovery"], json!(false));

    settle().await;
    let events = rig.sharing_events().await;
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            SecurityEventKind::DriveFileLinkUnshared,
            SecurityEventKind::DriveFileLinkShared
        ]
    );
    for e in &events {
        assert_eq!(e.actor_user_id.as_deref(), Some(MEMBER));
        assert_eq!(e.tenant, Some(TEST_TENANT_ID));
        assert_eq!(e.subject.as_deref(), Some(id.as_str()));
        assert_eq!(e.detail.agent.as_deref(), Some("agent-a"));
        assert_eq!(e.detail.channel_kind.as_deref(), Some("discord"));
        assert_eq!(e.client_ip, None);
    }
}

/// Spec "透過聊天取消公開檔案": a LINE user who is not a member is allowed;
/// the record's actor is `line:<LINE user id>`, channel kind `line`, and
/// the record holds no message text or file name.
#[tokio::test]
async fn line_guest_is_allowed_and_recorded_by_line_id() {
    let rig = Rig::new().await;
    let id = rig.create_id("cat-picture.png").await;
    let out = rig.set(&line_guest(), &id, false).await;
    assert!(!out.is_error, "guest must not be refused: {}", out.content);
    assert_eq!(parse(&out)["sharing"], json!("private"));
    assert!(!rig.h.mock.link_shared(&id));

    settle().await;
    let events = rig.sharing_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.kind, SecurityEventKind::DriveFileLinkUnshared);
    assert_eq!(
        e.actor_user_id.as_deref(),
        Some(format!("line:{LINE_GUEST}").as_str())
    );
    assert_eq!(e.tenant, Some(TEST_TENANT_ID));
    assert_eq!(e.subject.as_deref(), Some(id.as_str()));
    assert_eq!(e.detail.agent.as_deref(), Some("agent-a"));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    let dump = format!("{:?}", all_events(&rig.h.store).await);
    assert!(!dump.contains("TOPSECRET"), "no message text: {dump}");
    assert!(!dump.contains("cat-picture"), "no file name: {dump}");
}

/// Spec "透過聊天取消公開檔案": a LINE user linked to a member is recorded
/// by the member's user id (not `line:<id>`), channel kind `line`.
#[tokio::test]
async fn line_linked_member_is_recorded_by_member_user_id() {
    let rig = Rig::new().await;
    let id = rig.create_id("linked.txt").await;
    let out = rig.set(&line_linked_member(), &id, false).await;
    assert!(!out.is_error, "{}", out.content);

    settle().await;
    let events = rig.sharing_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].actor_user_id.as_deref(), Some(LINKED_MEMBER));
    assert_eq!(events[0].detail.channel_kind.as_deref(), Some("line"));
    assert_eq!(events[0].subject.as_deref(), Some(id.as_str()));
}

/// Spec "擁有者另外分享給特定人": unsharing removes only the anyone permission.
#[tokio::test]
async fn unshare_keeps_other_permissions() {
    let rig = Rig::new().await;
    let id = rig.create_id("shared-with-email.txt").await;
    rig.h.mock.add_permission(
        &id,
        json!({ "id": "perm-email-1", "type": "user", "role": "writer",
                "emailAddress": "friend@example.com" }),
    );
    let out = rig.set(&line_guest(), &id, false).await;
    assert!(!out.is_error, "{}", out.content);
    let perms = rig.h.mock.permissions(&id);
    assert!(!rig.h.mock.link_shared(&id));
    assert!(
        perms.iter().any(|p| p["id"] == "perm-email-1"),
        "email permission kept: {perms:?}"
    );
}

/// Spec "公開使用者選取的檔案" and the other refusals: picked files, folders
/// and files outside the allow-list are errors with no Google permission
/// request and no security record; a sharing failure at Google is an
/// error naming the organization policy and records nothing; a failed
/// unshare records nothing either.
#[tokio::test]
async fn errors_send_nothing_to_google_and_record_nothing() {
    let rig = Rig::new().await;
    let a = agent("agent-a");
    rig.h
        .mock
        .add_file("picked-acc", "Picked", "text/plain", "x");
    rig.h
        .store
        .add_drive_file(
            &a,
            "picked-acc",
            "Picked",
            "text/plain",
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    rig.h.mock.add_folder("folder-acc", "Reports", None);
    rig.h
        .store
        .add_drive_file(
            &a,
            "folder-acc",
            "Reports",
            "application/vnd.google-apps.folder",
            DriveFileSource::Created,
        )
        .await
        .unwrap();
    settle().await;
    rig.h.mock.clear_requests();
    for id in ["picked-acc", "folder-acc", "not-in-list"] {
        for shared in [true, false] {
            for o in [discord_member(), line_guest()] {
                let out = rig.set(&o, id, shared).await;
                assert!(out.is_error, "{id} shared={shared}: {}", out.content);
            }
        }
    }
    let out = rig
        .set(&discord_member(), "picked-acc", true)
        .await
        .content
        .to_lowercase();
    assert!(
        out.contains("created"),
        "picked refusal says only agent-created files: {out}"
    );
    assert!(
        rig.h.mock.permission_requests().is_empty(),
        "{:?}",
        rig.h.mock.permission_requests()
    );

    // Organization policy refuses link sharing.
    let id = rig.create_id("policy.txt").await;
    assert!(!rig.set(&discord_member(), &id, false).await.is_error);
    settle().await;
    let before = rig.sharing_events().await.len();
    rig.h.mock.set_share_failure(
        StatusCode::FORBIDDEN,
        "publishOutNotPermitted",
        "Sharing outside of the domain is not permitted by your organization's sharing policy",
    );
    let out = rig.set(&line_guest(), &id, true).await;
    assert!(out.is_error, "{}", out.content);
    let v = parse(&out);
    assert_eq!(v["sharing"], json!("private"), "{v}");
    let text = out.content.to_lowercase();
    assert!(
        text.contains("organization") || text.contains("policy"),
        "names the org policy: {}",
        out.content
    );
    assert!(!rig.link_shared(&id).await);

    // Unshare fails at Google.
    let other = {
        // Sharing still fails for new files: allow it again for this one.
        rig.h.mock.state().share_failure = None;
        rig.create_id("unshare-fails.txt").await
    };
    rig.h.mock.set_unshare_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "backendError",
        "Backend Error",
    );
    let out = rig.set(&discord_member(), &other, false).await;
    assert!(out.is_error, "{}", out.content);
    assert!(rig.link_shared(&other).await, "still recorded as shared");

    settle().await;
    assert_eq!(
        rig.sharing_events().await.len(),
        before,
        "no record on error"
    );
}

/// Spec "預設公開不逐檔記錄" and "公開檔案的結果": files shared by default
/// carry link + `anyone_with_link` and leave the security log unchanged.
#[tokio::test]
async fn default_sharing_writes_no_security_event() {
    let rig = Rig::new().await;
    settle().await;
    let before = all_events(&rig.h.store).await.len();
    for name in ["one.png", "two.png"] {
        let f = rig.create(name).await;
        let id = f["id"].as_str().unwrap();
        assert_eq!(f["sharing"], json!("anyone_with_link"), "{f}");
        assert_eq!(
            f["link"],
            json!(format!("https://drive.google.com/file/d/{id}/view"))
        );
        assert!(rig.link_shared(id).await);
    }
    settle().await;
    let after = all_events(&rig.h.store).await;
    assert_eq!(after.len(), before, "{after:?}");
}

// ----- console rig -------------------------------------------------------------

const ORIGIN: &str = "https://console.test";
const CLIENT_SECRET: &str = "acc-share-client-secret";
const SESSION_COOKIE: &str = "__Host-agents_session";
const OWNER_B: &str = "300000000000000009";
const CLIENT_IP: &str = "198.51.100.23";

struct FixedClock;
impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

struct NoBots;
impl BotStatusSource for NoBots {
    fn status(&self, _: TenantId) -> BotStatusView {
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
    async fn emit(&self, _: ConsoleEvent) -> Result<(), StoreError> {
        Ok(())
    }
}

struct OkKeys;
#[async_trait]
impl agents_web::console::ModelKeyValidator for OkKeys {
    async fn validate(
        &self,
        _: agents_store::KeyProvider,
        _: &str,
    ) -> agents_web::console::KeyValidation {
        agents_web::console::KeyValidation::Valid
    }
}

/// Mock Discord: OAuth code -> user id.
#[derive(Clone, Default)]
struct Discord(Arc<Mutex<HashMap<String, String>>>);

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
    axum::Json(json!({
        "access_token": format!("acc-access-{code}"),
        "token_type": "Bearer",
        "expires_in": 604800,
        "refresh_token": "r",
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
    let Some(code) = auth.strip_prefix("Bearer acc-access-") else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match d.0.lock().unwrap().get(code) {
        Some(id) => {
            axum::Json(json!({ "id": id, "username": "u", "global_name": "U" })).into_response()
        }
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

struct Console {
    rig: Rig,
    router: Router,
    discord: Discord,
    _data: tempfile::TempDir,
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Resp {
    fn location(&self) -> String {
        self.headers
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    }

    fn csrf(&self) -> String {
        let m = "name=\"csrf\" value=\"";
        let s = self
            .body
            .find(m)
            .unwrap_or_else(|| panic!("no csrf in page ({}): {}", self.status, self.body))
            + m.len();
        let e = self.body[s..].find('"').unwrap();
        self.body[s..s + e].to_owned()
    }
}

struct Browser {
    router: Router,
    cookies: BTreeMap<String, String>,
}

impl Browser {
    async fn send(&mut self, method: &str, path: &str, form: Option<&[(&str, &str)]>) -> Resp {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ACCEPT_LANGUAGE, "zh-TW");
        if !self.cookies.is_empty() {
            let c = self
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            b = b.header(header::COOKIE, c);
        }
        let body = match form {
            Some(fields) => {
                b = b
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::ORIGIN, ORIGIN);
                Body::from(
                    url::form_urlencoded::Serializer::new(String::new())
                        .extend_pairs(fields)
                        .finish(),
                )
            }
            None => Body::empty(),
        };
        let mut req = b.body(body).unwrap();
        req.extensions_mut()
            .insert(agents_web::ClientIp(CLIENT_IP.parse::<IpAddr>().unwrap()));
        let resp = self.router.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        for c in headers.get_all(header::SET_COOKIE) {
            let c = c.to_str().unwrap();
            let first = c.split(';').next().unwrap();
            let (k, v) = first.split_once('=').unwrap();
            if v.is_empty() || c.contains("Max-Age=0") {
                self.cookies.remove(k.trim());
            } else {
                self.cookies.insert(k.trim().to_owned(), v.to_owned());
            }
        }
        Resp {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(&mut self, path: &str) -> Resp {
        self.send("GET", path, None).await
    }

    async fn post(&mut self, path: &str, fields: &[(&str, &str)]) -> Resp {
        self.send("POST", path, Some(fields)).await
    }
}

impl Console {
    async fn new() -> Self {
        let rig = Rig::new().await;
        let store = rig.h.store.clone();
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
        let clock: Arc<dyn Clock> = Arc::new(FixedClock);
        let scheduler = agents_web::console::standalone::scheduler(
            store.clone(),
            directory.clone(),
            clock.clone(),
            agents_scheduler::SchedulerSettings::default(),
        );
        let mut oauth = DiscordOAuth::new("acc-client-id", SecretString::new(CLIENT_SECRET));
        oauth.api_base = api.clone();
        let registrar =
            BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[3u8; 32]).unwrap())
                .with_api_base(api);
        let google = ConsoleGoogle::new(Some(rig.h.gdrive.service()), None, directory.clone());
        let deps = ConsoleDeps {
            store: store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth,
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
            master_key: MasterKey::from_bytes(&[3u8; 32]).unwrap(),
            key_validator: Arc::new(OkKeys),
            gdrive_enabled: true,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: Some(Arc::new(google)),
            line: None,
            directory,
            bot_status: Arc::new(NoBots),
            registrar: Arc::new(registrar),
            events: Arc::new(NullSink),
            clock,
            egress: Arc::new(FixedEgressStatus::default()),
            scheduler,
            rate_limits: agents_core::config::RateLimitsConfig {
                console_write_burst: 10_000,
                ..Default::default()
            },
            security_log: Some(SecurityLog::new(&store)),
            testing_sessions: false,
            chat: None,
        };
        Self {
            rig,
            router: router(deps),
            discord,
            _data: data,
        }
    }

    async fn signed_in(&self, user: &str) -> Browser {
        let mut b = Browser {
            router: self.router.clone(),
            cookies: BTreeMap::new(),
        };
        let page = b.get("/console/login").await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let csrf = page.csrf();
        let r = b
            .post("/console/auth/discord", &[("csrf", csrf.as_str())])
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let u = url::Url::parse(&r.location()).unwrap();
        let state = u
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let code = format!("code-{user}-{}", uuid::Uuid::new_v4().simple());
        self.discord
            .0
            .lock()
            .unwrap()
            .insert(code.clone(), user.to_owned());
        let r = b
            .get(&format!("/console/auth/callback?code={code}&state={state}"))
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login: {}", r.body);
        assert!(b.cookies.contains_key(SESSION_COOKIE));
        b
    }

    async fn default_of(&self, slug: &str) -> Option<bool> {
        self.rig
            .h
            .store
            .tenant(TEST_TENANT_ID)
            .drive_link_sharing_default(key_of(slug))
            .await
            .unwrap()
    }

    async fn default_events(&self) -> Vec<SecurityEvent> {
        let mut v: Vec<_> = all_events(&self.rig.h.store)
            .await
            .into_iter()
            .filter(|e| e.kind == SecurityEventKind::DriveLinkSharingDefaultChanged)
            .collect();
        v.sort_by_key(|e| e.id);
        v
    }
}

fn tab(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}/google")
}

fn toggle(ws: TenantId, slug: &str) -> String {
    format!("{}/drive/link-sharing", tab(ws, slug))
}

/// The checkbox `enabled` inside the link-sharing form is checked.
fn toggle_checked(body: &str) -> bool {
    let start = body
        .find("/drive/link-sharing")
        .unwrap_or_else(|| panic!("no link-sharing form: {body}"));
    let rest = &body[start..];
    let end = rest.find("</form>").unwrap_or(rest.len());
    let form = &rest[..end];
    let input = form
        .find("name=\"enabled\"")
        .expect("enabled checkbox in the form");
    let tag_start = form[..input].rfind('<').unwrap();
    let tag_end = input + form[input..].find('>').unwrap();
    form[tag_start..tag_end].contains("checked")
}

// ----- console -----------------------------------------------------------------

/// Spec "預設公開設定" / "升級前的 Agent" / "關閉預設公開" (security-audit-log):
/// default on; the toggle needs CSRF; turning it off persists and records
/// actor, tenant, agent, new value and client IP; re-saving the same value
/// records nothing; turning it on records the new value.
#[tokio::test]
async fn console_toggle_requires_csrf_persists_and_records() {
    let c = Console::new().await;
    let ws = TEST_TENANT_ID;
    let mut b = c.signed_in(MEMBER).await;

    let page = b.get(&tab(ws, "agent-a")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(toggle_checked(&page.body), "default on");
    assert!(
        page.body.contains("任何拿到連結的人"),
        "explains that anyone with the link can view"
    );
    let csrf = page.csrf();

    // No CSRF token / wrong token: refused, nothing changes.
    let r = b.post(&toggle(ws, "agent-a"), &[]).await;
    assert!(
        !r.status.is_success() && r.status != StatusCode::SEE_OTHER,
        "no csrf: {}",
        r.status
    );
    let r = b
        .post(&toggle(ws, "agent-a"), &[("csrf", "forged-token")])
        .await;
    assert!(
        !r.status.is_success() && r.status != StatusCode::SEE_OTHER,
        "bad csrf: {}",
        r.status
    );
    assert_ne!(c.default_of("agent-a").await, Some(false));
    settle().await;
    assert!(c.default_events().await.is_empty());

    // Off (checkbox absent).
    let r = b.post(&toggle(ws, "agent-a"), &[("csrf", &csrf)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().contains(&tab(ws, "agent-a")),
        "back to the tab: {}",
        r.location()
    );
    assert_eq!(c.default_of("agent-a").await, Some(false));
    let page = b.get(&tab(ws, "agent-a")).await;
    assert!(!toggle_checked(&page.body), "shows off after saving");

    settle().await;
    let events = c.default_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.actor_user_id.as_deref(), Some(MEMBER));
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.detail.agent.as_deref(), Some("agent-a"));
    assert_eq!(e.detail.link_sharing, Some(false));
    assert_eq!(e.client_ip, Some(CLIENT_IP.parse().unwrap()));

    // Same value again: no new record.
    let r = b.post(&toggle(ws, "agent-a"), &[("csrf", &csrf)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    settle().await;
    assert_eq!(c.default_events().await.len(), 1);

    // On again.
    let r = b
        .post(&toggle(ws, "agent-a"), &[("csrf", &csrf), ("enabled", "1")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(c.default_of("agent-a").await, Some(true));
    settle().await;
    let events = c.default_events().await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].detail.link_sharing, Some(true));
    assert_eq!(events[1].client_ip, Some(CLIENT_IP.parse().unwrap()));

    // Other agents keep their own default.
    assert_ne!(c.default_of("agent-b").await, Some(false));
}

/// Spec "清單標示已公開" and "關閉預設公開": two files shared by default, then
/// the default is turned off and a third file stays private; only the two
/// shared rows carry 「已公開」, and they stay shared.
#[tokio::test]
async fn console_badge_only_on_shared_rows() {
    let c = Console::new().await;
    let ws = TEST_TENANT_ID;
    let one = c.rig.create_id("pic-one.png").await;
    let two = c.rig.create_id("pic-two.png").await;

    let mut b = c.signed_in(MEMBER).await;
    let csrf = b.get(&tab(ws, "agent-a")).await.csrf();
    let r = b.post(&toggle(ws, "agent-a"), &[("csrf", &csrf)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    let private = c.rig.create("notes-private.txt").await;
    assert_eq!(private["sharing"], json!("private"), "{private}");
    assert!(
        private["sharing_note"]
            .as_str()
            .is_some_and(|n| !n.is_empty())
    );
    let private_id = private["id"].as_str().unwrap().to_owned();
    assert!(!c.rig.h.mock.link_shared(&private_id));
    assert!(c.rig.h.mock.link_shared(&one) && c.rig.h.mock.link_shared(&two));
    assert!(c.rig.link_shared(&one).await && c.rig.link_shared(&two).await);

    let page = b.get(&tab(ws, "agent-a")).await;
    assert_eq!(page.status, StatusCode::OK);
    let rows: Vec<&str> = page.body.split("<tr").collect();
    let row_of = |name: &str| -> &str {
        rows.iter()
            .find(|r| r.contains(name))
            .unwrap_or_else(|| panic!("no row for {name}: {}", page.body))
    };
    assert!(row_of("pic-one.png").contains("已公開"));
    assert!(row_of("pic-two.png").contains("已公開"));
    assert!(!row_of("notes-private.txt").contains("已公開"));
    assert_eq!(page.body.matches("data-shared=\"link\"").count(), 2);
}

/// The panel is shown for an agent whose Drive is not connected, and the
/// POST is 404 for an unknown agent or another workspace's agent.
#[tokio::test]
async fn console_toggle_scope() {
    let c = Console::new().await;
    let ws = TEST_TENANT_ID;
    let mut b = c.signed_in(MEMBER).await;
    // agent-b has the connector but no Google connection.
    let page = b.get(&tab(ws, "agent-b")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(toggle_checked(&page.body));
    let csrf = page.csrf();

    let r = b.post(&toggle(ws, "nope"), &[("csrf", &csrf)]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Owner of another workspace posts to agent-a under their workspace.
    let other = c
        .rig
        .h
        .store
        .operator()
        .create_tenant("Other", OWNER_B)
        .await
        .unwrap()
        .id;
    let mut ob = c.signed_in(OWNER_B).await;
    let ocsrf = ob.get(&format!("/console/w/{other}")).await;
    let ocsrf = if ocsrf.body.contains("name=\"csrf\"") {
        ocsrf.csrf()
    } else {
        ob.get(&format!("/console/w/{other}/agents")).await.csrf()
    };
    let r = ob
        .post(&toggle(other, "agent-a"), &[("csrf", &ocsrf)])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_ne!(c.default_of("agent-a").await, Some(false));
    settle().await;
    assert!(c.default_events().await.is_empty());
}

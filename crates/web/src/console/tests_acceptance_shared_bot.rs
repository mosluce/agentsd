//! Blind acceptance tests (security focus) for shared-discord-bot task
//! group 3: one-click install (state binding, token response trust, secret
//! leakage), release, capacity, setup guide by mode, DM workspace and i18n.

use agents_store::{ClaimOutcome, SecurityEventFilter};

use super::*;

const GA: &str = "320000000000000001";
const GB: &str = "320000000000000002";
const GC: &str = "320000000000000003";
const GD: &str = "320000000000000004";
const CB: &str = "/console/discord/install/callback";

// ----- harness with a scriptable token endpoint ------------------------------------

/// Codes whose token exchange answers with a fixed (status, body).
type Specials = Arc<Mutex<HashMap<String, (u16, String)>>>;

#[derive(Clone)]
struct AccMock {
    m: MockDiscord,
    special: Specials,
}

async fn acc_token(
    axum::extract::State(s): axum::extract::State<AccMock>,
    body: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let form: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect();
    let code = form.get("code").cloned().unwrap_or_default();
    let special = s.special.lock().unwrap().get(&code).cloned();
    if let Some((status, b)) = special {
        s.m.token_requests.lock().unwrap().push(body);
        return (
            StatusCode::from_u16(status).unwrap(),
            [(header::CONTENT_TYPE, "application/json")],
            b,
        )
            .into_response();
    }
    mock_token(axum::extract::State(s.m), body).await
}

async fn acc_me(
    axum::extract::State(s): axum::extract::State<AccMock>,
    headers: HeaderMap,
) -> axum::response::Response {
    mock_me(axum::extract::State(s.m), headers).await
}

async fn acc_app(
    axum::extract::State(s): axum::extract::State<AccMock>,
    headers: HeaderMap,
) -> axum::response::Response {
    mock_app(axum::extract::State(s.m), headers).await
}

/// A harness like `Harness::build_with(.., security_log = true)` whose
/// Discord token endpoint can be scripted per code, with the shared bot
/// enabled (capacity `max`).
async fn acc_harness(max: u32) -> (Harness, Specials) {
    let store = Store::open_in_memory().await.unwrap();
    let security_log = Some(agents_store::SecurityLog::new(&store));
    let dir = tempfile::tempdir().unwrap();
    let directory = AgentDirectory::load(
        store.clone(),
        DirectoryConfig {
            data_dir: dir.path().to_path_buf(),
            default_resources: ResourceLimits::default(),
        },
    )
    .await
    .unwrap();
    let discord = MockDiscord::default();
    let special: Specials = Arc::default();
    let api = {
        let app = Router::new()
            .route("/oauth2/token", axum::routing::post(acc_token))
            .route("/users/@me", axum::routing::get(acc_me))
            .route("/applications/@me", axum::routing::get(acc_app))
            .with_state(AccMock {
                m: discord.clone(),
                special: special.clone(),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    };
    let clock = Arc::new(ManualClock(Mutex::new(
        "2026-11-10T09:00:00Z".parse().unwrap(),
    )));
    let bots = Arc::new(FakeBots::default());
    let mut oauth = DiscordOAuth::new("client-1", SecretString::new(CLIENT_SECRET));
    oauth.api_base = api.clone();
    let registrar = BotRegistrar::new(store.clone(), MasterKey::from_bytes(&[7u8; 32]).unwrap())
        .with_api_base(api);
    let directory = Arc::new(directory);
    let events = Arc::new(RecordingSink::default());
    let egress = Arc::new(SwitchEgress::default());
    let scheduler = standalone::scheduler(
        store.clone(),
        directory.clone(),
        clock.clone(),
        agents_scheduler::SchedulerSettings::default(),
    );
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
                input_per_mtok_micros: 3000000,
                output_per_mtok_micros: 15000000,
            }),
        }],
        platform: agents_core::PlatformModel {
            model: "claude-sonnet-5-5".into(),
            effort: agents_core::agent::Effort::Medium,
        },
        master_key: MasterKey::from_bytes(&[9u8; 32]).unwrap(),
        key_validator: Arc::new(FakeKeyValidator),
        gdrive_enabled: false,
        gcal_enabled: false,
        github: None,
        image_platform_key: false,
        google: None,
        line: None,
        directory: directory.clone(),
        bot_status: bots.clone(),
        registrar: Arc::new(registrar),
        events: events.clone(),
        clock: clock.clone(),
        egress: egress.clone(),
        scheduler: scheduler.clone(),
        rate_limits: agents_core::config::RateLimitsConfig::default(),
        security_log,
        testing_sessions: false,
        chat: None,
    };
    let h = Harness {
        scheduler,
        router: router(deps),
        store,
        clock,
        bots,
        discord,
        directory,
        events,
        egress,
        dir,
        google: None,
        github: None,
        line_mock: None,
    };
    acc_enable(&h, max);
    (h, special)
}

fn acc_enable(h: &Harness, max: u32) {
    *h.bots.1.lock().unwrap() = Some(SharedBotStatus {
        view: BotStatusView {
            state: BotConnectionState::Connected,
            guilds: vec![],
            last_close: None,
            connected_at: Some("2026-11-10T08:00:00Z".parse().unwrap()),
        },
        max_guilds: max,
        unknown: false,
    });
}

fn acc_left(h: &Harness) -> Vec<String> {
    h.bots.2.lock().unwrap().clone()
}

/// Token exchanges for the install callback (sign-in exchanges excluded).
fn acc_token_requests(h: &Harness) -> usize {
    h.discord
        .token_requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.contains("install%2Fcallback"))
        .count()
}

async fn acc_claims(h: &Harness, ws: TenantId) -> Vec<String> {
    h.store
        .tenant(ws)
        .guild_claims()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.guild_id)
        .collect()
}

async fn acc_claim(h: &Harness, ws: TenantId, guild: &str, name: &str, user: &str) {
    let r = h
        .store
        .tenant(ws)
        .claim_guild(guild, name, user, 1000, 20)
        .await
        .unwrap();
    assert_eq!(r, ClaimOutcome::Claimed);
}

async fn acc_security_dump(h: &Harness) -> String {
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let rows = h
        .store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(1000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap();
    format!("{rows:?}")
}

async fn acc_start(b: &mut Browser, ws: TenantId) -> String {
    let resp = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(
        resp.location().starts_with("https://discord.com/"),
        "{}",
        resp.location()
    );
    let url = url::Url::parse(resp.location()).unwrap();
    url.query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned()
}

fn acc_cb_url(code: &str, state: &str, guild_id: Option<&str>) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    s.append_pair("code", code).append_pair("state", state);
    if let Some(g) = guild_id {
        s.append_pair("guild_id", g);
    }
    s.append_pair("permissions", "309237746752");
    format!("{CB}?{}", s.finish())
}

/// A code the mock exchanges for `guild`.
fn acc_code(h: &Harness, guild: &str, name: &str) -> String {
    let code = format!("install-{}", security::random_token());
    h.discord
        .installs
        .lock()
        .unwrap()
        .insert(code.clone(), (guild.into(), name.into()));
    code
}

async fn acc_finish(h: &Harness, b: &mut Browser, state: &str, guild: &str, name: &str) -> Resp {
    let code = acc_code(h, guild, name);
    b.get(&acc_cb_url(&code, state, Some(guild))).await
}

async fn acc_install(h: &Harness, b: &mut Browser, ws: TenantId, guild: &str, name: &str) -> Resp {
    let state = acc_start(b, ws).await;
    acc_finish(h, b, &state, guild, name).await
}

/// Captures this thread's logs while the returned guards live.
fn acc_logs() -> (LogBuf, tracing::subscriber::DefaultGuard, tracing::Dispatch) {
    let logs = LogBuf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(logs.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    agents_core::testing::ensure_log_capture();
    let guard = tracing::subscriber::set_default(subscriber);
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    (logs, guard, second)
}

fn acc_no_secrets(hay: &str, secrets: &[&str], what: &str) {
    for s in secrets {
        assert!(!hay.contains(s), "{what} contains secret {s:?}:\n{hay}");
    }
}

/// Text (outside tags) of an HTML page.
fn acc_text(body: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in body.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Message keys of the console that appear verbatim as page text (a
/// missing translation renders as its key).
fn acc_raw_keys(body: &str, keys: &BTreeSet<String>) -> Vec<String> {
    let text = acc_text(body);
    keys.iter()
        .filter(|k| k.contains('-'))
        .filter(|k| {
            text.match_indices(k.as_str()).any(|(i, _)| {
                let before = text[..i].chars().next_back();
                let after = text[i + k.len()..].chars().next();
                let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '-');
                !word(before) && !word(after)
            })
        })
        .cloned()
        .collect()
}

/// Whether `s` contains something shaped like a Discord bot token
/// (three base64url segments: >=20 '.' >=5 '.' >=20).
fn acc_token_like(s: &str) -> Option<String> {
    let is_b64 = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let bytes: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if is_b64(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_b64(bytes[i]) {
                i += 1;
            }
            runs.push((start, i));
        } else {
            i += 1;
        }
    }
    for w in runs.windows(3) {
        let (a, b, c) = (w[0], w[1], w[2]);
        if a.1 + 1 == b.0
            && b.1 + 1 == c.0
            && bytes[a.1] == '.'
            && bytes[b.1] == '.'
            && a.1 - a.0 >= 20
            && b.1 - b.0 >= 5
            && c.1 - c.0 >= 20
        {
            return Some(bytes[a.0..c.1].iter().collect());
        }
    }
    None
}

// ----- state binding ---------------------------------------------------------------

#[tokio::test]
async fn acc_state_reuse_after_success_is_refused_without_exchange() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let state = acc_start(&mut b, ws).await;
    let resp = acc_finish(&h, &mut b, &state, GA, "Alpha").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(acc_claims(&h, ws).await, vec![GA.to_owned()]);
    let before = acc_token_requests(&h);

    let resp = acc_finish(&h, &mut b, &state, GB, "Beta").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(acc_claims(&h, ws).await, vec![GA.to_owned()]);
    assert_eq!(
        acc_token_requests(&h),
        before,
        "a used state must not reach Discord"
    );
}

#[tokio::test]
async fn acc_state_belongs_to_the_workspace_it_was_started_for() {
    let (h, _) = acc_harness(90).await;
    let a = h.workspace("Alpha", OWNER).await;
    let bws = h.workspace("Beta", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let state_a = acc_start(&mut b, a).await;
    // The user then switches to B's pages (and even starts B's install).
    assert_eq!(
        b.get(&format!("/console/w/{bws}/servers")).await.status,
        StatusCode::OK
    );
    let state_b = acc_start(&mut b, bws).await;

    let resp = acc_finish(&h, &mut b, &state_a, GA, "G-A").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), format!("/console/w/{a}/setup"));
    assert_eq!(acc_claims(&h, a).await, vec![GA.to_owned()]);
    assert!(acc_claims(&h, bws).await.is_empty());

    let resp = acc_finish(&h, &mut b, &state_b, GB, "G-B").await;
    assert_eq!(resp.location(), format!("/console/w/{bws}/setup"));
    assert_eq!(acc_claims(&h, bws).await, vec![GB.to_owned()]);
    assert_eq!(acc_claims(&h, a).await, vec![GA.to_owned()]);
}

#[tokio::test]
async fn acc_state_with_swapped_tenant_claims_nothing_anywhere() {
    let (h, _) = acc_harness(90).await;
    let a = h.workspace("Alpha", OWNER).await;
    let bws = h.workspace("Beta", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let state = acc_start(&mut b, a).await;
    let (_, rand) = state.split_once('.').expect("state is {tenant}.{random}");
    let forged = format!("{bws}.{rand}");
    let resp = acc_finish(&h, &mut b, &forged, GA, "G").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(acc_claims(&h, a).await.is_empty());
    assert!(acc_claims(&h, bws).await.is_empty());
    assert_eq!(acc_token_requests(&h), 0);
    // A state with garbage in place of the tenant.
    let resp = acc_finish(&h, &mut b, &format!("x.{rand}"), GA, "G").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(acc_claims(&h, a).await.is_empty());
}

#[tokio::test]
async fn acc_state_of_another_users_session_is_refused() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    // The attacker is even a member (admin) of the same workspace.
    h.store
        .tenant(ws)
        .add_member(ADMIN, TenantRole::Admin)
        .await
        .unwrap();
    let mut owner = h.signed_in(OWNER, "Mei").await;
    let mut admin = h.signed_in(ADMIN, "Ken").await;
    let state = acc_start(&mut owner, ws).await;
    let resp = acc_finish(&h, &mut admin, &state, GA, "G").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(acc_claims(&h, ws).await.is_empty());
    assert_eq!(acc_token_requests(&h), 0);

    // And a stranger (not a member at all).
    let state = acc_start(&mut owner, ws).await;
    let mut stranger = h.signed_in(OTHER, "Zed").await;
    let resp = acc_finish(&h, &mut stranger, &state, GA, "G").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(acc_claims(&h, ws).await.is_empty());
}

#[tokio::test]
async fn acc_state_expires_after_ten_minutes() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    // Within ten minutes: accepted.
    let state = acc_start(&mut b, ws).await;
    h.clock.advance(Duration::minutes(9));
    let resp = acc_finish(&h, &mut b, &state, GA, "G").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(acc_claims(&h, ws).await, vec![GA.to_owned()]);
    // Just past ten minutes: refused.
    let state = acc_start(&mut b, ws).await;
    h.clock
        .advance(Duration::minutes(10) + Duration::seconds(1));
    let resp = acc_finish(&h, &mut b, &state, GB, "G").await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(acc_claims(&h, ws).await, vec![GA.to_owned()]);
}

#[tokio::test]
async fn acc_missing_state_or_code_claims_nothing_and_never_calls_discord() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let code = acc_code(&h, GA, "G");
    for path in [
        format!("{CB}?code={code}&guild_id={GA}"),
        format!("{CB}?code={code}&state=&guild_id={GA}"),
        format!("{CB}?code={code}&state={ws}&guild_id={GA}"),
        format!("{CB}?code={code}&state={ws}.&guild_id={GA}"),
        CB.to_owned(),
    ] {
        let resp = b.get(&path).await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{path}");
    }
    assert_eq!(acc_token_requests(&h), 0);
    assert!(acc_claims(&h, ws).await.is_empty());

    // A valid state without a code.
    let state = acc_start(&mut b, ws).await;
    let resp = b.get(&format!("{CB}?state={state}&guild_id={GA}")).await;
    assert_ne!(resp.status, StatusCode::OK);
    assert!(acc_claims(&h, ws).await.is_empty());
    assert_eq!(acc_token_requests(&h), 0);
}

#[tokio::test]
async fn acc_callback_without_session_claims_nothing() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let state = acc_start(&mut b, ws).await;
    let mut anon = h.browser();
    let resp = acc_finish(&h, &mut anon, &state, GA, "G").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(resp.location().starts_with("/console/login"));
    assert!(acc_claims(&h, ws).await.is_empty());
    assert_eq!(acc_token_requests(&h), 0);
    assert!(acc_left(&h).is_empty());
}

// ----- token response trust ----------------------------------------------------------

#[tokio::test]
async fn acc_guild_mismatch_never_claims_or_leaves_the_query_guild() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let rival = h.workspace("Rival", OTHER).await;
    acc_claim(&h, rival, GC, "Rival HQ", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;

    // Response says GB, query says GA (unclaimed).
    let state = acc_start(&mut b, ws).await;
    let code = acc_code(&h, GB, "Real");
    let resp = b.get(&acc_cb_url(&code, &state, Some(GA))).await;
    assert!(
        !acc_claims(&h, ws).await.contains(&GA.to_owned()),
        "query guild must never be claimed ({})",
        resp.status
    );
    // Response says GB, query says GC (someone else's).
    let state = acc_start(&mut b, ws).await;
    let code = acc_code(&h, GB, "Real");
    b.get(&acc_cb_url(&code, &state, Some(GC))).await;
    assert!(!acc_claims(&h, ws).await.contains(&GC.to_owned()));
    assert_eq!(acc_claims(&h, rival).await, vec![GC.to_owned()]);
    let left = acc_left(&h);
    assert!(!left.contains(&GA.to_owned()), "{left:?}");
    assert!(!left.contains(&GC.to_owned()), "{left:?}");
    // If anything was claimed, it can only be the response guild.
    for g in acc_claims(&h, ws).await {
        assert_eq!(g, GB);
    }
}

#[tokio::test]
async fn acc_token_response_without_guild_claims_nothing() {
    let (logs, _g, _d) = acc_logs();
    let (h, special) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let state = acc_start(&mut b, ws).await;
    let code = "noguild-code-7f3a9";
    let access = "noguild-access-Qw8zLp2";
    special.lock().unwrap().insert(
        code.into(),
        (
            200,
            format!(
                "{{\"access_token\":\"{access}\",\"token_type\":\"Bearer\",\"scope\":\"bot applications.commands\"}}"
            ),
        ),
    );
    let resp = b.get(&acc_cb_url(code, &state, Some(GA))).await;
    assert!(acc_claims(&h, ws).await.is_empty());
    assert!(h.store.tenant(ws).guilds().await.unwrap().is_empty());
    let mut hay = resp.body.clone();
    if resp.status == StatusCode::SEE_OTHER {
        hay.push_str(&b.get(resp.location()).await.body);
    }
    acc_no_secrets(&hay, &[access, CLIENT_SECRET], "response");
    acc_no_secrets(&logs.text(), &[access, CLIENT_SECRET, code], "logs");
    acc_no_secrets(
        &acc_security_dump(&h).await,
        &[access, CLIENT_SECRET, code],
        "security events",
    );
}

#[tokio::test]
async fn acc_token_response_with_invalid_guild_id_claims_nothing() {
    let (h, special) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    for (i, id) in ["../../x", "", "12ab", "1' OR '1'='1"].iter().enumerate() {
        let state = acc_start(&mut b, ws).await;
        let code = format!("badguild-{i}");
        let body = serde_json::json!({
            "access_token": "x", "token_type": "Bearer",
            "guild": {"id": id, "name": "Evil"}
        })
        .to_string();
        special.lock().unwrap().insert(code.clone(), (200, body));
        b.get(&acc_cb_url(&code, &state, Some(id))).await;
    }
    assert!(acc_claims(&h, ws).await.is_empty());
}

#[tokio::test]
async fn acc_token_endpoint_error_claims_nothing_and_leaks_nothing() {
    let (logs, _g, _d) = acc_logs();
    let (h, special) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    for (status, code) in [(400u16, "errcode-400-Hk2"), (500, "errcode-500-Jm4")] {
        let access = format!("leaky-access-{code}");
        // A hostile/odd error body echoing the request: whatever is
        // logged or shown must not carry it.
        special.lock().unwrap().insert(
            code.into(),
            (
                status,
                format!(
                    "{{\"error\":\"invalid_grant\",\"error_description\":\"code {code} client_secret {CLIENT_SECRET} access {access}\"}}"
                ),
            ),
        );
        let state = acc_start(&mut b, ws).await;
        let resp = b.get(&acc_cb_url(code, &state, Some(GA))).await;
        assert!(acc_claims(&h, ws).await.is_empty());
        let mut hay = format!("{:?}{}", resp.headers, resp.body);
        if resp.status == StatusCode::SEE_OTHER {
            assert_eq!(resp.location(), format!("/console/w/{ws}/servers"));
            let page = b.get(resp.location()).await;
            assert!(has(
                &page.body,
                &Tr::new(Lang::En).t("servers-flash-install-discord")
            ));
            hay.push_str(&page.body);
        }
        acc_no_secrets(&hay, &[CLIENT_SECRET, code, &access], "response/flash");
        acc_no_secrets(&logs.text(), &[CLIENT_SECRET, code, &access], "logs");
    }
    acc_no_secrets(
        &acc_security_dump(&h).await,
        &[CLIENT_SECRET, "errcode-", "leaky-access-"],
        "security events",
    );
    assert!(h.store.tenant(ws).guilds().await.unwrap().is_empty());
}

#[tokio::test]
async fn acc_successful_install_leaks_no_secret() {
    let (logs, _g, _d) = acc_logs();
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let state = acc_start(&mut b, ws).await;
    let code = acc_code(&h, GA, "Acme HQ");
    let resp = b.get(&acc_cb_url(&code, &state, Some(GA))).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(acc_claims(&h, ws).await, vec![GA.to_owned()]);
    let page = b.get(resp.location()).await;
    let access = format!("install-access-{code}");
    let hay = format!("{:?}{}{}", resp.headers, resp.body, page.body);
    acc_no_secrets(&hay, &[CLIENT_SECRET, &access], "pages");
    acc_no_secrets(&logs.text(), &[CLIENT_SECRET, &code, &access], "logs");
    acc_no_secrets(
        &acc_security_dump(&h).await,
        &[CLIENT_SECRET, &code, &access],
        "security events",
    );
    // The authorize redirect never carries the client secret either.
    let r = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert!(!r.location().contains(CLIENT_SECRET));
}

// ----- cross-tenant --------------------------------------------------------------------

#[tokio::test]
async fn acc_cross_tenant_install_release_and_dm_are_refused() {
    let (h, _) = acc_harness(90).await;
    let a = h.workspace("Alpha", OWNER).await;
    let bws = h.workspace("Beta", OTHER).await;
    acc_claim(&h, a, GA, "Alpha HQ", OWNER).await;
    acc_claim(&h, bws, GB, "Beta HQ", OTHER).await;
    // A second shared workspace of OWNER so the DM selector exists.
    let a2 = h.workspace("Alpha Two", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;

    // Install for B's workspace.
    let resp = b.get(&format!("/console/w/{bws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert!(!resp.location().contains("discord.com"));

    let csrf = b.get(&format!("/console/w/{a}/servers")).await.csrf();
    // B's guild through A's URL.
    let p = format!("/console/w/{a}/servers/{GB}/remove");
    assert_eq!(b.get(&p).await.status, StatusCode::NOT_FOUND);
    let resp = b.post(&p, &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND, "{}", resp.body);
    // B's guild through B's URL.
    let p = format!("/console/w/{bws}/servers/{GB}/remove");
    assert_eq!(b.get(&p).await.status, StatusCode::NOT_FOUND);
    let resp = b.post(&p, &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    // A's guild through B's URL.
    let p = format!("/console/w/{bws}/servers/{GA}/remove");
    let resp = b.post(&p, &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert_eq!(acc_claims(&h, bws).await, vec![GB.to_owned()]);
    assert_eq!(acc_claims(&h, a).await, vec![GA.to_owned()]);
    assert!(acc_left(&h).is_empty());

    // DM workspace = B.
    let page = b.get("/console/workspaces").await;
    assert!(page.body.contains(&format!("<option value=\"{a2}\"")));
    assert!(!page.body.contains(&format!("value=\"{bws}\"")));
    let bs = bws.to_string();
    b.post(
        "/console/workspaces/dm",
        &page.csrf(),
        &[("workspace", &bs)],
    )
    .await;
    assert_eq!(h.store.operator().dm_workspace(OWNER).await.unwrap(), None);
    assert_eq!(h.store.operator().dm_workspace(OTHER).await.unwrap(), None);

    let dump = acc_security_dump(&h).await;
    assert!(!dump.contains("GuildRemoved"), "{dump}");
}

#[tokio::test]
async fn acc_dm_workspace_refuses_own_mode_and_suspended_workspaces() {
    let (h, _) = acc_harness(90).await;
    let a = h.workspace("Alpha", OWNER).await;
    let _b2 = h.workspace("Beta", OWNER).await;
    let own = h.workspace("Own", OWNER).await;
    let susp = h.workspace("Frozen", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let token = bot_token("dmX1");
    h.discord_bot(&token, "130000000000000077", "own-bot", true);
    let csrf = b.get(&format!("/console/w/{own}/bot")).await.csrf();
    let r = b
        .post(
            &format!("/console/w/{own}/bot"),
            &csrf,
            &[("token", &token)],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    h.store.operator().suspend(susp).await.unwrap();

    let page = b.get("/console/workspaces").await;
    assert!(page.body.contains(&format!("<option value=\"{a}\"")));
    assert!(!page.body.contains(&format!("value=\"{own}\"")));
    assert!(!page.body.contains(&format!("value=\"{susp}\"")));
    let csrf = page.csrf();
    for ws in [own, susp] {
        let s = ws.to_string();
        b.post("/console/workspaces/dm", &csrf, &[("workspace", &s)])
            .await;
        assert_eq!(
            h.store.operator().dm_workspace(OWNER).await.unwrap(),
            None,
            "{ws}"
        );
    }
}

#[tokio::test]
async fn acc_taken_by_other_never_names_the_other_workspace() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let rival = h.workspace("Secret Rival Co", OTHER).await;
    acc_claim(&h, rival, GA, "Rival Internal Name", OTHER).await;
    for (lang, key) in [("en", Lang::En), ("zh-TW", Lang::ZhHant), ("ja", Lang::Ja)] {
        let mut b = h.signed_in(OWNER, "Mei").await;
        b.accept_language = Some(lang.into());
        let resp = acc_install(&h, &mut b, ws, GA, "Shared HQ").await;
        let mut body = resp.body.clone();
        if resp.status == StatusCode::SEE_OTHER {
            body.push_str(&b.get(resp.location()).await.body);
        }
        assert!(
            has(&body, &Tr::new(key).t("servers-flash-install-taken")),
            "{lang}"
        );
        for leak in [
            "Secret Rival Co",
            &rival.to_string(),
            OTHER,
            "Rival Internal Name",
        ] {
            assert!(!body.contains(leak), "{lang}: page leaks {leak}");
        }
    }
    assert_eq!(acc_claims(&h, rival).await, vec![GA.to_owned()]);
    assert!(acc_claims(&h, ws).await.is_empty());
}

// ----- CSRF ----------------------------------------------------------------------------

#[tokio::test]
async fn acc_release_and_dm_require_csrf() {
    let (h, _) = acc_harness(90).await;
    let a = h.workspace("Alpha", OWNER).await;
    let a2 = h.workspace("Alpha Two", OWNER).await;
    acc_claim(&h, a, GA, "Alpha HQ", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let mut other_session = h.signed_in(OWNER, "Mei").await;
    let foreign_csrf = other_session
        .get(&format!("/console/w/{a}/servers"))
        .await
        .csrf();
    let path = format!("/console/w/{a}/servers/{GA}/remove");
    let good = b.get(&path).await.csrf();

    let r = b.post_raw(&path, &[], Some(ORIGIN)).await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    let r = b.post(&path, "not-the-token", &[]).await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    let r = b.post(&path, &foreign_csrf, &[]).await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    let r = b
        .post_raw(&path, &[("csrf", &good)], Some("https://evil.example"))
        .await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(acc_claims(&h, a).await, vec![GA.to_owned()]);
    assert!(acc_left(&h).is_empty());

    let s = a2.to_string();
    let r = b
        .post("/console/workspaces/dm", "wrong", &[("workspace", &s)])
        .await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    let r = b
        .post(
            "/console/workspaces/dm",
            &foreign_csrf,
            &[("workspace", &s)],
        )
        .await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    let r = b
        .post_raw(
            "/console/workspaces/dm",
            &[("csrf", &good), ("workspace", &s)],
            Some("https://evil.example"),
        )
        .await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(h.store.operator().dm_workspace(OWNER).await.unwrap(), None);

    // With the right token both work.
    assert_eq!(
        b.post(&path, &good, &[]).await.status,
        StatusCode::SEE_OTHER
    );
    assert!(acc_claims(&h, a).await.is_empty());
    let r = b
        .post("/console/workspaces/dm", &good, &[("workspace", &s)])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        h.store.operator().dm_workspace(OWNER).await.unwrap(),
        Some(a2)
    );
}

// ----- own mode ------------------------------------------------------------------------

#[tokio::test]
async fn acc_own_mode_workspace_has_no_shared_pages() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    // An install started while still shared...
    let state = acc_start(&mut b, ws).await;
    let token = bot_token("own7");
    h.discord_bot(&token, "130000000000000099", "own-bot", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let r = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // ...cannot complete after switching to an own bot.
    acc_finish(&h, &mut b, &state, GA, "G").await;
    assert!(acc_claims(&h, ws).await.is_empty());
    assert!(h.store.tenant(ws).guilds().await.unwrap().is_empty());

    let r = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    assert!(!r.body.contains("oauth2/authorize"));
    let servers = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(servers.body.contains("id=\"guild_id\""));
    assert!(!servers.body.contains("/discord/install"));
    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(!setup.body.contains("/discord/install"));
    assert!(
        has(
            &setup.body,
            &Tr::new(Lang::En).n2("setup-progress", "done", 1, "total", 6)
        ) || has(
            &setup.body,
            &Tr::new(Lang::En).n2("setup-progress", "done", 2, "total", 6)
        )
    );
    let bot = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(!has(&bot.body, &Tr::new(Lang::En).t("bot-mode-shared")));
}

// ----- capacity ------------------------------------------------------------------------

#[tokio::test]
async fn acc_capacity_full_then_released() {
    let (h, _) = acc_harness(2).await;
    let ws = h.workspace("Acme", OWNER).await;
    let other = h.workspace("Beta", OTHER).await;
    acc_claim(&h, other, GB, "Beta HQ", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    // One slot left: start, then the slot is taken meanwhile.
    let state = acc_start(&mut b, ws).await;
    acc_claim(&h, other, GC, "Beta Two", OTHER).await;
    let resp = acc_finish(&h, &mut b, &state, GA, "Acme HQ").await;
    assert!(acc_claims(&h, ws).await.is_empty());
    assert_eq!(acc_left(&h), vec![GA.to_owned()]);
    let page = b.get(resp.location()).await;
    assert!(has(
        &page.body,
        &Tr::new(Lang::En).t("servers-flash-install-capacity")
    ));

    // Full: no join anywhere, starting is refused.
    for p in ["servers", "setup"] {
        let page = b.get(&format!("/console/w/{ws}/{p}")).await;
        assert!(!page.body.contains("/discord/install"), "{p}");
    }
    let r = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert!(!r.location().contains("discord.com"));

    // Beta releases one: join is offered again on both pages.
    let mut beta = h.signed_in(OTHER, "Zed").await;
    let path = format!("/console/w/{other}/servers/{GC}/remove");
    let csrf = beta.get(&path).await.csrf();
    assert_eq!(
        beta.post(&path, &csrf, &[]).await.status,
        StatusCode::SEE_OTHER
    );
    for p in ["servers", "setup"] {
        let page = b.get(&format!("/console/w/{ws}/{p}")).await;
        assert!(
            page.body
                .contains(&format!("href=\"/console/w/{ws}/discord/install\"")),
            "{p}"
        );
    }
    let resp = acc_install(&h, &mut b, ws, GD, "Acme HQ").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(acc_claims(&h, ws).await, vec![GD.to_owned()]);
}

// ----- setup guide ---------------------------------------------------------------------

#[tokio::test]
async fn acc_setup_guide_by_mode() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(
        &page.body,
        &tr.n2("setup-progress", "done", 0, "total", 3)
    ));
    let join = page.body.find(&esc(&tr.t("setup-step-join"))).unwrap();
    let agent = page.body.find(&esc(&tr.t("setup-step-agent"))).unwrap();
    let bind = page.body.find(&esc(&tr.t("setup-step-bind"))).unwrap();
    assert!(join < agent && agent < bind, "order join < agent < bind");
    for k in [
        "setup-step-token",
        "setup-step-intent",
        "setup-step-invite",
        "setup-step-allow",
    ] {
        assert!(!has(&page.body, &tr.t(k)), "{k}");
    }
    // Step 1 done from server-side data alone (no live guild report).
    acc_claim(&h, ws, GA, "Acme HQ", OWNER).await;
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(
        &page.body,
        &tr.n2("setup-progress", "done", 1, "total", 3)
    ));
    // The own-bot guide.
    let own = b.get(&format!("/console/w/{ws}/setup?mode=own")).await;
    assert_eq!(own.status, StatusCode::OK);
    assert!(has(
        &own.body,
        &tr.n2("setup-progress", "done", 0, "total", 6)
    ));
    assert!(has(&own.body, &tr.t("setup-step-token")));
    assert!(has(&own.body, &tr.t("setup-step-intent")));
}

// ----- no token on any page ----------------------------------------------------------------

#[tokio::test]
async fn acc_no_token_like_string_on_any_console_page() {
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let ws2 = h.workspace("Second", OWNER).await;
    acc_claim(&h, ws, GA, "Acme HQ", OWNER).await;
    h.bots
        .1
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .view
        .guilds
        .push(BotGuild {
            id: GA.into(),
            name: "Acme HQ".into(),
        });
    // Another workspace of the same user with its own bot token.
    let own = h.workspace("Own", OWNER).await;
    let token = bot_token("tK9z");
    h.discord_bot(&token, "130000000000000055", "own-bot", true);
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{own}/bot")).await.csrf();
    b.post(
        &format!("/console/w/{own}/bot"),
        &csrf,
        &[("token", &token)],
    )
    .await;
    // A realistic-looking Discord bot token shape.
    let discord_shaped = "MTA4NzY1NDMyMTA5ODc2NTQzMg.GhIjKl.abcdefghijklmnopqrstuvwxyz0123456789AB";
    assert!(acc_token_like(discord_shaped).is_some());

    for p in [
        "/console/workspaces".to_owned(),
        format!("/console/w/{ws}"),
        format!("/console/w/{ws}/bot"),
        format!("/console/w/{ws}/servers"),
        format!("/console/w/{ws}/servers/{GA}/remove"),
        format!("/console/w/{ws}/setup"),
        format!("/console/w/{ws}/setup?mode=own"),
        format!("/console/w/{ws}/settings"),
        format!("/console/w/{ws2}/bot"),
        format!("/console/w/{ws2}/setup"),
        format!("/console/w/{ws}/search?q=bot"),
        format!("/console/w/{ws}/search.json?q=discord"),
    ] {
        let r = b.get(&p).await;
        assert!(r.status.is_success(), "{p}: {} {}", r.status, r.location());
        assert!(
            !r.body.contains(&token),
            "{p} leaks another workspace's token"
        );
        assert!(!r.body.contains("MTA4"), "{p} has a token prefix");
        assert!(!r.body.contains(CLIENT_SECRET), "{p} has the client secret");
        assert_eq!(acc_token_like(&r.body), None, "{p}");
    }
}

// ----- i18n -------------------------------------------------------------------------------

#[tokio::test]
async fn acc_new_pages_render_in_all_locales_without_raw_keys() {
    let (logs, _g, _d) = acc_logs();
    let keys: BTreeSet<String> = ftl_messages(&locale_file("en")).into_keys().collect();
    let (h, _) = acc_harness(90).await;
    let ws = h.workspace("Acme", OWNER).await;
    let ws2 = h.workspace("Acme Two", OWNER).await;
    acc_claim(&h, ws, GA, "Acme HQ", OWNER).await;

    for (lang, code) in [("en", "en"), ("zh-TW", "zh-Hant"), ("ja", "ja")] {
        let mut b = h.signed_in(OWNER, "Mei").await;
        b.accept_language = Some(lang.into());
        let mut pages = vec![
            "/console/workspaces".to_owned(),
            format!("/console/w/{ws}"),
            format!("/console/w/{ws}/servers"),
            format!("/console/w/{ws}/servers/{GA}/remove"),
            format!("/console/w/{ws}/bot"),
            format!("/console/w/{ws}/setup"),
            format!("/console/w/{ws}/setup?mode=own"),
        ];
        // Callback error page.
        pages.push(format!("{CB}?code=x&state={ws}.nope"));
        for p in &pages {
            let r = b.get(p).await;
            assert!(
                r.status.is_success() || r.status == StatusCode::BAD_REQUEST,
                "{lang} {p}: {}",
                r.status
            );
            assert!(
                r.body.contains(&format!("lang=\"{code}\""))
                    || r.body.contains(&format!("lang=\"{lang}\"")),
                "{lang} {p}: html lang"
            );
            let raw = acc_raw_keys(&r.body, &keys);
            assert!(raw.is_empty(), "{lang} {p}: raw keys {raw:?}");
        }
        // Flash messages of the install flow.
        let resp = acc_install(&h, &mut b, ws, GA, "Acme HQ").await;
        let page = b.get(resp.location()).await;
        let raw = acc_raw_keys(&page.body, &keys);
        assert!(raw.is_empty(), "{lang} flash: {raw:?}");
        // Capacity-full pages.
        acc_enable(&h, 1);
        for p in ["servers", "setup"] {
            let r = b.get(&format!("/console/w/{ws2}/{p}")).await;
            let raw = acc_raw_keys(&r.body, &keys);
            assert!(raw.is_empty(), "{lang} full {p}: {raw:?}");
        }
        acc_enable(&h, 90);
    }
    let l = logs.text();
    assert!(!l.contains("missing console translation"), "{l}");
}

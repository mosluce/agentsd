//! Dev preview of the tenant console with seeded fake data and no Discord
//! (UX review, task 7.8; see `docs/console-ux/review.md`).
//!
//! ```text
//! cargo run -p agents-web --example console_preview [-- --port 8091]
//! ```
//!
//! Serves the real [`console::router`] on `127.0.0.1` with an in-memory
//! store, a fake bot supervisor and a fake token registrar. Seven
//! workspaces cover the states the UX design defines (onboarding 3/6,
//! ready with quota 82 %, quota exhausted, suspended, invalid token, intent
//! missing, empty).
//!
//! Sign-in without Discord exists **only in this example**: requests under
//! `/_preview/{persona}/{lang}/...` are rewritten to `/console/...` with a
//! seeded session cookie and the language cookie injected, so a headless
//! browser can screenshot any page with a plain URL. `persona` is `owner`
//! (Mei, member of every workspace), `admin` (Ken, admin of Acme Studio) or
//! `anon` (signed out). `/_preview/{persona}/{lang}/post/console/...?a=b`
//! sends the query as a same-origin form POST with the session's CSRF
//! token, to render validation errors and flash messages; a 303 response is
//! redirected back under the preview prefix. The production router has no
//! such route.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_channel_discord::{
    BotConnectionState, BotGuild, BotStatusView, RegisterError, RegisteredBot,
};
use agents_core::agent::Effort;
use agents_core::config::TenantsConfig;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, ResourceLimits, RunId, TenantId, TenantRole};
use agents_store::AgentDefinition;
use agents_store::usage::UsageRecord;
use agents_store::{
    BotStatus, LineCodeKind, MasterKey, NewBot, SecretString, SkillEditMode, Store, StoreError,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::console::{
    self, BotRegistration, BotStatusSource, ConsoleDeps, ConsoleEvent, DiscordOAuth, ModelFamily,
    ModelOption, ModelPrice, SystemClock, TenantEventSink, security,
};
use async_trait::async_trait;
use axum::ServiceExt as _;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{Duration, Utc};
use tower::Layer;

const OWNER: &str = "100000000000000001";
const ADMIN: &str = "100000000000000002";
const PENDING: &str = "100000000000000003";

/// Fixed workspace ids, so preview URLs are stable.
const ONBOARDING: &str = "00000000-0000-4000-8000-000000000101";
const ACME: &str = "00000000-0000-4000-8000-000000000102";
const QUOTA_OUT: &str = "00000000-0000-4000-8000-000000000103";
const SUSPENDED: &str = "00000000-0000-4000-8000-000000000104";
const BOT_INVALID: &str = "00000000-0000-4000-8000-000000000105";
const INTENT: &str = "00000000-0000-4000-8000-000000000106";
const EMPTY: &str = "00000000-0000-4000-8000-000000000107";

#[derive(Default)]
struct FakeBots(Mutex<HashMap<TenantId, BotStatusView>>);

impl BotStatusSource for FakeBots {
    fn status(&self, tenant: TenantId) -> BotStatusView {
        self.0
            .lock()
            .expect("fake bot lock")
            .get(&tenant)
            .cloned()
            .unwrap_or(BotStatusView {
                state: BotConnectionState::NotRegistered,
                guilds: vec![],
                last_close: None,
                connected_at: None,
            })
    }
}

/// Never stores a token: short input gets the format error (like the real
/// registrar's pre-check), anything else Discord's refusal.
/// Fake provider check: keys containing `BAD` are rejected, containing
/// `DOWN` cannot be checked; everything else is valid.
pub struct FakeKeyValidator;

/// Google Calendar for the preview (gcal-multi-calendar): Acme's `writer`
/// is connected with two calendars, `research-assistant` was disconnected but keeps
/// one, `ops` is connected without any calendar yet; every other agent is
/// not connected. Changes are kept in memory. Drive is not offered.
#[derive(Default)]
struct PreviewGoogle(Mutex<HashMap<String, (bool, Vec<console::CalendarEntry>)>>);

impl PreviewGoogle {
    fn seeded() -> Self {
        let cal = |id: &str, name: &str, is_default: bool| console::CalendarEntry {
            calendar_id: format!("{id}@group.calendar.google.com"),
            name: name.into(),
            is_default,
        };
        let mut m = HashMap::new();
        m.insert(
            "writer".to_owned(),
            (
                true,
                vec![
                    cal("c1", "oh my agent · Writer", true),
                    cal("c2", "專案 X", false),
                ],
            ),
        );
        m.insert(
            "research-assistant".to_owned(),
            (false, vec![cal("c3", "Research notes", true)]),
        );
        m.insert("ops".to_owned(), (true, vec![]));
        Self(Mutex::new(m))
    }

    fn edit<T>(
        &self,
        agent: &agents_core::AgentSpec,
        f: impl FnOnce(&mut (bool, Vec<console::CalendarEntry>)) -> T,
    ) -> T {
        let mut m = self.0.lock().expect("preview google lock");
        f(m.entry(agent.id.as_str().to_owned()).or_default())
    }
}

#[async_trait]
impl console::GoogleConnectors for PreviewGoogle {
    fn drive_available(&self) -> bool {
        false
    }
    fn calendar_available(&self) -> bool {
        true
    }
    async fn drive_state(
        &self,
        _: &agents_core::AgentSpec,
        list: &console::DriveListQuery,
    ) -> Result<console::DriveState, console::GoogleError> {
        Ok(list.apply(Vec::new()))
    }
    async fn calendar_state(
        &self,
        agent: &agents_core::AgentSpec,
    ) -> Result<console::CalendarState, console::GoogleError> {
        let enabled = agent.has_connector("gcal");
        Ok(
            self.edit(agent, |(connected, cals)| console::CalendarState {
                enabled,
                connected: *connected,
                calendars: cals.clone(),
            }),
        )
    }
    async fn drive_connect(
        &self,
        _: &agents_core::AgentSpec,
        _: &str,
        _: &str,
    ) -> Result<String, console::GoogleError> {
        Err(console::GoogleError::NotAvailable)
    }
    async fn drive_add_files(
        &self,
        _: &agents_core::AgentSpec,
        _: &str,
        _: &str,
    ) -> Result<String, console::GoogleError> {
        Err(console::GoogleError::NotAvailable)
    }
    async fn drive_remove_files(
        &self,
        _: &agents_core::AgentSpec,
        _: &[String],
    ) -> Result<u64, console::GoogleError> {
        Err(console::GoogleError::NotAvailable)
    }
    async fn drive_disconnect(
        &self,
        _: &agents_core::AgentSpec,
    ) -> Result<console::DriveDisconnected, console::GoogleError> {
        Err(console::GoogleError::NotAvailable)
    }
    async fn calendar_connect(
        &self,
        agent: &agents_core::AgentSpec,
        _: &str,
        return_to: &str,
    ) -> Result<String, console::GoogleError> {
        self.edit(agent, |s| s.0 = true);
        Ok(format!("{return_to}?google=calendar-connected"))
    }
    async fn calendar_rename(
        &self,
        agent: &agents_core::AgentSpec,
        calendar_id: &str,
        name: &str,
    ) -> Result<String, console::GoogleError> {
        self.edit(agent, |(_, cals)| {
            if cals
                .iter()
                .any(|c| c.calendar_id != calendar_id && c.name == name)
            {
                return Err(console::GoogleError::DuplicateName);
            }
            let c = cals
                .iter_mut()
                .find(|c| c.calendar_id == calendar_id)
                .ok_or(console::GoogleError::CalendarNotFound)?;
            c.name = name.to_owned();
            Ok(c.name.clone())
        })
    }
    async fn calendar_set_default(
        &self,
        agent: &agents_core::AgentSpec,
        calendar_id: &str,
    ) -> Result<(), console::GoogleError> {
        self.edit(agent, |(_, cals)| {
            if !cals.iter().any(|c| c.calendar_id == calendar_id) {
                return Err(console::GoogleError::CalendarNotFound);
            }
            for c in cals.iter_mut() {
                c.is_default = c.calendar_id == calendar_id;
            }
            Ok(())
        })
    }
    async fn calendar_remove(
        &self,
        agent: &agents_core::AgentSpec,
        calendar_id: &str,
    ) -> Result<(), console::GoogleError> {
        self.edit(agent, |(_, cals)| {
            let i = cals
                .iter()
                .position(|c| c.calendar_id == calendar_id)
                .ok_or(console::GoogleError::CalendarNotFound)?;
            let was_default = cals.remove(i).is_default;
            if was_default && let Some(first) = cals.first_mut() {
                first.is_default = true;
            }
            Ok(())
        })
    }
    async fn calendar_disconnect(
        &self,
        agent: &agents_core::AgentSpec,
    ) -> Result<bool, console::GoogleError> {
        Ok(self.edit(agent, |s| std::mem::replace(&mut s.0, false)))
    }
}

/// The platform LINE OA of the preview (line-group-skill-edit-mode): the
/// LINE page shows Acme's seeded groups.
struct PreviewLine;

impl console::LineConsole for PreviewLine {
    fn oa_name(&self) -> String {
        "oh my agent".into()
    }
    fn add_friend_url(&self) -> String {
        "https://line.me/R/ti/p/@preview".into()
    }
    fn basic_id(&self) -> Option<String> {
        Some("@preview".into())
    }
    fn group_limits(&self) -> (u32, u32) {
        (100, 10)
    }
    fn wake_departures(&self) {}
}

/// Claims LINE group `id` for `tenant` the way the LINE side does, binds it
/// to `agent` and sets its skill edit mode.
async fn line_group(
    store: &Store,
    tenant: TenantId,
    id: &str,
    name: &str,
    agent: agents_core::AgentKey,
    mode: SkillEditMode,
) {
    let t = store.tenant(tenant);
    let code = t
        .create_line_code(LineCodeKind::Group, OWNER, Utc::now())
        .await
        .expect("line code");
    store
        .operator()
        .redeem_group_code(&code.code, id, name, 100, 10, Utc::now())
        .await
        .expect("claim group");
    t.bind_channel("line", id, agent, OWNER)
        .await
        .expect("bind group");
    t.set_line_group_skill_edits(id, mode)
        .await
        .expect("group mode");
}

#[async_trait::async_trait]
impl agents_web::console::ModelKeyValidator for FakeKeyValidator {
    async fn validate(
        &self,
        _provider: agents_store::KeyProvider,
        key: &str,
    ) -> agents_web::console::KeyValidation {
        use agents_web::console::KeyValidation;
        if key.contains("BAD") {
            KeyValidation::Invalid("the provider rejected the key (HTTP 401)".into())
        } else if key.contains("DOWN") {
            KeyValidation::Unavailable("the provider answered HTTP 503".into())
        } else {
            KeyValidation::Valid
        }
    }
}

struct FakeRegistrar;

#[async_trait]
impl BotRegistration for FakeRegistrar {
    async fn register(&self, _: TenantId, token: &str) -> Result<RegisteredBot, RegisterError> {
        if token.trim().len() < 50 {
            return Err(RegisterError::TokenFormat);
        }
        Err(RegisterError::TokenInvalid)
    }

    async fn recheck(&self, _: TenantId) -> Result<RegisteredBot, RegisterError> {
        Err(RegisterError::DiscordUnavailable)
    }
}

struct LogSink;

#[async_trait]
impl TenantEventSink for LogSink {
    async fn emit(&self, event: ConsoleEvent) -> Result<(), StoreError> {
        println!("console event: {event:?}");
        Ok(())
    }
}

/// A seeded session: the cookie value and its CSRF token.
#[derive(Clone)]
struct PreviewSession {
    cookie: String,
    csrf: String,
}

#[derive(Clone)]
struct Preview {
    origin: String,
    sessions: Arc<HashMap<&'static str, PreviewSession>>,
}

fn tid(s: &str) -> TenantId {
    s.parse().expect("valid tenant id")
}

fn guild(id: &str, name: &str) -> BotGuild {
    BotGuild {
        id: id.into(),
        name: name.into(),
    }
}

fn agent(slug: &str, name: &str, model: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).expect("valid slug"),
        name: name.into(),
        model: model.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: "You are a helpful writing assistant for the Acme Studio team.".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn usage(store: &Store, tenant: TenantId, key: agents_core::AgentKey, calls: u64, cost: u64) {
    let t = store.tenant(tenant);
    let per = cost / calls;
    for i in 0..calls {
        let extra = if i == 0 { cost - per * calls } else { 0 };
        t.record_usage(&UsageRecord {
            agent_key: key,
            conversation_id: None,
            run_id: RunId::new(),
            provider: "bedrock".into(),
            model: "claude-sonnet-5-5".into(),
            input_tokens: 3_100,
            output_tokens: 520,
            cache_creation_tokens: 220,
            cache_read_tokens: 7_600,
            cost_micros: per + extra,
        })
        .await
        .expect("record usage");
    }
}

async fn t_key(
    store: &Store,
    master: &MasterKey,
    tenant: TenantId,
    provider: agents_store::KeyProvider,
    secret: &str,
    invalid: Option<&str>,
) {
    let t = store.tenant(tenant);
    let info = t
        .set_model_key(
            master,
            &agents_store::NewModelKey {
                provider,
                key: SecretString::new(secret.to_owned()),
                created_by: OWNER.to_owned(),
            },
        )
        .await
        .expect("set model key");
    if let Some(reason) = invalid {
        t.set_model_key_status(
            provider,
            info.version,
            agents_store::KeyStatus::Invalid,
            Some(reason),
        )
        .await
        .expect("key status");
    }
}

async fn bot(
    store: &Store,
    key: &MasterKey,
    n: u64,
    tenant: TenantId,
    name: &str,
    status: BotStatus,
) {
    let t = store.tenant(tenant);
    let token = format!("preview-token-{}-{}", tenant, "x".repeat(40));
    t.set_bot(
        key,
        &NewBot {
            application_id: format!("14{:017}", n),
            bot_user_id: format!("13{:017}", n),
            bot_name: name.into(),
            token: SecretString::new(token),
        },
    )
    .await
    .expect("set bot");
    t.set_bot_status(status).await.expect("bot status");
}

async fn seed(store: &Store, directory: &AgentDirectory, bots: &FakeBots) {
    let op = store.operator();
    let accounts = store.accounts();
    let now = Utc::now();
    let key = MasterKey::from_bytes(&[7u8; 32]).expect("master key");
    accounts
        .upsert_discord_person(OWNER, "Mei Chen", "meichen", now)
        .await
        .expect("user");
    accounts
        .upsert_discord_person(ADMIN, "Ken Watanabe-Lindqvist", "ken.wl", now)
        .await
        .expect("user");

    let workspaces = [
        (ONBOARDING, "Onboarding Co"),
        (ACME, "Acme Studio"),
        (QUOTA_OUT, "Quota Out Ltd"),
        (SUSPENDED, "Paused Partners"),
        (BOT_INVALID, "Broken Bot Inc"),
        (INTENT, "Intent Missing GmbH"),
        (
            EMPTY,
            "Empty Workspace with a Rather Long Name for Wrapping",
        ),
    ];
    for (id, name) in workspaces {
        op.ensure_tenant(tid(id), name).await.expect("tenant");
        store
            .tenant(tid(id))
            .add_member(OWNER, TenantRole::Owner)
            .await
            .expect("member");
    }
    let live = |state, guilds: Vec<BotGuild>| BotStatusView {
        state,
        guilds,
        last_close: None,
        connected_at: Some(now - Duration::hours(3)),
    };
    let mut map = HashMap::new();

    // Onboarding 3/6: token, intent and invite done; nothing allowed yet.
    bot(
        store,
        &key,
        1,
        tid(ONBOARDING),
        "Onboarding Helper",
        BotStatus::Active,
    )
    .await;
    map.insert(
        tid(ONBOARDING),
        live(
            BotConnectionState::Connected,
            vec![guild("1100000000000000001", "Onboarding HQ")],
        ),
    );

    // Acme: ready, quota 82 %, a disabled agent, a model that is gone, a
    // deleted agent with usage, admin member, server states and roles.
    let acme = tid(ACME);
    let t = store.tenant(acme);
    bot(store, &key, 2, acme, "Acme Writer Bot", BotStatus::Active).await;
    map.insert(
        acme,
        live(
            BotConnectionState::Connected,
            vec![
                guild("1200000000000000001", "Acme Studio"),
                guild("1200000000000000003", "Acme Partners Lounge — 外部協作"),
            ],
        ),
    );
    t.allow_guild("1200000000000000001").await.expect("guild");
    t.allow_guild("1200000000000000002").await.expect("guild");
    t.add_admin_role("1200000000000000001", "1250000000000000001")
        .await
        .expect("role");
    t.add_member(ADMIN, TenantRole::Admin)
        .await
        .expect("member");
    t.add_member(PENDING, TenantRole::Admin)
        .await
        .expect("member");
    let writer = directory
        .create(acme, agent("writer", "Writer", "claude-sonnet-5-5"))
        .await
        .expect("agent");
    let mut research = agent(
        "research-assistant",
        "Research assistant (long name test)",
        "claude-opus-5-5",
    );
    research.network = NetworkMode::Egress;
    research.effort = Effort::High;
    research.connectors = vec!["gdrive".into()];
    let research = directory.create(acme, research).await.expect("agent");
    let mut ops = agent("ops", "Ops digest", "claude-sonnet-5-5");
    ops.disabled = true;
    let ops = directory.create(acme, ops).await.expect("agent");
    let legacy = directory
        .create(acme, agent("legacy", "Legacy bot", "claude-retired-3"))
        .await
        .expect("agent");
    let old = directory
        .create(acme, agent("old-helper", "Old helper", "claude-sonnet-5-5"))
        .await
        .expect("agent");
    t.bind_channel("discord", "1210000000000000001", writer.key, OWNER)
        .await
        .expect("bind");
    usage(store, acme, writer.key, 40, 21_800_000).await;
    usage(store, acme, research.key, 20, 13_200_000).await;
    usage(store, acme, ops.key, 4, 3_000).await;
    usage(store, acme, legacy.key, 2, 4_000).await;
    usage(store, acme, old.key, 6, 6_000_000).await;
    directory.delete(acme, old.key).await.expect("delete agent");
    let _ = legacy;

    // LINE groups (line-group-skill-edit-mode): owner only, all members,
    // and all members on an agent whose chat skill edits are off.
    line_group(
        store,
        acme,
        "Cpreview0001",
        "業務群",
        writer.key,
        SkillEditMode::OwnerOnly,
    )
    .await;
    line_group(
        store,
        acme,
        "Cpreview0002",
        "門市夥伴",
        writer.key,
        SkillEditMode::Auto,
    )
    .await;
    line_group(
        store,
        acme,
        "Cpreview0003",
        "外包協作",
        research.key,
        SkillEditMode::Auto,
    )
    .await;
    t.set_chat_skill_edits_enabled(research.key, false)
        .await
        .expect("chat skill edits off");

    // Bring-your-own keys: Acme registered an OpenAI key and runs a GPT agent
    // on it; Quota Out Ltd's Anthropic key was rejected during a run.
    t_key(
        store,
        &key,
        acme,
        agents_store::KeyProvider::OpenAi,
        "sk-proj-PREVIEWFAKE0123456789ab12",
        None,
    )
    .await;
    let gpt = directory
        .create(acme, agent("gpt-helper", "GPT helper", "gpt-6.1-sol"))
        .await
        .expect("agent");
    let own = |priced| agents_store::UsageMeta {
        source: agents_store::CredentialSource::Tenant,
        priced,
    };
    for (i, cost) in [4_200_000u64, 3_100_000, 0].into_iter().enumerate() {
        store
            .tenant(acme)
            .record_usage_with(
                &UsageRecord {
                    agent_key: gpt.key,
                    conversation_id: None,
                    run_id: RunId::new(),
                    provider: "openai".into(),
                    model: "gpt-6.1-sol".into(),
                    input_tokens: 5_400,
                    output_tokens: 900,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 2_000,
                    cost_micros: cost,
                },
                own(i != 2),
            )
            .await
            .expect("record usage");
    }
    t_key(
        store,
        &key,
        tid(QUOTA_OUT),
        agents_store::KeyProvider::Anthropic,
        "sk-ant-api03-PREVIEWFAKE0123456789WXYZ",
        Some("the provider rejected the key (HTTP 401)"),
    )
    .await;

    // Quota exhausted.
    let qo = tid(QUOTA_OUT);
    bot(store, &key, 3, qo, "Quota Bot", BotStatus::Active).await;
    map.insert(
        qo,
        live(
            BotConnectionState::Connected,
            vec![guild("1300000000000000001", "Quota Guild")],
        ),
    );
    store
        .tenant(qo)
        .allow_guild("1300000000000000001")
        .await
        .expect("guild");
    let qa = directory
        .create(qo, agent("writer", "Writer", "claude-sonnet-5-5"))
        .await
        .expect("agent");
    store
        .tenant(qo)
        .bind_channel("discord", "1310000000000000001", qa.key, OWNER)
        .await
        .expect("bind");
    op.set_monthly_quota(qo, Some(20_000_000))
        .await
        .expect("quota");
    usage(store, qo, qa.key, 10, 20_400_000).await;

    // Suspended.
    op.suspend(tid(SUSPENDED)).await.expect("suspend");

    // Invalid token.
    bot(
        store,
        &key,
        5,
        tid(BOT_INVALID),
        "Broken Bot",
        BotStatus::Invalid,
    )
    .await;
    map.insert(tid(BOT_INVALID), live(BotConnectionState::Invalid, vec![]));

    // Intent missing.
    bot(
        store,
        &key,
        6,
        tid(INTENT),
        "Silent Bot",
        BotStatus::IntentMissing,
    )
    .await;
    map.insert(tid(INTENT), live(BotConnectionState::IntentMissing, vec![]));
    bots.0.lock().expect("fake bot lock").extend(map);
}

/// Acme's writer: a channel schedule whose last result was delivered, a
/// paused direct-message schedule whose last direct message failed, two
/// pending proposals (a new schedule and a changed cron) and a rejected
/// one in the history.
async fn seed_schedules(
    store: &Store,
    directory: &AgentDirectory,
    scheduler: &agents_scheduler::Scheduler,
) {
    use agents_scheduler::{
        Actor, DecisionSource, ScheduleChange, ScheduleChanges, ScheduleDelivery,
        ScheduleDraftInput,
    };
    use agents_store::{DeliveryStatus, ProposalOrigin, RunStatus};

    let acme = tid(ACME);
    let svc = scheduler.service(acme);
    let writer = AgentId::new("writer").expect("slug");
    let owner = Actor::Member(OWNER.into());
    let channel = ScheduleDelivery::channel("discord", "1210000000000000001");
    let daily = svc
        .create(
            &writer,
            &owner,
            ScheduleDraftInput {
                cron: "0 9 * * 1-5".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "Summarize yesterday's open tasks and list today's deadlines.".into(),
                delivery: channel.clone(),
            },
        )
        .await
        .expect("schedule");
    let weekly = svc
        .create(
            &writer,
            &owner,
            ScheduleDraftInput {
                cron: "0 18 * * 5".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "Draft my weekly report from this week's conversations.".into(),
                delivery: ScheduleDelivery::direct_message("discord", OWNER),
            },
        )
        .await
        .expect("schedule");
    svc.pause_by(&writer, &owner, weekly.id)
        .await
        .expect("pause");
    let t = store.tenant(acme);
    let key = directory.by_slug(acme, &writer).expect("writer").key;
    for (id, delivery) in [
        (daily.id, DeliveryStatus::Delivered),
        (
            weekly.id,
            DeliveryStatus::Failed {
                error: "the recipient does not accept direct messages from the bot".into(),
            },
        ),
    ] {
        let run = t
            .start_run(key, id)
            .await
            .expect("run")
            .expect("schedule exists");
        t.finish_run(key, run, RunStatus::Succeeded, "")
            .await
            .expect("finish");
        t.record_delivery(key, run, &delivery)
            .await
            .expect("delivery");
    }
    let agent = Actor::Agent {
        run_id: "preview-run".into(),
        requester: ADMIN.into(),
    };
    let origin = ProposalOrigin {
        guild_id: Some("1200000000000000001".into()),
        channel_id: Some("1210000000000000001".into()),
        thread_id: Some("1220000000000000001".into()),
        channel_kind: None,
    };
    let rejected = svc
        .propose(
            &writer,
            &agent,
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "*/30 * * * *".into(),
                timezone: "UTC".into(),
                prompt: "Check the build every half hour.".into(),
                delivery: channel.clone(),
            }),
            origin.clone(),
        )
        .await
        .expect("proposal");
    svc.reject(rejected.id, OWNER, DecisionSource::Console)
        .await
        .expect("reject");
    svc.propose(
        &writer,
        &agent,
        ScheduleChange::Create(ScheduleDraftInput {
            cron: "30 8 * * 1".into(),
            timezone: "Asia/Taipei".into(),
            prompt: "Every Monday, list the meetings of the week and what to prepare for each.\nKeep it short.".into(),
            delivery: ScheduleDelivery::direct_message("discord", ADMIN),
        }),
        origin.clone(),
    )
    .await
    .expect("proposal");
    svc.propose(
        &writer,
        &agent,
        ScheduleChange::Update {
            id: daily.id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * 1-5".into()),
                ..ScheduleChanges::default()
            },
        },
        origin,
    )
    .await
    .expect("proposal");
}

/// Acme's writer: skills with a history (skill-direct-apply 3.5): two
/// skills the owner added in the console, a change Ken made in a Discord
/// thread, a skill taught in a LINE group, one taught in chat and deleted
/// in the console, and a restore, so the timeline, the comparison and the
/// change feed have something to show.
async fn seed_skills(store: &Store, directory: &AgentDirectory) {
    use agents_store::{SkillChangeActor, SkillChatSource, SkillDraft};

    let acme = tid(ACME);
    let ts = store.tenant(acme);
    let key = directory
        .by_slug(acme, &AgentId::new("writer").expect("slug"))
        .expect("writer")
        .key;
    let now = Utc::now();
    let owner = SkillChangeActor::console(OWNER, None, TenantRole::Owner);
    let chat = |channel_kind: &str, channel: &str, thread: Option<&str>, excerpt: &str| {
        SkillChangeActor::chat(
            ADMIN,
            Some("Ken".into()),
            TenantRole::Admin,
            SkillChatSource {
                channel_kind: channel_kind.into(),
                channel_id: Some(channel.into()),
                thread_id: thread.map(Into::into),
                run_id: RunId::new().to_string(),
                source_excerpt: Some(excerpt.into()),
                ..SkillChatSource::default()
            },
        )
    };
    let line_group = chat(
        "line",
        "C4f1e2d3c4b5a69788",
        None,
        "記住：報價單一律附上有效期限 30 天，並註明未稅。",
    );
    let thread = chat(
        "discord",
        "1210000000000000001",
        Some("1310000000000000042"),
        "From now on the weekly report should also list blocked tasks, and skip the word count limit.",
    );
    let report = SkillDraft::new(
        "Weekly report",
        "When writing the Friday status report",
        "Start with the three most important outcomes.\nUse bullet points, one line each.\nKeep it under 200 words.\nEnd with next week's risks.",
    );
    let tone = SkillDraft::new(
        "Customer tone",
        "When replying to customers or drafting customer email",
        "Be warm and direct.\nNever promise a delivery date without checking the schedule.",
    );
    let created = ts
        .create_skill(key, &report, &owner, now - Duration::days(3))
        .await
        .expect("store")
        .expect("valid skill");
    let tone_id = ts
        .create_skill(key, &tone, &owner, now - Duration::days(3))
        .await
        .expect("store")
        .expect("valid skill")
        .skill
        .id;
    ts.update_skill(
        key,
        created.skill.id,
        &SkillDraft::new(
            "Weekly report",
            "When writing the Friday status report",
            "Start with the three most important outcomes.\nUse bullet points, one line each.\nList blocked tasks with who can unblock them.\nEnd with next week's risks.",
        ),
        &thread,
        now - Duration::days(2),
    )
    .await
    .expect("store")
    .expect("valid skill");
    ts.update_skill(
        key,
        tone_id,
        &SkillDraft::new(
            "Customer tone",
            "When replying to customers or drafting customer email",
            "Be warm and direct.\nNever promise a delivery date without checking the schedule.\nSign off with the team name.",
        ),
        &owner,
        now - Duration::hours(20),
    )
    .await
    .expect("store")
    .expect("valid skill");
    ts.create_skill(
        key,
        &SkillDraft::new(
            "報價單格式",
            "製作或修改報價單時",
            "報價單一律附上有效期限 30 天。\n金額註明未稅。\n付款條件寫在最後一段。",
        ),
        &line_group,
        now - Duration::hours(5),
    )
    .await
    .expect("store")
    .expect("valid skill");
    let notes = ts
        .create_skill(
            key,
            &SkillDraft::new(
                "Meeting notes",
                "When summarizing a meeting",
                "List decisions first, then action items with owners and due dates.",
            ),
            &thread,
            now - Duration::hours(4),
        )
        .await
        .expect("store")
        .expect("valid skill");
    ts.delete_skill(key, notes.skill.id, &owner, now - Duration::hours(3))
        .await
        .expect("store")
        .expect("deleted");
    // The owner put the weekly report back the way it was.
    ts.restore_skill(key, created.revision.id, &owner, now - Duration::hours(2))
        .await
        .expect("store")
        .expect("restored");
}

async fn seed_session(store: &Store, user: &str) -> PreviewSession {
    let cookie = security::random_token();
    let csrf = security::random_token();
    let now = Utc::now();
    store
        .console()
        .create_session(
            &security::sha256(cookie.as_bytes()),
            user,
            &csrf,
            now,
            now + Duration::days(7),
        )
        .await
        .expect("session");
    PreviewSession { cookie, csrf }
}

/// Rewrites `/_preview/{persona}/{lang}/[post/]console/...` (see the module
/// docs). Everything else passes through unchanged.
async fn preview_layer(
    axum::extract::State(p): axum::extract::State<Preview>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_owned();
    let Some(rest) = path.strip_prefix("/_preview/") else {
        return next.run(req).await;
    };
    let mut parts = rest.splitn(3, '/');
    let (Some(persona), Some(lang), Some(tail)) = (parts.next(), parts.next(), parts.next()) else {
        return (StatusCode::NOT_FOUND, "preview: bad path").into_response();
    };
    let (post, tail) = match tail.strip_prefix("post/") {
        Some(t) => (true, t),
        None => (false, tail),
    };
    let prefix = format!("/_preview/{persona}/{lang}");
    let session = p.sessions.get(persona).cloned();
    if persona != "anon" && session.is_none() {
        return (StatusCode::NOT_FOUND, "preview: unknown persona").into_response();
    }
    let mut cookies = format!("lang={lang}");
    if let Some(s) = &session {
        cookies.push_str(&format!("; {}={}", security::SESSION_COOKIE, s.cookie));
    }
    let query = req.uri().query().map(str::to_owned);
    let (mut parts, _) = req.into_parts();
    let target = if post {
        format!("/{tail}")
    } else {
        match &query {
            Some(q) => format!("/{tail}?{q}"),
            None => format!("/{tail}"),
        }
    };
    parts.uri = target
        .parse::<Uri>()
        .unwrap_or_else(|_| Uri::from_static("/console"));
    parts.headers.remove(header::COOKIE);
    if let Ok(v) = HeaderValue::from_str(&cookies) {
        parts.headers.insert(header::COOKIE, v);
    }
    let body = if post {
        parts.method = Method::POST;
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        if let Some(s) = &session {
            form.append_pair("csrf", &s.csrf);
        }
        for (k, v) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            form.append_pair(&k, &v);
        }
        if let Ok(v) = HeaderValue::from_str(&p.origin) {
            parts.headers.insert(header::ORIGIN, v);
        }
        parts.headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        Body::from(form.finish())
    } else {
        Body::empty()
    };
    let mut resp = next.run(Request::from_parts(parts, body)).await;
    // Keep redirects inside the preview so the browser stays signed in.
    if let Some(loc) = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        && loc.starts_with("/console")
        && let Ok(v) = HeaderValue::from_str(&format!("{prefix}{loc}"))
    {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .skip_while(|a| a != "--port")
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(8091);
    let origin = format!("http://127.0.0.1:{port}");
    let store = Store::open_in_memory().await.expect("store");
    let data = tempfile::tempdir().expect("temp dir");
    let directory = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: data.path().to_path_buf(),
                default_resources: ResourceLimits::default(),
            },
        )
        .await
        .expect("directory"),
    );
    let bots = Arc::new(FakeBots::default());
    seed(&store, &directory, &bots).await;
    let scheduler = console::standalone::scheduler(
        store.clone(),
        directory.clone(),
        Arc::new(SystemClock),
        agents_scheduler::SchedulerSettings::default(),
    );
    seed_schedules(&store, &directory, &scheduler).await;
    seed_skills(&store, &directory).await;
    let mut sessions = HashMap::new();
    sessions.insert("owner", seed_session(&store, OWNER).await);
    sessions.insert("admin", seed_session(&store, ADMIN).await);

    let deps = ConsoleDeps {
        store: store.clone(),
        public_url: origin.parse().expect("origin url"),
        oauth: DiscordOAuth::new("preview-client", SecretString::new("preview-secret")),
        line_login: None,
        support_url: Some("https://support.example.com/agents".into()),
        tenants: TenantsConfig {
            max_resources: ResourceLimits {
                cpus: 2.0,
                memory_mb: 4096,
                pids: 1024,
            },
            ..TenantsConfig::default()
        },
        models: vec![
            ModelOption {
                id: "claude-opus-5-5".into(),
                family: ModelFamily::Claude,
                platform_price: Some(ModelPrice {
                    input_per_mtok_micros: 15000000,
                    output_per_mtok_micros: 75000000,
                }),
            },
            ModelOption {
                id: "claude-sonnet-5-5".into(),
                family: ModelFamily::Claude,
                platform_price: Some(ModelPrice {
                    input_per_mtok_micros: 3000000,
                    output_per_mtok_micros: 15000000,
                }),
            },
            ModelOption {
                id: "gpt-6.1-sol".into(),
                family: ModelFamily::OpenAi,
                platform_price: None,
            },
        ],
        platform: agents_core::PlatformModel {
            model: "claude-opus-5-5".into(),
            effort: agents_core::agent::Effort::Medium,
        },
        master_key: MasterKey::from_bytes(&[7u8; 32]).expect("master key"),
        key_validator: Arc::new(FakeKeyValidator),
        gdrive_enabled: true,
        gcal_enabled: true,
        github: None,
        image_platform_key: false,
        google: Some(Arc::new(PreviewGoogle::seeded())),
        line: Some(Arc::new(PreviewLine)),
        directory: directory.clone(),
        bot_status: bots,
        registrar: Arc::new(FakeRegistrar),
        events: Arc::new(LogSink),
        clock: Arc::new(SystemClock),
        egress: Arc::new(agents_core::sandbox::FixedEgressStatus::default()),
        scheduler,
        rate_limits: agents_core::config::RateLimitsConfig::default(),
        security_log: None,
        testing_sessions: false,
        chat: None,
    };
    let preview = Preview {
        origin: origin.clone(),
        sessions: Arc::new(sessions),
    };
    let app =
        axum::middleware::from_fn_with_state(preview, preview_layer).layer(console::router(deps));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind 127.0.0.1");
    println!("console preview on {origin}/_preview/owner/en/console");
    for (name, id) in [
        ("onboarding", ONBOARDING),
        ("acme (ready, quota 82%)", ACME),
        ("quota exhausted", QUOTA_OUT),
        ("suspended", SUSPENDED),
        ("bot invalid", BOT_INVALID),
        ("intent missing", INTENT),
        ("empty", EMPTY),
    ] {
        println!("  {name:<24} /console/w/{id}");
    }
    axum::serve(listener, app.into_make_service())
        .await
        .expect("serve");
}

//! Not a test: an `#[ignore]`d helper that seeds realistic data and writes
//! the rendered console pages to `$SNAPSHOT_DIR` for visual review.
//!
//! ```text
//! SNAPSHOT_DIR=/tmp/snap cargo test -p agents-web dump_pages_for_review -- --ignored
//! ```

use std::path::{Path, PathBuf};

use agents_core::TenantId;
use agents_scheduler::{Actor, ScheduleChange, ScheduleDelivery, ScheduleDraftInput};
use agents_store::{NewSchedule, ProposalOrigin};

use super::*;

const MEMBER: &str = "100000000000000004";
const REQUESTER: &str = "100000000000000009";
const GUILD: &str = "118726354091283746";

/// Agents of the main workspace: slug, name, model, disabled, channel,
/// instructions.
const AGENTS: &[(&str, &str, &str, bool, &str, &str)] = &[
    (
        "weekly-notes",
        "週會助理",
        "claude-sonnet-5-5",
        false,
        "1210000000000000001",
        "整理每週例會的討論重點與待辦事項，以條列方式回覆，並標出負責人與期限。",
    ),
    (
        "billing",
        "帳務小幫手",
        "gpt-6.1-sol",
        false,
        "1210000000000000002",
        "協助核對請款單與發票，金額有出入時列出差異，不要自行修改任何資料。",
    ),
    (
        "design-review",
        "設計稿審閱",
        "claude-opus-5-5",
        false,
        "1210000000000000003",
        "審閱上傳的設計稿，從可讀性、對比與一致性三方面給出具體建議。",
    ),
    (
        "morning",
        "晨報摘要",
        "claude-sonnet-5-5",
        false,
        "1210000000000000004",
        "每天早上彙整昨日頻道中的重要訊息，三到五點即可。",
    ),
    (
        "support-v1",
        "舊版客服",
        "claude-sonnet-5-5",
        true,
        "1210000000000000005",
        "回答客戶關於方案與帳單的常見問題。",
    ),
];

async fn add_agent(h: &Harness, ws: TenantId, a: &(&str, &str, &str, bool, &str, &str)) {
    let (slug, name, model, disabled, channel, instructions) = *a;
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new(slug).unwrap(),
                name: name.into(),
                model: model.into(),
                effort: Default::default(),
                network: Default::default(),
                instructions: instructions.into(),
                connectors: vec![],
                resources: None,
                disabled,
            },
        )
        .await
        .unwrap();
    let key = h.agent(ws, slug).unwrap().key;
    let _ = h
        .store
        .tenant(ws)
        .bind_channel("discord", channel, key, OWNER)
        .await;
}

async fn propose(h: &Harness, ws: TenantId, slug: &str, channel: &str, cron: &str, prompt: &str) {
    let spec = h.agent(ws, slug).unwrap();
    h.scheduler
        .service(ws)
        .propose(
            &spec.id,
            &Actor::Agent {
                run_id: "run-1".into(),
                requester: REQUESTER.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: cron.into(),
                timezone: "Asia/Taipei".into(),
                prompt: prompt.into(),
                delivery: ScheduleDelivery::channel("discord", channel),
            }),
            ProposalOrigin {
                guild_id: Some(GUILD.into()),
                channel_id: Some(channel.into()),
                thread_id: None,
                channel_kind: None,
            },
        )
        .await
        .unwrap();
}

/// Registers and connects a bot for `ws`.
async fn connect_bot(h: &Harness, b: &mut Browser, ws: TenantId, last4: &str, user_id: &str) {
    let token = bot_token(last4);
    h.discord_bot(&token, user_id, "super8-helper", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // Consume the one-time "registered" flash.
    b.get(&format!("/console/w/{ws}/bot")).await;
    h.set_live(
        ws,
        BotConnectionState::Connected,
        &[
            (GUILD, "SUPER 8 Studio"),
            ("109827364501928374", "外包夥伴"),
        ],
    );
}

struct Out(PathBuf);

impl Out {
    fn page(&self, name: &str, resp: &Resp) {
        assert!(
            resp.status.is_success()
                || resp.status == StatusCode::NOT_FOUND
                || resp.status == StatusCode::UNPROCESSABLE_ENTITY,
            "{name}: {} {}",
            resp.status,
            resp.body
        );
        let mut html = resp.body.clone();
        while let Some(start) = html.find("/console/static/console.css") {
            let rest = &html[start..];
            let end = rest.find('"').unwrap_or(rest.len());
            html.replace_range(start..start + end, "console.css");
        }
        std::fs::write(self.0.join(name), html).unwrap();
        println!("wrote {name}");
    }
}

async fn raw(h: &Harness, path: &str) -> Vec<u8> {
    let resp = h
        .router
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{path}");
    axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec()
}

fn with_lang(b: &Browser, lang: Lang) -> Browser {
    let mut b = b.clone();
    b.cookies.insert("lang".into(), lang.code().into());
    b
}

#[tokio::test]
#[ignore = "writes HTML snapshots to $SNAPSHOT_DIR for visual review"]
async fn dump_pages_for_review() {
    let Some(dir) = std::env::var_os("SNAPSHOT_DIR") else {
        eprintln!("SNAPSHOT_DIR not set; nothing to do");
        return;
    };
    let dir = PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = Out(dir.clone());
    dump(&out, &dir).await;
}

async fn dump(out: &Out, dir: &Path) {
    let h = Harness::with_support(Some("mailto:support@example.com")).await;
    // Usage is recorded at the real time; keep the console's clock with it.
    let now = Utc::now();
    h.clock.set(now);

    // ----- static assets ------------------------------------------------------
    let css = String::from_utf8(raw(&h, "/console/static/console.css").await).unwrap();
    let css = css.replace(
        "/console/static/fonts/bricolage-grotesque.woff2",
        "bricolage-grotesque.woff2",
    );
    std::fs::write(dir.join("console.css"), css).unwrap();
    let font = raw(&h, "/console/static/fonts/bricolage-grotesque.woff2").await;
    std::fs::write(dir.join("bricolage-grotesque.woff2"), font).unwrap();

    // ----- public pages -------------------------------------------------------
    // The landing as production shows it (Google, image generation, LINE
    // and the shared bot all on), once without Google, and once without
    // LINE or the shared bot (landing-b1-positioning).
    let full = Harness::with_platform(true, true, true, true).await;
    full.set_shared_bot(Some(BotConnectionState::Connected), 3, 90);
    for (lang, name) in [
        (Lang::En, "landing-en.html"),
        (Lang::ZhHant, "landing-zh.html"),
        (Lang::Ja, "landing-ja.html"),
    ] {
        let mut b = with_lang(&full.browser(), lang);
        out.page(name, &b.get("/").await);
    }
    let no_google = Harness::with_platform(false, false, false, true).await;
    no_google.set_shared_bot(Some(BotConnectionState::Connected), 3, 90);
    let mut b = with_lang(&no_google.browser(), Lang::ZhHant);
    out.page("landing-zh-no-google.html", &b.get("/").await);
    let discord_only = Harness::with_google(true, true).await;
    let mut b = with_lang(&discord_only.browser(), Lang::ZhHant);
    out.page("landing-zh-no-line-own-bot.html", &b.get("/").await);
    let mut anon = with_lang(&h.browser(), Lang::ZhHant);
    out.page("login.html", &anon.get("/console/login").await);

    // ----- main workspace -----------------------------------------------------
    let ws = h.workspace("SUPER 8 Studio", OWNER).await;
    let fresh = h.workspace("新專案工作區", OWNER).await;
    let quota_ws = h.workspace("行銷部試用", OWNER).await;
    let suspended = h.workspace("舊版測試區", OWNER).await;
    h.store
        .tenant(ws)
        .add_member(MEMBER, TenantRole::Admin)
        .await
        .unwrap();
    // Record the admin's and the requester's names as a sign-in would.
    let accounts = h.store.accounts();
    accounts
        .upsert_discord_person(MEMBER, "阿哲", "azhe", now)
        .await
        .unwrap();
    accounts
        .upsert_discord_person(REQUESTER, "小美", "xiaomei", now)
        .await
        .unwrap();

    let signed = h.signed_in(OWNER, "Mos").await;
    let mut b = with_lang(&signed, Lang::ZhHant);

    connect_bot(&h, &mut b, ws, "k9Qx", "130192837465019283").await;
    h.store.tenant(ws).allow_guild(GUILD).await.unwrap();
    for a in AGENTS {
        add_agent(&h, ws, a).await;
    }
    h.store
        .operator()
        .set_monthly_quota(ws, Some(50_000_000))
        .await
        .unwrap();
    let ts = h.store.tenant(ws);
    for (slug, cost, input) in [
        ("weekly-notes", 4_210_000, 182_000),
        ("design-review", 6_830_000, 96_000),
        ("morning", 1_160_000, 54_000),
        ("support-v1", 380_000, 21_000),
    ] {
        let key = h.agent(ws, slug).unwrap().key;
        ts.record_usage(&usage(key, cost, input)).await.unwrap();
    }

    // Schedules across agents.
    for (slug, channel, cron, tz, hours, prompt) in [
        (
            "weekly-notes",
            "1210000000000000001",
            "0 10 * * 1",
            "Asia/Taipei",
            26,
            "整理本週例會的待辦事項並 @ 負責人",
        ),
        (
            "morning",
            "1210000000000000004",
            "30 8 * * 1-5",
            "Asia/Taipei",
            3,
            "彙整昨天各頻道的重要訊息",
        ),
        (
            "design-review",
            "1210000000000000003",
            "0 17 * * 5",
            "Asia/Tokyo",
            50,
            "提醒大家上傳本週設計稿",
        ),
        (
            "weekly-notes",
            "1210000000000000001",
            "0 18 * * 5",
            "Asia/Taipei",
            8,
            "週五下班前列出未完成的待辦",
        ),
        (
            "morning",
            "1210000000000000004",
            "0 9 1 * *",
            "UTC",
            120,
            "上個月的重點回顧",
        ),
    ] {
        let key = h.agent(ws, slug).unwrap().key;
        ts.create_schedule(
            key,
            NewSchedule {
                cron: cron.into(),
                timezone: tz.into(),
                prompt: prompt.into(),
                channel_kind: "discord".into(),
                channel_key: channel.into(),
                next_run_at: now + Duration::hours(hours),
                created_by: OWNER.into(),
            },
        )
        .await
        .unwrap();
    }
    propose(
        &h,
        ws,
        "weekly-notes",
        "1210000000000000001",
        "30 9 * * 1",
        "每週一早上提醒大家更新專案進度表",
    )
    .await;
    propose(
        &h,
        ws,
        "design-review",
        "1210000000000000003",
        "0 14 * * 3",
        "每週三下午彙整設計稿的回饋意見",
    )
    .await;

    out.page("workspaces.html", &b.get("/console/workspaces").await);
    let base = format!("/console/w/{ws}");
    out.page("overview.html", &b.get(&base).await);
    out.page(
        "overview-en.html",
        &with_lang(&signed, Lang::En).get(&base).await,
    );
    out.page(
        "overview-ja.html",
        &with_lang(&signed, Lang::Ja).get(&base).await,
    );
    for (name, path) in [
        ("agents.html", "/agents"),
        ("agents-attention.html", "/agents?filter=attention"),
        // The agent page's four tabs (settings is the agent's own URL).
        ("agent-edit.html", "/agents/weekly-notes"),
        ("agent-tools.html", "/agents/weekly-notes/tools"),
        ("agent-advanced.html", "/agents/weekly-notes/advanced"),
        ("agent-schedules.html", "/agents/design-review/schedules"),
        // The short create form.
        ("agent-new.html", "/agents/new"),
        ("schedule-new.html", "/agents/weekly-notes/schedules/new"),
        ("agent-delete.html", "/agents/support-v1/delete"),
        ("bot.html", "/bot"),
        ("servers.html", "/servers"),
        ("setup.html", "/setup"),
        ("usage.html", "/usage"),
        ("members.html", "/members"),
        ("settings.html", "/settings"),
        ("security.html", "/security"),
        ("not-found.html", "/agents/no-such-agent"),
    ] {
        out.page(name, &b.get(&format!("{base}{path}")).await);
    }

    // ----- fresh workspace: setup checklist, empty agent list --------------------
    out.page(
        "overview-setup.html",
        &b.get(&format!("/console/w/{fresh}")).await,
    );
    out.page(
        "agents-empty.html",
        &b.get(&format!("/console/w/{fresh}/agents")).await,
    );

    // ----- quota exhausted --------------------------------------------------------
    connect_bot(&h, &mut b, quota_ws, "m2Rt", "130192837465019284").await;
    add_agent(&h, quota_ws, &AGENTS[3]).await;
    h.store
        .operator()
        .set_monthly_quota(quota_ws, Some(10_000_000))
        .await
        .unwrap();
    let key = h.agent(quota_ws, "morning").unwrap().key;
    h.store
        .tenant(quota_ws)
        .record_usage(&usage(key, 10_420_000, 410_000))
        .await
        .unwrap();
    out.page(
        "overview-quota.html",
        &b.get(&format!("/console/w/{quota_ws}")).await,
    );

    // ----- on top-up (tenant-quota-topup) ------------------------------------------
    h.store
        .operator()
        .add_quota_entry(quota_ws, 10_000_000, "snapshot")
        .await
        .unwrap();
    out.page(
        "overview-topup.html",
        &b.get(&format!("/console/w/{quota_ws}")).await,
    );
    out.page(
        "usage-topup.html",
        &b.get(&format!("/console/w/{quota_ws}/usage")).await,
    );

    // ----- suspended ----------------------------------------------------------
    h.store.operator().suspend(suspended).await.unwrap();
    out.page(
        "suspended.html",
        &b.get(&format!("/console/w/{suspended}")).await,
    );

    // ----- shared bot mode (shared-discord-bot) ----------------------------------
    let sh = Harness::new().await;
    sh.clock.set(now);
    *sh.bots.1.lock().unwrap() = Some(SharedBotStatus {
        view: BotStatusView {
            state: BotConnectionState::Connected,
            guilds: vec![BotGuild {
                id: GUILD.into(),
                name: "SUPER 8 Studio".into(),
            }],
            last_close: None,
            connected_at: Some(now),
        },
        max_guilds: 90,
        unknown: false,
    });
    let shared_new = sh.workspace("新專案工作區", OWNER).await;
    let shared_ws = sh.workspace("SUPER 8 Studio", OWNER).await;
    sh.store
        .tenant(shared_ws)
        .claim_guild(GUILD, "SUPER 8 Studio", OWNER, 90, 20)
        .await
        .unwrap();
    add_agent(&sh, shared_ws, &AGENTS[0]).await;
    let signed = sh.signed_in(OWNER, "Mos").await;
    let mut b = with_lang(&signed, Lang::ZhHant);
    out.page(
        "shared-setup-new.html",
        &b.get(&format!("/console/w/{shared_new}/setup")).await,
    );
    out.page(
        "shared-servers-empty.html",
        &b.get(&format!("/console/w/{shared_new}/servers")).await,
    );
    let base = format!("/console/w/{shared_ws}");
    for (name, path) in [
        ("shared-overview.html", ""),
        ("shared-bot.html", "/bot"),
        ("shared-servers.html", "/servers"),
        ("shared-setup.html", "/setup"),
        ("shared-setup-own.html", "/setup?mode=own"),
    ] {
        out.page(name, &b.get(&format!("{base}{path}")).await);
    }
    out.page(
        "shared-server-release.html",
        &b.get(&format!("{base}/servers/{GUILD}/remove")).await,
    );
    out.page(
        "shared-workspaces.html",
        &b.get("/console/workspaces").await,
    );
    // Capacity full: the first step points to the own bot.
    sh.bots.1.lock().unwrap().as_mut().unwrap().max_guilds = 1;
    out.page(
        "shared-setup-full.html",
        &b.get(&format!("/console/w/{shared_new}/setup")).await,
    );
    out.page(
        "shared-servers-full.html",
        &b.get(&format!("/console/w/{shared_new}/servers")).await,
    );

    // ----- two-step verification (console-totp-2fa) ----------------------------
    let mh = Harness::new().await;
    let signed = mh.signed_in("100000000000000077", "陳美玲").await;
    let mut b = with_lang(&signed, Lang::ZhHant);
    out.page("account-mfa-off.html", &b.get("/console/account").await);
    let page = b.get("/console/account").await;
    b.post("/console/account/2fa/setup", &page.csrf(), &[])
        .await;
    let pending = b.get("/console/account").await;
    out.page("account-mfa-pending.html", &pending);
    let marker = "data-mfa-secret>";
    let start = pending.body.find(marker).unwrap() + marker.len();
    let secret = agents_store::SecretString::new(
        pending.body[start..start + pending.body[start..].find('<').unwrap()].replace(' ', ""),
    );
    let code =
        agents_store::mfa::totp::code_at(&secret, agents_store::mfa::totp::step_of(mh.clock.now()))
            .unwrap();
    let codes = b
        .post(
            "/console/account/2fa/enable",
            &pending.csrf(),
            &[("code", &code)],
        )
        .await;
    out.page("account-mfa-codes.html", &codes);
    out.page("account-mfa-on.html", &b.get("/console/account").await);
    let mut second = with_lang(&mh.browser(), Lang::ZhHant);
    second.login(&mh, "100000000000000077", "陳美玲").await;
    out.page("mfa-challenge.html", &second.get("/console/2fa").await);
    let page = second.get("/console/2fa").await;
    out.page(
        "mfa-challenge-wrong.html",
        &second
            .post("/console/2fa", &page.csrf(), &[("code", "000000")])
            .await,
    );

    // ----- operator area (console-operator-tools) --------------------------------
    mh.store
        .operators()
        .grant(
            &agents_store::PersonId::from_stored("100000000000000077"),
            mh.clock.now(),
        )
        .await
        .unwrap();
    let acme = mh.workspace("Acme 設計", "100000000000000001").await;
    mh.workspace("北區門市", "100000000000000002").await;
    mh.store
        .operator()
        .add_quota_entry(acme, 25_000_000, "11 月加購 #1234")
        .await
        .unwrap();
    out.page("ops-tenants.html", &b.get("/console/ops").await);
    let page = b.get("/console/ops/invites").await;
    let created = b
        .post(
            "/console/ops/invites",
            &page.csrf(),
            &[("expiry", "7d"), ("note", "給 Acme 設計")],
        )
        .await;
    out.page("ops-invites-created.html", &created);
    out.page(
        "ops-topup.html",
        &b.get(&format!("/console/ops/tenants/{acme}/topup")).await,
    );
}

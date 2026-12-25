//! shared-discord-bot tasks 3.1–3.6: one-click install of the platform
//! shared bot, the servers / bot / setup pages by bot mode, the
//! direct-message workspace selector and search entries.

use std::time::Duration as StdDuration;

use agents_store::{ClaimOutcome, SecurityEvent, SecurityEventFilter, SecurityEventKind};

use super::*;

const G1: &str = "300000000000000001";
const G2: &str = "300000000000000002";
const G3: &str = "300000000000000003";

const CALLBACK: &str = "/console/discord/install/callback";

impl Harness {
    /// Turns the platform shared bot on (connected) with capacity `max`.
    fn enable_shared(&self, max: u32) {
        *self.bots.1.lock().unwrap() = Some(SharedBotStatus {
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

    /// The shared bot is now in `guild` (as GUILD_CREATE would report).
    fn shared_in(&self, guild: &str, name: &str) {
        if let Some(s) = self.bots.1.lock().unwrap().as_mut() {
            s.view.guilds.push(BotGuild {
                id: guild.into(),
                name: name.into(),
            });
        }
    }

    /// Guilds the shared bot was asked to leave if unclaimed.
    fn left(&self) -> Vec<String> {
        self.bots.2.lock().unwrap().clone()
    }

    async fn claims(&self, ws: TenantId) -> Vec<String> {
        self.store
            .tenant(ws)
            .guild_claims()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.guild_id)
            .collect()
    }

    async fn claim(&self, ws: TenantId, guild: &str, name: &str) {
        let r = self
            .store
            .tenant(ws)
            .claim_guild(guild, name, OWNER, 1000, 20)
            .await
            .unwrap();
        assert_eq!(r, ClaimOutcome::Claimed);
    }

    fn shared_events(&self, ws: TenantId) -> usize {
        self.events()
            .iter()
            .filter(|e| **e == ConsoleEvent::SharedGuildsChanged(ws))
            .count()
    }
}

async fn security_events(h: &Harness) -> Vec<SecurityEvent> {
    // Writes run in the background.
    tokio::time::sleep(StdDuration::from_millis(150)).await;
    h.store
        .security_events()
        .query(&SecurityEventFilter {
            limit: Some(1000),
            ..SecurityEventFilter::default()
        })
        .await
        .unwrap()
}

fn en() -> Tr {
    Tr::new(Lang::En)
}

/// Starts the install; returns the authorize redirect's query and state.
async fn start_install(b: &mut Browser, ws: TenantId) -> (HashMap<String, String>, String) {
    let resp = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let url = url::Url::parse(resp.location()).unwrap();
    assert!(resp.location().starts_with(DISCORD_AUTHORIZE_URL));
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let state = q["state"].clone();
    (q, state)
}

/// Discord's redirect back after the user approved `guild`.
async fn finish_install(
    h: &Harness,
    b: &mut Browser,
    state: &str,
    guild: &str,
    name: &str,
    query_guild: Option<&str>,
) -> Resp {
    let code = format!("install-{}", security::random_token());
    h.discord
        .installs
        .lock()
        .unwrap()
        .insert(code.clone(), (guild.into(), name.into()));
    let q = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("code", &code)
        .append_pair("state", state)
        .append_pair("guild_id", query_guild.unwrap_or(guild))
        .append_pair("permissions", "309237746752")
        .finish();
    b.get(&format!("{CALLBACK}?{q}")).await
}

/// A complete install of `guild` for `ws`; returns the callback response.
async fn install(h: &Harness, b: &mut Browser, ws: TenantId, guild: &str, name: &str) -> Resp {
    let (_, state) = start_install(b, ws).await;
    finish_install(h, b, &state, guild, name, None).await
}

/// A shared-bot platform with workspace "Acme" owned by OWNER, signed in.
async fn setup() -> (Harness, Browser, TenantId) {
    let h = Harness::build_with(
        None,
        true,
        false,
        agents_core::config::RateLimitsConfig::default(),
        true,
    )
    .await;
    h.enable_shared(90);
    let ws = h.workspace("Acme", OWNER).await;
    let b = h.signed_in(OWNER, "Mei").await;
    (h, b, ws)
}

// ----- 3.1 one-click install --------------------------------------------------

#[tokio::test]
async fn install_after_finished_setup_returns_to_the_servers_page() {
    let (h, mut b, ws) = setup().await;
    // First server while setup is unfinished: the setup guide.
    let resp = install(&h, &mut b, ws, G1, "Acme HQ").await;
    assert_eq!(resp.location(), format!("/console/w/{ws}/setup"));
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(
        page.body.contains("Acme HQ"),
        "flash shown on the setup guide"
    );
    // Finish setup: an agent and a channel binding.
    let created = create_agent(&mut b, ws, "Writer", "writer").await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    let agents = h.store.tenant(ws).list_agents().await.unwrap();
    let key = agents[0].key;
    h.store
        .tenant(ws)
        .bind_channel("discord", "c1", key, OWNER)
        .await
        .unwrap();
    // A further server: back to the servers page.
    let resp = install(&h, &mut b, ws, "222222222222222222", "Second").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(resp.location(), format!("/console/w/{ws}/servers"));
}

#[tokio::test]
async fn install_success_claims_the_guild_from_the_token_response() {
    let (h, mut b, ws) = setup().await;
    let (q, state) = start_install(&mut b, ws).await;
    assert_eq!(q["client_id"], "client-1");
    assert_eq!(q["scope"], "bot applications.commands");
    assert_eq!(q["permissions"], bot::INVITE_PERMISSIONS.to_string());
    assert_eq!(q["response_type"], "code");
    assert_eq!(
        q["redirect_uri"],
        "https://console.test/console/discord/install/callback"
    );
    assert!(state.starts_with(&format!("{ws}.")));

    let resp = finish_install(&h, &mut b, &state, G1, "Acme HQ", None).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // Setup unfinished (no agent yet): back to the setup guide.
    assert_eq!(resp.location(), format!("/console/w/{ws}/setup"));
    assert_eq!(h.claims(ws).await, vec![G1.to_owned()]);
    let claim = &h.store.tenant(ws).guild_claims().await.unwrap()[0];
    assert_eq!(claim.guild_name, "Acme HQ");
    assert_eq!(claim.claimed_by, OWNER);
    assert_eq!(h.shared_events(ws), 1);
    assert!(h.left().is_empty());
    // The client secret went to Discord; the access token is stored nowhere.
    let req = h
        .discord
        .token_requests
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap();
    assert!(req.contains(CLIENT_SECRET));

    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(has(
        &page.body,
        &en().t1("servers-flash-installed", "name", "Acme HQ")
    ));
    assert!(page.body.contains(G1));
    assert!(!page.body.contains("install-access-"));

    let events = security_events(&h).await;
    let added: Vec<_> = events
        .iter()
        .filter(|e| e.kind == SecurityEventKind::GuildAdded)
        .collect();
    assert_eq!(added.len(), 1, "{events:#?}");
    assert_eq!(added[0].tenant, Some(ws));
    assert_eq!(added[0].actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(added[0].subject.as_deref(), Some(G1));
}

#[tokio::test]
async fn forged_callbacks_are_rejected_without_claiming() {
    let (h, mut b, ws) = setup().await;

    // Unknown state.
    let resp = finish_install(&h, &mut b, &format!("{ws}.nope"), G1, "G", None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(has(&resp.body, &en().t("servers-install-state-title")));

    // A state of another session (same user, other browser).
    let (_, state) = start_install(&mut b, ws).await;
    let mut other = h.signed_in(OWNER, "Mei").await;
    let resp = finish_install(&h, &mut other, &state, G1, "G", None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    // ...which also consumed it: the right session cannot use it either.
    let resp = finish_install(&h, &mut b, &state, G1, "G", None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);

    // A used state.
    let (_, state) = start_install(&mut b, ws).await;
    let resp = finish_install(&h, &mut b, &state, G1, "G", None).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    h.store.tenant(ws).release_guild(G1).await.unwrap();
    let resp = finish_install(&h, &mut b, &state, G1, "G", None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(h.claims(ws).await.is_empty());

    // A state whose workspace part was changed.
    let beta = h.workspace("Beta", OWNER).await;
    let (_, state) = start_install(&mut b, ws).await;
    let forged = format!("{beta}{}", &state[state.find('.').unwrap()..]);
    let resp = finish_install(&h, &mut b, &forged, G2, "G", None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(h.claims(beta).await.is_empty());

    // A tampered guild_id parameter: only the token response counts, and a
    // mismatch claims nothing.
    let (_, state) = start_install(&mut b, ws).await;
    let resp = finish_install(&h, &mut b, &state, G2, "Real", Some(G3)).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(h.claims(ws).await.is_empty());
    assert_eq!(h.left(), vec![G2.to_owned()]);

    // Expired state.
    let (_, state) = start_install(&mut b, ws).await;
    h.clock.advance(Duration::minutes(11));
    let resp = finish_install(&h, &mut b, &state, G2, "G", None).await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(h.claims(ws).await.is_empty());

    // Signed out: back to sign-in, nothing claimed.
    let (_, state) = start_install(&mut b, ws).await;
    let mut anon = h.browser();
    let resp = finish_install(&h, &mut anon, &state, G2, "G", None).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(resp.location().starts_with("/console/login"));
    assert!(h.claims(ws).await.is_empty());
}

#[tokio::test]
async fn cancel_in_discord_returns_to_servers_with_a_message() {
    let (h, mut b, ws) = setup().await;
    let (_, state) = start_install(&mut b, ws).await;
    let resp = b
        .get(&format!(
            "{CALLBACK}?error=access_denied&error_description=cancelled&state={state}"
        ))
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), format!("/console/w/{ws}/servers"));
    let page = b.get(resp.location()).await;
    assert!(has(&page.body, &en().t("servers-flash-install-cancelled")));
    assert!(h.claims(ws).await.is_empty());
    assert_eq!(h.shared_events(ws), 0);
}

#[tokio::test]
async fn own_mode_workspace_cannot_install() {
    let (h, mut b, ws) = setup().await;
    let token = bot_token("own1");
    h.discord_bot(&token, "130000000000000001", "acme-bot", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let resp = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
    assert!(has(&resp.body, &en().t("servers-install-own-body")));
    assert!(!resp.body.contains("oauth2/authorize"));
    // The own-mode servers page keeps the guild-id form.
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(page.body.contains("id=\"guild_id\""));
}

#[tokio::test]
async fn install_unavailable_without_shared_bot() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let resp = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::CONFLICT);
    // No "Join Discord" anywhere: the own-bot pages as before.
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(!page.body.contains("/discord/install"));
    assert!(page.body.contains("id=\"guild_id\""));
    let setup = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(
        &setup.body,
        &en().n2("setup-progress", "done", 0, "total", 6)
    ));
}

#[tokio::test]
async fn guild_claimed_by_another_workspace_is_refused_anonymously() {
    let (h, mut b, ws) = setup().await;
    let secret = h.workspace("Secret Rival Co", OTHER).await;
    h.claim(secret, G1, "Shared HQ").await;
    let resp = install(&h, &mut b, ws, G1, "Shared HQ").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get(resp.location()).await;
    assert!(has(&page.body, &en().t("servers-flash-install-taken")));
    assert!(!page.body.contains("Secret Rival Co"));
    assert!(!page.body.contains(&secret.to_string()));
    assert_eq!(h.claims(secret).await, vec![G1.to_owned()]);
    assert!(h.claims(ws).await.is_empty());
    // The supervisor leaves only if unclaimed: it keeps serving the owner.
    assert_eq!(h.left(), vec![G1.to_owned()]);
    assert_eq!(h.shared_events(ws), 0);
}

#[tokio::test]
async fn same_workspace_reinstall_keeps_the_claim() {
    let (h, mut b, ws) = setup().await;
    install(&h, &mut b, ws, G1, "Acme HQ").await;
    b.get(&format!("/console/w/{ws}/servers")).await;
    let resp = install(&h, &mut b, ws, G1, "Acme HQ").await;
    let page = b.get(resp.location()).await;
    assert!(has(
        &page.body,
        &en().t1("servers-flash-install-already", "name", "Acme HQ")
    ));
    assert_eq!(h.claims(ws).await, vec![G1.to_owned()]);
    assert!(h.left().is_empty());
}

#[tokio::test]
async fn install_over_the_server_limit_is_refused_and_the_bot_leaves() {
    let (h, mut b, ws) = setup().await;
    for i in 0..20 {
        h.claim(ws, &format!("3100000000000000{i:02}"), "S").await;
    }
    let resp = install(&h, &mut b, ws, G1, "One too many").await;
    let page = b.get(resp.location()).await;
    assert!(has(
        &page.body,
        &en().msg(&Message::new("servers-error-limit").num("max", 20))
    ));
    assert_eq!(h.claims(ws).await.len(), 20);
    assert!(!h.claims(ws).await.contains(&G1.to_owned()));
    assert_eq!(h.left(), vec![G1.to_owned()]);
}

#[tokio::test]
async fn capacity_full_at_callback_is_refused_and_the_bot_leaves() {
    let (h, mut b, ws) = setup().await;
    h.enable_shared(1);
    let (_, state) = start_install(&mut b, ws).await;
    // Someone else takes the last slot meanwhile.
    let other = h.workspace("Beta", OTHER).await;
    h.claim(other, G2, "Beta").await;
    let resp = finish_install(&h, &mut b, &state, G1, "Acme", None).await;
    let page = b.get(resp.location()).await;
    assert!(has(&page.body, &en().t("servers-flash-install-capacity")));
    assert!(h.claims(ws).await.is_empty());
    assert_eq!(h.left(), vec![G1.to_owned()]);
    // And starting another install is refused up front.
    let resp = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), format!("/console/w/{ws}/servers"));
}

#[tokio::test]
async fn install_is_rate_limited_per_session() {
    let h = Harness::build_with(
        None,
        true,
        false,
        agents_core::config::RateLimitsConfig {
            console_write_per_minute: 1,
            console_write_burst: 2,
            ..agents_core::config::RateLimitsConfig::default()
        },
        false,
    )
    .await;
    h.enable_shared(90);
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let mut statuses = Vec::new();
    for _ in 0..4 {
        statuses.push(
            b.get(&format!("/console/w/{ws}/discord/install"))
                .await
                .status,
        );
    }
    assert_eq!(statuses[0], StatusCode::SEE_OTHER);
    assert!(
        statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn non_member_cannot_start_an_install() {
    let (h, _, ws) = setup().await;
    let mut stranger = h.signed_in(OTHER, "Zed").await;
    let resp = stranger
        .get(&format!("/console/w/{ws}/discord/install"))
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
}

// ----- 3.2 servers page by mode ---------------------------------------------------

#[tokio::test]
async fn shared_servers_page_has_join_button_and_no_guild_id_form() {
    let (h, mut b, ws) = setup().await;
    h.claim(ws, G1, "Acme HQ").await;
    h.shared_in(G1, "Acme HQ");
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/discord/install\""))
    );
    assert!(has(&page.body, &en().t("servers-install-button")));
    assert!(page.body.contains("Acme HQ") && page.body.contains(G1));
    assert!(
        page.body
            .contains(&format!("/console/w/{ws}/servers/{G1}/remove"))
    );
    assert!(!page.body.contains("id=\"guild_id\""));
    assert!(!has(&page.body, &en().t("servers-add-title")));

    // Posting a guild id anyway is refused.
    let resp = b
        .post(
            &format!("/console/w/{ws}/servers"),
            &page.csrf(),
            &[("guild_id", G2)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert!(has(&resp.body, &en().t("servers-error-shared-mode")));
    assert!(h.store.tenant(ws).guilds().await.unwrap().is_empty());
    assert_eq!(h.claims(ws).await, vec![G1.to_owned()]);
}

#[tokio::test]
async fn release_guild_after_confirmation() {
    let (h, mut b, ws) = setup().await;
    install(&h, &mut b, ws, G1, "Acme HQ").await;
    b.get(&format!("/console/w/{ws}/servers")).await;
    let path = format!("/console/w/{ws}/servers/{G1}/remove");
    let confirm = b.get(&path).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(has(
        &confirm.body,
        &en().t1("servers-release-title", "name", "Acme HQ")
    ));
    // Unclaimed (or someone else's) guild: 404.
    assert_eq!(
        b.get(&format!("/console/w/{ws}/servers/{G2}/remove"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let resp = b.post(&path, &confirm.csrf(), &[]).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(h.claims(ws).await.is_empty());
    // Claim + release: the supervisor re-syncs (and leaves G1) each time.
    assert_eq!(h.shared_events(ws), 2);
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(has(&page.body, &en().t("servers-flash-released")));
    assert!(!page.body.contains(G1));
    let events = security_events(&h).await;
    let removed: Vec<_> = events
        .iter()
        .filter(|e| e.kind == SecurityEventKind::GuildRemoved)
        .collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(removed[0].subject.as_deref(), Some(G1));
    // G1 can be claimed by any workspace again.
    let other = h.workspace("Beta", OTHER).await;
    h.claim(other, G1, "Acme HQ").await;
}

#[tokio::test]
async fn capacity_full_hides_join_and_freed_capacity_shows_it_again() {
    let (h, mut b, ws) = setup().await;
    h.enable_shared(1);
    let other = h.workspace("Beta", OTHER).await;
    h.claim(other, G1, "Beta HQ").await;
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(!page.body.contains("/discord/install"));
    assert!(has(&page.body, &en().t("servers-capacity-title")));
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/bot#own-bot\""))
    );

    // Beta releases its server through the console.
    let mut beta = h.signed_in(OTHER, "Zed").await;
    let path = format!("/console/w/{other}/servers/{G1}/remove");
    let csrf = beta.get(&path).await.csrf();
    assert_eq!(
        beta.post(&path, &csrf, &[]).await.status,
        StatusCode::SEE_OTHER
    );
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/discord/install\""))
    );
    assert!(!has(&page.body, &en().t("servers-capacity-title")));
}

#[tokio::test]
async fn shared_admin_roles_use_claimed_servers() {
    let (h, mut b, ws) = setup().await;
    h.claim(ws, G1, "Acme HQ").await;
    let page = b.get(&format!("/console/w/{ws}/servers")).await;
    let resp = b
        .post(
            &format!("/console/w/{ws}/roles"),
            &page.csrf(),
            &[("guild_id", G1), ("role_id", "400000000000000001")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    // An unclaimed server is not accepted.
    let resp = b
        .post(
            &format!("/console/w/{ws}/roles"),
            &page.csrf(),
            &[("guild_id", G2), ("role_id", "400000000000000002")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ----- 3.3 bot page and overview by mode --------------------------------------------

#[tokio::test]
async fn shared_bot_page_shows_the_shared_bot_and_no_token() {
    let (h, mut b, ws) = setup().await;
    h.claim(ws, G1, "Acme HQ").await;
    h.shared_in(G1, "Acme HQ");
    let tr = en();
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, &tr.t("bot-mode-shared")));
    assert!(page.body.contains(PRODUCT_NAME));
    assert!(has(&page.body, &tr.t("bot-status-connected")));
    assert!(page.body.contains("Acme HQ"));
    assert!(has(&page.body, &tr.t("bot-shared-own-title")));
    assert!(
        page.body
            .contains("<details class=\"disclosure\" id=\"own-bot\">")
    );
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/setup?mode=own\""))
    );
    // Never any token: no token row, no masked token, no value attribute.
    let token_row = format!("<dt>{}</dt>", esc(&tr.t("bot-token-label")));
    assert!(!page.body.contains(&token_row));
    assert!(!page.body.contains("MTA4"));
    assert!(!page.body.contains("type=\"password\" value"));

    // The overview's bot card follows the mode.
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(overview.body.contains(PRODUCT_NAME));
    assert!(has(
        &overview.body,
        &tr.n("overview-bot-servers", "count", 1)
    ));
    assert!(has(&overview.body, &tr.t("bot-status-connected")));
    // Before any server: "not added yet".
    let fresh = h.workspace("Fresh", OWNER).await;
    let overview = b.get(&format!("/console/w/{fresh}")).await;
    assert!(has(&overview.body, &tr.t("bot-status-shared-none")));
}

#[tokio::test]
async fn registering_from_the_shared_bot_page_switches_to_own_mode() {
    let (h, mut b, ws) = setup().await;
    let token = bot_token("sw1t");
    h.discord_bot(&token, "130000000000000002", "own-bot", true);
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    // A rejected token keeps the section open with the error.
    let resp = b
        .post(
            &format!("/console/w/{ws}/bot"),
            &page.csrf(),
            &[("token", "")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(resp.body.contains("id=\"own-bot\" open"));
    let resp = b
        .post(
            &format!("/console/w/{ws}/bot"),
            &page.csrf(),
            &[("token", &token)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(page.body.contains("own-bot"));
    let token_row = format!("<dt>{}</dt>", esc(&en().t("bot-token-label")));
    assert!(page.body.contains(&token_row));
    assert!(!has(&page.body, &en().t("bot-mode-shared")));
}

// ----- 3.4 setup guide by mode -------------------------------------------------------

#[tokio::test]
async fn setup_guide_polls_progress_while_unfinished() {
    let (h, mut b, ws) = setup().await;
    let script = "src=\"/console/static/setup.js";
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(
        page.body.contains(script),
        "unfinished guide loads setup.js"
    );
    assert!(page.body.contains(&format!(
        "data-setup-progress=\"/console/w/{ws}/setup/progress\" data-done=\"0\""
    )));

    // The progress endpoint follows the store (e.g. a claim made elsewhere).
    let p = b.get(&format!("/console/w/{ws}/setup/progress")).await;
    assert_eq!(p.status, StatusCode::OK);
    assert_eq!(p.body, r#"{"done":0,"total":3}"#);
    install(&h, &mut b, ws, G1, "Acme HQ").await;
    let p = b.get(&format!("/console/w/{ws}/setup/progress")).await;
    assert_eq!(p.body, r#"{"done":1,"total":3}"#);

    // The own-bot guide of a shared workspace has other steps: no polling.
    let own = b.get(&format!("/console/w/{ws}/setup?mode=own")).await;
    assert!(!own.body.contains(script));

    // Finished: no polling.
    create_agent(&mut b, ws, "Writer", "writer").await;
    let key = h.store.tenant(ws).list_agents().await.unwrap()[0].key;
    h.store
        .tenant(ws)
        .bind_channel("discord", "c1", key, OWNER)
        .await
        .unwrap();
    let p = b.get(&format!("/console/w/{ws}/setup/progress")).await;
    assert_eq!(p.body, r#"{"done":3,"total":3}"#);
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(!page.body.contains(script));

    // The script itself is served as JavaScript.
    let js = b.get("/console/static/setup.js").await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(js.body.contains("data-setup-progress"));
}

#[tokio::test]
async fn setup_progress_of_another_workspace_is_not_found() {
    let (h, mut b, _ws) = setup().await;
    let other = h.workspace("Other", "999999999999999999").await;
    let p = b.get(&format!("/console/w/{other}/setup/progress")).await;
    assert_eq!(p.status, StatusCode::NOT_FOUND);
    assert!(!p.body.contains("\"done\""));
}

#[tokio::test]
async fn new_shared_workspace_setup_has_three_steps_and_join_first() {
    let (h, mut b, ws) = setup().await;
    let tr = en();
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(
        &page.body,
        &tr.n2("setup-progress", "done", 0, "total", 3)
    ));
    assert!(has(&page.body, &tr.t("setup-step-join")));
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/discord/install\""))
    );
    assert!(!has(&page.body, &tr.t("setup-step-token")));
    assert!(!has(&page.body, &tr.t("setup-step-intent")));
    assert!(!page.body.contains("id=\"token-input\""));
    // The sidebar counts three steps.
    assert!(page.body.contains(">0/3<"), "nav progress");

    // After the install the first step is done and the agent is next.
    install(&h, &mut b, ws, G1, "Acme HQ").await;
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(
        &page.body,
        &tr.n2("setup-progress", "done", 1, "total", 3)
    ));
    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(overview.body.contains(&format!(
        "href=\"/console/w/{ws}/agents/new?from=setup\">{}",
        esc(&tr.t("setup-step-agent-action"))
    )));
}

#[tokio::test]
async fn shared_bot_full_setup_guides_to_own_bot() {
    let (h, mut b, ws) = setup().await;
    h.enable_shared(1);
    let other = h.workspace("Beta", OTHER).await;
    h.claim(other, G1, "Beta").await;
    let tr = en();
    let page = b.get(&format!("/console/w/{ws}/setup")).await;
    assert!(has(&page.body, &tr.t("setup-status-full")));
    assert!(has(&page.body, &tr.t("servers-capacity-body")));
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{ws}/setup?mode=own\""))
    );
    assert!(!page.body.contains("/discord/install"));
    // The own-bot guide: six steps with the token form.
    let own = b.get(&format!("/console/w/{ws}/setup?mode=own")).await;
    assert_eq!(own.status, StatusCode::OK);
    assert!(has(
        &own.body,
        &tr.n2("setup-progress", "done", 0, "total", 6)
    ));
    assert!(own.body.contains("id=\"token-input\""));
}

// ----- 3.5 DM workspace ----------------------------------------------------------------

#[tokio::test]
async fn dm_workspace_selector_for_owners_of_several_shared_workspaces() {
    let (h, mut b, a) = setup().await;
    let bws = h.workspace("Beta", OWNER).await;
    let c = h.workspace("Gamma", OTHER).await;
    h.store
        .tenant(c)
        .add_member(OWNER, TenantRole::Admin)
        .await
        .unwrap();
    // Another owner of A.
    h.store
        .tenant(a)
        .add_member(ADMIN, TenantRole::Owner)
        .await
        .unwrap();
    let tr = en();
    let page = b.get("/console/workspaces").await;
    assert!(has(&page.body, &tr.t("workspaces-dm-title")));
    assert!(page.body.contains(&format!("<option value=\"{a}\"")));
    assert!(page.body.contains(&format!("<option value=\"{bws}\"")));
    assert!(!page.body.contains(&format!("<option value=\"{c}\"")));

    // Choose B.
    let b_str = bws.to_string();
    let resp = b
        .post(
            "/console/workspaces/dm",
            &page.csrf(),
            &[("workspace", &b_str)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let ops = h.store.operator();
    assert_eq!(ops.dm_workspace(OWNER).await.unwrap(), Some(bws));
    assert_eq!(ops.dm_workspace(ADMIN).await.unwrap(), None);
    let page = b.get("/console/workspaces").await;
    assert!(has(&page.body, &tr.t("workspaces-dm-flash-saved")));
    assert!(
        page.body
            .contains(&format!("<option value=\"{bws}\" selected"))
    );

    // A workspace where the user is only an admin: refused, unchanged.
    let c_str = c.to_string();
    let resp = b
        .post(
            "/console/workspaces/dm",
            &page.csrf(),
            &[("workspace", &c_str)],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let page = b.get("/console/workspaces").await;
    assert!(has(&page.body, &tr.t("workspaces-dm-error-not-owner")));
    assert_eq!(ops.dm_workspace(OWNER).await.unwrap(), Some(bws));
    // Garbage too.
    b.post(
        "/console/workspaces/dm",
        &page.csrf(),
        &[("workspace", "x")],
    )
    .await;
    assert_eq!(ops.dm_workspace(OWNER).await.unwrap(), Some(bws));

    // CSRF is required.
    let a_str = a.to_string();
    let resp = b
        .post_raw(
            "/console/workspaces/dm",
            &[("workspace", &a_str)],
            Some(ORIGIN),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST);
    assert_eq!(ops.dm_workspace(OWNER).await.unwrap(), Some(bws));
}

#[tokio::test]
async fn dm_workspace_selector_hidden_with_one_shared_workspace() {
    let (h, mut b, _) = setup().await;
    // An own-mode workspace does not count.
    let own = h.workspace("Own", OWNER).await;
    let token = bot_token("dm01");
    h.discord_bot(&token, "130000000000000003", "own-bot", true);
    let csrf = b.get(&format!("/console/w/{own}/bot")).await.csrf();
    b.post(
        &format!("/console/w/{own}/bot"),
        &csrf,
        &[("token", &token)],
    )
    .await;
    let page = b.get("/console/workspaces").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!has(&page.body, &en().t("workspaces-dm-title")));
    assert!(!page.body.contains("/console/workspaces/dm"));
}

// ----- 3.6 search ------------------------------------------------------------------------

fn q(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn search_finds_join_discord_and_dm_workspace_when_relevant() {
    let (h, mut b, ws) = setup().await;
    b.accept_language = Some("zh-TW".into());
    let page = b
        .get(&format!("/console/w/{ws}/search?q={}", q("加入 Discord")))
        .await;
    assert!(
        page.body
            .contains(&format!("/console/w/{ws}/servers#install"))
    );
    // Only one shared workspace: no DM workspace entry.
    let page = b
        .get(&format!("/console/w/{ws}/search?q={}", q("私訊工作區")))
        .await;
    assert!(!page.body.contains("/console/workspaces#dm-workspace"));
    h.workspace("Beta", OWNER).await;
    let json = b
        .get(&format!(
            "/console/w/{ws}/search.json?q={}",
            q("私訊工作區")
        ))
        .await;
    assert!(
        json.body.contains("/console/workspaces#dm-workspace"),
        "{}",
        json.body
    );

    // A workspace with its own bot has no "Join Discord".
    let own = h.workspace("Own", OWNER).await;
    let token = bot_token("se01");
    h.discord_bot(&token, "130000000000000004", "own-bot", true);
    let csrf = b.get(&format!("/console/w/{own}/bot")).await.csrf();
    b.post(
        &format!("/console/w/{own}/bot"),
        &csrf,
        &[("token", &token)],
    )
    .await;
    let page = b
        .get(&format!("/console/w/{own}/search?q={}", q("加入 Discord")))
        .await;
    assert!(!page.body.contains("servers#install"));
}

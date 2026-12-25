//! Acceptance (multi-tenancy wave 2, track E, task 6.4): `docs/discord-setup.md`
//! is written from the tenant's (workspace admin's) point of view and matches
//! the console pages and copy in `docs/console-ux.md`.

const SETUP: &str = include_str!("../../../docs/discord-setup.md");
const UX: &str = include_str!("../../../docs/console-ux.md");

#[test]
fn setup_doc_covers_tenant_flow() {
    for needle in [
        "Message Content Intent",
        "permissions=309237746752",
        "scope=bot+applications.commands",
        "/agent bind",
        "/console/w/{workspace}/bot",
        "/console/w/{workspace}/servers",
        "Servers",
        "4004",
        "4014",
    ] {
        assert!(SETUP.contains(needle), "discord-setup.md lacks {needle:?}");
    }
    // Workspace / server terminology, not the single-tenant config.
    assert!(SETUP.contains("工作區") && SETUP.contains("伺服器"));
    for legacy in ["[discord]", "allowed_guilds"] {
        assert!(
            !SETUP.contains(legacy),
            "discord-setup.md still mentions single-tenant {legacy:?}"
        );
    }
    // The bot token variable and the config file belong to the operator's
    // shared-bot section (shared-discord-bot) only; the tenant flow after it
    // never mentions them.
    let operator_end = SETUP
        .find("\n## 一鍵加入 Discord")
        .expect("discord-setup.md has the tenant one-click section");
    let tenant_flow = &SETUP[operator_end..];
    for operator_only in ["DISCORD_BOT_TOKEN", "agents.toml"] {
        assert!(
            !tenant_flow.contains(operator_only),
            "discord-setup.md mentions {operator_only:?} outside the operator section"
        );
    }
}

#[test]
fn setup_doc_matches_console_routes_and_invite() {
    // Same invite URL and routes as the console UX spec.
    let invite = "scope=bot+applications.commands&permissions=309237746752";
    assert!(UX.contains(invite) && SETUP.contains(invite));
    for route in ["/bot", "/servers", "/setup"] {
        assert!(UX.contains(&format!("/console/w/{{ws}}{route}")), "{route}");
        assert!(
            SETUP.contains(&format!("/console/w/{{workspace}}{route}")),
            "{route}"
        );
    }
    // Error copy shown by the console for token registration.
    for copy in [
        "Discord didn't accept this token",
        "This bot is already connected to another workspace",
    ] {
        assert!(UX.contains(copy) && SETUP.contains(copy), "{copy}");
    }
}

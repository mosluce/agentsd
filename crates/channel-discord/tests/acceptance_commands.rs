//! Acceptance tests for tasks 8.1 / 8.2 and the "管理者權限" and
//! "Channel 綁定 Agent" requirements of the discord-channel spec.

mod common;

use agents_channel_discord::AccessLists;
use agents_channel_discord::{AccessPolicy, Commands, ScheduleCommand};
use common::*;

fn commands(world: &World) -> Commands {
    Commands::new(policy(), world.backends())
}

#[test]
fn guild_allow_list_only_accepts_configured_guilds() {
    let p = policy();
    assert!(p.guild_allowed(Some(GUILD)));
    assert!(p.guild_allowed(Some("1001")));
    assert!(!p.guild_allowed(Some("9999")));
    // Prefix / substring of an allowed id must not match.
    assert!(!p.guild_allowed(Some("100")));
    assert!(!p.guild_allowed(Some("10000")));
    assert!(!p.guild_allowed(Some("")));
    assert!(!p.guild_allowed(None));
}

#[test]
fn empty_admin_config_makes_nobody_admin() {
    let p = AccessPolicy::new(&AccessLists {
        allowed_guilds: vec![GUILD.into()],
        admin_user_ids: vec![],
        admin_role_ids: vec![],
    });
    assert!(!p.is_admin(&invoker("11", &["77"])));
    assert!(!p.is_admin(&invoker("", &[""])));
}

#[test]
fn admin_role_ids_and_user_ids_are_not_interchangeable() {
    let p = policy();
    // A user whose *user id* equals an admin role id is not an admin.
    assert!(!p.is_admin(&invoker(ADMIN_ROLE, &[])));
    // Holding a role whose id equals an admin user id is not admin either.
    assert!(!p.is_admin(&invoker("12", &[ADMIN_USER])));
    assert!(p.is_admin(&invoker("12", &["1", ADMIN_ROLE, "2"])));
}

#[tokio::test]
async fn admin_binds_channel_by_user_id_and_by_role() {
    let world = World::new(&[]);
    let cmds = commands(&world);

    let reply = cmds.bind(&invoker(ADMIN_USER, &[]), "c1", "alpha").await;
    assert!(reply.contains("alpha"), "{reply}");
    let reply = cmds.bind(&invoker("42", &[ADMIN_ROLE]), "c2", "beta").await;
    assert!(reply.contains("beta"), "{reply}");

    let snap = world.bindings.snapshot();
    assert_eq!(snap.get("c1"), Some(&id("alpha")));
    assert_eq!(snap.get("c2"), Some(&id("beta")));
    // The binding records who made it.
    assert_eq!(
        world.bindings.writes(),
        vec![
            "bind c1 alpha 11".to_string(),
            "bind c2 beta 42".to_string()
        ]
    );
}

#[tokio::test]
async fn non_admin_bind_is_refused_and_binding_unchanged() {
    let world = World::new(&[("c1", "alpha")]);
    let cmds = commands(&world);
    let before = world.bindings.snapshot();

    let nobody = invoker("42", &["5", "6"]);
    let r1 = cmds.bind(&nobody, "c1", "beta").await;
    let r2 = cmds.bind(&nobody, "c2", "beta").await;
    let r3 = cmds.unbind(&nobody, "c1").await;

    for r in [&r1, &r2, &r3] {
        assert!(
            r.to_lowercase().contains("admin"),
            "refusal should explain: {r}"
        );
    }
    assert_eq!(r1, r3, "same refusal for every admin command");
    assert_eq!(world.bindings.snapshot(), before);
    assert!(world.bindings.writes().is_empty(), "no write attempted");
}

#[tokio::test]
async fn rebind_reports_old_and_new_agent() {
    let world = World::new(&[("c1", "alpha")]);
    let cmds = commands(&world);
    let reply = cmds.bind(&invoker(ADMIN_USER, &[]), "c1", "beta").await;
    assert!(reply.contains("alpha"), "old agent missing: {reply}");
    assert!(reply.contains("beta"), "new agent missing: {reply}");
    let old = reply.find("alpha").unwrap();
    let new = reply.find("beta").unwrap();
    assert!(
        old < new,
        "old agent should be reported before new: {reply}"
    );
    assert_eq!(world.bindings.snapshot().get("c1"), Some(&id("beta")));
}

#[tokio::test]
async fn rebinding_one_channel_leaves_other_channels_alone() {
    let world = World::new(&[("c1", "alpha"), ("c2", "alpha")]);
    let cmds = commands(&world);
    cmds.bind(&invoker(ADMIN_USER, &[]), "c1", "beta").await;
    let snap = world.bindings.snapshot();
    assert_eq!(snap.get("c1"), Some(&id("beta")));
    assert_eq!(
        snap.get("c2"),
        Some(&id("alpha")),
        "one agent, many channels"
    );
}

#[tokio::test]
async fn binding_unknown_or_invalid_agent_is_refused() {
    let world = World::new(&[("c1", "alpha")]);
    let cmds = commands(&world);
    let admin = invoker(ADMIN_USER, &[]);
    for bad in ["ghost", "../alpha", "", "   ", "ALPHA ; drop"] {
        let reply = cmds.bind(&admin, "c1", bad).await;
        assert!(
            reply.to_lowercase().contains("unknown"),
            "{bad:?} -> {reply}"
        );
    }
    assert_eq!(world.bindings.snapshot().get("c1"), Some(&id("alpha")));
    assert!(world.bindings.writes().is_empty());
}

#[tokio::test]
async fn bind_trims_whitespace_around_agent_id() {
    let world = World::new(&[]);
    let cmds = commands(&world);
    cmds.bind(&invoker(ADMIN_USER, &[]), "c1", "  beta ").await;
    assert_eq!(world.bindings.snapshot().get("c1"), Some(&id("beta")));
}

#[tokio::test]
async fn unbind_removes_binding_and_reports_agent() {
    let world = World::new(&[("c1", "alpha"), ("c2", "beta")]);
    let cmds = commands(&world);
    let reply = cmds.unbind(&invoker(ADMIN_USER, &[]), "c1").await;
    assert!(reply.contains("alpha"), "{reply}");
    let snap = world.bindings.snapshot();
    assert!(!snap.contains_key("c1"));
    assert_eq!(snap.get("c2"), Some(&id("beta")));

    // Unbinding again is harmless.
    let reply = cmds.unbind(&invoker(ADMIN_USER, &[]), "c1").await;
    assert!(!reply.contains("alpha"), "{reply}");
}

fn all_schedule_commands() -> Vec<ScheduleCommand> {
    vec![
        ScheduleCommand::Add {
            cron: "0 9 * * 1-5".into(),
            timezone: Some("Asia/Taipei".into()),
            prompt: "daily report".into(),
        },
        ScheduleCommand::List,
        ScheduleCommand::Pause("s1".into()),
        ScheduleCommand::Resume("s1".into()),
        ScheduleCommand::Delete("s1".into()),
        ScheduleCommand::Run("s1".into()),
    ]
}

#[tokio::test]
async fn schedule_commands_are_admin_only() {
    let world = World::new(&[("c1", "alpha")]);
    let cmds = commands(&world);
    let nobody = invoker("42", &[]);
    for cmd in all_schedule_commands() {
        let reply = cmds.schedule(&nobody, "c1", cmd).await;
        assert!(reply.to_lowercase().contains("admin"), "{reply}");
    }
    assert!(world.schedules.calls().is_empty());
}

#[tokio::test]
async fn schedule_uses_the_agent_bound_to_the_channel() {
    let world = World::new(&[("c1", "alpha"), ("c2", "beta")]);
    let cmds = commands(&world);
    let admin = invoker("42", &[ADMIN_ROLE]);

    for cmd in all_schedule_commands() {
        cmds.schedule(&admin, "c2", cmd).await;
    }
    cmds.schedule(&admin, "c1", ScheduleCommand::List).await;

    assert_eq!(
        world.schedules.calls(),
        vec![
            "beta|c2|42|add 0 9 * * 1-5 Some(\"Asia/Taipei\") daily report",
            "beta|c2|42|list",
            "beta|c2|42|pause s1",
            "beta|c2|42|resume s1",
            "beta|c2|42|delete s1",
            "beta|c2|42|run s1",
            "alpha|c1|42|list",
        ]
    );
}

#[tokio::test]
async fn backend_reply_and_error_text_reach_the_user() {
    let world = World::new(&[("c1", "alpha")]);
    let cmds = commands(&world);
    let admin = invoker(ADMIN_USER, &[]);
    let ok = cmds.schedule(&admin, "c1", ScheduleCommand::List).await;
    assert_eq!(ok, "ok: alpha|c1|11|list");
    let err = cmds
        .schedule(&admin, "c1", ScheduleCommand::Pause("fail-me".into()))
        .await;
    assert_eq!(err, "backend error: pause fail-me");
}

#[tokio::test]
async fn management_commands_in_unbound_channel_do_not_reach_backend() {
    let world = World::new(&[("c1", "alpha")]);
    let cmds = commands(&world);
    let admin = invoker(ADMIN_USER, &[]);
    let r = cmds.schedule(&admin, "c9", ScheduleCommand::List).await;
    assert!(r.to_lowercase().contains("not bound"), "{r}");
    assert!(world.schedules.calls().is_empty());
}

#[tokio::test]
async fn command_context_is_admin_checked_before_lookup() {
    let world = World::new(&[]);
    let cmds = commands(&world);
    // A non-admin in an unbound channel gets the admin refusal, not a hint
    // about the binding.
    let err = cmds.context(&invoker("42", &[]), "c9").await.unwrap_err();
    assert!(err.to_lowercase().contains("admin"), "{err}");
    let ctx = World::new(&[("c1", "beta")]);
    let ctx = Commands::new(policy(), ctx.backends())
        .context(&invoker(ADMIN_USER, &[]), "c1")
        .await
        .unwrap();
    assert_eq!(ctx.agent, id("beta"));
    assert_eq!(ctx.channel_id, "c1");
    assert_eq!(ctx.user_id, ADMIN_USER);
}

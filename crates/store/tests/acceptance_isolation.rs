//! Acceptance tests for task 3.2 / spec agent-management
//! "Agent 之間的狀態隔離": operations scoped to one agent never read or modify
//! another agent's sessions, schedules, runs, Drive credentials or Drive files,
//! even when keys (conversation, file id) coincide.

mod common;
use common::{Legacy, key_of};

use agents_core::AgentId;
use agents_store::{DriveFileSource, MasterKey, NewSchedule, RunStatus, SecretString};
use chrono::{Duration, Utc};

fn agents() -> (AgentId, AgentId) {
    (
        AgentId::new("agent-a").unwrap(),
        AgentId::new("agent-b").unwrap(),
    )
}

fn schedule(prompt: &str) -> NewSchedule {
    NewSchedule {
        cron: "*/5 * * * *".into(),
        timezone: "UTC".into(),
        prompt: prompt.into(),
        channel_kind: "discord".into(),
        channel_key: "chan".into(),
        next_run_at: Utc::now() - Duration::minutes(1),
        created_by: "admin".into(),
    }
}

fn key() -> MasterKey {
    MasterKey::from_bytes(&[42u8; 32]).unwrap()
}

fn scopes() -> Vec<String> {
    vec!["https://www.googleapis.com/auth/drive.file".into()]
}

/// Schedules: listing, due lookup, mutation and runs of A never include B's.
#[tokio::test]
async fn schedules_listing_and_due_only_show_own_agent() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let sa = store.create_schedule(&a, schedule("a1")).await.unwrap();
    let sb1 = store.create_schedule(&b, schedule("b1")).await.unwrap();
    let sb2 = store.create_schedule(&b, schedule("b2")).await.unwrap();

    let la = store.list_schedules(&a).await.unwrap();
    assert_eq!(la.len(), 1);
    assert_eq!(la[0].id, sa.id);
    assert!(la.iter().all(|s| s.agent_key == key_of(&a)));

    let lb = store.list_schedules(&b).await.unwrap();
    let ids: Vec<_> = lb.iter().map(|s| s.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&sb1.id) && ids.contains(&sb2.id));
    assert!(lb.iter().all(|s| s.agent_key == key_of(&b)));

    let due_a = store.due_schedules(&a, Utc::now()).await.unwrap();
    assert_eq!(due_a.iter().map(|s| s.id).collect::<Vec<_>>(), [sa.id]);
}

#[tokio::test]
async fn deleting_own_schedule_keeps_other_agents_schedules_and_runs() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let sa = store.create_schedule(&a, schedule("a")).await.unwrap();
    let sb = store.create_schedule(&b, schedule("b")).await.unwrap();
    store.start_run(&a, sa.id).await.unwrap().unwrap();
    store.start_run(&b, sb.id).await.unwrap().unwrap();

    assert!(store.delete_schedule(&a, sa.id).await.unwrap());
    assert!(store.list_runs(&a, sa.id, 10).await.unwrap().is_empty());
    assert!(store.schedule(&b, sb.id).await.unwrap().is_some());
    assert_eq!(store.list_runs(&b, sb.id, 10).await.unwrap().len(), 1);
    assert!(store.has_unfinished_run(&b, sb.id).await.unwrap());
}

#[tokio::test]
async fn failing_own_unfinished_runs_does_not_touch_other_agent() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let sa = store.create_schedule(&a, schedule("a")).await.unwrap();
    let sb = store.create_schedule(&b, schedule("b")).await.unwrap();
    store.start_run(&a, sa.id).await.unwrap().unwrap();
    let rb = store.start_run(&b, sb.id).await.unwrap().unwrap();

    assert_eq!(store.fail_unfinished_runs(&a, "restart").await.unwrap(), 1);
    assert!(!store.has_unfinished_run(&a, sa.id).await.unwrap());
    assert!(store.has_unfinished_run(&b, sb.id).await.unwrap());

    let runs_b = store.list_runs(&b, sb.id, 10).await.unwrap();
    assert_eq!(runs_b.len(), 1);
    assert_eq!(runs_b[0].id, rb);
    assert_eq!(runs_b[0].status, RunStatus::Running);
    assert_eq!(runs_b[0].agent_key, key_of(&b));
    assert!(runs_b[0].finished_at.is_none());
}

#[tokio::test]
async fn pausing_own_schedule_does_not_pause_other_agent() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let sa = store.create_schedule(&a, schedule("a")).await.unwrap();
    let sb = store.create_schedule(&b, schedule("b")).await.unwrap();
    assert!(store.set_schedule_paused(&a, sa.id, true).await.unwrap());
    assert!(
        store
            .due_schedules(&a, Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.due_schedules(&b, Utc::now()).await.unwrap().len(), 1);
    assert!(!store.schedule(&b, sb.id).await.unwrap().unwrap().paused);
}

/// Scenario "連接器憑證不跨 Agent": A authorized Drive, B did not. B sees no
/// credential and none of A's files.
#[tokio::test]
async fn unauthorized_agent_cannot_see_other_agents_drive_state() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let k = key();
    store
        .save_drive_credential(&a, &k, &SecretString::new("a-refresh"), &scopes())
        .await
        .unwrap();
    store
        .add_drive_file(&a, "fa", "A doc", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();

    assert!(!store.has_drive_credential(&b).await.unwrap());
    assert_eq!(store.drive_credential(&b, &k).await.unwrap(), None);
    assert!(store.list_drive_files(&b).await.unwrap().is_empty());
    assert!(!store.contains_drive_file(&b, "fa").await.unwrap());
    assert_eq!(store.drive_file(&b, "fa").await.unwrap(), None);
}

/// Each agent's credential decrypts to its own token, never the other's.
#[tokio::test]
async fn both_agents_authorized_get_their_own_tokens() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let k = key();
    store
        .save_drive_credential(&a, &k, &SecretString::new("token-a"), &scopes())
        .await
        .unwrap();
    store
        .save_drive_credential(&b, &k, &SecretString::new("token-b"), &scopes())
        .await
        .unwrap();
    // Re-saving A must not overwrite B.
    store
        .save_drive_credential(&a, &k, &SecretString::new("token-a2"), &scopes())
        .await
        .unwrap();
    let ca = store.drive_credential(&a, &k).await.unwrap().unwrap();
    let cb = store.drive_credential(&b, &k).await.unwrap().unwrap();
    assert_eq!(ca.refresh_token.expose(), "token-a2");
    assert_eq!(cb.refresh_token.expose(), "token-b");
}

/// Spec google-drive-connector "撤銷 Drive 授權": disconnect removes the
/// agent's credential and allow-list — and only that agent's.
#[tokio::test]
async fn disconnect_only_affects_the_given_agent() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let k = key();
    for (agent, tok) in [(&a, "ta"), (&b, "tb")] {
        store
            .save_drive_credential(agent, &k, &SecretString::new(tok), &scopes())
            .await
            .unwrap();
        // Same Drive file id on purpose.
        store
            .add_drive_file(agent, "shared", "S", "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();
    }

    assert!(store.disconnect_drive(&a).await.unwrap());
    assert!(!store.has_drive_credential(&a).await.unwrap());
    assert!(store.list_drive_files(&a).await.unwrap().is_empty());

    assert!(store.has_drive_credential(&b).await.unwrap());
    assert_eq!(
        store
            .drive_credential(&b, &k)
            .await
            .unwrap()
            .unwrap()
            .refresh_token
            .expose(),
        "tb"
    );
    assert!(store.contains_drive_file(&b, "shared").await.unwrap());
}

#[tokio::test]
async fn deleting_own_credential_keeps_other_agents_credential() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let k = key();
    store
        .save_drive_credential(&a, &k, &SecretString::new("ta"), &scopes())
        .await
        .unwrap();
    store
        .save_drive_credential(&b, &k, &SecretString::new("tb"), &scopes())
        .await
        .unwrap();
    assert!(store.delete_drive_credential(&a).await.unwrap());
    assert!(store.has_drive_credential(&b).await.unwrap());
}

/// Channel bindings are keyed by channel and return the bound agent; a
/// rebind moves the channel out of the previous agent's listing.
#[tokio::test]
async fn channel_bindings_resolve_to_the_right_agent() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    store
        .bind_channel("discord", "1", &a, "admin")
        .await
        .unwrap();
    store
        .bind_channel("discord", "2", &b, "admin")
        .await
        .unwrap();

    assert_eq!(
        store
            .channel_binding("discord", "1")
            .await
            .unwrap()
            .unwrap()
            .agent_slug,
        a
    );
    assert_eq!(
        store
            .channel_binding("discord", "2")
            .await
            .unwrap()
            .unwrap()
            .agent_slug,
        b
    );
    // Same key under a different channel kind is a different channel.
    assert_eq!(store.channel_binding("slack", "1").await.unwrap(), None);

    // A channel has at most one agent: rebinding moves it.
    let prev = store
        .bind_channel("discord", "1", &b, "admin")
        .await
        .unwrap();
    assert_eq!(prev, Some(a.clone()));
    assert!(store.list_channel_bindings(&a).await.unwrap().is_empty());
    assert_eq!(store.list_channel_bindings(&b).await.unwrap().len(), 2);
}

/// A run id belonging to B cannot be finished through A, and B can still
/// finish it afterwards.
#[tokio::test]
async fn other_agents_run_cannot_be_finished() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let sb = store.create_schedule(&b, schedule("b")).await.unwrap();
    let rb = store.start_run(&b, sb.id).await.unwrap().unwrap();
    assert!(
        !store
            .finish_run(&a, rb, RunStatus::Succeeded, "hijack")
            .await
            .unwrap()
    );
    assert!(
        store
            .finish_run(&b, rb, RunStatus::Succeeded, "ok")
            .await
            .unwrap()
    );
    let run = &store.list_runs(&b, sb.id, 1).await.unwrap()[0];
    assert_eq!(run.detail, "ok");
}

//! Agent A's queries never return or modify agent B's data, for every
//! agent-owned table (spec: agent-management, "Agent 之間的狀態隔離").

mod common;
use common::Legacy;

use agents_core::AgentId;
use agents_store::{DriveFileSource, MasterKey, NewSchedule, RunStatus, SecretString};
use chrono::Utc;

fn agents() -> (AgentId, AgentId) {
    (
        AgentId::new("agent-a").unwrap(),
        AgentId::new("agent-b").unwrap(),
    )
}

fn new_schedule(prompt: &str) -> NewSchedule {
    NewSchedule {
        cron: "* * * * *".into(),
        timezone: "UTC".into(),
        prompt: prompt.into(),
        channel_kind: "discord".into(),
        channel_key: "1".into(),
        next_run_at: Utc::now(),
        created_by: "admin".into(),
    }
}

#[tokio::test]
async fn schedules_and_runs_are_isolated() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let sb = store.create_schedule(&b, new_schedule("b")).await.unwrap();
    let rb = store.start_run(&b, sb.id).await.unwrap().unwrap();

    assert!(store.list_schedules(&a).await.unwrap().is_empty());
    assert!(
        store
            .due_schedules(&a, Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.schedule(&a, sb.id).await.unwrap(), None);
    assert!(!store.set_schedule_paused(&a, sb.id, true).await.unwrap());
    assert!(
        !store
            .set_schedule_next_run(&a, sb.id, Utc::now())
            .await
            .unwrap()
    );
    assert!(!store.delete_schedule(&a, sb.id).await.unwrap());

    assert_eq!(store.start_run(&a, sb.id).await.unwrap(), None);
    assert_eq!(
        store.record_skipped_run(&a, sb.id, "x").await.unwrap(),
        None
    );
    assert!(!store.has_unfinished_run(&a, sb.id).await.unwrap());
    assert!(store.list_runs(&a, sb.id, 10).await.unwrap().is_empty());
    assert!(
        !store
            .finish_run(&a, rb, RunStatus::Failed, "x")
            .await
            .unwrap()
    );
    assert_eq!(store.fail_unfinished_runs(&a, "x").await.unwrap(), 0);

    // B's data is untouched.
    let still = store.schedule(&b, sb.id).await.unwrap().unwrap();
    assert!(!still.paused);
    assert!(store.has_unfinished_run(&b, sb.id).await.unwrap());
    assert_eq!(store.list_runs(&b, sb.id, 10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn drive_files_are_isolated() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    store
        .add_drive_file(&b, "file-b", "B doc", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();

    assert!(store.list_drive_files(&a).await.unwrap().is_empty());
    assert!(!store.contains_drive_file(&a, "file-b").await.unwrap());
    assert_eq!(store.drive_file(&a, "file-b").await.unwrap(), None);
    assert_eq!(store.remove_all_drive_files(&a).await.unwrap(), 0);

    // Both agents may list the same Drive file independently.
    store
        .add_drive_file(
            &a,
            "file-b",
            "A view",
            "text/plain",
            DriveFileSource::Created,
        )
        .await
        .unwrap();
    assert_eq!(store.remove_all_drive_files(&a).await.unwrap(), 1);
    assert!(store.contains_drive_file(&b, "file-b").await.unwrap());
    assert_eq!(
        store.drive_file(&b, "file-b").await.unwrap().unwrap().name,
        "B doc"
    );
}

#[tokio::test]
async fn channel_bindings_list_is_isolated() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    store
        .bind_channel("discord", "1", &b, "admin")
        .await
        .unwrap();
    assert!(store.list_channel_bindings(&a).await.unwrap().is_empty());
    assert_eq!(store.list_channel_bindings(&b).await.unwrap().len(), 1);
}

#[tokio::test]
async fn drive_credentials_are_isolated() {
    let store = Legacy::open_in_memory().await.unwrap();
    let (a, b) = agents();
    let key = MasterKey::from_bytes(&[9u8; 32]).unwrap();
    let scopes = ["https://www.googleapis.com/auth/drive.file".to_owned()];
    store
        .save_drive_credential(&b, &key, &SecretString::new("b-token"), &scopes)
        .await
        .unwrap();

    assert_eq!(store.drive_credential(&a, &key).await.unwrap(), None);
    assert!(!store.has_drive_credential(&a).await.unwrap());
    assert!(!store.delete_drive_credential(&a).await.unwrap());
    assert!(!store.disconnect_drive(&a).await.unwrap());

    let cred = store.drive_credential(&b, &key).await.unwrap().unwrap();
    assert_eq!(cred.refresh_token.expose(), "b-token");
}

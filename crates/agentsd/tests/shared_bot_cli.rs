//! shared-discord-bot 2.9: `agentsd admin shared-guilds` and
//! `agentsd admin shared-leave` against a mock Discord API and a real
//! database. The token is only sent in the Authorization header and never
//! printed.

use std::path::Path;
use std::sync::{Arc, Mutex};

use agents_channel_discord::DiscordRest;
use agents_store::Store;
use agentsd::admin::{shared_guilds, shared_leave};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde_json::{Value, json};

const TOKEN: &str = "c2hhcmVkLWJvdC10b2tlbg.Gsecret.shared-token-value";

#[derive(Default)]
struct Mock {
    /// Guilds the bot is in: (id, name).
    guilds: Mutex<Vec<(String, String)>>,
    left: Mutex<Vec<String>>,
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bot {TOKEN}"))
}

async fn list(
    State(m): State<Arc<Mock>>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Result<Json<Value>, StatusCode> {
    if !authorized(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    // Discord's page size; `after` continues after the last id seen.
    assert_eq!(q.get("limit").map(String::as_str), Some("200"));
    let after = q.get("after").cloned().unwrap_or_default();
    let page: Vec<Value> = m
        .guilds
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _)| after.is_empty() || id.as_str() > after.as_str())
        .take(200)
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect();
    Ok(Json(Value::Array(page)))
}

async fn leave(
    State(m): State<Arc<Mock>>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> StatusCode {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED;
    }
    let mut guilds = m.guilds.lock().unwrap();
    if !guilds.iter().any(|(g, _)| *g == id) {
        return StatusCode::NOT_FOUND;
    }
    guilds.retain(|(g, _)| *g != id);
    m.left.lock().unwrap().push(id);
    StatusCode::NO_CONTENT
}

async fn mock(guilds: &[(&str, &str)]) -> (Arc<Mock>, DiscordRest) {
    let m = Arc::new(Mock::default());
    *m.guilds.lock().unwrap() = guilds
        .iter()
        .map(|(i, n)| ((*i).into(), (*n).into()))
        .collect();
    let app = Router::new()
        .route("/users/@me/guilds", get(list))
        .route("/users/@me/guilds/{id}", delete(leave))
        .with_state(m.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        m,
        DiscordRest::new().with_api_base(format!("http://{addr}")),
    )
}

async fn setup(dir: &Path) -> (std::path::PathBuf, Store) {
    let config = dir.join("agents.toml");
    std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let store = Store::open(dir.join("data").join("agents.db"))
        .await
        .unwrap();
    (config, store)
}

#[tokio::test]
async fn shared_guilds_lists_unclaimed_guilds_or_all_with_their_tenant() {
    let dir = tempfile::tempdir().unwrap();
    let (config, store) = setup(dir.path()).await;
    let a = store.operator().create_tenant("A", "u").await.unwrap().id;
    store
        .tenant(a)
        .claim_guild("111", "Claimed", "u", 90, 20)
        .await
        .unwrap();
    let (_m, rest) = mock(&[
        ("111", "Claimed"),
        ("222", "Stray\u{1b}[31m"),
        ("333", "Other"),
    ])
    .await;

    let out = shared_guilds(&config, TOKEN, &rest, false).await.unwrap();
    assert!(out.starts_with("GUILD ID"), "{out}");
    assert!(!out.contains("111"), "claimed guild hidden: {out}");
    assert!(out.contains("222") && out.contains("333"), "{out}");
    assert!(!out.contains('\u{1b}'), "control characters are replaced");
    assert!(!out.contains(TOKEN));

    let all = shared_guilds(&config, TOKEN, &rest, true).await.unwrap();
    let claimed = all.lines().find(|l| l.starts_with("111")).unwrap();
    assert!(claimed.contains(&a.to_string()), "{all}");
    assert!(
        all.lines()
            .any(|l| l.starts_with("222") && l.contains(" - "))
    );

    store.tenant(a).release_guild("111").await.unwrap();
    let (_m, rest) = mock(&[]).await;
    assert_eq!(
        shared_guilds(&config, TOKEN, &rest, false).await.unwrap(),
        "no unclaimed guilds\n"
    );
}

#[tokio::test]
async fn shared_guilds_follows_pages() {
    let dir = tempfile::tempdir().unwrap();
    let (config, _store) = setup(dir.path()).await;
    let ids: Vec<String> = (0..450).map(|i| format!("{:04}", 1000 + i)).collect();
    let guilds: Vec<(&str, &str)> = ids.iter().map(|i| (i.as_str(), "G")).collect();
    let (_m, rest) = mock(&guilds).await;
    let out = shared_guilds(&config, TOKEN, &rest, false).await.unwrap();
    assert_eq!(out.lines().count(), 1 + 450, "header plus every guild");
}

#[tokio::test]
async fn shared_leave_leaves_only_unclaimed_guilds() {
    let dir = tempfile::tempdir().unwrap();
    let (config, store) = setup(dir.path()).await;
    let a = store.operator().create_tenant("A", "u").await.unwrap().id;
    store
        .tenant(a)
        .claim_guild("111", "Claimed", "u", 90, 20)
        .await
        .unwrap();
    let (m, rest) = mock(&[("111", "Claimed"), ("222", "Stray")]).await;

    let out = shared_leave(&config, TOKEN, &rest, "222").await.unwrap();
    assert_eq!(out, "the shared bot left guild 222\n");
    assert_eq!(*m.left.lock().unwrap(), vec!["222".to_owned()]);

    let err = shared_leave(&config, TOKEN, &rest, "111")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("claimed by tenant"), "{err}");
    assert_eq!(m.left.lock().unwrap().len(), 1, "claimed guild kept");

    let err = shared_leave(&config, TOKEN, &rest, "999")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not in guild 999"), "{err}");

    assert!(shared_leave(&config, TOKEN, &rest, "../x").await.is_err());
    let err = shared_leave(&config, "wrong", &rest, "333")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("rejected the shared bot token"), "{err}");
    assert!(!err.contains("wrong"));
}

#[test]
fn shared_bot_commands_need_the_token_variable() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("agents.toml"), "data_dir = \"data\"\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agentsd"))
        .args(["--config"])
        .arg(dir.path().join("agents.toml"))
        .args(["admin", "shared-guilds"])
        .env_remove("DISCORD_BOT_TOKEN")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("DISCORD_BOT_TOKEN"), "{stderr}");
}

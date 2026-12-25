//! Tasks 10.1–10.3: `/drive connect` OAuth flow (PKCE, offline, drive.file
//! only), callback storing the encrypted refresh token for the link's agent,
//! and the Picker page / `/drive pick` adding files to the allow-list.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::time::{SystemTime, UNIX_EPOCH};

use agents_connector_gdrive::{DRIVE_FILE_SCOPE, DriveError, PICKER_FILES_PATH};
use agents_store::{DriveFileSource, MasterKey, Store};
use agents_web::LinkPayload;
use agents_web::signed_link;
use axum::http::{StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use common::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

fn signed(agent_id: &str, purpose: &str, expires_at: u64) -> String {
    let payload = LinkPayload {
        tenant_id: agents_core::testing::TEST_TENANT_ID,
        agent_key: key_of(agent_id),
        discord_user_id: "discord-user-1".into(),
        purpose: purpose.into(),
        expires_at,
        return_to: None,
    };
    signed_link::sign(&payload, LINK_KEY.as_bytes())
}

fn in_future() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600
}

// ---- 10.1 -------------------------------------------------------------------

#[tokio::test]
async fn connect_link_is_signed_time_limited_and_bound_to_agent() {
    let h = Harness::start().await;
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let link = h
        .gdrive
        .service()
        .connect_link(&spec("agent-a"), "discord-user-1")
        .await
        .unwrap();
    assert!(
        link.as_str()
            .starts_with("https://agents.example.com/drive/connect?t=")
    );
    let token = query(&link, "t").unwrap();
    let payload = signed_link::verify(&token, LINK_KEY.as_bytes(), SystemTime::now()).unwrap();
    assert_eq!(payload.agent_key, key_of("agent-a"));
    assert_eq!(payload.tenant_id, agents_core::testing::TEST_TENANT_ID);
    assert_eq!(payload.discord_user_id, "discord-user-1");
    assert_eq!(payload.purpose, "gdrive-connect");
    // D8: 10 minutes.
    assert!((before + 600..=before + 602).contains(&payload.expires_at));

    let err = h
        .gdrive
        .service()
        .connect_link(&spec("not-enabled"), "u")
        .await
        .unwrap_err();
    assert!(matches!(err, DriveError::NotEnabled(_)), "{err}");
}

#[tokio::test]
async fn authorize_url_requests_only_drive_file_with_pkce_and_offline_access() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;

    assert_eq!(
        authorize.as_str().split('?').next().unwrap(),
        h.mock_url.join("authorize").unwrap().as_str()
    );
    // Exactly one scope parameter, holding exactly drive.file.
    assert_eq!(all_query(&authorize, "scope"), [DRIVE_FILE_SCOPE]);
    assert_eq!(
        DRIVE_FILE_SCOPE,
        "https://www.googleapis.com/auth/drive.file"
    );
    assert!(query(&authorize, "include_granted_scopes").is_none());
    assert_eq!(query(&authorize, "client_id").unwrap(), CLIENT_ID);
    assert_eq!(query(&authorize, "response_type").unwrap(), "code");
    assert_eq!(query(&authorize, "access_type").unwrap(), "offline");
    assert_eq!(query(&authorize, "prompt").unwrap(), "consent");
    assert_eq!(query(&authorize, "code_challenge_method").unwrap(), "S256");
    assert_eq!(
        query(&authorize, "redirect_uri").unwrap(),
        "https://agents.example.com/drive/callback"
    );
    let challenge = query(&authorize, "code_challenge").unwrap();
    assert_eq!(challenge.len(), 43);
    let state = query(&authorize, "state").unwrap();
    assert!(state.len() >= 43);
    // The state never carries the signed link or the agent id in clear.
    assert!(!state.contains("agent-a"));
    assert!(cookie.starts_with("gdrive_oauth_state="));
    assert!(cookie.ends_with(&state));
    // No secret goes to the browser.
    assert!(!authorize.as_str().contains(CLIENT_SECRET));

    // Complete the flow: the code exchange sends the verifier matching the challenge.
    let mut cb = Url::parse("https://agents.example.com/drive/callback").unwrap();
    cb.query_pairs_mut()
        .append_pair("state", &state)
        .append_pair("code", "code-a");
    let resp = h.get(cb.as_str(), Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let exchange = h.mock.token_requests("authorization_code");
    assert_eq!(exchange.len(), 1);
    let form = exchange[0].form();
    let verifier = &form["code_verifier"];
    assert_eq!(
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        challenge
    );
    assert_eq!(
        form["redirect_uri"],
        "https://agents.example.com/drive/callback"
    );
    assert_eq!(form["code"], "code-a");
    // The verifier never left the server before the exchange.
    assert!(!authorize.as_str().contains(verifier.as_str()));
}

#[tokio::test]
async fn invalid_expired_or_tampered_links_do_not_start_oauth() {
    let h = Harness::start().await;
    let good = h
        .gdrive
        .service()
        .connect_link(&spec("agent-a"), "discord-user-1")
        .await
        .unwrap();
    let token = query(&good, "t").unwrap();
    let (body, tag) = token.split_once('.').unwrap();

    // Payload swapped to another agent, keeping the old signature.
    let forged_body = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(
            &json!({"a":"agent-b","u":"discord-user-1","p":"gdrive-connect","e":u64::MAX}),
        )
        .unwrap(),
    );
    let past = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 1;
    let cases = [
        String::new(),
        "garbage".to_owned(),
        format!("{forged_body}.{tag}"),
        format!("{body}.{}", &tag[..tag.len() - 2]),
        signed("agent-a", "gdrive-connect", past),
        // Signed with another key.
        signed_link::sign(
            &LinkPayload {
                tenant_id: agents_core::testing::TEST_TENANT_ID,
                agent_key: key_of("agent-a"),
                discord_user_id: "u".into(),
                purpose: "gdrive-connect".into(),
                expires_at: in_future(),
                return_to: None,
            },
            b"other-key",
        ),
        // A pick link cannot start the connect flow.
        signed("agent-a", "gdrive-pick", in_future()),
        // Agent without the gdrive connector.
        signed("not-enabled", "gdrive-connect", in_future()),
    ];
    for t in cases {
        let resp = h
            .get(&format!("/drive/connect?t={}", urlencode(&t)), None)
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{t}");
        assert!(resp.headers().get(header::LOCATION).is_none(), "{t}");
        assert!(resp.headers().get(header::SET_COOKIE).is_none(), "{t}");
        let page = body_string(resp).await;
        assert!(
            page.contains("Google services") && !page.contains("/drive "),
            "{page}"
        );
        assert!(!page.contains("authorize"), "{page}");
    }
    assert!(h.mock.requests().is_empty());
}

fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

// ---- 10.2 -------------------------------------------------------------------

#[tokio::test]
async fn callback_stores_only_ciphertext_for_the_linking_agent() {
    let dir = std::env::temp_dir().join(format!("gdrive-test-{}", rand_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("agents.db");
    let store = Store::open(&db).await.unwrap();
    let h = Harness::with_store(store.clone()).await;

    let picker = h.connect("agent-a", "code-a").await;
    assert!(
        picker.starts_with("https://agents.example.com/drive/picker?t="),
        "{picker}"
    );

    let key = MasterKey::from_base64(&master_key_b64()).unwrap();
    let refresh = refresh_for("code-a");
    let cred = store
        .drive_credential(&agent("agent-a"), &key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cred.refresh_token.expose(), refresh);
    assert_eq!(cred.scopes, [DRIVE_FILE_SCOPE]);
    // Attributed to agent-a only.
    assert!(!store.has_drive_credential(&agent("agent-b")).await.unwrap());
    // Without the master key the credential cannot be read.
    let other = MasterKey::from_base64(&STANDARD.encode([9u8; 32])).unwrap();
    assert!(
        store
            .drive_credential(&agent("agent-a"), &other)
            .await
            .is_err()
    );

    // The plaintext refresh token (and access token) appear nowhere on disk.
    drop(h);
    store_bytes_do_not_contain(&dir, &[refresh.as_str(), "ya29.ACCESS"]);
    std::fs::remove_dir_all(&dir).ok();
}

fn rand_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn store_bytes_do_not_contain(dir: &std::path::Path, needles: &[&str]) {
    let mut checked = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        checked += bytes.len();
        for n in needles {
            assert!(
                !bytes.windows(n.len()).any(|w| w == n.as_bytes()),
                "plaintext {n:?} found in database files"
            );
        }
    }
    assert!(checked > 0);
}

#[tokio::test]
async fn callback_requires_the_originating_browser_and_single_use_state() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let cb = format!("/drive/callback?state={state}&code=code-a");

    // No / wrong state cookie → rejected, nothing exchanged or stored.
    for c in [None, Some("gdrive_oauth_state=other")] {
        let resp = h.get(&cb, c).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
    // Unknown state, even with a matching cookie.
    let resp = h
        .get(
            "/drive/callback?state=forged&code=code-a",
            Some("gdrive_oauth_state=forged"),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(h.mock.token_requests("authorization_code").is_empty());
    assert!(
        !h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap()
    );

    // Proper callback succeeds once; replaying it fails.
    assert_eq!(
        h.get(&cb, Some(&cookie)).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(
        h.get(&cb, Some(&cookie)).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(h.mock.token_requests("authorization_code").len(), 1);
}

#[tokio::test]
async fn denied_consent_or_rejected_code_stores_nothing() {
    let h = Harness::start().await;
    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&error=access_denied"),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_string(resp).await.contains("not connected"));

    let (authorize, cookie) = h.start_connect("agent-a").await;
    let state = query(&authorize, "state").unwrap();
    let resp = h
        .get(
            &format!("/drive/callback?state={state}&code=bad-code"),
            Some(&cookie),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert!(
        !h.store
            .has_drive_credential(&agent("agent-a"))
            .await
            .unwrap()
    );
}

// ---- 10.3 -------------------------------------------------------------------

#[tokio::test]
async fn picker_page_gets_short_lived_access_token_never_refresh_token() {
    let h = Harness::start().await;
    let picker = h.connect("agent-a", "code-a").await;
    let resp = h.get(&picker, None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    // Origin only: enough for the website-restricted Picker API key, while
    // the signed link token in this page's query never leaves in a Referer.
    assert_eq!(resp.headers()[header::REFERRER_POLICY], "strict-origin");
    let html = body_string(resp).await;

    assert!(
        html.contains(&format!("\"developerKey\":\"{API_KEY}\"")),
        "{html}"
    );
    assert!(html.contains(&format!("\"appId\":\"{PROJECT_NUMBER}\"")));
    assert!(html.contains(".setAppId(cfg.appId)"));
    assert!(html.contains("google.picker.DocsView"));
    // drive-folder-placement: folders can be picked, and the page says what
    // picking a folder grants.
    assert!(html.contains(".setIncludeFolders(true)"));
    assert!(html.contains(".setSelectFolderEnabled(true)"));
    // Separate tabs instead of one flat list of every folder.
    assert!(html.contains(r#"docs("My Drive").setParent("root")"#));
    assert!(html.contains(r#"docs("Shared with me").setOwnedByMe(false)"#));
    assert!(html.contains(r#"docs("Shared drives").setEnableDrives(true)"#));
    assert!(html.contains("does not let the agent read the files already in it"));
    assert!(html.contains("https://apis.google.com/js/api.js"));
    assert!(
        html.contains("ya29.ACCESS-1"),
        "access token handed to the Picker"
    );
    assert!(html.contains(&format!("https://agents.example.com{PICKER_FILES_PATH}")));
    assert!(
        !html.contains(&refresh_for("code-a")),
        "refresh token leaked"
    );
    assert!(!html.contains(CLIENT_SECRET));
}

#[tokio::test]
async fn picker_post_adds_files_and_keeps_existing_entries() {
    let h = Harness::start().await;
    let picker = h.connect("agent-a", "code-a").await;
    let session = query(&Url::parse(&picker).unwrap(), "t").unwrap();
    let a = agent("agent-a");
    h.store
        .add_drive_file(&a, "old-1", "Old", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();

    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({
                "t": session,
                "files": [
                    { "id": "doc-1", "name": "Plan", "mimeType": "application/vnd.google-apps.document" },
                    { "id": "sheet-1", "name": "Budget", "mimeType": "application/vnd.google-apps.spreadsheet" },
                ],
            }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_string(resp).await, r#"{"added":2}"#);

    let mut ids: Vec<_> = h
        .store
        .list_drive_files(&a)
        .await
        .unwrap()
        .into_iter()
        .map(|f| (f.file_id, f.source))
        .collect();
    ids.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        ids,
        [
            ("doc-1".to_owned(), DriveFileSource::Picked),
            ("old-1".to_owned(), DriveFileSource::Picked),
            ("sheet-1".to_owned(), DriveFileSource::Picked),
        ]
    );
    // Nothing leaked into another agent's list.
    assert!(
        h.store
            .list_drive_files(&agent("agent-b"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn picker_post_adds_a_picked_folder_as_one_folder_entry() {
    let h = Harness::start().await;
    let picker = h.connect("agent-a", "code-a").await;
    let session = query(&Url::parse(&picker).unwrap(), "t").unwrap();
    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({
                "t": session,
                "files": [
                    { "id": "folder-1", "name": "訂單", "mimeType": "application/vnd.google-apps.folder" },
                ],
            }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let files = h.store.list_drive_files(&agent("agent-a")).await.unwrap();
    assert_eq!(files.len(), 1, "only the folder itself, never its contents");
    assert_eq!(files[0].file_id, "folder-1");
    assert_eq!(files[0].mime_type, "application/vnd.google-apps.folder");
    assert_eq!(files[0].source, DriveFileSource::Picked);
}

#[tokio::test]
async fn picker_post_requires_a_valid_pick_session() {
    let h = Harness::start().await;
    let picker = h.connect("agent-a", "code-a").await;
    let session = query(&Url::parse(&picker).unwrap(), "t").unwrap();
    let files = json!([{ "id": "doc-1", "name": "Plan", "mimeType": "text/plain" }]);
    let past = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 1;
    let (body, tag) = session.split_once('.').unwrap();
    for t in [
        "nope".to_owned(),
        format!("{body}.{}", &tag[1..]),
        signed("agent-a", "gdrive-pick", past),
        signed("agent-a", "gdrive-connect", in_future()),
    ] {
        let resp = h
            .post_json(PICKER_FILES_PATH, &json!({ "t": t, "files": files }))
            .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{t}");
    }
    // Agent-b's session cannot write while agent-b is not connected.
    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({ "t": signed("agent-b", "gdrive-pick", in_future()), "files": files }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    // Bad ids are refused.
    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({ "t": session, "files": [{ "id": "../x" }] }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        h.store
            .list_drive_files(&agent("agent-a"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        h.store
            .list_drive_files(&agent("agent-b"))
            .await
            .unwrap()
            .is_empty()
    );

    // Expired / tampered picker page links show an error page.
    let resp = h
        .get(
            &format!("/drive/picker?t={}", signed("agent-a", "gdrive-pick", past)),
            None,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn drive_pick_reopens_picker_with_fresh_token_from_stored_refresh_token() {
    let mut h = Harness::start().await;
    let a = agent("agent-a");
    let err = h
        .gdrive
        .service()
        .pick_link(&spec("agent-a"), "u")
        .await
        .unwrap_err();
    assert!(matches!(err, DriveError::NotConnected(_)), "{err}");

    h.connect("agent-a", "code-a").await;
    h.store
        .add_drive_file(&a, "first", "First", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    // Simulate a later `/drive pick` after a restart: no cached access token.
    h.restart();
    h.mock.clear_requests();

    let link = h
        .gdrive
        .service()
        .pick_link(&spec("agent-a"), "discord-user-1")
        .await
        .unwrap();
    assert!(
        link.as_str()
            .starts_with("https://agents.example.com/drive/picker?t=")
    );
    let t = query(&link, "t").unwrap();
    let p = signed_link::verify(&t, LINK_KEY.as_bytes(), SystemTime::now()).unwrap();
    assert_eq!(
        (p.agent_key, p.purpose.as_str()),
        (key_of("agent-a"), "gdrive-pick")
    );

    let html = body_string(h.get(link.as_str(), None).await).await;
    let refreshes = h.mock.token_requests("refresh_token");
    assert_eq!(refreshes.len(), 1);
    assert_eq!(refreshes[0].form()["refresh_token"], refresh_for("code-a"));
    assert!(html.contains("ya29.ACCESS-2"), "freshly minted token");

    let resp = h
        .post_json(
            PICKER_FILES_PATH,
            &json!({ "t": t, "files": [{ "id": "second", "name": "Second", "mimeType": "text/plain" }] }),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let names: Vec<_> = h
        .store
        .list_drive_files(&a)
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.file_id)
        .collect();
    assert!(names.contains(&"first".to_owned()) && names.contains(&"second".to_owned()));
}

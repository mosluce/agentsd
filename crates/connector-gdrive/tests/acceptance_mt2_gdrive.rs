//! Black-box acceptance tests (multi-tenancy wave 2, track D): Drive
//! connector isolation between tenants that use the same agent slug.

mod common;

use std::time::SystemTime;

use agents_connector_gdrive::{CONNECTOR_ID, DriveError};
use agents_core::connector::ToolError;
use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentKey, AgentSpec, TenantId};
use agents_store::{AgentDefinition, DriveFileSource, Store};
use agents_web::{LinkPayload, signed_link};
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use serde_json::json;
use url::Url;

async fn tenant_b(store: &Store) -> AgentSpec {
    let tenant = TenantId::random();
    store
        .operator()
        .ensure_tenant(tenant, "tenant-b")
        .await
        .unwrap();
    let mut spec = spec("agent-a");
    spec.tenant_id = tenant;
    spec.key = AgentKey::derive(tenant, &spec.id);
    store
        .tenant(tenant)
        .upsert_agent(
            spec.key,
            AgentDefinition {
                slug: spec.id.clone(),
                name: spec.name.clone(),
                model: spec.model.clone(),
                effort: spec.effort,
                network: spec.network,
                instructions: String::new(),
                connectors: vec![CONNECTOR_ID.to_owned()],
                resources: None,
                disabled: false,
            },
        )
        .await
        .unwrap();
    spec
}

fn link(tenant: TenantId, key: AgentKey, purpose: &str, path: &str) -> Url {
    let payload = LinkPayload::new(
        tenant,
        key,
        "user-1",
        purpose,
        SystemTime::now(),
        std::time::Duration::from_secs(600),
    );
    let mut url = Url::parse(&format!("{PUBLIC_URL}{path}")).unwrap();
    url.query_pairs_mut()
        .append_pair("t", &signed_link::sign(&payload, LINK_KEY.as_bytes()));
    url
}

/// Starts the OAuth flow for `s`; returns (authorize url, state cookie).
async fn start(h: &Harness, s: &AgentSpec) -> (Url, String) {
    let resp = h
        .get(
            link(s.tenant_id, s.key, "gdrive-connect", "/drive/connect").as_str(),
            None,
        )
        .await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let authorize = Url::parse(location(&resp)).unwrap();
    let cookie = resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    (authorize, cookie)
}

fn callback_url(authorize: &Url, code: &str) -> Url {
    let mut cb = Url::parse(&format!("{PUBLIC_URL}/drive/callback")).unwrap();
    cb.query_pairs_mut()
        .append_pair("state", &query(authorize, "state").unwrap())
        .append_pair("code", code);
    cb
}

async fn connect_as(h: &Harness, s: &AgentSpec, code: &str) -> StatusCode {
    let (authorize, cookie) = start(h, s).await;
    h.get(callback_url(&authorize, code).as_str(), Some(&cookie))
        .await
        .status()
}

fn pick_session(s: &AgentSpec) -> String {
    query(
        &link(s.tenant_id, s.key, "gdrive-pick", "/drive/picker"),
        "t",
    )
    .unwrap()
}

#[tokio::test]
async fn signed_link_payload_names_tenant_and_agent_key() {
    let h = Harness::start().await;
    let a = spec("agent-a");
    let url = h.gdrive.service().connect_link(&a, "u").await.unwrap();
    let token = query(&url, "t").unwrap();
    let (body, _) = token.split_once('.').unwrap();
    let decoded = String::from_utf8(URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    assert!(decoded.contains(&a.tenant_id.to_string()), "{decoded}");
    assert!(decoded.contains(&a.key.to_string()), "{decoded}");
}

#[tokio::test]
async fn each_same_slug_agent_uses_only_its_own_credential() {
    let mut h = Harness::start().await;
    let a = spec("agent-a");
    let b = tenant_b(&h.store).await;
    assert_eq!(connect_as(&h, &a, "code-a").await, StatusCode::SEE_OTHER);
    assert_eq!(connect_as(&h, &b, "code-b").await, StatusCode::SEE_OTHER);
    h.mock.add_file("fa", "A", "text/plain", "A-DATA");
    h.mock.add_file("fb", "B", "text/plain", "B-DATA");
    for (s, id) in [(&a, "fa"), (&b, "fb")] {
        h.store
            .tenant(s.tenant_id)
            .agent(s.key)
            .await
            .unwrap()
            .add_drive_file(id, id, "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();
    }
    // Empty the in-memory token cache so tokens are refreshed from the store.
    h.restart();
    h.mock.clear_requests();
    let c = h.gdrive.connector();
    let out = c
        .call_tool(&b, "read_file", json!({"file_id": "fb"}))
        .await
        .unwrap();
    assert!(out.text.contains("B-DATA"));
    let refreshes = h.mock.token_requests("refresh_token");
    assert_eq!(refreshes.len(), 1);
    assert_eq!(refreshes[0].form()["refresh_token"], refresh_for("code-b"));
    let err = c
        .call_tool(&b, "read_file", json!({"file_id": "fa"}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::ResourceNotAuthorized(_)), "{err}");
    let err = c
        .call_tool(&a, "read_file", json!({"file_id": "fb"}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::ResourceNotAuthorized(_)), "{err}");
    let out = c
        .call_tool(&a, "read_file", json!({"file_id": "fa"}))
        .await
        .unwrap();
    assert!(out.text.contains("A-DATA"));
    let refreshes = h.mock.token_requests("refresh_token");
    assert_eq!(refreshes.len(), 2);
    assert_eq!(refreshes[1].form()["refresh_token"], refresh_for("code-a"));
}

#[tokio::test]
async fn disconnecting_one_tenant_leaves_the_same_slug_agent_connected() {
    let h = Harness::start().await;
    let a = spec("agent-a");
    let b = tenant_b(&h.store).await;
    connect_as(&h, &a, "code-a").await;
    connect_as(&h, &b, "code-b").await;
    let svc = h.gdrive.service();

    // A spec claiming A's key under B's tenant is "not found": disconnect is
    // a no-op for it.
    let mut forged = a.clone();
    forged.tenant_id = b.tenant_id;
    let r = svc.disconnect(&forged).await.unwrap();
    assert!(!r.had_credential);
    let a_store = h.store.tenant(a.tenant_id).agent(a.key).await.unwrap();
    assert!(a_store.has_drive_credential().await.unwrap());

    let r = svc.disconnect(&b).await.unwrap();
    assert!(r.had_credential);
    assert!(a_store.has_drive_credential().await.unwrap());
    let b_store = h.store.tenant(b.tenant_id).agent(b.key).await.unwrap();
    assert!(!b_store.has_drive_credential().await.unwrap());
    assert!(!h.mock.state().revoked.contains(&refresh_for("code-a")));
}

#[tokio::test]
async fn other_tenants_credential_does_not_satisfy_pick_or_connect() {
    let h = Harness::start().await;
    let a = spec("agent-a");
    let b = tenant_b(&h.store).await;
    connect_as(&h, &a, "code-a").await;
    let err = h.gdrive.service().pick_link(&b, "u").await.unwrap_err();
    assert!(matches!(err, DriveError::NotConnected(_)), "{err}");
    let mut forged = a.clone();
    forged.tenant_id = b.tenant_id;
    assert!(h.gdrive.service().connect_link(&forged, "u").await.is_err());
    assert!(h.gdrive.service().pick_link(&forged, "u").await.is_err());
}

#[tokio::test]
async fn picker_post_only_touches_the_sessions_tenant() {
    let h = Harness::start().await;
    let a = spec("agent-a");
    let b = tenant_b(&h.store).await;
    connect_as(&h, &a, "code-a").await;
    connect_as(&h, &b, "code-b").await;
    let post = format!("{PUBLIC_URL}/drive/picker/files");
    let resp = h
        .post_json(
            &post,
            &json!({"t": pick_session(&b), "files": [{"id": "only-b", "name": "n", "mimeType": "text/plain"}]}),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let a_store = h.store.tenant(a.tenant_id).agent(a.key).await.unwrap();
    let b_store = h.store.tenant(b.tenant_id).agent(b.key).await.unwrap();
    assert!(a_store.drive_file("only-b").await.unwrap().is_none());
    assert!(b_store.drive_file("only-b").await.unwrap().is_some());

    // Tampered tenant, old signature.
    let tok = pick_session(&a);
    let (body, tag) = tok.split_once('.').unwrap();
    let mut p: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    p["t"] = json!(b.tenant_id.to_string());
    let forged = format!(
        "{}.{tag}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&p).unwrap())
    );
    let resp = h
        .post_json(
            &post,
            &json!({"t": forged, "files": [{"id": "evil", "name": "n", "mimeType": "x"}]}),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Validly signed, mismatched (tenant, key) pair.
    let mismatched = query(
        &link(b.tenant_id, a.key, "gdrive-pick", "/drive/picker"),
        "t",
    )
    .unwrap();
    let resp = h
        .post_json(
            &post,
            &json!({"t": mismatched, "files": [{"id": "evil", "name": "n", "mimeType": "x"}]}),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = h
        .get(
            link(b.tenant_id, a.key, "gdrive-pick", "/drive/picker").as_str(),
            None,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    for s in [&a, &b] {
        let st = h.store.tenant(s.tenant_id).agent(s.key).await.unwrap();
        assert!(st.drive_file("evil").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn callback_for_a_deleted_tenant_stores_nothing_and_skips_google() {
    let h = Harness::start().await;
    let b = tenant_b(&h.store).await;
    let (authorize, cookie) = start(&h, &b).await;
    h.store.tenant(b.tenant_id).delete_tenant().await.unwrap();
    h.mock.clear_requests();
    let resp = h
        .get(callback_url(&authorize, "code-b").as_str(), Some(&cookie))
        .await;
    assert!(
        !resp.status().is_success() && !resp.status().is_redirection(),
        "{}",
        resp.status()
    );
    assert!(h.mock.token_requests("authorization_code").is_empty());
    assert!(h.store.tenant(b.tenant_id).agent(b.key).await.is_err());
}

#[tokio::test]
async fn rejection_pages_and_tool_errors_never_leak_secrets() {
    let h = Harness::start().await;
    let a = spec("agent-a");
    let b = tenant_b(&h.store).await;
    connect_as(&h, &a, "code-a").await;
    let mut bodies = vec![];
    for url in [
        link(b.tenant_id, a.key, "gdrive-connect", "/drive/connect"),
        link(
            TenantId::random(),
            b.key,
            "gdrive-connect",
            "/drive/connect",
        ),
        link(TEST_TENANT_ID, b.key, "gdrive-pick", "/drive/picker"),
    ] {
        let resp = h.get(url.as_str(), None).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        bodies.push(body_string(resp).await);
    }
    let err = h
        .gdrive
        .connector()
        .call_tool(&b, "list_files", json!({}))
        .await
        .unwrap_err();
    bodies.push(err.to_string());
    let mut secrets = vec![
        LINK_KEY.to_owned(),
        CLIENT_SECRET.to_owned(),
        refresh_for("code-a"),
    ];
    secrets.extend(h.mock.all_secrets());
    for body in bodies {
        for s in &secrets {
            assert!(!body.contains(s), "leaked {s} in {body}");
        }
    }
}

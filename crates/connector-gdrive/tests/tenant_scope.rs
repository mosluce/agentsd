//! Tenant scoping of the Drive connector: signed links are bound to a tenant
//! and agent key, the callback only stores credentials for an agent that
//! belongs to the link's tenant, and tools never cross tenants even when two
//! tenants have an agent with the same slug.

mod common;

use std::time::SystemTime;

use agents_connector_gdrive::CONNECTOR_ID;
use agents_core::connector::ToolError;
use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentKey, AgentSpec, TenantId};
use agents_store::{AgentDefinition, DriveFileSource, Store};
use agents_web::LinkPayload;
use agents_web::signed_link;
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::*;
use serde_json::json;
use url::Url;

/// A second tenant with an agent of the same slug as the harness's
/// `agent-a`, with the gdrive connector enabled.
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

fn sign_for(tenant: TenantId, key: AgentKey, purpose: &str) -> String {
    let payload = LinkPayload::new(
        tenant,
        key,
        "discord-user-1",
        purpose,
        SystemTime::now(),
        std::time::Duration::from_secs(600),
    );
    let token = signed_link::sign(&payload, LINK_KEY.as_bytes());
    let mut url = Url::parse(&format!("{PUBLIC_URL}/drive/connect")).unwrap();
    url.query_pairs_mut().append_pair("t", &token);
    url.to_string()
}

#[tokio::test]
async fn link_with_tampered_tenant_is_rejected() {
    let h = Harness::start().await;
    let b = tenant_b(&h.store).await;
    let link = h
        .gdrive
        .service()
        .connect_link(&spec("agent-a"), "u")
        .await
        .unwrap();
    let token = query(&link, "t").unwrap();
    let (body, tag) = token.split_once('.').unwrap();

    // Rewrite the tenant but keep the old signature.
    let mut payload: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    payload["t"] = json!(b.tenant_id.to_string());
    let forged = format!(
        "{}.{tag}",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
    );
    let mut url = Url::parse(&format!("{PUBLIC_URL}/drive/connect")).unwrap();
    url.query_pairs_mut().append_pair("t", &forged);
    let resp = h.get(url.as_str(), None).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn validly_signed_link_naming_an_agent_of_another_tenant_is_rejected() {
    let h = Harness::start().await;
    let b = tenant_b(&h.store).await;
    // Test-tenant agent-a's key under tenant B's id: the signature is valid
    // but the agent does not belong to that tenant.
    let mismatched = sign_for(b.tenant_id, spec("agent-a").key, "gdrive-connect");
    assert_eq!(
        h.get(&mismatched, None).await.status(),
        StatusCode::FORBIDDEN
    );
    // And the other way round.
    let mismatched = sign_for(TEST_TENANT_ID, b.key, "gdrive-connect");
    assert_eq!(
        h.get(&mismatched, None).await.status(),
        StatusCode::FORBIDDEN
    );
    // An unknown tenant.
    let unknown = sign_for(TenantId::random(), b.key, "gdrive-connect");
    assert_eq!(h.get(&unknown, None).await.status(), StatusCode::FORBIDDEN);
    // The matching pair is accepted.
    let ok = sign_for(b.tenant_id, b.key, "gdrive-connect");
    assert!(h.get(&ok, None).await.status().is_redirection());
}

#[tokio::test]
async fn callback_stores_the_credential_only_for_the_links_tenant() {
    let h = Harness::start().await;
    let b = tenant_b(&h.store).await;
    let link = sign_for(b.tenant_id, b.key, "gdrive-connect");
    let resp = h.get(&link, None).await;
    assert!(resp.status().is_redirection());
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
    let mut cb = Url::parse(&format!("{PUBLIC_URL}/drive/callback")).unwrap();
    cb.query_pairs_mut()
        .append_pair("state", &query(&authorize, "state").unwrap())
        .append_pair("code", "code-b");
    let resp = h.get(cb.as_str(), Some(&cookie)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);

    let b_store = h.store.tenant(b.tenant_id).agent(b.key).await.unwrap();
    assert!(b_store.has_drive_credential().await.unwrap());
    // The same-slug agent of the test tenant is untouched.
    let a_store = h
        .store
        .tenant(TEST_TENANT_ID)
        .agent(spec("agent-a").key)
        .await
        .unwrap();
    assert!(!a_store.has_drive_credential().await.unwrap());
}

#[tokio::test]
async fn drive_tools_do_not_cross_tenants_with_the_same_slug() {
    let h = Harness::start().await;
    h.connect("agent-a", "code-a").await;
    let a = spec("agent-a");
    let a_store = h.store.tenant(a.tenant_id).agent(a.key).await.unwrap();
    h.mock
        .add_file("a-doc", "A's file", "text/plain", "tenant A data");
    a_store
        .add_drive_file("a-doc", "A's file", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();

    // Tenant B's same-slug agent is not connected: it sees nothing of A.
    let b = tenant_b(&h.store).await;
    let c = h.gdrive.connector();
    let err = c.call_tool(&b, "list_files", json!({})).await.unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");
    let err = c
        .call_tool(&b, "read_file", json!({ "file_id": "a-doc" }))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");

    // Even once B is connected with its own credential, A's file stays out
    // of reach and B's list is its own.
    let b_store = h.store.tenant(b.tenant_id).agent(b.key).await.unwrap();
    b_store
        .save_drive_credential(
            &agents_store::MasterKey::from_base64(&master_key_b64()).unwrap(),
            &agents_store::SecretString::new(refresh_for("code-b")),
            &["https://www.googleapis.com/auth/drive.file".to_owned()],
        )
        .await
        .unwrap();
    h.mock.clear_requests();
    let list = c.call_tool(&b, "list_files", json!({})).await.unwrap();
    assert!(!list.text.contains("a-doc"), "{}", list.text);
    let err = c
        .call_tool(&b, "read_file", json!({ "file_id": "a-doc" }))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::ResourceNotAuthorized(_)), "{err}");
    assert!(h.mock.requests().is_empty(), "no Google request for B");

    // A still reads its own file.
    let out = c
        .call_tool(&a, "read_file", json!({ "file_id": "a-doc" }))
        .await
        .unwrap();
    assert!(out.text.contains("tenant A data"), "{}", out.text);

    // An agent that is not in its claimed tenant gets nothing either.
    let mut forged = a.clone();
    forged.tenant_id = b.tenant_id;
    let err = c
        .call_tool(&forged, "list_files", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::NotAuthorized(_)), "{err}");
}

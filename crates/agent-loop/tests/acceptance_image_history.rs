//! Blind acceptance tests of agent-image-input (agent loop side): images of
//! a user message reach the first model request, stay in the conversation
//! history (stored privately, not in the workspace and not as base64 in
//! `messages`), are expanded up to the history limit, are explained when the
//! model cannot see them, never leak across agents / tenants, are metered
//! only through provider-reported tokens, and survive a switch to an OpenAI
//! model.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::HashMap;
use std::sync::Arc;

use agents_agent_loop::images::{DEFAULT_IMAGE_HISTORY_MAX, hydrate_images, reference_block};
use agents_agent_loop::testing::{FakeProvider, text_response, usage};
use agents_agent_loop::{
    AgentLoop, InputImage, MessageContext, PlatformResolver, Pricing, RunInput,
};
use agents_core::config::{PricingEntry, ProviderKind as ConfigKind};
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, AgentSpec, RunId, TenantId};
use agents_model::{MessagesRequest, OpenAiProvider, ProviderSet};
use agents_store::NewImage;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::openai::{FakeOpenAi, PLATFORM_OPENAI_KEY, input_items};
use common::*;
use serde_json::{Value, json};

// ---------------------------------------------------------------- helpers

/// A distinctive payload per image tag (the loop never decodes; the bytes
/// only have to be recognisable in requests and in the database).
fn payload(tag: &str) -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.extend_from_slice(format!("IMAGE-PAYLOAD-{tag}-").as_bytes());
    v.extend((0..512u32).map(|i| (i.wrapping_mul(31) ^ tag.len() as u32) as u8));
    v
}

/// A 64-hex-char fake sha256 unique per tag.
fn fake_sha(tag: &str) -> String {
    let mut s: String = tag.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    while s.len() < 64 {
        s.push('0');
    }
    s.truncate(64);
    s
}

fn image(tag: &str, media_type: &str) -> InputImage {
    InputImage {
        media_type: media_type.into(),
        data: payload(tag),
        sha256: fake_sha(tag),
        width: 640,
        height: 480,
        name: format!("{tag}.png"),
        path: format!("/workspace/inbox/m-{tag}/{tag}.png"),
    }
}

fn png(tag: &str) -> InputImage {
    image(tag, "image/png")
}

fn b64(tag: &str) -> String {
    STANDARD.encode(payload(tag))
}

fn input_for<'a>(
    h: &'a Harness,
    agent: &'a AgentSpec,
    key: &str,
    text: &str,
    images: Vec<InputImage>,
) -> RunInput<'a> {
    RunInput {
        agent,
        run_id: RunId::new(),
        conversation: thread(key),
        user_text: text.into(),
        context: MessageContext {
            sent_at: None,
            user_name: Some("tester".into()),
            images,
            skill_edits: None,
            timezone: None,
        },
        tools: vec![],
        observer: None,
        skills: Vec::new(),
        trace: None,
        sandbox: Arc::new(h.sandbox.clone()) as Arc<dyn ToolSandbox>,
    }
}

async fn run_with(
    h: &Harness,
    lp: &AgentLoop,
    key: &str,
    text: &str,
    images: Vec<InputImage>,
) -> agents_agent_loop::RunOutcome {
    lp.run(input_for(h, &h.agent, key, text, images)).await
}

/// Every `image` block of a request, in order, as (media_type, data).
fn image_blocks(req: &MessagesRequest) -> Vec<(String, String)> {
    req.messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "image")
        .map(|b| {
            assert_eq!(b["source"]["type"], "base64", "{b}");
            (
                b["source"]["media_type"].as_str().unwrap().to_owned(),
                b["source"]["data"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Text of every text block of a request.
fn texts(req: &MessagesRequest) -> Vec<String> {
    req.messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

async fn sql_count(h: &Harness, sql: &str) -> i64 {
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    n
}

/// Every stored message content of the agent's conversations, as one JSON
/// string straight from the database.
async fn all_stored_content(h: &Harness) -> String {
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar("SELECT content_json FROM messages")
        .fetch_all(&pool)
        .await
        .unwrap();
    pool.close().await;
    rows.join("\n")
}

// ------------------------------------------------- 詢問一張照片

#[tokio::test]
async fn first_model_call_contains_the_image_before_the_user_text() {
    let mut h = Harness::new().await;
    h.agent.model = "claude-opus-5-5".into();
    h.provider.push_response(text_response("It is a cat."));
    let lp = h.agent_loop();
    let out = run_with(
        &h,
        &lp,
        "t-photo",
        "這是什麼",
        vec![image("cat", "image/jpeg")],
    )
    .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    // No tool needed: one model call answers.
    assert_eq!(out.model_calls, 1);

    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 1);
    let last = reqs[0].messages.last().unwrap();
    assert_eq!(last["role"], "user");
    let content = last["content"].as_array().unwrap();
    let img_pos = content
        .iter()
        .position(|b| b["type"] == "image")
        .unwrap_or_else(|| panic!("no image block in the first request: {last}"));
    let text_pos = content
        .iter()
        .position(|b| b["type"] == "text" && b["text"].as_str().unwrap().contains("這是什麼"))
        .expect("user text in the request");
    assert!(
        img_pos < text_pos,
        "image must precede the user text: {last}"
    );
    assert_eq!(content[img_pos]["source"]["type"], "base64");
    assert_eq!(content[img_pos]["source"]["media_type"], "image/jpeg");
    assert_eq!(content[img_pos]["source"]["data"], b64("cat"));
    // Nothing internal leaks to the provider.
    let s = serde_json::to_string(&reqs[0].messages).unwrap();
    assert!(!s.contains("platform_image"), "{s}");
}

#[tokio::test]
async fn several_images_keep_their_order_in_the_first_request() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("ok"));
    let lp = h.agent_loop();
    let out = run_with(
        &h,
        &lp,
        "t-order",
        "compare",
        vec![png("a1"), png("b2"), png("c3")],
    )
    .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let blocks = image_blocks(&h.provider.requests()[0]);
    let datas: Vec<String> = blocks.into_iter().map(|(_, d)| d).collect();
    assert_eq!(datas, vec![b64("a1"), b64("b2"), b64("c3")]);
}

// ------------------------------------------------- 追問先前的圖片

#[tokio::test]
async fn follow_up_in_the_same_conversation_still_sends_the_image_also_after_restart() {
    let mut h = Harness::new().await;
    h.provider.push_response(text_response("Total is 42."));
    h.provider.push_response(text_response("2026-11-01."));
    h.provider.push_response(text_response("Store X."));
    let lp = h.agent_loop();
    let first = run_with(
        &h,
        &lp,
        "t-receipt",
        "金額多少",
        vec![image("receipt", "image/jpeg")],
    )
    .await;
    assert!(first.result.is_success(), "{:?}", first.result);

    let second = run_with(&h, &lp, "t-receipt", "日期是哪天", vec![]).await;
    assert!(second.result.is_success(), "{:?}", second.result);
    assert_eq!(second.conversation_id, first.conversation_id);
    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        image_blocks(&reqs[1]),
        vec![("image/jpeg".to_owned(), b64("receipt"))],
        "the second run's request must still contain the receipt image"
    );

    // Platform restart: a fresh store handle and loop on the same DB file.
    h.reopen().await;
    let lp2 = AgentLoop::new(
        Arc::new(h.provider.clone()),
        h.store.clone(),
        h.pricing.clone(),
        h.limits,
    );
    let third = run_with(&h, &lp2, "t-receipt", "哪家店", vec![]).await;
    assert!(third.result.is_success(), "{:?}", third.result);
    assert_eq!(third.conversation_id, first.conversation_id);
    let reqs = h.provider.requests();
    assert_eq!(
        image_blocks(&reqs[2]),
        vec![("image/jpeg".to_owned(), b64("receipt"))],
        "after a restart the image is still sent"
    );
}

// ------------------------------------------------- Agent 改寫 inbox 不影響歷史

#[tokio::test]
async fn deleting_the_workspace_file_does_not_remove_the_image_from_history() {
    let mut h = Harness::new().await;
    // A private workspace for this test.
    h.agent.workspace_dir = h.dir.path().join("ws");
    let inbox = h.agent.workspace_dir.join("inbox").join("m-shot");
    std::fs::create_dir_all(&inbox).unwrap();
    let file = inbox.join("shot.png");
    std::fs::write(&file, payload("shot")).unwrap();

    h.provider.push_response(text_response("an error dialog"));
    h.provider
        .push_response(text_response("still an error dialog"));
    let lp = h.agent_loop();
    let mut img = png("shot");
    img.name = "shot.png".into();
    img.path = "/workspace/inbox/m-shot/shot.png".into();
    let first = run_with(&h, &lp, "t-inbox", "what is this", vec![img]).await;
    assert!(first.result.is_success(), "{:?}", first.result);

    // The agent deletes (or rewrites) the inbox file.
    std::fs::remove_file(&file).unwrap();
    std::fs::remove_dir_all(h.agent.workspace_dir.join("inbox")).unwrap();

    let second = run_with(&h, &lp, "t-inbox", "and that image again?", vec![]).await;
    assert!(second.result.is_success(), "{:?}", second.result);
    assert_eq!(
        image_blocks(&h.provider.requests()[1]),
        vec![("image/png".to_owned(), b64("shot"))]
    );
}

#[tokio::test]
async fn rewriting_the_workspace_file_does_not_change_the_image_sent() {
    let mut h = Harness::new().await;
    h.agent.workspace_dir = h.dir.path().join("ws2");
    let inbox = h.agent.workspace_dir.join("inbox").join("m-orig");
    std::fs::create_dir_all(&inbox).unwrap();
    let file = inbox.join("orig.png");
    std::fs::write(&file, payload("orig")).unwrap();

    h.provider.push_response(text_response("a"));
    h.provider.push_response(text_response("b"));
    let lp = h.agent_loop();
    let mut img = png("orig");
    img.path = "/workspace/inbox/m-orig/orig.png".into();
    run_with(&h, &lp, "t-rewrite", "look", vec![img]).await;
    std::fs::write(&file, payload("TAMPERED")).unwrap();
    run_with(&h, &lp, "t-rewrite", "again", vec![]).await;
    assert_eq!(
        image_blocks(&h.provider.requests()[1]),
        vec![("image/png".to_owned(), b64("orig"))]
    );
}

// ------------------------------------------------- 超過展開上限

#[tokio::test]
async fn only_the_newest_ten_images_are_expanded_older_become_placeholders() {
    let h = Harness::new().await;
    assert_eq!(h.limits.image_history_max, DEFAULT_IMAGE_HISTORY_MAX);
    assert_eq!(DEFAULT_IMAGE_HISTORY_MAX, 10);
    let lp = h.agent_loop();
    for i in 0..12 {
        h.provider
            .push_response(text_response(&format!("seen {i}")));
        let out = run_with(
            &h,
            &lp,
            "t-many",
            &format!("image {i}"),
            vec![png(&format!("img{i:02}"))],
        )
        .await;
        assert!(out.result.is_success(), "{i}: {:?}", out.result);
    }
    h.provider.push_response(text_response("summary"));
    let out = run_with(&h, &lp, "t-many", "summarise all", vec![]).await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let reqs = h.provider.requests();
    let last = reqs.last().unwrap();
    let blocks = image_blocks(last);
    assert_eq!(blocks.len(), 10, "exactly 10 images expanded");
    let expected: Vec<String> = (2..12).map(|i| b64(&format!("img{i:02}"))).collect();
    assert_eq!(
        blocks.into_iter().map(|(_, d)| d).collect::<Vec<_>>(),
        expected,
        "the newest 10, in conversation order"
    );
    let all_text = texts(last).join("\n");
    for i in 0..2 {
        let name = format!("img{i:02}.png");
        let path = format!("/workspace/inbox/m-img{i:02}/img{i:02}.png");
        let placeholder = texts(last)
            .into_iter()
            .find(|t| t.contains(&name) && t.contains(&path))
            .unwrap_or_else(|| panic!("no placeholder naming {name} and {path}: {all_text}"));
        assert!(!placeholder.is_empty());
    }
    // The newest ones are not also mentioned as omitted.
    assert!(!all_text.contains("omitted: img11.png"), "{all_text}");
}

#[tokio::test]
async fn image_history_limit_is_configurable() {
    let mut h = Harness::new().await;
    h.limits.image_history_max = 2;
    let lp = h.agent_loop();
    for i in 0..3 {
        h.provider.push_response(text_response("ok"));
        run_with(&h, &lp, "t-lim", "x", vec![png(&format!("lim{i}"))]).await;
    }
    let reqs = h.provider.requests();
    let blocks = image_blocks(reqs.last().unwrap());
    assert_eq!(
        blocks.into_iter().map(|(_, d)| d).collect::<Vec<_>>(),
        vec![b64("lim1"), b64("lim2")]
    );
}

// ------------------------------------------------- 模型看不到圖片時的告知

#[test]
fn without_vision_the_note_says_the_model_cannot_see_and_must_not_use_tools() {
    let img = png("blind");
    let mut messages = vec![json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "[context] current time: x"},
            reference_block(&img),
            {"type": "text", "text": "這是什麼"},
        ],
    })];
    let mut loaded = HashMap::new();
    loaded.insert(
        img.sha256.clone(),
        (img.media_type.clone(), img.data.clone()),
    );
    hydrate_images(&mut messages, &loaded, false, 10);
    let s = serde_json::to_string(&messages).unwrap();
    assert!(
        !s.contains("\"image\""),
        "no image block for a blind model: {s}"
    );
    assert!(!s.contains("platform_image"), "{s}");
    assert!(!s.contains(&b64("blind")), "{s}");
    let content = messages[0]["content"].as_array().unwrap();
    assert_eq!(content.len(), 3);
    let note = content[1]["text"]
        .as_str()
        .expect("a text note replaces the image");
    let lower = note.to_lowercase();
    assert!(note.contains("blind.png"), "names the file: {note}");
    assert!(lower.contains("cannot see"), "says it cannot see: {note}");
    assert!(
        lower.contains("not support image"),
        "says the model does not support images: {note}"
    );
    assert!(
        lower.contains("do not try to view") && lower.contains("tool"),
        "tells the model not to use tools: {note}"
    );
    assert!(
        lower.contains("tell the user"),
        "tells it to tell the user: {note}"
    );
    // The user text stays after the note.
    assert_eq!(content[2]["text"], "這是什麼");
}

#[test]
fn hydrate_with_vision_turns_a_reference_into_a_base64_image_block() {
    let img = image("hv", "image/webp");
    let mut messages = vec![json!({"role": "user", "content": [reference_block(&img)]})];
    let mut loaded = HashMap::new();
    loaded.insert(
        img.sha256.clone(),
        (img.media_type.clone(), img.data.clone()),
    );
    hydrate_images(&mut messages, &loaded, true, 10);
    assert_eq!(
        messages[0]["content"][0],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/webp", "data": b64("hv")}})
    );
}

// ------------------------------------------------- 歷史不含 base64

#[tokio::test]
async fn stored_history_has_references_but_no_image_bytes() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("ok"));
    let lp = h.agent_loop();
    let img = png("stored");
    let out = run_with(&h, &lp, "t-store", "keep this", vec![img.clone()]).await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let history = h.history(out.conversation_id.unwrap()).await;
    let s = serde_json::to_string(&history.iter().map(|m| &m.content).collect::<Vec<_>>()).unwrap();
    assert!(
        !s.contains(&b64("stored")),
        "history must not hold base64 data: {s}"
    );
    assert!(!s.contains("\"data\""), "{s}");
    assert!(
        s.contains(&img.sha256),
        "the reference keeps the sha256: {s}"
    );
    let raw = all_stored_content(&h).await;
    assert!(
        !raw.contains(&b64("stored")),
        "messages table holds no base64"
    );
    assert!(!raw.contains("\"type\":\"image\""), "{raw}");

    // The image bytes are in the agent's private image store instead.
    let agent_store = h
        .store
        .tenant(h.agent.tenant_id)
        .agent(h.agent.key)
        .await
        .unwrap();
    let got = agent_store
        .get_images(std::slice::from_ref(&img.sha256))
        .await
        .unwrap();
    let stored = got.get(&img.sha256).expect("image stored for the agent");
    assert_eq!(stored.media_type, "image/png");
    assert_eq!(stored.data, img.data);
}

// ------------------------------------------------- 圖片不跨 Agent 或租戶外流

fn other_tenant_agent(slug: &str, tenant: TenantId) -> AgentSpec {
    let mut a = agent_spec(slug);
    a.tenant_id = tenant;
    a.key = AgentKey::derive(tenant, &a.id);
    a
}

#[tokio::test]
async fn same_image_in_two_tenants_survives_deleting_one_agent() {
    let h = Harness::new().await;
    let tenant_b = TenantId::from_u128(0xB0B0_0000_0000_0000_0000_0000_0000_0042);
    let agent_b = other_tenant_agent("bravo", tenant_b);
    h.register(&agent_b).await;
    let lp = h.agent_loop();

    // Same bytes, same sha, for both tenants.
    h.provider.push_response(text_response("A sees it"));
    let a1 = run_with(&h, &lp, "t-a", "what", vec![png("shared")]).await;
    assert!(a1.result.is_success(), "{:?}", a1.result);
    h.provider.push_response(text_response("B sees it"));
    let b1 = lp
        .run(input_for(&h, &agent_b, "t-b", "what", vec![png("shared")]))
        .await;
    assert!(b1.result.is_success(), "{:?}", b1.result);

    let sha = fake_sha("shared");
    assert_eq!(
        sql_count(
            &h,
            &format!("SELECT COUNT(*) FROM message_images WHERE sha256 = '{sha}'")
        )
        .await,
        2,
        "stored once per agent"
    );

    // Tenant A deletes its agent.
    assert!(
        h.store
            .tenant(h.agent.tenant_id)
            .delete_agent(h.agent.key)
            .await
            .unwrap()
    );
    assert_eq!(
        sql_count(
            &h,
            &format!(
                "SELECT COUNT(*) FROM message_images WHERE tenant_id = '{}'",
                h.agent.tenant_id
            )
        )
        .await,
        0,
        "tenant A keeps no image"
    );

    // Tenant B's conversation still sees the image.
    h.provider.push_response(text_response("still here"));
    let b2 = lp
        .run(input_for(&h, &agent_b, "t-b", "again?", vec![]))
        .await;
    assert!(b2.result.is_success(), "{:?}", b2.result);
    assert_eq!(
        image_blocks(h.provider.requests().last().unwrap()),
        vec![("image/png".to_owned(), b64("shared"))]
    );
}

#[tokio::test]
async fn another_agents_image_is_not_readable_or_sent() {
    let h = Harness::new().await;
    let mut beta = agent_spec("beta");
    beta.instructions = "beta".into();
    h.register(&beta).await;
    let tenant_c = TenantId::from_u128(0xC0C0_0000_0000_0000_0000_0000_0000_0007);
    let gamma = other_tenant_agent("gamma", tenant_c);
    h.register(&gamma).await;

    let a = h
        .store
        .tenant(h.agent.tenant_id)
        .agent(h.agent.key)
        .await
        .unwrap();
    let data = payload("secret");
    let sha = fake_sha("secret");
    a.put_image(&NewImage {
        sha256: &sha,
        media_type: "image/png",
        width: 1,
        height: 1,
        data: &data,
    })
    .await
    .unwrap();
    assert!(
        a.get_images(std::slice::from_ref(&sha))
            .await
            .unwrap()
            .contains_key(&sha)
    );

    // Another agent of the same tenant, and an agent of another tenant.
    let b = h
        .store
        .tenant(beta.tenant_id)
        .agent(beta.key)
        .await
        .unwrap();
    assert!(
        b.get_images(std::slice::from_ref(&sha))
            .await
            .unwrap()
            .is_empty()
    );
    let g = h
        .store
        .tenant(gamma.tenant_id)
        .agent(gamma.key)
        .await
        .unwrap();
    assert!(
        g.get_images(std::slice::from_ref(&sha))
            .await
            .unwrap()
            .is_empty()
    );
    // Agent A cannot be reached through tenant C.
    assert!(h.store.tenant(tenant_c).agent(h.agent.key).await.is_err());

    // A run of beta never contains alpha's image bytes.
    h.provider.push_response(text_response("nothing"));
    let out = h
        .agent_loop()
        .run(input_for(&h, &beta, "t-beta", "anything?", vec![]))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    let s = serde_json::to_string(&h.provider.requests().last().unwrap().messages).unwrap();
    assert!(!s.contains(&b64("secret")), "{s}");
}

#[tokio::test]
async fn deleting_an_agent_deletes_its_images() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("ok"));
    let lp = h.agent_loop();
    run_with(&h, &lp, "t-del", "x", vec![png("gone1"), png("gone2")]).await;
    let q = format!(
        "SELECT COUNT(*) FROM message_images WHERE tenant_id = '{}' AND agent_key = '{}'",
        h.agent.tenant_id, h.agent.key
    );
    assert_eq!(sql_count(&h, &q).await, 2);
    assert!(
        h.store
            .tenant(h.agent.tenant_id)
            .delete_agent(h.agent.key)
            .await
            .unwrap()
    );
    assert_eq!(sql_count(&h, &q).await, 0);
}

// ------------------------------------------------- usage-metering 含圖片的呼叫

#[tokio::test]
async fn usage_of_a_call_with_an_image_is_the_provider_reported_tokens_only() {
    let h = Harness::new().await;
    let mut resp = text_response("a receipt");
    resp.usage = usage(2_100, 10);
    h.provider.push_response(resp);
    let lp = h.agent_loop();
    let out = run_with(&h, &lp, "t-usage", "what is it", vec![png("metered")]).await;
    assert!(out.result.is_success(), "{:?}", out.result);

    let rows = h.usage_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, 2_100);
    assert_eq!(rows[0].output_tokens, 10);
    // 2100 * 4 USD/MTok + 10 * 20 USD/MTok = 8400 + 200 micro-USD.
    assert_eq!(rows[0].cost_micros, 8_600);

    // Nothing image-related in the usage table: no image column (except the
    // image generation token counts of migration 0025, which stay 0 for a
    // chat call), and no row holds the image's bytes, base64, sha256 or
    // name.
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('model_usage')")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(!cols.is_empty());
    const IMAGE_TOKEN_COLUMNS: [&str; 2] = ["image_input_tokens", "image_output_tokens"];
    assert!(
        cols.iter()
            .filter(|c| !IMAGE_TOKEN_COLUMNS.contains(&c.as_str()))
            .all(|c| !c.to_lowercase().contains("image")),
        "{cols:?}"
    );
    let (image_in, image_out): (i64, i64) =
        sqlx::query_as("SELECT image_input_tokens, image_output_tokens FROM model_usage")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((image_in, image_out), (0, 0));
    let concat = cols
        .iter()
        .map(|c| format!("COALESCE(CAST(\"{c}\" AS TEXT), '')"))
        .collect::<Vec<_>>()
        .join(" || '|' || ");
    let dump: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {concat} FROM model_usage"
    )))
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    let dump = dump.join("\n");
    assert!(!dump.contains(&b64("metered")), "{dump}");
    assert!(!dump.contains("IMAGE-PAYLOAD"), "{dump}");
    assert!(!dump.contains(&fake_sha("metered")), "{dump}");
    assert!(!dump.contains("metered.png"), "{dump}");
}

// ------------------------------------------------- 換家族後追問先前的圖片

fn price(provider: ConfigKind, model: &str) -> PricingEntry {
    PricingEntry {
        provider,
        model: model.into(),
        input_per_mtok_micros: 1_000_000,
        output_per_mtok_micros: 5_000_000,
        cache_write_per_mtok_micros: 1_250_000,
        cache_read_per_mtok_micros: 100_000,
    }
}

#[tokio::test]
async fn after_switching_to_openai_the_earlier_image_is_sent_as_a_data_url() {
    let mut h = Harness::new().await;
    h.agent.model = "claude-sonnet-5-5".into();
    let api = FakeOpenAi::start().await;
    let claude = FakeProvider::new();
    let openai =
        Arc::new(OpenAiProvider::new(PLATFORM_OPENAI_KEY.into()).with_base_url(api.base.clone()));
    let set = ProviderSet::single(Arc::new(claude.clone())).with(openai);
    let lp = AgentLoop::with_resolver(
        Arc::new(PlatformResolver::new(set)),
        h.store.clone(),
        Pricing::new(vec![
            price(ConfigKind::Anthropic, "claude-sonnet-5-5"),
            price(ConfigKind::OpenAi, "gpt-6.1-terra"),
        ]),
        h.limits,
    );
    claude.push_response(text_response("A red bicycle."));
    let first = run_with(
        &h,
        &lp,
        "t-switch",
        "what is in the photo?",
        vec![image("bike", "image/jpeg")],
    )
    .await;
    assert!(first.result.is_success(), "{:?}", first.result);
    assert_eq!(image_blocks(&claude.requests()[0]).len(), 1);

    h.agent.model = "gpt-6.1-terra".into();
    api.push_text("It is red.");
    let second = run_with(&h, &lp, "t-switch", "what colour was it?", vec![]).await;
    assert!(second.result.is_success(), "{:?}", second.result);
    assert_eq!(second.conversation_id, first.conversation_id);

    let reqs = api.requests();
    assert_eq!(reqs.len(), 1);
    let items = input_items(&reqs[0]);
    let parts: Vec<Value> = items
        .iter()
        .filter(|i| i["role"] == "user")
        .filter_map(|i| i["content"].as_array())
        .flatten()
        .cloned()
        .collect();
    let want = format!("data:image/jpeg;base64,{}", b64("bike"));
    let img = parts
        .iter()
        .find(|p| p["type"] == "input_image")
        .unwrap_or_else(|| {
            panic!(
                "no input_image in OpenAI request: {}",
                serde_json::to_string(&items).unwrap()
            )
        });
    assert_eq!(img["image_url"], want);
    // Kept in the user turn's order: image before the question it came with.
    let img_pos = parts
        .iter()
        .position(|p| p["type"] == "input_image")
        .unwrap();
    let q_pos = parts
        .iter()
        .position(|p| {
            p["type"] == "input_text"
                && p["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("what is in the photo?")
        })
        .expect("first question present");
    assert!(img_pos < q_pos, "{parts:?}");
    let s = serde_json::to_string(&items).unwrap();
    assert!(!s.contains("platform_image"), "{s}");
}

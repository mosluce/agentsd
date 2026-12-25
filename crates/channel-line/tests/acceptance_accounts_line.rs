//! Blind acceptance tests: LINE 1:1 routing by account (console-line-login
//! specs line-direct-messages, line-channel, user-accounts).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_line::adapter::{LineShared, TenantLineChannel};
use agents_channel_line::api::{LineApi, LineMessage};
use agents_channel_line::buffer::{AttachmentBuffer, BUFFER_MAX_PER_KEY, BUFFER_TTL};
use agents_channel_line::departures::Departures;
use agents_channel_line::dispatch::{
    DispatchDeps, Dispatcher, NOTICE_INTERVAL, NoticeLimiter, TenantHandlers,
};
use agents_channel_line::events::{LineEvent, parse_events};
use agents_channel_line::replies::PendingReplies;
use agents_channel_line::resolver::StoreLineResolver;
use agents_channel_line::testing::{Call, FakeLineApi, SentVia, json, webhook_body};
use agents_channel_line::{CONTENT_SCHEME, KIND};
use agents_core::channel::{
    Author, ChannelAdapter, ChannelError, ConversationRef, InboundHandler, InboundMessage,
    OutboundContext, OutboundMessage, OutboundPurpose, OutboundTarget,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, TenantId, TenantRole};
use agents_store::testing::register_test_agents;
use agents_store::{IdentityKind, IdentityProfile, PersonId, Store};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rec {
    Msg(TenantId, InboundMessage),
    ResetDirect(TenantId, Author, ConversationRef),
}

type Log = Arc<Mutex<Vec<Rec>>>;

struct Recorder {
    tenant: TenantId,
    log: Log,
}

#[async_trait]
impl InboundHandler for Recorder {
    async fn handle(&self, msg: InboundMessage) {
        self.log.lock().unwrap().push(Rec::Msg(self.tenant, msg));
    }
    async fn reset_direct_conversation(
        &self,
        owner: &Author,
        conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        self.log
            .lock()
            .unwrap()
            .push(Rec::ResetDirect(self.tenant, owner.clone(), conversation));
        Ok(())
    }
}

struct Handlers {
    log: Log,
}

impl TenantHandlers for Handlers {
    fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler> {
        Arc::new(Recorder {
            tenant,
            log: self.log.clone(),
        })
    }
}

struct Fx {
    api: Arc<FakeLineApi>,
    store: Store,
    disp: Dispatcher,
    shared: Arc<LineShared>,
    departures: Arc<Departures>,
    log: Log,
    seq: std::sync::atomic::AtomicUsize,
}

async fn fixture() -> Fx {
    let api = Arc::new(FakeLineApi::new());
    let dyn_api: Arc<dyn LineApi> = api.clone();
    let store = Store::open_in_memory().await.expect("store");
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(PendingReplies::new(Duration::from_secs(50)));
    let departures = Arc::new(Departures::new(store.clone(), dyn_api.clone()));
    let now = Utc::now();
    let disp = Dispatcher::new(DispatchDeps {
        api: dyn_api.clone(),
        store: store.clone(),
        resolver: Arc::new(StoreLineResolver::new(store.clone())),
        handlers: Arc::new(Handlers { log: log.clone() }),
        buffer: Arc::new(AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY)),
        replies: replies.clone(),
        notices: Arc::new(NoticeLimiter::new(NOTICE_INTERVAL)),
        departures: departures.clone(),
        max_groups: 500,
        max_groups_per_tenant: 20,
        console_url: "https://agents.example.com".to_owned(),
        now: Arc::new(move || now),
    });
    let shared = Arc::new(LineShared::new(dyn_api, store.clone(), replies));
    Fx {
        api,
        store,
        disp,
        shared,
        departures,
        log,
        seq: std::sync::atomic::AtomicUsize::new(0),
    }
}

fn one_event(raw: Value) -> LineEvent {
    let mut evs = parse_events(&webhook_body(&[raw])).expect("parse");
    assert_eq!(evs.len(), 1);
    evs.remove(0)
}

fn text_of(m: &LineMessage) -> String {
    match m {
        LineMessage::Text { text, .. } => text.clone(),
    }
}

fn reply_ctx(agent: Option<AgentKey>) -> OutboundContext {
    OutboundContext {
        purpose: OutboundPurpose::Reply,
        agent,
    }
}

impl Fx {
    fn next(&self) -> usize {
        self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    async fn send(&self, raw: Value) {
        if let Some(h) = self.disp.handle(one_event(raw)).await {
            tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .expect("run finished")
                .expect("no panic");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    async fn dm_text(&self, user: &str, text: &str) -> String {
        let n = self.next();
        let mid = format!("m{n}");
        self.send(json::text(
            &format!("ev{n}"),
            json::user_source(user),
            &mid,
            &format!("rt-{mid}"),
            text,
            None,
        ))
        .await;
        mid
    }

    async fn dm_image(&self, user: &str) -> String {
        let n = self.next();
        let mid = format!("img{n}");
        self.send(json::image(
            &format!("ev{n}"),
            json::user_source(user),
            &mid,
            &format!("rt-{mid}"),
        ))
        .await;
        mid
    }

    fn records(&self) -> Vec<Rec> {
        self.log.lock().unwrap().clone()
    }

    fn msgs(&self) -> Vec<(TenantId, InboundMessage)> {
        self.records()
            .into_iter()
            .filter_map(|r| match r {
                Rec::Msg(t, m) => Some((t, m)),
                _ => None,
            })
            .collect()
    }

    fn clear(&self) {
        self.log.lock().unwrap().clear();
        self.api.clear_calls();
    }

    fn reply_texts(&self) -> Vec<String> {
        self.api
            .calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::Reply { messages, .. } => Some(messages),
                _ => None,
            })
            .flat_map(|ms| ms.iter().map(text_of).collect::<Vec<_>>())
            .collect()
    }

    async fn tenant(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .expect("tenant")
            .id
    }

    /// Tenant with a default agent.
    async fn tenant_with_agent(&self, name: &str, owner: &str) -> (TenantId, AgentKey) {
        let t = self.tenant(name, owner).await;
        let mut spec = agent_spec("assistant");
        spec.tenant_id = t;
        spec.key = AgentKey::derive(t, &spec.id);
        let key = spec.key;
        register_test_agents(&self.store, &[spec])
            .await
            .expect("agent");
        self.store
            .tenant(t)
            .set_default_agent(Some(key))
            .await
            .expect("default");
        (t, key)
    }

    async fn set_dm(&self, person: &str, t: TenantId) {
        self.store
            .accounts()
            .set_dm_workspace(&PersonId::from_stored(person), t, Utc::now())
            .await
            .expect("dm workspace");
    }

    /// An account created by signing in with LINE.
    async fn line_account(&self, line_user: &str) -> String {
        self.store
            .accounts()
            .sign_in(
                &IdentityProfile {
                    kind: IdentityKind::Line,
                    ext_id: line_user.to_owned(),
                    display_name: "LINE person".to_owned(),
                    username: String::new(),
                },
                Utc::now(),
            )
            .await
            .expect("sign in")
            .person
            .as_str()
            .to_owned()
    }

    fn channel(&self, t: TenantId) -> TenantLineChannel {
        TenantLineChannel::new(t, self.shared.clone())
    }
}

// ----- line-direct-messages ---------------------------------------------

// Scenario: owner 在 1:1 傳訊
#[tokio::test]
async fn sole_owner_account_dm_reaches_default_agent() {
    let fx = fixture().await;
    let (a, _) = fx.tenant_with_agent("Alpha", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    let mid = fx.dm_text("Uowner", "hello").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{:?}", fx.records());
    assert_eq!(msgs[0].0, a);
    assert_eq!(msgs[0].1.text, "hello");
    assert_eq!(msgs[0].1.message_id, mid);
}

// Scenario: 擁有多個工作區
#[tokio::test]
async fn multi_workspace_owner_goes_to_dm_workspace() {
    let fx = fixture().await;
    let (_a, _) = fx.tenant_with_agent("Alpha", "d-owner").await;
    let (b, _) = fx.tenant_with_agent("Beta", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    fx.set_dm("d-owner", b).await;
    fx.dm_text("Uowner", "hi").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{:?}", fx.records());
    assert_eq!(msgs[0].0, b);
}

// Scenario: 擁有多個工作區但未選定
#[tokio::test]
async fn multi_workspace_owner_without_selection_gets_console_notice() {
    let fx = fixture().await;
    fx.tenant_with_agent("Alpha", "d-owner").await;
    fx.tenant_with_agent("Beta", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    fx.dm_text("Uowner", "hi").await;
    assert!(fx.msgs().is_empty(), "ran without a selection");
    let texts = fx.reply_texts();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("https://agents.example.com"), "{texts:?}");
    assert_eq!(fx.api.push_count(), 0);
}

// Scenario: owner 身分被移除
#[tokio::test]
async fn demoted_owner_gets_no_permission_and_no_run() {
    let fx = fixture().await;
    let (a, _) = fx.tenant_with_agent("Alpha", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    fx.dm_text("Uowner", "first").await;
    assert_eq!(fx.msgs().len(), 1);
    fx.clear();
    fx.store
        .tenant(a)
        .add_member("d-other", TenantRole::Owner)
        .await
        .unwrap();
    // billing-accounts: the new owner takes over paying before the old
    // owner (the payer) can step down.
    fx.store
        .billing()
        .take_over_payment(a, &agents_store::PersonId::from_stored("d-other"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        fx.store
            .tenant(a)
            .set_member_role("d-owner", TenantRole::Admin)
            .await
            .unwrap()
    );
    fx.dm_text("Uowner", "again").await;
    assert!(fx.msgs().is_empty(), "demoted owner ran");
    assert_eq!(
        fx.reply_texts().len(),
        1,
        "a no-permission reply is expected"
    );
    assert_eq!(fx.api.push_count(), 0);
}

// Scenario: 先傳圖再傳文字
#[tokio::test]
async fn image_then_text_runs_once_with_the_image() {
    let fx = fixture().await;
    fx.tenant_with_agent("Alpha", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    let img = fx.dm_image("Uowner").await;
    assert!(fx.msgs().is_empty());
    fx.dm_text("Uowner", "這張是什麼").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].1.attachments.len(), 1);
    assert_eq!(
        msgs[0].1.attachments[0].url,
        format!("{CONTENT_SCHEME}{img}")
    );
}

// Scenario: 陌生人加好友
#[tokio::test]
async fn stranger_gets_one_notice_for_three_messages() {
    let fx = fixture().await;
    let n = fx.next();
    fx.send(json::follow(&format!("ev{n}"), "Ustranger", "rt-follow"))
        .await;
    for t in ["a", "b", "c"] {
        fx.dm_text("Ustranger", t).await;
    }
    assert_eq!(fx.reply_texts().len(), 1, "{:?}", fx.reply_texts());
    assert_eq!(fx.api.push_count(), 0);
    assert!(fx.msgs().is_empty());
}

// Scenario: 用 LINE 登入後就能交辦
#[tokio::test]
async fn line_sign_in_then_owner_dm_needs_no_code() {
    let fx = fixture().await;
    fx.dm_text("Unew", "hi").await;
    assert!(fx.msgs().is_empty());
    let person = fx.line_account("Unew").await;
    let (a, _) = fx.tenant_with_agent("Alpha", &person).await;
    fx.clear();
    fx.dm_text("Unew", "now it works").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{:?}", fx.records());
    assert_eq!(msgs[0].0, a);
    assert_eq!(msgs[0].1.text, "now it works");
}

// Scenario: 延續與重置
#[tokio::test]
async fn continuation_and_new_reset() {
    let fx = fixture().await;
    let (a, _) = fx.tenant_with_agent("Alpha", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    fx.dm_text("Uowner", "q1").await;
    fx.dm_text("Uowner", "q2").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 2);
    assert_eq!(
        msgs[0].1.conversation, msgs[1].1.conversation,
        "follow-up must continue the same conversation"
    );
    fx.clear();
    fx.dm_text("Uowner", "/new").await;
    let recs = fx.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    match &recs[0] {
        Rec::ResetDirect(t, _, conv) => {
            assert_eq!(*t, a);
            assert_eq!(conv, &msgs[0].1.conversation);
        }
        other => panic!("expected reset, got {other:?}"),
    }
    assert_eq!(fx.reply_texts().len(), 1, "/new is confirmed");
}

// ----- line-channel -----------------------------------------------------

// Scenario: 刪除租戶不影響帳號的 LINE 身分
#[tokio::test]
async fn deleting_dm_workspace_keeps_line_identity_and_falls_back() {
    let fx = fixture().await;
    let (a, _) = fx.tenant_with_agent("Alpha", "d-owner").await;
    let (b, _) = fx.tenant_with_agent("Beta", "d-owner").await;
    agents_store::testing::bind_line(&fx.store, "d-owner", "Uowner", "n").await;
    fx.set_dm("d-owner", a).await;
    fx.store.tenant(a).delete_tenant().await.expect("delete");
    let _ = fx.departures.process_once().await;

    let accounts = fx.store.accounts();
    assert_eq!(
        accounts
            .person_by_identity(IdentityKind::Line, "Uowner")
            .await
            .unwrap(),
        Some(PersonId::from_stored("d-owner"))
    );
    assert_eq!(
        accounts
            .dm_workspace(&PersonId::from_stored("d-owner"))
            .await
            .unwrap(),
        None
    );
    fx.dm_text("Uowner", "hi").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{:?}", fx.records());
    assert_eq!(msgs[0].0, b);
}

// ----- user-accounts ----------------------------------------------------

// Scenario: 只綁定 LINE 的 owner (帳號 id 不是通道位址)
#[tokio::test]
async fn line_only_owner_is_addressed_by_line_id_never_person_id() {
    let fx = fixture().await;
    let person = fx.line_account("Uline").await;
    assert_ne!(person, "Uline");
    let (a, key) = fx.tenant_with_agent("Alpha", &person).await;
    let mid = fx.dm_text("Uline", "hello").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{:?}", fx.records());
    let conv = msgs[0].1.conversation.clone();

    // Reply path.
    fx.clear();
    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(conv.clone()),
            OutboundMessage { text: "ans".into() },
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    assert!(
        fx.api.calls().iter().any(|c| matches!(
            c,
            Call::Reply { reply_token, .. } if reply_token == &format!("rt-{mid}")
        )),
        "{:?}",
        fx.api.calls()
    );

    // Push path (reply token refused): must go to the LINE user id.
    fx.api
        .state
        .lock()
        .unwrap()
        .refused_reply_tokens
        .insert(format!("rt-{mid}"));
    fx.clear();
    fx.channel(a)
        .send_with(
            OutboundTarget::Conversation(conv),
            OutboundMessage {
                text: "ans2".into(),
            },
            reply_ctx(Some(key)),
        )
        .await
        .expect("send");
    let pushes: Vec<String> = fx
        .api
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::Push { to, .. } => Some(to),
            _ => None,
        })
        .collect();
    assert!(!pushes.is_empty(), "expected a push after refused token");
    for to in &pushes {
        assert_eq!(to, "Uline", "pushed to the wrong address");
    }
    for (via, _) in fx.api.sent_texts() {
        if let SentVia::Push(to) = via {
            assert_eq!(to, "Uline");
        }
    }
    let _ = KIND;
}

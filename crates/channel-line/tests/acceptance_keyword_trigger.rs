//! Blind acceptance tests for line-group-keyword-trigger (line-channel
//! delta spec): group messages that start with the tenant's trigger keyword
//! (default `oma`) behave like `@OA`.
//!
//! Written from the spec and public signatures only: a real [`Dispatcher`]
//! over an in-memory store and [`FakeLineApi`], with a recording tenant
//! handler (same harness shape as `acceptance_dispatch.rs`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_channel_line::api::{LineApi, LineMessage};
use agents_channel_line::buffer::{AttachmentBuffer, BUFFER_MAX_PER_KEY, BUFFER_TTL};
use agents_channel_line::departures::Departures;
use agents_channel_line::dispatch::{
    DispatchDeps, Dispatcher, NOTICE_INTERVAL, NoticeLimiter, TenantHandlers,
};
use agents_channel_line::events::{LineEvent, parse_events};
use agents_channel_line::replies::PendingReplies;
use agents_channel_line::resolver::StoreLineResolver;
use agents_channel_line::testing::{Call, FakeLineApi, json, webhook_body};
use agents_channel_line::{CONTENT_SCHEME, KIND};
use agents_core::channel::{
    Author, ChannelError, ConversationRef, InboundHandler, InboundMessage, InboundRoute,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentKey, TenantId};
use agents_store::testing::register_test_agents;
use agents_store::{LineCodeKind, Store};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Recording handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Rec {
    Msg(TenantId, InboundMessage),
    Reset(TenantId, ConversationRef),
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

    async fn reset_conversation(&self, conversation: ConversationRef) -> Result<(), ChannelError> {
        self.log
            .lock()
            .unwrap()
            .push(Rec::Reset(self.tenant, conversation));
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

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

struct Fx {
    api: Arc<FakeLineApi>,
    store: Store,
    disp: Dispatcher,
    buffer: Arc<AttachmentBuffer>,
    log: Log,
    now: DateTime<Utc>,
    seq: AtomicUsize,
}

async fn fixture() -> Fx {
    let api = Arc::new(FakeLineApi::new());
    let dyn_api: Arc<dyn LineApi> = api.clone();
    let store = Store::open_in_memory().await.expect("store");
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let buffer = Arc::new(AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY));
    let replies = Arc::new(PendingReplies::new(Duration::from_secs(50)));
    let departures = Arc::new(Departures::new(store.clone(), dyn_api.clone()));
    let now = Utc::now();
    let disp = Dispatcher::new(DispatchDeps {
        api: dyn_api,
        store: store.clone(),
        resolver: Arc::new(StoreLineResolver::new(store.clone())),
        handlers: Arc::new(Handlers { log: log.clone() }),
        buffer: buffer.clone(),
        replies,
        notices: Arc::new(NoticeLimiter::new(NOTICE_INTERVAL)),
        departures,
        max_groups: 500,
        max_groups_per_tenant: 20,
        console_url: "https://agents.example.com".to_owned(),
        now: Arc::new(move || now),
    });
    Fx {
        api,
        store,
        disp,
        buffer,
        log,
        now,
        seq: AtomicUsize::new(0),
    }
}

impl Fx {
    fn next(&self) -> usize {
        self.seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    async fn send(&self, raw: Value) {
        let mut evs = parse_events(&webhook_body(&[raw])).expect("parse");
        assert_eq!(evs.len(), 1);
        let ev: LineEvent = evs.remove(0);
        if let Some(h) = self.disp.handle(ev).await {
            tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .expect("spawned run finished")
                .expect("spawned run did not panic");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    /// `@OA <rest>`; returns the LINE message id.
    async fn mention(&self, group: &str, user: &str, rest: &str) -> String {
        let n = self.next();
        let mid = format!("m{n}");
        let text = if rest.is_empty() {
            "@OA".to_owned()
        } else {
            format!("@OA {rest}")
        };
        self.send(json::text(
            &format!("ev{n}"),
            json::group_source(group, user),
            &mid,
            &format!("rt-{mid}"),
            &text,
            Some((0, 3)),
        ))
        .await;
        mid
    }

    /// A text without any mention (keyword messages go through here).
    async fn say(&self, group: &str, user: &str, text: &str) -> String {
        let n = self.next();
        let mid = format!("m{n}");
        self.send(json::text(
            &format!("ev{n}"),
            json::group_source(group, user),
            &mid,
            &format!("rt-{mid}"),
            text,
            None,
        ))
        .await;
        mid
    }

    async fn image(&self, group: &str, user: &str) -> String {
        let n = self.next();
        let mid = format!("img{n}");
        self.send(json::image(
            &format!("ev{n}"),
            json::group_source(group, user),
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
            .flatten()
            .map(|m| match m {
                LineMessage::Text { text, .. } => text,
            })
            .collect()
    }

    fn reply_count(&self) -> usize {
        self.api
            .calls()
            .iter()
            .filter(|c| matches!(c, Call::Reply { .. }))
            .count()
    }

    /// Asserts nothing at all happened: no handler call, no LINE API call,
    /// nothing buffered.
    fn assert_silent(&self, what: &str) {
        assert!(
            self.records().is_empty(),
            "{what}: handler got {:?}",
            self.records()
        );
        assert!(
            self.api.calls().is_empty(),
            "{what}: LINE calls {:?}",
            self.api.calls()
        );
        assert!(self.buffer.is_empty(), "{what}: something was buffered");
    }

    async fn tenant(&self, name: &str, owner: &str) -> TenantId {
        self.store
            .operator()
            .create_tenant(name, owner)
            .await
            .expect("tenant")
            .id
    }

    async fn agent(&self, t: TenantId, slug: &str) -> AgentKey {
        let mut spec = agent_spec(slug);
        spec.tenant_id = t;
        spec.key = AgentKey::derive(t, &spec.id);
        let key = spec.key;
        register_test_agents(&self.store, &[spec])
            .await
            .expect("agent");
        key
    }

    async fn code(&self, t: TenantId, by: &str) -> String {
        self.store
            .tenant(t)
            .create_line_code(LineCodeKind::Group, by, self.now)
            .await
            .expect("code")
            .code
    }

    async fn claim_direct(&self, t: TenantId, by: &str, group: &str) {
        let code = self.code(t, by).await;
        let r = self
            .store
            .operator()
            .redeem_group_code(&code, group, "Some group", 500, 20, self.now)
            .await
            .expect("redeem");
        assert!(
            matches!(r, agents_store::GroupRedeem::Claimed { .. }),
            "{r:?}"
        );
    }

    async fn bound_group(&self, name: &str, owner: &str, group: &str) -> TenantId {
        let t = self.tenant(name, owner).await;
        let key = self.agent(t, "assistant").await;
        self.claim_direct(t, owner, group).await;
        self.store
            .tenant(t)
            .bind_channel(KIND, group, key, owner)
            .await
            .expect("bind");
        t
    }

    async fn set_keyword(&self, t: TenantId, k: Option<&str>, by: &str) {
        self.store
            .tenant(t)
            .set_line_trigger_keyword(k, by, self.now)
            .await
            .expect("store")
            .expect("valid keyword");
    }

    async fn group_holder(&self, group: &str) -> Option<TenantId> {
        self.store
            .operator()
            .line_group_owner(group)
            .await
            .expect("owner")
            .map(|(t, _)| t)
    }
}

fn group_conv(group: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: KIND.to_owned(),
        channel_key: group.to_owned(),
        conversation_key: group.to_owned(),
    }
}

/// Sends `text` to a fresh bound group and returns what the agent received
/// (`None` when nothing was handed over).
async fn agent_text_for(text: &str) -> Option<String> {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.say("Cg1", "U1", text).await;
    let msgs = fx.msgs();
    assert!(msgs.len() <= 1, "{msgs:?}");
    msgs.into_iter().next().map(|(_, m)| m.text)
}

// ---------------------------------------------------------------------------
// 群組關鍵字比對規則
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_keyword_triggers_and_hands_over_the_rest() {
    // 以關鍵字呼叫 / 未設定時使用預設關鍵字
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.api
        .state
        .lock()
        .unwrap()
        .member_names
        .insert(("Cg1".into(), "U1".into()), "Alice".into());
    let mid = fx.say("Cg1", "U1", "oma 幫我整理今天的待辦").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    let (t, m) = &msgs[0];
    assert_eq!(*t, a);
    assert_eq!(m.text, "幫我整理今天的待辦");
    assert_eq!(m.conversation, group_conv("Cg1"));
    assert_eq!(m.route, InboundRoute::Bound);
    assert_eq!(m.message_id, mid);
    assert_eq!(m.author.display_name, "Alice", "sender name given to agent");
    assert!(m.attachments.is_empty());
}

#[tokio::test]
async fn keyword_is_case_insensitive() {
    assert_eq!(
        agent_text_for("OMA 幫我整理待辦").await.as_deref(),
        Some("幫我整理待辦")
    );
    assert_eq!(
        agent_text_for("Oma 幫我查").await.as_deref(),
        Some("幫我查")
    );
}

#[tokio::test]
async fn full_width_space_and_newline_count_as_whitespace() {
    assert_eq!(
        agent_text_for("oma\u{3000}幫我查").await.as_deref(),
        Some("幫我查")
    );
    assert_eq!(
        agent_text_for("oma\n幫我查").await.as_deref(),
        Some("幫我查")
    );
}

#[tokio::test]
async fn leading_whitespace_and_runs_of_whitespace_are_stripped() {
    // 去掉開頭空白後 ... 去掉開頭的關鍵字與其後的空白
    assert_eq!(
        agent_text_for("  oma 幫我查").await.as_deref(),
        Some("幫我查")
    );
    assert_eq!(
        agent_text_for("oma \u{3000}\n 幫我查").await.as_deref(),
        Some("幫我查")
    );
}

#[tokio::test]
async fn keyword_glued_to_text_does_not_trigger() {
    for text in ["oma幫我查", "omaha 好玩嗎"] {
        let fx = fixture().await;
        fx.bound_group("Acme", "d-owner-a", "Cg1").await;
        fx.say("Cg1", "U1", text).await;
        fx.assert_silent(text);
    }
}

#[tokio::test]
async fn keyword_not_at_start_does_not_trigger() {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.say("Cg1", "U1", "我覺得 oma 很好用").await;
    fx.assert_silent("keyword in the middle");
}

#[tokio::test]
async fn keyword_alone_is_handled_like_a_bare_mention() {
    // 只有關鍵字、沒有其他內容的訊息，與只 @OA 不帶內容的訊息處理方式相同。
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "").await;
    let mention_msgs: Vec<String> = fx.msgs().into_iter().map(|(_, m)| m.text).collect();
    let mention_replies = fx.reply_count();
    let mention_pushes = fx.api.push_count();

    let fx2 = fixture().await;
    fx2.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx2.say("Cg1", "U1", "oma").await;
    let kw_msgs: Vec<String> = fx2.msgs().into_iter().map(|(_, m)| m.text).collect();
    assert_eq!(kw_msgs, mention_msgs, "handler input differs");
    assert_eq!(fx2.reply_count(), mention_replies, "replies differ");
    assert_eq!(fx2.api.push_count(), mention_pushes, "pushes differ");
}

#[tokio::test]
async fn keyword_and_mention_share_the_group_conversation() {
    // 延續上文: both trigger kinds land in the same group conversation.
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "第一個問題").await;
    fx.say("Cg1", "U2", "oma 那第二點呢").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].1.conversation, msgs[1].1.conversation);
    assert_eq!(msgs[1].1.text, "那第二點呢");
}

#[tokio::test]
async fn keyword_in_claimed_unbound_group_is_handed_over_like_a_mention() {
    // 群組尚未綁定 Agent: same path as @OA (the handler refuses).
    let fx = fixture().await;
    let a = fx.tenant("Acme", "d-owner-a").await;
    fx.claim_direct(a, "d-owner-a", "Cg1").await;
    fx.mention("Cg1", "U1", "hello").await;
    let via_mention = fx.msgs();
    fx.clear();
    fx.say("Cg1", "U1", "oma hello").await;
    let via_kw = fx.msgs();
    assert_eq!(
        via_kw.len(),
        via_mention.len(),
        "{via_kw:?} vs {via_mention:?}"
    );
    if let (Some(k), Some(m)) = (via_kw.first(), via_mention.first()) {
        assert_eq!(k.0, m.0);
        assert_eq!(k.1.route, m.1.route);
        assert_eq!(k.1.text, "hello");
    }
}

// ---------------------------------------------------------------------------
// 群組觸發關鍵字設定 (effect on dispatch)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn custom_keyword_replaces_oma_and_mention_still_works() {
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.set_keyword(a, Some("小花"), "d-owner-a").await;

    fx.say("Cg1", "U1", "oma 你好").await;
    fx.assert_silent("oma after custom keyword");

    fx.say("Cg1", "U1", "小花 你好").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].0, a);
    assert_eq!(msgs[0].1.text, "你好");

    fx.clear();
    fx.mention("Cg1", "U1", "還在嗎").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "@OA stopped working: {msgs:?}");
    assert_eq!(msgs[0].1.text, "還在嗎");
}

#[tokio::test]
async fn custom_latin_keyword_is_case_insensitive() {
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.set_keyword(a, Some("Hana"), "d-owner-a").await;
    fx.say("Cg1", "U1", "hANA 查一下").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].1.text, "查一下");
    fx.clear();
    fx.say("Cg1", "U1", "Hanami 好").await;
    fx.assert_silent("custom keyword glued to text");
}

#[tokio::test]
async fn custom_keyword_only_applies_to_its_tenant() {
    let fx = fixture().await;
    let a = fx.bound_group("Alpha", "d-owner-a", "Cg1").await;
    let b = fx.bound_group("Beta", "d-owner-b", "Cg2").await;
    fx.set_keyword(a, Some("小花"), "d-owner-a").await;

    fx.say("Cg2", "U1", "小花 你好").await;
    fx.assert_silent("A's keyword in B's group");
    fx.say("Cg2", "U1", "oma 你好").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].0, b);
}

#[tokio::test]
async fn clearing_the_keyword_restores_oma() {
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.set_keyword(a, Some("小花"), "d-owner-a").await;
    fx.set_keyword(a, None, "d-owner-a").await;

    fx.say("Cg1", "U1", "小花 你好").await;
    fx.assert_silent("old custom keyword after clearing");
    fx.say("Cg1", "U1", "oma 你好").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].0, a);
    assert_eq!(msgs[0].1.text, "你好");
}

#[tokio::test]
async fn suspended_tenant_ignores_keyword() {
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    assert!(fx.store.operator().suspend(a).await.unwrap());
    fx.say("Cg1", "U1", "oma 你好").await;
    assert!(fx.msgs().is_empty(), "suspended tenant ran");
    assert_eq!(fx.reply_count(), 0, "suspended group is not silent");
    assert_eq!(fx.api.push_count(), 0);

    assert!(fx.store.operator().resume(a).await.unwrap());
    fx.say("Cg1", "U1", "oma 你好").await;
    assert_eq!(fx.msgs().len(), 1, "resumed tenant did not run");
}

// ---------------------------------------------------------------------------
// 群組對話延續與重置
// ---------------------------------------------------------------------------

#[tokio::test]
async fn keyword_new_resets_the_group_conversation() {
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.say("Cg1", "U1", "oma /new").await;
    assert_eq!(fx.records(), vec![Rec::Reset(a, group_conv("Cg1"))]);
    assert_eq!(fx.reply_count(), 1, "/new is confirmed");
    assert_eq!(fx.api.push_count(), 0);
}

#[tokio::test]
async fn custom_keyword_new_resets_the_group_conversation() {
    let fx = fixture().await;
    let a = fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    fx.set_keyword(a, Some("小花"), "d-owner-a").await;
    fx.say("Cg1", "U1", "小花 /new").await;
    assert_eq!(fx.records(), vec![Rec::Reset(a, group_conv("Cg1"))]);
    assert_eq!(fx.reply_count(), 1, "/new is confirmed");
}

// ---------------------------------------------------------------------------
// 群組中的附件
// ---------------------------------------------------------------------------

#[tokio::test]
async fn image_then_keyword_by_same_sender_carries_the_attachment() {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let img = fx.image("Cg1", "U1").await;
    assert!(fx.msgs().is_empty(), "an image alone triggered a run");
    fx.say("Cg1", "U1", "oma 幫我看這張").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0].1.text, "幫我看這張");
    let atts = &msgs[0].1.attachments;
    assert_eq!(atts.len(), 1, "{atts:?}");
    assert_eq!(atts[0].url, format!("{CONTENT_SCHEME}{img}"));
    assert!(fx.buffer.is_empty(), "attachment not removed from buffer");
}

#[tokio::test]
async fn another_senders_keyword_does_not_take_the_attachment() {
    let fx = fixture().await;
    fx.bound_group("Acme", "d-owner-a", "Cg1").await;
    let img = fx.image("Cg1", "U1").await;
    fx.say("Cg1", "U2", "oma 看看").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 1);
    assert!(
        msgs[0].1.attachments.is_empty(),
        "{:?}",
        msgs[0].1.attachments
    );
    assert!(!fx.buffer.is_empty(), "U1's image must stay buffered");

    fx.say("Cg1", "U1", "oma 這張").await;
    let msgs = fx.msgs();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1].1.attachments.len(), 1);
    assert_eq!(
        msgs[1].1.attachments[0].url,
        format!("{CONTENT_SCHEME}{img}")
    );
}

// ---------------------------------------------------------------------------
// 以認領碼認領群組 / 未認領的群組
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oma_with_valid_code_claims_and_names_tenant_and_keyword() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    let code = fx.code(a, "d-owner-a").await;
    fx.say("Cg1", "U1", &format!("oma {code}")).await;

    assert_eq!(fx.group_holder("Cg1").await, Some(a));
    assert_eq!(fx.reply_count(), 1, "{:?}", fx.api.calls());
    let text = fx.reply_texts().join("\n");
    assert!(
        text.contains("Acme Workspace"),
        "reply names the tenant: {text}"
    );
    assert!(
        text.contains("oma"),
        "reply names the current keyword: {text}"
    );
    assert_eq!(fx.api.push_count(), 0);
    assert!(fx.msgs().is_empty(), "a claim starts no run");
}

#[tokio::test]
async fn oma_claim_reply_names_the_tenants_custom_keyword() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    fx.set_keyword(a, Some("小花"), "d-owner-a").await;
    let code = fx.code(a, "d-owner-a").await;
    // 未認領的群組只接受預設關鍵字 `oma`, even for a tenant with a custom one.
    fx.say("Cg1", "U1", &format!("oma {code}")).await;
    assert_eq!(fx.group_holder("Cg1").await, Some(a));
    let text = fx.reply_texts().join("\n");
    assert!(text.contains("Acme Workspace"), "{text}");
    assert!(
        text.contains("小花"),
        "reply names the current keyword: {text}"
    );

    // After the claim, the custom keyword is what triggers.
    let key = fx.agent(a, "assistant").await;
    fx.store
        .tenant(a)
        .bind_channel(KIND, "Cg1", key, "d-owner-a")
        .await
        .unwrap();
    fx.clear();
    fx.say("Cg1", "U1", "小花 嗨").await;
    assert_eq!(fx.msgs().len(), 1);
}

#[tokio::test]
async fn custom_keyword_does_nothing_before_the_claim() {
    let fx = fixture().await;
    let a = fx.tenant("Acme Workspace", "d-owner-a").await;
    fx.set_keyword(a, Some("小花"), "d-owner-a").await;
    let code = fx.code(a, "d-owner-a").await;
    fx.say("Cg1", "U1", &format!("小花 {code}")).await;
    assert_eq!(
        fx.group_holder("Cg1").await,
        None,
        "claimed via custom keyword"
    );
    fx.assert_silent("custom keyword in unclaimed group");

    // The code was not consumed: it still works with oma.
    fx.say("Cg1", "U1", &format!("oma {code}")).await;
    assert_eq!(fx.group_holder("Cg1").await, Some(a));
}

#[tokio::test]
async fn oma_in_unclaimed_group_gets_one_claim_notice() {
    let fx = fixture().await;
    fx.say("Cg1", "U1", "oma 你好").await;
    assert!(fx.msgs().is_empty(), "unclaimed group ran");
    assert_eq!(fx.reply_count(), 1, "{:?}", fx.api.calls());
    assert_eq!(fx.api.push_count(), 0, "notice must be a reply");
    let text = fx.reply_texts().join("\n");
    assert!(text.contains("oma"), "notice explains `oma <code>`: {text}");

    fx.say("Cg1", "U1", "oma 你好").await;
    fx.say("Cg1", "U2", "oma 在嗎").await;
    assert_eq!(fx.reply_count(), 1, "at most one notice per 24h");
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn unclaimed_notice_limit_is_shared_between_mention_and_keyword() {
    let fx = fixture().await;
    fx.mention("Cg1", "U1", "hello").await;
    fx.say("Cg1", "U1", "oma 你好").await;
    assert_eq!(
        fx.reply_count(),
        1,
        "mention then keyword: {:?}",
        fx.api.calls()
    );

    fx.say("Cg2", "U1", "oma 你好").await;
    fx.mention("Cg2", "U1", "hello").await;
    assert_eq!(
        fx.reply_count(),
        2,
        "keyword then mention: {:?}",
        fx.api.calls()
    );
    assert!(fx.msgs().is_empty());
}

#[tokio::test]
async fn non_keyword_text_in_unclaimed_group_is_ignored() {
    let fx = fixture().await;
    fx.say("Cg1", "U1", "omaha 好玩嗎").await;
    fx.say("Cg1", "U1", "大家好").await;
    fx.assert_silent("plain text in unclaimed group");
}

#[tokio::test]
async fn joining_notice_mentions_the_oma_usage() {
    let fx = fixture().await;
    let n = fx.next();
    fx.send(json::join(&format!("ev{n}"), "Cg1", "rt-join"))
        .await;
    let text = fx.reply_texts().join("\n");
    assert_eq!(fx.reply_count(), 1);
    assert!(
        text.contains("oma"),
        "join notice explains `oma <code>`: {text}"
    );
    assert!(fx.msgs().is_empty());
}

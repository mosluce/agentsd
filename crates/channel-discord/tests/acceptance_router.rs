//! Acceptance tests for task 8.3 ("Thread 對應對話", "僅回應允許的 guild",
//! "停用 Agent — 停用後收到訊息") and the ChannelAdapter delivery contract.

mod common;

use std::sync::Arc;

use agents_channel_discord::{
    Commands, IgnoreReason, MessageEvent, MessageRouter, RouteOutcome, deliver,
};
use agents_core::channel::{Attachment, ConversationRef, OutboundMessage, OutboundTarget};
use common::*;

fn router(bindings: Arc<MemBindings>) -> MessageRouter {
    MessageRouter::new(policy(), bindings, directory())
}

fn msg(channel: &str, message_id: &str, mention: bool, text: &str) -> MessageEvent {
    MessageEvent {
        guild_id: Some(GUILD.into()),
        channel_id: channel.into(),
        message_id: message_id.into(),
        author: author("500"),
        author_is_bot: false,
        mentions_bot: mention,
        text: text.into(),
        attachments: vec![],
        placement: None,
    }
}

fn conv(channel: &str, thread: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: "discord".into(),
        channel_key: channel.into(),
        conversation_key: thread.into(),
    }
}

#[tokio::test]
async fn mention_then_thread_follow_up_share_one_conversation() {
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let r = router(MemBindings::with(&[("c1", "alpha")]));

    let out = r
        .route(&api, &inbox, msg("c1", "m1", true, "first question"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Dispatched(conv("c1", "thread-1")));
    assert_eq!(api.calls(), vec!["thread_from c1 m1 first question"]);

    // Follow-up inside the bot-created thread, no mention.
    let out = r
        .route(&api, &inbox, msg("thread-1", "m2", false, "and then?"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Dispatched(conv("c1", "thread-1")));
    assert_eq!(api.calls().len(), 1, "no second thread: {:?}", api.calls());

    let msgs = inbox.all();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].conversation, msgs[1].conversation);
    assert_eq!(msgs[0].message_id, "m1");
    assert_eq!(msgs[1].message_id, "m2");
    assert_eq!(msgs[1].text, "and then?");
    assert_eq!(msgs[1].author.id, "500");
}

#[tokio::test]
async fn each_mention_in_main_channel_starts_a_new_conversation() {
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let r = router(MemBindings::with(&[("c1", "alpha")]));
    r.route(&api, &inbox, msg("c1", "m1", true, "one"))
        .await
        .unwrap();
    r.route(&api, &inbox, msg("c1", "m2", true, "two"))
        .await
        .unwrap();
    let keys: Vec<_> = inbox
        .all()
        .into_iter()
        .map(|m| m.conversation.conversation_key)
        .collect();
    assert_eq!(keys, vec!["thread-1", "thread-2"]);
}

#[tokio::test]
async fn conversations_of_two_bound_channels_stay_separate() {
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let r = router(MemBindings::with(&[("ca", "alpha"), ("cb", "beta")]));
    r.route(&api, &inbox, msg("ca", "m1", true, "for alpha"))
        .await
        .unwrap();
    r.route(&api, &inbox, msg("cb", "m2", true, "for beta"))
        .await
        .unwrap();
    r.route(&api, &inbox, msg("thread-2", "m3", false, "beta again"))
        .await
        .unwrap();
    let convs: Vec<_> = inbox.all().into_iter().map(|m| m.conversation).collect();
    assert_eq!(
        convs,
        vec![
            conv("ca", "thread-1"),
            conv("cb", "thread-2"),
            conv("cb", "thread-2")
        ]
    );
}

#[tokio::test]
async fn mention_in_unbound_channel_replies_and_does_not_dispatch() {
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let out = router(MemBindings::with(&[("c1", "alpha")]))
        .route(&api, &inbox, msg("c2", "m7", true, "hello?"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    let calls = api.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].starts_with("reply c2 m7 "), "{calls:?}");
    assert!(calls[0].to_lowercase().contains("not bound"), "{calls:?}");
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn mention_in_thread_of_unbound_channel_replies_not_bound() {
    let api = FakeApi::default();
    api.thread("ut", "c2", false);
    let inbox = Inbox::default();
    let out = router(MemBindings::with(&[]))
        .route(&api, &inbox, msg("ut", "m1", true, "hi"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn after_unbind_messages_do_not_trigger_runs() {
    // Spec "解除綁定": after /agent unbind, later messages trigger nothing.
    let world = World::new(&[("c1", "alpha")]);
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let r = router(world.bindings.clone());
    r.route(&api, &inbox, msg("c1", "m1", true, "hi"))
        .await
        .unwrap();
    assert_eq!(inbox.all().len(), 1);

    Commands::new(policy(), world.backends())
        .unbind(&invoker(ADMIN_USER, &[]), "c1")
        .await;

    let out = r
        .route(&api, &inbox, msg("thread-1", "m2", false, "still there?"))
        .await
        .unwrap();
    assert!(matches!(out, RouteOutcome::Ignored(_)), "{out:?}");
    let out = r
        .route(&api, &inbox, msg("c1", "m3", true, "hello"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert_eq!(inbox.all().len(), 1, "nothing dispatched after unbind");
}

#[tokio::test]
async fn rebinding_routes_existing_threads_to_the_new_agent_channel() {
    // Thread conversations are keyed by the parent channel; the platform
    // resolves the agent from the binding at dispatch time.
    let world = World::new(&[("c1", "alpha")]);
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let r = router(world.bindings.clone());
    r.route(&api, &inbox, msg("c1", "m1", true, "hi"))
        .await
        .unwrap();
    Commands::new(policy(), world.backends())
        .bind(&invoker(ADMIN_USER, &[]), "c1", "sleepy")
        .await;
    let out = r
        .route(&api, &inbox, msg("thread-1", "m2", false, "hi again"))
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::AgentDisabled(id("sleepy")));
    assert_eq!(inbox.all().len(), 1);
}

#[tokio::test]
async fn disabled_agent_replies_disabled_and_starts_nothing() {
    let api = FakeApi::default();
    api.thread("t-old", "c1", true);
    let inbox = Inbox::default();
    let r = router(MemBindings::with(&[("c1", "sleepy")]));
    let mut with_file = msg("t-old", "m3", false, "");
    with_file.attachments = vec![Attachment {
        filename: "a.txt".into(),
        url: "http://127.0.0.1:1/a.txt".into(),
        size: 1,
    }];
    for ev in [
        msg("c1", "m1", true, "hello"),
        msg("t-old", "m2", false, "hello"),
        with_file,
    ] {
        let (channel, mid) = (ev.channel_id.clone(), ev.message_id.clone());
        let out = r.route(&api, &inbox, ev).await.unwrap();
        assert_eq!(out, RouteOutcome::AgentDisabled(id("sleepy")));
        let last = api.calls().pop().unwrap();
        assert!(
            last.starts_with(&format!("reply {channel} {mid} ")),
            "{last}"
        );
        assert!(last.contains("disabled"), "{last}");
    }
    assert!(inbox.all().is_empty(), "no run for a disabled agent");
    assert!(
        api.calls().iter().all(|c| c.starts_with("reply")),
        "no thread / typing for a disabled agent: {:?}",
        api.calls()
    );
}

#[tokio::test]
async fn messages_from_bots_are_ignored_everywhere() {
    let api = FakeApi::default();
    api.thread("t1", "c1", true);
    let inbox = Inbox::default();
    let r = router(MemBindings::with(&[("c1", "alpha")]));
    for (channel, mention) in [("c1", true), ("t1", false), ("t1", true), ("c9", true)] {
        let mut ev = msg(channel, "m1", mention, "beep");
        ev.author_is_bot = true;
        assert_eq!(
            r.route(&api, &inbox, ev).await.unwrap(),
            RouteOutcome::Ignored(IgnoreReason::FromBot)
        );
    }
    assert!(api.calls().is_empty());
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn disallowed_guild_gets_no_reply_no_thread_no_run() {
    let api = FakeApi::default();
    api.thread("t1", "c1", true);
    let inbox = Inbox::default();
    // Even when the channel id happens to be bound.
    let r = router(MemBindings::with(&[("c1", "alpha")]));
    for (channel, mention) in [("c1", true), ("t1", false), ("c2", true)] {
        let mut ev = msg(channel, "m1", mention, "hello");
        ev.guild_id = Some("31337".into());
        assert_eq!(
            r.route(&api, &inbox, ev).await.unwrap(),
            RouteOutcome::Ignored(IgnoreReason::GuildNotAllowed("31337".into()))
        );
    }
    assert!(api.calls().is_empty(), "{:?}", api.calls());
    assert!(inbox.all().is_empty());
}

#[tokio::test]
async fn attachment_only_message_is_dispatched_with_attachments() {
    let api = FakeApi::default();
    api.thread("t1", "c1", true);
    let inbox = Inbox::default();
    let mut ev = msg("t1", "m1", false, "");
    let file = Attachment {
        filename: "report.pdf".into(),
        url: "https://cdn.example/report.pdf".into(),
        size: 1234,
    };
    ev.attachments = vec![file.clone()];
    let out = router(MemBindings::with(&[("c1", "alpha")]))
        .route(&api, &inbox, ev)
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Dispatched(conv("c1", "t1")));
    assert_eq!(inbox.all()[0].attachments, vec![file]);
}

#[tokio::test]
async fn thread_name_is_bounded_for_long_cjk_mentions() {
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let text = "請幫我整理".repeat(100);
    router(MemBindings::with(&[("c1", "alpha")]))
        .route(&api, &inbox, msg("c1", "m1", true, &text))
        .await
        .unwrap();
    let call = &api.calls()[0];
    let name = call.strip_prefix("thread_from c1 m1 ").unwrap();
    assert!(!name.is_empty());
    assert!(name.chars().count() <= 100, "Discord limit: {name}");
    // The full text is still dispatched.
    assert_eq!(inbox.all()[0].text, text);
}

// ---- ChannelAdapter delivery (deliver) ----

#[tokio::test]
async fn deliver_to_conversation_posts_into_the_thread() {
    let api = FakeApi::default();
    let target = conv("c1", "thread-9");
    let out = deliver(
        &api,
        OutboundTarget::Conversation(target.clone()),
        OutboundMessage {
            text: "done!".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(out, target);
    assert_eq!(api.sent(), vec![("thread-9".into(), "done!".into())]);
}

#[tokio::test]
async fn deliver_long_reply_sends_ordered_chunks_into_the_thread() {
    let api = FakeApi::default();
    let text: String = (0..400).map(|i| format!("line {i:04}\n")).collect();
    deliver(
        &api,
        OutboundTarget::Conversation(conv("c1", "t1")),
        OutboundMessage { text: text.clone() },
    )
    .await
    .unwrap();
    let sent = api.sent();
    assert!(sent.len() >= 2);
    assert!(sent.iter().all(|(ch, _)| ch == "t1"));
    assert!(sent.iter().all(|(_, c)| c.chars().count() <= 2000));
    let joined: Vec<String> = sent
        .iter()
        .flat_map(|(_, c)| c.lines().map(str::to_owned).collect::<Vec<_>>())
        .collect();
    let expected: Vec<String> = text.lines().map(str::to_owned).collect();
    assert_eq!(joined, expected, "order and content preserved");
}

#[tokio::test]
async fn deliver_new_conversation_creates_thread_in_bound_channel() {
    let api = FakeApi::default();
    let out = deliver(
        &api,
        OutboundTarget::NewConversation {
            channel_kind: "discord".into(),
            channel_key: "c5".into(),
            title: "Daily report".into(),
        },
        OutboundMessage {
            text: "Report body".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(out, conv("c5", "thread-1"));
    assert_eq!(api.calls(), vec!["thread c5 Daily report", "send thread-1"]);
    assert_eq!(api.sent(), vec![("thread-1".into(), "Report body".into())]);

    // Replies in that thread are routed back into the same conversation.
    let inbox = Inbox::default();
    let routed = router(MemBindings::with(&[("c5", "alpha")]))
        .route(&api, &inbox, msg("thread-1", "m1", false, "thanks"))
        .await
        .unwrap();
    assert_eq!(routed, RouteOutcome::Dispatched(out));
}

#[tokio::test]
async fn deliver_rejects_foreign_conversation_kinds() {
    let api = FakeApi::default();
    let mut foreign = conv("c1", "t1");
    foreign.channel_kind = "slack".into();
    let err = deliver(
        &api,
        OutboundTarget::Conversation(foreign),
        OutboundMessage { text: "x".into() },
    )
    .await;
    assert!(err.is_err());
    let err = deliver(
        &api,
        OutboundTarget::NewConversation {
            channel_kind: "slack".into(),
            channel_key: "c1".into(),
            title: "t".into(),
        },
        OutboundMessage { text: "x".into() },
    )
    .await;
    assert!(err.is_err());
    assert!(api.calls().is_empty());
}

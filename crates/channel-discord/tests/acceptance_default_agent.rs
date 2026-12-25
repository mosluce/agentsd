//! Blind acceptance: 未綁定 channel 不使用預設 Agent, via the real store.

mod common;

use std::sync::Arc;

use agents_channel_discord::{
    MessageEvent, MessageRouter, RouteOutcome, StoreAccess, StoreAgents, StoreBindings,
};
use agents_core::AgentId;
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_store::{AgentDefinition, Store};
use common::{FakeApi, Inbox, author};

const OWNER: &str = "5001";
const GUILD: &str = "620000000000000001";

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

#[tokio::test]
async fn unbound_channel_mention_does_not_use_default_agent() {
    let store = Store::open_in_memory().await.unwrap();
    let id = store.operator().create_tenant("A", OWNER).await.unwrap().id;
    let ts = store.tenant(id);
    ts.allow_guild(GUILD).await.unwrap();
    let w = ts.create_agent(def("w")).await.unwrap().key;
    assert_eq!(ts.default_agent().await.unwrap(), Some(w));
    let router = MessageRouter::new(
        Arc::new(StoreAccess::new(ts.clone())),
        Arc::new(StoreBindings::new(ts.clone(), "discord")),
        Arc::new(StoreAgents::new(ts.clone())),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let ev = MessageEvent {
        guild_id: Some(GUILD.into()),
        channel_id: "chan-unbound".into(),
        message_id: "m1".into(),
        author: author(OWNER),
        author_is_bot: false,
        mentions_bot: true,
        text: "hello".into(),
        attachments: vec![],
        placement: None,
    };
    let out = router.route(&api, &inbox, ev).await.unwrap();
    assert_eq!(out, RouteOutcome::NotBound);
    assert!(inbox.all().is_empty(), "no run may start");
    assert!(
        api.calls().iter().all(|c| !c.starts_with("thread")),
        "{:?}",
        api.calls()
    );
}

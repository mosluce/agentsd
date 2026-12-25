//! agent-schedules task 3.3, narrowed by owner-dm-agent: the bot handles
//! direct messages from the tenant's owners only. A DM from anyone else
//! (here an admin who is not an owner), even one that mentions the bot,
//! with text or attachments, and even when its "channel" id happens to be
//! bound, starts no run and gets no reply.

mod common;

use std::sync::Arc;

use agents_channel_discord::proposals::{
    ButtonAction, ButtonPress, ButtonResponse, NO_PERMISSION, custom_id,
};
use agents_channel_discord::{
    IgnoreReason, MessageEvent, MessageRouter, NoProposals, ProposalButtons, RouteOutcome,
};
use agents_core::channel::Attachment;
use common::*;

fn dm(channel: &str, mention: bool, text: &str, attachments: Vec<Attachment>) -> MessageEvent {
    MessageEvent {
        guild_id: None,
        channel_id: channel.into(),
        message_id: "m1".into(),
        author: author(ADMIN_USER),
        author_is_bot: false,
        mentions_bot: mention,
        text: text.into(),
        attachments,
        placement: None,
    }
}

#[tokio::test]
async fn direct_messages_start_nothing_and_get_no_reply() {
    // Even an id that is bound as a channel does not make a DM routable.
    let router = MessageRouter::new(
        policy(),
        MemBindings::with(&[("dm-1", "alpha")]),
        directory(),
    );
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let cases = [
        dm("dm-1", false, "hello", vec![]),
        dm("dm-1", true, "please run something", vec![]),
        dm(
            "dm-2",
            true,
            "",
            vec![Attachment {
                filename: "a.txt".into(),
                url: "https://cdn.example/a.txt".into(),
                size: 3,
            }],
        ),
        dm("dm-2", false, "/schedule add", vec![]),
    ];
    for ev in cases {
        let out = router.route(&api, &inbox, ev).await.unwrap();
        assert_eq!(out, RouteOutcome::Ignored(IgnoreReason::DirectMessage));
    }
    assert!(inbox.all().is_empty(), "no run was started");
    assert!(
        api.calls().is_empty(),
        "nothing was sent: {:?}",
        api.calls()
    );
    assert!(api.sent().is_empty());
}

#[tokio::test]
async fn proposal_buttons_in_direct_messages_refuse_non_owners() {
    let buttons = ProposalButtons::new(policy(), Arc::new(NoProposals));
    let press = ButtonPress {
        guild_id: None,
        channel_id: "dm-1".into(),
        message_id: "m1".into(),
        user_id: ADMIN_USER.into(),
        role_ids: vec![],
        custom_id: custom_id(
            "8a4f3c1e-0000-4000-8000-000000000001",
            ButtonAction::Approve,
        ),
    };
    assert_eq!(
        buttons.handle(&press).await,
        ButtonResponse::Notice(NO_PERMISSION.into())
    );
}

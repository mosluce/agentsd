//! Blind acceptance (discord-progress-feedback): the bot invite link must
//! request Add Reactions (bit 6) together with the existing permissions.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;

const VIEW_CHANNELS: u64 = 1 << 10;
const SEND_MESSAGES: u64 = 1 << 11;
const ADD_REACTIONS: u64 = 1 << 6;
const ATTACH_FILES: u64 = 1 << 15;
const READ_MESSAGE_HISTORY: u64 = 1 << 16;
const CREATE_PUBLIC_THREADS: u64 = 1 << 35;
const SEND_IN_THREADS: u64 = 1 << 38;

#[tokio::test]
async fn invite_link_requests_add_reactions_and_existing_permissions() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    let p = format!("/console/w/{ws}/bot");
    let token = bot_token("Rx1z");
    h.fake_bot(&token, "310000000000000009", "react-bot", true);
    let r = b.submit(&p, &p, &[("token", &token)]).await;
    assert_eq!(r.status, axum::http::StatusCode::SEE_OTHER, "{}", r.body);
    let body = b.get(&p).await.body;
    let rest = body
        .split("permissions=")
        .nth(1)
        .expect("invite link with permissions");
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let perms: u64 = digits.parse().unwrap();
    let want = VIEW_CHANNELS
        | SEND_MESSAGES
        | ADD_REACTIONS
        | ATTACH_FILES
        | READ_MESSAGE_HISTORY
        | CREATE_PUBLIC_THREADS
        | SEND_IN_THREADS;
    assert_ne!(perms & ADD_REACTIONS, 0, "Add Reactions (bit 6) missing");
    assert_eq!(perms, want);
}

//! Accounts and identities (console-line-login task 2.2, user-accounts spec).

use agents_core::TenantRole;
use agents_store::{
    BindOutcome, DmWorkspaceError, IdentityKind, IdentityProfile, PersonId, Store, UnbindOutcome,
};
use chrono::{DateTime, TimeZone, Utc};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 20, 9, 0, 0).unwrap()
}

fn discord(id: &str, name: &str) -> IdentityProfile {
    IdentityProfile {
        kind: IdentityKind::Discord,
        ext_id: id.into(),
        display_name: name.into(),
        username: name.to_lowercase(),
    }
}

fn line(id: &str, name: &str) -> IdentityProfile {
    IdentityProfile {
        kind: IdentityKind::Line,
        ext_id: id.into(),
        display_name: name.into(),
        username: String::new(),
    }
}

#[tokio::test]
async fn first_sign_in_creates_a_person_with_a_fresh_id() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    let first = acc.sign_in(&line("U1", "Fang"), t0()).await.unwrap();
    assert!(first.created);
    let id = first.person.as_str();
    assert!(id.starts_with("p_") && id.len() == 28, "{id}");
    assert!(
        id[2..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
    );
    let person = acc.person(&first.person).await.unwrap().unwrap();
    assert_eq!(person.display_name, "Fang");
    assert_eq!(person.last_login_kind, Some(IdentityKind::Line));
    // No memberships.
    assert!(acc.owner_tenants(&first.person).await.unwrap().is_empty());

    // Signing in again finds the same person and refreshes the names.
    let again = acc.sign_in(&line("U1", "Fang Lin"), t0()).await.unwrap();
    assert_eq!(again.person, first.person);
    assert!(!again.created);
    let identity = acc
        .identity_of(&first.person, IdentityKind::Line)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(identity.display_name, "Fang Lin");
    assert_eq!(
        acc.person(&first.person)
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Fang Lin"
    );
}

#[tokio::test]
async fn a_second_provider_without_binding_is_a_separate_person() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    let p = acc.sign_in(&line("U1", "Fang"), t0()).await.unwrap().person;
    let q = acc
        .sign_in(&discord("900", "Fang"), t0())
        .await
        .unwrap()
        .person;
    assert_ne!(p, q, "never matched by name");
    // A person created from Discord keeps the Discord id as person id.
    assert_eq!(q.as_str(), "900");
}

#[tokio::test]
async fn a_freed_discord_id_that_is_a_person_id_gets_a_fresh_person() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    // Person "900" (from Discord 900) binds LINE, then unbinds Discord.
    let p = acc
        .sign_in(&discord("900", "Mei"), t0())
        .await
        .unwrap()
        .person;
    acc.bind_identity(&p, &line("U1", "Mei"), t0())
        .await
        .unwrap();
    acc.unbind_identity(&p, IdentityKind::Discord)
        .await
        .unwrap();
    // Someone signing in with Discord 900 now is a new person, not "900".
    let q = acc.sign_in(&discord("900", "Ken"), t0()).await.unwrap();
    assert!(q.created);
    assert_ne!(q.person, p);
    assert!(q.person.as_str().starts_with("p_"));
}

#[tokio::test]
async fn binding_outcomes() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    let p = acc
        .sign_in(&discord("100", "Mei"), t0())
        .await
        .unwrap()
        .person;
    let q = acc
        .sign_in(&discord("200", "Ken"), t0())
        .await
        .unwrap()
        .person;

    assert_eq!(
        acc.bind_identity(&p, &line("U1", "Mei L"), t0())
            .await
            .unwrap(),
        BindOutcome::Bound
    );
    // The same identity again: already yours, names refreshed.
    assert_eq!(
        acc.bind_identity(&p, &line("U1", "Mei LINE"), t0())
            .await
            .unwrap(),
        BindOutcome::AlreadyYours
    );
    assert_eq!(
        acc.identity_of(&p, IdentityKind::Line)
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Mei LINE"
    );
    // Someone else's identity: refused, nothing moves.
    assert_eq!(
        acc.bind_identity(&q, &line("U1", "x"), t0()).await.unwrap(),
        BindOutcome::OwnedByOther
    );
    assert_eq!(
        acc.person_by_identity(IdentityKind::Line, "U1")
            .await
            .unwrap(),
        Some(p.clone())
    );
    assert_eq!(acc.identity_of(&q, IdentityKind::Line).await.unwrap(), None);
    // A second identity of a kind the person has: refused.
    assert_eq!(
        acc.bind_identity(&p, &line("U2", "other"), t0())
            .await
            .unwrap(),
        BindOutcome::KindTaken
    );
    assert_eq!(
        acc.person_by_identity(IdentityKind::Line, "U2")
            .await
            .unwrap(),
        None
    );
    // Discord identity of another person: refused.
    assert_eq!(
        acc.bind_identity(&p, &discord("200", "Ken"), t0())
            .await
            .unwrap(),
        BindOutcome::OwnedByOther
    );
    let kinds: Vec<_> = acc
        .identities_of(&p)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.kind)
        .collect();
    assert_eq!(kinds, vec![IdentityKind::Discord, IdentityKind::Line]);
}

#[tokio::test]
async fn unbinding_keeps_at_least_one_identity() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    let p = acc
        .sign_in(&discord("100", "Mei"), t0())
        .await
        .unwrap()
        .person;
    acc.bind_identity(&p, &line("U1", "Mei"), t0())
        .await
        .unwrap();

    assert_eq!(
        acc.unbind_identity(&p, IdentityKind::Line).await.unwrap(),
        UnbindOutcome::Unbound
    );
    assert_eq!(
        acc.person_by_identity(IdentityKind::Line, "U1")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        acc.unbind_identity(&p, IdentityKind::Line).await.unwrap(),
        UnbindOutcome::NotBound
    );
    assert_eq!(
        acc.unbind_identity(&p, IdentityKind::Discord)
            .await
            .unwrap(),
        UnbindOutcome::LastIdentity
    );
    assert_eq!(
        acc.person_by_identity(IdentityKind::Discord, "100")
            .await
            .unwrap(),
        Some(p.clone())
    );
    // The freed LINE identity can now be bound by someone else.
    let q = acc
        .sign_in(&discord("200", "Ken"), t0())
        .await
        .unwrap()
        .person;
    assert_eq!(
        acc.bind_identity(&q, &line("U1", "Ken"), t0())
            .await
            .unwrap(),
        BindOutcome::Bound
    );
}

#[tokio::test]
async fn adding_a_member_by_discord_id_reuses_or_creates_a_person() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    let existing = acc
        .sign_in(&discord("100", "Mei"), t0())
        .await
        .unwrap()
        .person;
    assert_eq!(
        acc.ensure_person_for_discord("100", t0()).await.unwrap(),
        existing
    );

    let fresh = acc.ensure_person_for_discord("300", t0()).await.unwrap();
    assert_eq!(fresh.as_str(), "300");
    assert_eq!(
        acc.ensure_person_for_discord("300", t0()).await.unwrap(),
        fresh
    );
    assert_eq!(
        acc.person(&fresh).await.unwrap().unwrap().display_name,
        "300"
    );
    // Their first Discord sign-in enters that person.
    let first = acc.sign_in(&discord("300", "Joy"), t0()).await.unwrap();
    assert_eq!(first.person, fresh);
    assert!(!first.created);
}

#[tokio::test]
async fn dm_workspace_needs_an_active_owned_tenant_and_clears_on_deletion() {
    let store = Store::open_in_memory().await.unwrap();
    let acc = store.accounts();
    let p = acc.sign_in(&line("U1", "Fang"), t0()).await.unwrap().person;
    let op = store.operator();
    let a = op.create_tenant("A", p.as_str()).await.unwrap().id;
    let b = op.create_tenant("B", p.as_str()).await.unwrap().id;
    let c = op.create_tenant("C", "someone").await.unwrap().id;
    store
        .tenant(c)
        .add_member(p.as_str(), TenantRole::Admin)
        .await
        .unwrap();

    assert_eq!(acc.owner_tenants(&p).await.unwrap(), vec![a, b]);
    acc.set_dm_workspace(&p, b, t0()).await.unwrap();
    assert_eq!(acc.dm_workspace(&p).await.unwrap(), Some(b));
    // Only as an admin of C: refused.
    assert!(matches!(
        acc.set_dm_workspace(&p, c, t0()).await,
        Err(DmWorkspaceError::NotOwner)
    ));
    // Suspended: refused, and no longer a candidate.
    op.suspend(a).await.unwrap();
    assert!(matches!(
        acc.set_dm_workspace(&p, a, t0()).await,
        Err(DmWorkspaceError::Suspended)
    ));
    assert_eq!(acc.owner_tenants(&p).await.unwrap(), vec![b]);

    // Deleting the chosen tenant clears the choice; the LINE identity stays.
    store.tenant(b).delete_tenant().await.unwrap();
    assert_eq!(acc.dm_workspace(&p).await.unwrap(), None);
    assert_eq!(
        acc.person_by_identity(IdentityKind::Line, "U1")
            .await
            .unwrap(),
        Some(p.clone())
    );
}

#[tokio::test]
async fn a_person_id_wraps_a_stored_value_verbatim() {
    let p = PersonId::from_stored("123456789012345678");
    assert_eq!(p.as_str(), "123456789012345678");
    assert_eq!(p.to_string(), "123456789012345678");
}

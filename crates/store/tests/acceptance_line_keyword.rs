//! Blind acceptance tests for the line-channel requirement
//! 「群組觸發關鍵字設定」 (line-group-keyword-trigger), store side: the
//! validation rules and the per-tenant setting. Written from the spec and
//! the public API only.

use agents_store::{DEFAULT_LINE_KEYWORD, KeywordError, Store, validate_line_keyword};
use chrono::Utc;

async fn store_with(names: &[&str]) -> (Store, Vec<agents_core::TenantId>) {
    let store = Store::open_in_memory().await.expect("store");
    let mut ids = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let t = store
            .operator()
            .create_tenant(n, &format!("d-owner-{i}"))
            .await
            .expect("tenant");
        ids.push(t.id);
    }
    (store, ids)
}

#[test]
fn default_keyword_is_oma() {
    assert_eq!(DEFAULT_LINE_KEYWORD, "oma");
}

#[test]
fn valid_keywords_of_1_to_16_chars_are_accepted() {
    for k in [
        "a",
        "小",
        "小花",
        "oma",
        "Bot1",
        "x-y_z",
        "花花花花花花花花花花花花花花花花",
    ] {
        assert!(validate_line_keyword(k).is_ok(), "{k:?} should be valid");
    }
    assert!(validate_line_keyword(&"a".repeat(16)).is_ok());
    // Length counts characters, not bytes.
    assert_eq!("花花花花花花花花花花花花花花花花".chars().count(), 16);
}

#[test]
fn seventeen_chars_is_rejected() {
    assert!(validate_line_keyword(&"a".repeat(17)).is_err());
    assert!(validate_line_keyword(&"花".repeat(17)).is_err());
}

#[test]
fn empty_is_rejected() {
    assert!(validate_line_keyword("").is_err());
}

#[test]
fn whitespace_inside_is_rejected() {
    for k in ["hey bot", "hey\u{3000}bot", "hey\tbot", "hey\nbot"] {
        assert!(validate_line_keyword(k).is_err(), "{k:?} should be invalid");
    }
}

#[test]
fn control_characters_are_rejected() {
    for k in ["a\u{7}b", "a\u{0}b", "a\u{1b}b", "\u{7f}x"] {
        assert!(validate_line_keyword(k).is_err(), "{k:?} should be invalid");
    }
}

#[test]
fn leading_at_or_slash_is_rejected() {
    for k in ["@bot", "/bot", "@", "/"] {
        assert!(validate_line_keyword(k).is_err(), "{k:?} should be invalid");
    }
    // Only the first character is reserved.
    assert!(validate_line_keyword("a@b").is_ok());
    assert!(validate_line_keyword("a/b").is_ok());
}

#[test]
fn errors_have_a_reason() {
    // 「拒絕儲存並說明原因」: every error renders a non-empty message.
    for k in ["", "hey bot", "@bot", &"a".repeat(17)] {
        let e: KeywordError = validate_line_keyword(k).unwrap_err();
        assert!(!e.to_string().trim().is_empty(), "{k:?}: empty reason");
    }
    // Different problems are distinguishable.
    let ws = validate_line_keyword("hey bot").unwrap_err();
    let at = validate_line_keyword("@bot").unwrap_err();
    let long = validate_line_keyword(&"a".repeat(17)).unwrap_err();
    assert_ne!(ws, at);
    assert_ne!(ws, long);
    assert_ne!(at, long);
}

#[tokio::test]
async fn unset_tenant_uses_default() {
    let (store, ids) = store_with(&["Acme"]).await;
    assert_eq!(
        store.tenant(ids[0]).line_trigger_keyword().await.unwrap(),
        None
    );
}

#[tokio::test]
async fn set_then_clear_restores_default() {
    let (store, ids) = store_with(&["Acme"]).await;
    let t = store.tenant(ids[0]);
    t.set_line_trigger_keyword(Some("小花"), "d-owner-0", Utc::now())
        .await
        .unwrap()
        .expect("valid");
    assert_eq!(
        t.line_trigger_keyword().await.unwrap().as_deref(),
        Some("小花")
    );

    t.set_line_trigger_keyword(Some("bot2"), "d-owner-0", Utc::now())
        .await
        .unwrap()
        .expect("valid");
    assert_eq!(
        t.line_trigger_keyword().await.unwrap().as_deref(),
        Some("bot2")
    );

    t.set_line_trigger_keyword(None, "d-owner-0", Utc::now())
        .await
        .unwrap()
        .expect("clear");
    assert_eq!(t.line_trigger_keyword().await.unwrap(), None);
}

#[tokio::test]
async fn invalid_keyword_leaves_previous_value_unchanged() {
    let (store, ids) = store_with(&["Acme"]).await;
    let t = store.tenant(ids[0]);

    // From the default.
    for bad in ["hey bot", "@bot", "/bot", &"a".repeat(17), ""] {
        let r = t
            .set_line_trigger_keyword(Some(bad), "d-owner-0", Utc::now())
            .await
            .unwrap();
        assert!(r.is_err(), "{bad:?} was accepted");
        assert_eq!(t.line_trigger_keyword().await.unwrap(), None, "{bad:?}");
    }

    // From a custom value.
    t.set_line_trigger_keyword(Some("小花"), "d-owner-0", Utc::now())
        .await
        .unwrap()
        .expect("valid");
    for bad in ["hey bot", "@bot", "/bot", &"a".repeat(17), "a\u{7}b"] {
        let r = t
            .set_line_trigger_keyword(Some(bad), "d-owner-0", Utc::now())
            .await
            .unwrap();
        assert!(r.is_err(), "{bad:?} was accepted");
        assert_eq!(
            t.line_trigger_keyword().await.unwrap().as_deref(),
            Some("小花"),
            "{bad:?} changed the setting"
        );
    }
}

#[tokio::test]
async fn keywords_are_isolated_per_tenant() {
    let (store, ids) = store_with(&["Alpha", "Beta"]).await;
    let (a, b) = (store.tenant(ids[0]), store.tenant(ids[1]));
    a.set_line_trigger_keyword(Some("小花"), "d-owner-0", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.line_trigger_keyword().await.unwrap(), None);
    b.set_line_trigger_keyword(Some("beta"), "d-owner-1", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        a.line_trigger_keyword().await.unwrap().as_deref(),
        Some("小花")
    );
    a.set_line_trigger_keyword(None, "d-owner-0", Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        b.line_trigger_keyword().await.unwrap().as_deref(),
        Some("beta")
    );
}

#[tokio::test]
async fn deleting_a_tenant_removes_its_keyword() {
    let (store, ids) = store_with(&["Alpha", "Beta"]).await;
    store
        .tenant(ids[0])
        .set_line_trigger_keyword(Some("小花"), "d-owner-0", Utc::now())
        .await
        .unwrap()
        .unwrap();
    store
        .tenant(ids[1])
        .set_line_trigger_keyword(Some("beta"), "d-owner-1", Utc::now())
        .await
        .unwrap()
        .unwrap();
    store.tenant(ids[0]).delete_tenant().await.expect("delete");
    assert_eq!(
        store.tenant(ids[0]).line_trigger_keyword().await.unwrap(),
        None,
        "deleted tenant's keyword survived"
    );
    assert_eq!(
        store
            .tenant(ids[1])
            .line_trigger_keyword()
            .await
            .unwrap()
            .as_deref(),
        Some("beta"),
        "other tenant affected"
    );
}

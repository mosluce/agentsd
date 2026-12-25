//! Acceptance (multi-tenancy wave 1, task 1.1): tenant core types.

use agents_core::testing::TEST_TENANT_ID;
use agents_core::testing::agent_spec;
use agents_core::{AgentId, AgentKey, TenantId, TenantRole, TenantStatus};

#[test]
fn tenant_id_and_agent_key_round_trip_through_display_and_parse() {
    let t = TenantId::random();
    let s = t.to_string();
    assert_eq!(s.len(), 36);
    assert_eq!(s, s.to_lowercase());
    assert_eq!(s.parse::<TenantId>().unwrap(), t);

    let k = AgentKey::random();
    assert_eq!(k.to_string().parse::<AgentKey>().unwrap(), k);
    assert_ne!(TenantId::random(), TenantId::random());
}

#[test]
fn invalid_ids_are_rejected_with_their_kind() {
    for bad in ["", "not-a-uuid", "../etc/passwd", "1234"] {
        let e = bad.parse::<TenantId>().unwrap_err();
        assert!(e.to_string().contains("tenant"), "{e}");
        assert!(bad.parse::<AgentKey>().is_err());
    }
}

#[test]
fn ids_serialize_as_plain_strings() {
    let t = TenantId::random();
    let json = serde_json::to_string(&t).unwrap();
    assert_eq!(json, format!("\"{t}\""));
    assert_eq!(serde_json::from_str::<TenantId>(&json).unwrap(), t);
}

#[test]
fn roles_and_statuses_parse_and_display() {
    for (r, s) in [(TenantRole::Owner, "owner"), (TenantRole::Admin, "admin")] {
        assert_eq!(r.to_string(), s);
        assert_eq!(s.parse::<TenantRole>().unwrap(), r);
    }
    for (st, s) in [
        (TenantStatus::Active, "active"),
        (TenantStatus::Suspended, "suspended"),
        (TenantStatus::Deleting, "deleting"),
    ] {
        assert_eq!(st.to_string(), s);
        assert_eq!(s.parse::<TenantStatus>().unwrap(), st);
    }
    assert!("Owner ".parse::<TenantRole>().is_err());
    assert!("member".parse::<TenantRole>().is_err());
    assert!("deleted".parse::<TenantStatus>().is_err());
}

#[test]
fn agent_spec_carries_tenant_and_key() {
    let a = agent_spec("assistant");
    assert_eq!(a.tenant_id, TEST_TENANT_ID);
    assert_eq!(a.id.as_str(), "assistant");
    // Deterministic per slug, distinct across slugs.
    assert_eq!(agent_spec("assistant").key, a.key);
    assert_ne!(agent_spec("other").key, a.key);
}

#[test]
fn derived_agent_key_depends_on_tenant() {
    let slug = AgentId::new("assistant").unwrap();
    let t1 = TenantId::random();
    let t2 = TenantId::random();
    assert_eq!(AgentKey::derive(t1, &slug), AgentKey::derive(t1, &slug));
    assert_ne!(AgentKey::derive(t1, &slug), AgentKey::derive(t2, &slug));
    // The derived key is a valid UUID string.
    let k = AgentKey::derive(t1, &slug);
    assert_eq!(k.to_string().parse::<AgentKey>().unwrap(), k);
}

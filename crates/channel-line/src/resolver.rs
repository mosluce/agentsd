//! Per-event tenant resolution (design D2). The result is the only source
//! of the tenant an event is handled for; nothing in an event's content
//! may select another tenant (a claim code only creates the claim itself).
//! A 1:1 chat's tenant comes from the person the LINE user is bound to
//! (console-line-login): their active owned tenants, narrowed by their
//! direct-message workspace.

use agents_core::{TenantId, TenantStatus};
use agents_store::{DEFAULT_LINE_KEYWORD, IdentityKind, Store};
use async_trait::async_trait;

/// The tenant of a 1:1 chat's LINE user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserResolution {
    /// The LINE user's person owns `tenant`: their only active owned tenant,
    /// or their chosen direct-message workspace among several. `person` is
    /// the person id (author and conversation key of the 1:1 chat).
    Owner { tenant: TenantId, person: String },
    /// The person owns several active tenants and chose none of them (or a
    /// tenant that is no longer among them).
    NeedsChoice,
    /// The person owns no active tenant.
    NotOwner,
    /// A lookup failed: ignored silently.
    Inactive,
    /// The LINE user is bound to no person.
    Unlinked,
}

#[async_trait]
pub trait LineResolver: Send + Sync {
    /// The tenant holding `group_id`, if it is active. Suspended or deleting
    /// tenants and unclaimed groups give `None`.
    async fn group_tenant(&self, group_id: &str) -> Option<TenantId>;

    /// Whether `group_id` is claimed at all (any tenant status); tells an
    /// unclaimed group (notice) from a suspended tenant's group (silence).
    async fn group_claimed(&self, group_id: &str) -> bool;

    async fn user(&self, line_user_id: &str) -> UserResolution;

    /// The group trigger keyword that applies in `group_id`
    /// (line-group-keyword-trigger D3): the default for an unclaimed group,
    /// the claiming tenant's keyword (or the default) when it is active, and
    /// `None` (never trigger) for a suspended or deleting tenant or on a
    /// lookup error.
    async fn group_keyword(&self, group_id: &str) -> Option<String>;
}

/// [`LineResolver`] over the store. Lookup errors are logged and resolve to
/// "nothing" (`None` / [`UserResolution::Inactive`]), never to a tenant.
#[derive(Debug, Clone)]
pub struct StoreLineResolver {
    store: Store,
}

impl StoreLineResolver {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Whether `tenant` exists and is active; errors count as inactive.
    async fn tenant_active(&self, tenant: TenantId) -> bool {
        match self.store.operator().tenant(tenant).await {
            Ok(t) => t.is_some_and(|t| t.status == TenantStatus::Active),
            Err(e) => {
                tracing::warn!(%tenant, error = %e, "line: tenant lookup failed");
                false
            }
        }
    }
}

#[async_trait]
impl LineResolver for StoreLineResolver {
    async fn group_tenant(&self, group_id: &str) -> Option<TenantId> {
        let tenant = match self.store.operator().line_group_owner(group_id).await {
            Ok(owner) => owner?.0,
            Err(e) => {
                tracing::warn!(error = %e, "line: group claim lookup failed");
                return None;
            }
        };
        self.tenant_active(tenant).await.then_some(tenant)
    }

    async fn group_claimed(&self, group_id: &str) -> bool {
        match self.store.operator().line_group_owner(group_id).await {
            Ok(owner) => owner.is_some(),
            Err(e) => {
                // Treated as claimed so that no "unclaimed" notice goes out
                // on a lookup error.
                tracing::warn!(error = %e, "line: group claim lookup failed");
                true
            }
        }
    }

    async fn group_keyword(&self, group_id: &str) -> Option<String> {
        let tenant = match self.store.operator().line_group_owner(group_id).await {
            Ok(None) => return Some(DEFAULT_LINE_KEYWORD.to_owned()),
            Ok(Some((tenant, _))) => tenant,
            Err(e) => {
                tracing::warn!(error = %e, "line: group claim lookup failed");
                return None;
            }
        };
        if !self.tenant_active(tenant).await {
            return None;
        }
        match self.store.tenant(tenant).line_trigger_keyword().await {
            Ok(k) => Some(k.unwrap_or_else(|| DEFAULT_LINE_KEYWORD.to_owned())),
            Err(e) => {
                tracing::warn!(%tenant, error = %e, "line: trigger keyword lookup failed");
                None
            }
        }
    }

    async fn user(&self, line_user_id: &str) -> UserResolution {
        let accounts = self.store.accounts();
        let person = match accounts
            .person_by_identity(IdentityKind::Line, line_user_id)
            .await
        {
            Ok(Some(p)) => p,
            Ok(None) => return UserResolution::Unlinked,
            Err(e) => {
                tracing::warn!(error = %e, "line: identity lookup failed");
                return UserResolution::Inactive;
            }
        };
        let candidates = match accounts.owner_tenants(&person).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "line: owned tenants lookup failed");
                return UserResolution::Inactive;
            }
        };
        let tenant = match candidates.as_slice() {
            [] => return UserResolution::NotOwner,
            [only] => *only,
            _ => match accounts.dm_workspace(&person).await {
                Ok(Some(chosen)) if candidates.contains(&chosen) => chosen,
                Ok(_) => return UserResolution::NeedsChoice,
                Err(e) => {
                    tracing::warn!(error = %e, "line: DM workspace lookup failed");
                    return UserResolution::Inactive;
                }
            },
        };
        UserResolution::Owner {
            tenant,
            person: person.as_str().to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_store::LineCodeKind;
    use chrono::Utc;

    async fn tenant(store: &Store, name: &str, owner: &str) -> TenantId {
        store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    async fn claim(store: &Store, t: TenantId, by: &str, group: &str) {
        let now = Utc::now();
        let code = store
            .tenant(t)
            .create_line_code(LineCodeKind::Group, by, now)
            .await
            .unwrap()
            .code;
        let r = store
            .operator()
            .redeem_group_code(&code, group, "g", 100, 100, now)
            .await
            .unwrap();
        assert!(matches!(r, agents_store::GroupRedeem::Claimed { .. }));
    }

    async fn link(store: &Store, owner: &str, line_user: &str) {
        agents_store::testing::bind_line(store, owner, line_user, "name").await;
    }

    #[tokio::test]
    async fn two_tenants_share_the_oa_by_group() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        claim(&store, a, "oa", "Ga").await;
        claim(&store, b, "ob", "Gb").await;
        let r = StoreLineResolver::new(store);
        assert_eq!(r.group_tenant("Ga").await, Some(a));
        assert_eq!(r.group_tenant("Gb").await, Some(b));
        assert_eq!(r.group_tenant("Gx").await, None);
        assert!(r.group_claimed("Ga").await);
        assert!(!r.group_claimed("Gx").await);
    }

    #[tokio::test]
    async fn suspended_tenant_group_is_claimed_but_resolves_to_nothing() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        claim(&store, a, "oa", "G").await;
        assert!(store.operator().suspend(a).await.unwrap());
        let r = StoreLineResolver::new(store.clone());
        assert_eq!(r.group_tenant("G").await, None);
        assert!(r.group_claimed("G").await);
        assert!(store.operator().resume(a).await.unwrap());
        assert_eq!(r.group_tenant("G").await, Some(a));
        assert!(store.operator().mark_deleting(a).await.unwrap());
        assert_eq!(r.group_tenant("G").await, None);
    }

    #[tokio::test]
    async fn group_keyword_by_group_state() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        claim(&store, a, "oa", "Ga").await;
        claim(&store, b, "ob", "Gb").await;
        store
            .tenant(b)
            .set_line_trigger_keyword(Some("小花"), "ob", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let r = StoreLineResolver::new(store.clone());
        // Unclaimed: the default.
        assert_eq!(r.group_keyword("Gx").await.as_deref(), Some("oma"));
        // Active tenant without a keyword: the default; with one: its own.
        assert_eq!(r.group_keyword("Ga").await.as_deref(), Some("oma"));
        assert_eq!(r.group_keyword("Gb").await.as_deref(), Some("小花"));
        // Suspended or deleting: never triggers.
        assert!(store.operator().suspend(b).await.unwrap());
        assert_eq!(r.group_keyword("Gb").await, None);
        assert!(store.operator().resume(b).await.unwrap());
        assert_eq!(r.group_keyword("Gb").await.as_deref(), Some("小花"));
        assert!(store.operator().mark_deleting(a).await.unwrap());
        assert_eq!(r.group_keyword("Ga").await, None);
    }

    #[tokio::test]
    async fn user_states() {
        use agents_core::TenantRole;
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        link(&store, "oa", "U1").await;
        let r = StoreLineResolver::new(store.clone());
        // The only owned workspace.
        assert_eq!(
            r.user("U1").await,
            UserResolution::Owner {
                tenant: a,
                person: "oa".into()
            }
        );
        assert_eq!(r.user("U2").await, UserResolution::Unlinked);

        // Owner of two: the DM workspace decides; unset or stale needs a
        // choice.
        let b = tenant(&store, "b", "oa").await;
        assert_eq!(r.user("U1").await, UserResolution::NeedsChoice);
        store
            .accounts()
            .set_dm_workspace(&agents_store::PersonId::from_stored("oa"), b, Utc::now())
            .await
            .unwrap();
        assert_eq!(
            r.user("U1").await,
            UserResolution::Owner {
                tenant: b,
                person: "oa".into()
            }
        );
        // A suspended workspace is no candidate.
        assert!(store.operator().suspend(b).await.unwrap());
        assert_eq!(
            r.user("U1").await,
            UserResolution::Owner {
                tenant: a,
                person: "oa".into()
            }
        );

        // No longer an owner anywhere (another owner keeps `a` valid).
        store
            .tenant(a)
            .add_member("oa2", TenantRole::Owner)
            .await
            .unwrap();
        // billing-accounts: the new owner takes over paying before the old
        // owner (the payer) can step down.
        store
            .billing()
            .take_over_payment(a, &agents_store::PersonId::from_stored("oa2"))
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .tenant(a)
                .set_member_role("oa", TenantRole::Admin)
                .await
                .unwrap()
        );
        assert_eq!(r.user("U1").await, UserResolution::NotOwner);
        assert!(store.tenant(a).remove_member("oa").await.unwrap());
        assert_eq!(r.user("U1").await, UserResolution::NotOwner);
    }
}

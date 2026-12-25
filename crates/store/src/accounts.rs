//! [`AccountStore`]: accounts (persons) and their Discord and LINE identities
//! (console-line-login, user-accounts spec).
//!
//! A person is who signs in, holds memberships and acts in the security log;
//! a Discord or LINE user id is only an identity bound to one person. Every
//! column that used to hold "the Discord user id of a member" (tenant
//! members, sessions, schedule creators, skill revisions, ...) now holds a
//! [`PersonId`]. A person created from a Discord identity (before accounts,
//! at sign-in or when added as a member) has their Discord user id as person
//! id (design D1), so pre-accounts rows did not change and an older binary
//! still works for Discord users; persons created from a LINE identity (or
//! whose Discord id is already some person's id) get `p_` ids.
//!
//! A person id is never an address: to message someone, look up the
//! identity of that channel ([`AccountStore::identity_of`]) and use its
//! [`Identity::ext_id`].

use std::collections::HashMap;
use std::fmt;

use agents_core::TenantId;
use chrono::{DateTime, Utc};
use sqlx::sqlite::SqlitePool;

use crate::shared_bot::DmWorkspaceError;
use crate::{Result, StoreError, is_unique_violation, parse_tenant_id, ts};

/// The id of a person (account). Opaque: for a person created from a
/// Discord identity it equals that Discord user id, otherwise `p_` + 26
/// base32 characters. Never use it as a Discord or LINE user id.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PersonId(String);

/// Id prefix of test accounts (staging-e2e-session D1). Never produced by
/// sign-in: new persons get a Discord user id (digits) or `p_…`.
pub const TEST_PERSON_PREFIX: &str = "t_";

/// Whether the stored person id `id` is a test account.
pub fn is_test_person(id: &str) -> bool {
    id.len() > TEST_PERSON_PREFIX.len() && id.starts_with(TEST_PERSON_PREFIX)
}

impl PersonId {
    /// Wraps a stored id (from a membership, session or log row).
    pub fn from_stored(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is a test account (staging-e2e-session D1): `t_…`, no
    /// identity, reachable only through `agentsd testing`.
    pub fn is_test(&self) -> bool {
        is_test_person(&self.0)
    }

    /// A fresh id for a new person.
    fn generate() -> Self {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut bytes = [0u8; 26];
        rand::fill(&mut bytes);
        // 256 is a multiple of 32, so `% 32` keeps the choice uniform.
        let tail: String = bytes
            .iter()
            .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
            .collect();
        Self(format!("p_{tail}"))
    }
}

impl fmt::Display for PersonId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for PersonId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PersonId({})", self.0)
    }
}

impl AsRef<str> for PersonId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// The kind of an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityKind {
    Discord,
    Line,
}

impl IdentityKind {
    pub const ALL: [IdentityKind; 2] = [IdentityKind::Discord, IdentityKind::Line];

    pub fn as_str(self) -> &'static str {
        match self {
            IdentityKind::Discord => "discord",
            IdentityKind::Line => "line",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "discord" => Some(IdentityKind::Discord),
            "line" => Some(IdentityKind::Line),
            _ => None,
        }
    }
}

/// An identity bound to a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub kind: IdentityKind,
    /// The Discord user id or the LINE user id.
    pub ext_id: String,
    pub person_id: PersonId,
    /// The name on that platform at the last sign-in or binding.
    pub display_name: String,
    /// The Discord username (empty for LINE).
    pub username: String,
    pub bound_at: DateTime<Utc>,
}

/// A person (account).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: PersonId,
    /// The name from the last sign-in (or the identity it was created with).
    pub display_name: String,
    pub created_at: DateTime<Utc>,
    pub last_login_at: Option<DateTime<Utc>>,
    pub last_login_kind: Option<IdentityKind>,
}

/// The profile an identity provider returned at sign-in or binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityProfile {
    pub kind: IdentityKind,
    pub ext_id: String,
    pub display_name: String,
    pub username: String,
}

/// Result of [`AccountStore::sign_in`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignIn {
    pub person: PersonId,
    /// The identity was new: a person was created for it.
    pub created: bool,
}

/// Result of [`AccountStore::bind_identity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindOutcome {
    /// The identity is now bound to the person.
    Bound,
    /// The identity was already bound to this person (names refreshed).
    AlreadyYours,
    /// The identity belongs to another person; nothing changed.
    OwnedByOther,
    /// The person already has an identity of this kind; nothing changed.
    KindTaken,
}

/// Result of [`AccountStore::unbind_identity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnbindOutcome {
    Unbound,
    /// It is the person's last identity; nothing changed.
    LastIdentity,
    /// The person has no identity of this kind.
    NotBound,
}

/// Accounts and identities. Obtained from [`crate::Store::accounts`].
#[derive(Debug, Clone)]
pub struct AccountStore {
    pool: SqlitePool,
}

type IdentityRow = (String, String, String, String, String, DateTime<Utc>);
type PersonRow = (
    String,
    String,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Option<String>,
);

fn identity_from_row((kind, ext_id, person, name, username, at): IdentityRow) -> Result<Identity> {
    Ok(Identity {
        kind: IdentityKind::parse(&kind)
            .ok_or_else(|| StoreError::Corrupt(format!("identity kind {kind:?}")))?,
        ext_id,
        person_id: PersonId(person),
        display_name: name,
        username,
        bound_at: at,
    })
}

fn person_from_row((id, name, created, login_at, login_kind): PersonRow) -> Person {
    Person {
        id: PersonId(id),
        display_name: name,
        created_at: created,
        last_login_at: login_at,
        last_login_kind: login_kind.as_deref().and_then(IdentityKind::parse),
    }
}

impl AccountStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    // ----- lookups -------------------------------------------------------

    /// The person this Discord or LINE user id is bound to.
    pub async fn person_by_identity(
        &self,
        kind: IdentityKind,
        ext_id: &str,
    ) -> Result<Option<PersonId>> {
        let id: Option<String> =
            sqlx::query_scalar("SELECT person_id FROM identities WHERE kind = ? AND ext_id = ?")
                .bind(kind.as_str())
                .bind(ext_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(id.map(PersonId))
    }

    /// Creates test account `id` (staging-e2e-session D1) unless it exists,
    /// without any identity. [`StoreError::Invalid`] unless `id` is a test
    /// account id.
    pub async fn ensure_test_person(&self, id: &PersonId, display_name: &str) -> Result<Person> {
        if !id.is_test() {
            return Err(StoreError::InvalidArgument(format!(
                "{id} is not a test account id"
            )));
        }
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "INSERT INTO persons (id, display_name, created_at) VALUES (?, ?, ?)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(id.as_str())
        .bind(display_name)
        .bind(ts(Utc::now()))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.person(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("person {id}")))
    }

    /// Records that test account `id` signed in through `agentsd testing`
    /// (the console then shows it as a signed-in member). No-op for other
    /// accounts.
    pub async fn record_test_sign_in(&self, id: &PersonId, at: DateTime<Utc>) -> Result<()> {
        if !id.is_test() {
            return Ok(());
        }
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query("UPDATE persons SET last_login_at = ? WHERE id = ?")
            .bind(ts(at))
            .bind(id.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn person(&self, id: &PersonId) -> Result<Option<Person>> {
        let row: Option<PersonRow> = sqlx::query_as(
            "SELECT id, display_name, created_at, last_login_at, last_login_kind
             FROM persons WHERE id = ?",
        )
        .bind(id.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(person_from_row))
    }

    /// The persons among `ids` (stored person ids), keyed by id; unknown ids
    /// are left out.
    pub async fn persons(&self, ids: &[String]) -> Result<HashMap<String, Person>> {
        let mut out = HashMap::new();
        for id in ids {
            if let Some(p) = self.person(&PersonId::from_stored(id.as_str())).await? {
                out.insert(id.clone(), p);
            }
        }
        Ok(out)
    }

    /// The person's identities, Discord first.
    pub async fn identities_of(&self, person: &PersonId) -> Result<Vec<Identity>> {
        let rows: Vec<IdentityRow> = sqlx::query_as(
            "SELECT kind, ext_id, person_id, display_name, username, bound_at
             FROM identities WHERE person_id = ? ORDER BY kind",
        )
        .bind(person.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(identity_from_row).collect()
    }

    /// The person's identity of `kind`, if bound.
    pub async fn identity_of(
        &self,
        person: &PersonId,
        kind: IdentityKind,
    ) -> Result<Option<Identity>> {
        let row: Option<IdentityRow> = sqlx::query_as(
            "SELECT kind, ext_id, person_id, display_name, username, bound_at
             FROM identities WHERE person_id = ? AND kind = ?",
        )
        .bind(person.as_str())
        .bind(kind.as_str())
        .fetch_optional(&self.pool)
        .await?;
        row.map(identity_from_row).transpose()
    }

    // ----- sign-in and binding --------------------------------------------

    /// Signs in with an identity: the person it is bound to, or a new person
    /// bound only to it (no memberships). Refreshes the identity's names,
    /// the person's display name and last sign-in.
    pub async fn sign_in(&self, profile: &IdentityProfile, at: DateTime<Utc>) -> Result<SignIn> {
        let at = ts(at);
        let mut tx = crate::begin_write(&self.pool).await?;
        let existing: Option<String> =
            sqlx::query_scalar("SELECT person_id FROM identities WHERE kind = ? AND ext_id = ?")
                .bind(profile.kind.as_str())
                .bind(&profile.ext_id)
                .fetch_optional(&mut *tx)
                .await?;
        let (person, created) = match existing {
            Some(p) => {
                sqlx::query(
                    "UPDATE identities SET display_name = ?, username = ?
                     WHERE kind = ? AND ext_id = ?",
                )
                .bind(&profile.display_name)
                .bind(&profile.username)
                .bind(profile.kind.as_str())
                .bind(&profile.ext_id)
                .execute(&mut *tx)
                .await?;
                (PersonId(p), false)
            }
            None => {
                let person = new_person_id(&mut tx, profile).await?;
                sqlx::query("INSERT INTO persons (id, display_name, created_at) VALUES (?, ?, ?)")
                    .bind(person.as_str())
                    .bind(&profile.display_name)
                    .bind(at)
                    .execute(&mut *tx)
                    .await?;
                insert_identity(&mut tx, &person, profile, at).await?;
                (person, true)
            }
        };
        sqlx::query(
            "UPDATE persons SET display_name = ?, last_login_at = ?, last_login_kind = ?
             WHERE id = ?",
        )
        .bind(&profile.display_name)
        .bind(at)
        .bind(profile.kind.as_str())
        .bind(person.as_str())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SignIn { person, created })
    }

    /// The person bound to this Discord user id, creating one bound only to
    /// it when there is none (adding a member by Discord user id). The
    /// display name of a new person is the id until they sign in.
    pub async fn ensure_person_for_discord(
        &self,
        discord_user_id: &str,
        at: DateTime<Utc>,
    ) -> Result<PersonId> {
        if let Some(p) = self
            .person_by_identity(IdentityKind::Discord, discord_user_id)
            .await?
        {
            return Ok(p);
        }
        let at = ts(at);
        let profile = IdentityProfile {
            kind: IdentityKind::Discord,
            ext_id: discord_user_id.to_owned(),
            display_name: discord_user_id.to_owned(),
            username: String::new(),
        };
        let mut tx = crate::begin_write(&self.pool).await?;
        let person = new_person_id(&mut tx, &profile).await?;
        sqlx::query("INSERT INTO persons (id, display_name, created_at) VALUES (?, ?, ?)")
            .bind(person.as_str())
            .bind(discord_user_id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        match insert_identity(&mut tx, &person, &profile, at).await {
            Ok(()) => {
                tx.commit().await?;
                Ok(person)
            }
            // Bound concurrently: use the winner.
            Err(StoreError::Database(e)) if is_unique_violation(&e) => {
                drop(tx);
                self.person_by_identity(IdentityKind::Discord, discord_user_id)
                    .await?
                    .ok_or_else(|| StoreError::Corrupt("identity vanished".into()))
            }
            Err(e) => Err(e),
        }
    }

    /// Binds an identity to `person` (account page). Never merges persons:
    /// an identity of another person, or a second identity of a kind the
    /// person already has, is refused and nothing changes.
    pub async fn bind_identity(
        &self,
        person: &PersonId,
        profile: &IdentityProfile,
        at: DateTime<Utc>,
    ) -> Result<BindOutcome> {
        let at = ts(at);
        let mut tx = crate::begin_write(&self.pool).await?;
        let owner: Option<String> =
            sqlx::query_scalar("SELECT person_id FROM identities WHERE kind = ? AND ext_id = ?")
                .bind(profile.kind.as_str())
                .bind(&profile.ext_id)
                .fetch_optional(&mut *tx)
                .await?;
        match owner {
            Some(p) if p == person.as_str() => {
                sqlx::query(
                    "UPDATE identities SET display_name = ?, username = ?
                     WHERE kind = ? AND ext_id = ?",
                )
                .bind(&profile.display_name)
                .bind(&profile.username)
                .bind(profile.kind.as_str())
                .bind(&profile.ext_id)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(BindOutcome::AlreadyYours);
            }
            Some(_) => return Ok(BindOutcome::OwnedByOther),
            None => {}
        }
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM identities WHERE person_id = ? AND kind = ?)",
        )
        .bind(person.as_str())
        .bind(profile.kind.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Ok(BindOutcome::KindTaken);
        }
        match insert_identity(&mut tx, person, profile, at).await {
            Ok(()) => {
                tx.commit().await?;
                Ok(BindOutcome::Bound)
            }
            // Bound to someone else concurrently.
            Err(StoreError::Database(e)) if is_unique_violation(&e) => {
                Ok(BindOutcome::OwnedByOther)
            }
            Err(e) => Err(e),
        }
    }

    /// Removes the person's identity of `kind`, unless it is their last.
    pub async fn unbind_identity(
        &self,
        person: &PersonId,
        kind: IdentityKind,
    ) -> Result<UnbindOutcome> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let kinds: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM identities WHERE person_id = ?")
                .bind(person.as_str())
                .fetch_all(&mut *tx)
                .await?;
        if !kinds.iter().any(|k| k == kind.as_str()) {
            return Ok(UnbindOutcome::NotBound);
        }
        if kinds.len() <= 1 {
            return Ok(UnbindOutcome::LastIdentity);
        }
        sqlx::query("DELETE FROM identities WHERE person_id = ? AND kind = ?")
            .bind(person.as_str())
            .bind(kind.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(UnbindOutcome::Unbound)
    }

    /// Test helper: a person whose id IS `discord_user_id` and who is bound
    /// to that Discord identity, as migration 0027 creates for users who
    /// existed before accounts; names updated when it exists.
    #[cfg(any(test, feature = "testing"))]
    pub async fn upsert_discord_person(
        &self,
        discord_user_id: &str,
        display_name: &str,
        username: &str,
        at: DateTime<Utc>,
    ) -> Result<PersonId> {
        let at = ts(at);
        let person = PersonId(discord_user_id.to_owned());
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "INSERT INTO persons (id, display_name, created_at, last_login_at, last_login_kind)
             VALUES (?, ?, ?, ?, 'discord')
             ON CONFLICT (id) DO UPDATE SET display_name = excluded.display_name,
                 last_login_at = excluded.last_login_at, last_login_kind = 'discord'",
        )
        .bind(person.as_str())
        .bind(display_name)
        .bind(at)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO identities (kind, ext_id, person_id, display_name, username, bound_at)
             VALUES ('discord', ?, ?, ?, ?, ?)
             ON CONFLICT (kind, ext_id) DO UPDATE SET display_name = excluded.display_name,
                 username = excluded.username",
        )
        .bind(discord_user_id)
        .bind(person.as_str())
        .bind(display_name)
        .bind(username)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(person)
    }

    // ----- owner tenants and the direct-message workspace -------------------

    /// Active tenants where the person is an owner, in creation order: the
    /// candidates for LINE 1:1 messages and the console's workspace choice.
    pub async fn owner_tenants(&self, person: &PersonId) -> Result<Vec<TenantId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT t.id FROM tenants t
             JOIN tenant_members m ON m.tenant_id = t.id
             WHERE m.user_id = ? AND m.role = 'owner' AND t.status = 'active'
             ORDER BY t.created_at, t.rowid",
        )
        .bind(person.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|t| parse_tenant_id(t)).collect()
    }

    /// The person's direct-message workspace, as stored (callers check it is
    /// still among their candidates).
    pub async fn dm_workspace(&self, person: &PersonId) -> Result<Option<TenantId>> {
        let t: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM person_dm_workspace WHERE person_id = ?")
                .bind(person.as_str())
                .fetch_optional(&self.pool)
                .await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// Sets the person's direct-message workspace (shared by Discord DMs to
    /// the shared bot and LINE 1:1). Fails unless the person is an owner of
    /// an active `tenant`.
    pub async fn set_dm_workspace(
        &self,
        person: &PersonId,
        tenant: TenantId,
        at: DateTime<Utc>,
    ) -> std::result::Result<(), DmWorkspaceError> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let tid = tenant.to_string();
        let is_owner: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tenant_members
             WHERE tenant_id = ? AND user_id = ? AND role = 'owner')",
        )
        .bind(&tid)
        .bind(person.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if !is_owner {
            return Err(DmWorkspaceError::NotOwner);
        }
        let status: String = sqlx::query_scalar("SELECT status FROM tenants WHERE id = ?")
            .bind(&tid)
            .fetch_one(&mut *tx)
            .await?;
        if status != "active" {
            return Err(DmWorkspaceError::Suspended);
        }
        sqlx::query(
            "INSERT INTO person_dm_workspace (person_id, tenant_id, updated_at)
             VALUES (?, ?, ?)
             ON CONFLICT (person_id) DO UPDATE SET
                tenant_id = excluded.tenant_id, updated_at = excluded.updated_at",
        )
        .bind(person.as_str())
        .bind(&tid)
        .bind(ts(at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Makes sure a member id has a person (console-line-login D1), in the
/// member's transaction. Every member added by the platform already has
/// one (the console adds persons); an id without a person comes from a
/// caller that still names members by Discord user id (tests, tools), and
/// gets what migration 0027 gives such users: a person with that id, bound
/// to the Discord identity of the same id unless that identity is someone
/// else's. An existing person is never touched, so an identity it unbound
/// is not bound again.
pub(crate) async fn ensure_member_person(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    member_id: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM persons WHERE id = ?)")
        .bind(member_id)
        .fetch_one(&mut **tx)
        .await?;
    if exists {
        return Ok(());
    }
    sqlx::query("INSERT INTO persons (id, display_name, created_at) VALUES (?, ?, ?)")
        .bind(member_id)
        .bind(member_id)
        .bind(ts(at))
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "INSERT OR IGNORE INTO identities (kind, ext_id, person_id, display_name, username, bound_at)
         VALUES ('discord', ?, ?, ?, '', ?)",
    )
    .bind(member_id)
    .bind(member_id)
    .bind(member_id)
    .bind(ts(at))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The id of a new person created from `profile`: the Discord user id for a
/// Discord identity (unless some person already has that id, e.g. after its
/// owner unbound it), else a fresh `p_` id (design D1).
async fn new_person_id(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    profile: &IdentityProfile,
) -> Result<PersonId> {
    if profile.kind == IdentityKind::Discord {
        let taken: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM persons WHERE id = ?)")
            .bind(&profile.ext_id)
            .fetch_one(&mut **tx)
            .await?;
        if !taken {
            return Ok(PersonId(profile.ext_id.clone()));
        }
    }
    Ok(PersonId::generate())
}

async fn insert_identity(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    person: &PersonId,
    profile: &IdentityProfile,
    at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO identities (kind, ext_id, person_id, display_name, username, bound_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(profile.kind.as_str())
    .bind(&profile.ext_id)
    .bind(person.as_str())
    .bind(&profile.display_name)
    .bind(&profile.username)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod test_person_tests {
    use super::*;

    #[test]
    fn only_t_ids_are_test_accounts() {
        assert!(PersonId::from_stored("t_e2e_owner").is_test());
        assert!(!PersonId::from_stored("t_").is_test());
        assert!(!PersonId::from_stored("310000000000000001").is_test());
        for _ in 0..100 {
            assert!(!PersonId::generate().is_test());
        }
    }
}

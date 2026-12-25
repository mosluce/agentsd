//! [`TenantStore`]: the tenant-scoped view of the database, plus members,
//! the tenant's Discord bot, allowed guilds, admin roles and deletion.
//!
//! Agent definitions, bindings, schedules and usage are implemented on
//! [`TenantStore`] in their own modules.

use std::str::FromStr;

use agents_core::{AgentKey, TenantId, TenantRole};
use chrono::{DateTime, Utc};
use sqlx::sqlite::SqlitePool;

use crate::crypto::{MasterKey, SecretString};
use crate::operator::{Tenant, TenantEventKind, TenantRow, insert_event};
use crate::{Result, StoreError, now, parse_agent_key, unique_violation_on};

/// Everything one tenant owns. Obtained from [`crate::Store::tenant`]; every
/// statement it runs is restricted to its tenant.
#[derive(Debug, Clone)]
pub struct TenantStore {
    pub(crate) pool: SqlitePool,
    pub(crate) tenant_id: TenantId,
    /// `tenant_id` in its stored (hyphenated) form.
    pub(crate) tid: String,
}

/// A console member of the tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    /// Discord user id.
    pub user_id: String,
    pub role: TenantRole,
    pub created_at: DateTime<Utc>,
}

/// Input for [`TenantStore::set_bot`]; the token is validated against
/// Discord by the caller first.
#[derive(Debug, Clone)]
pub struct NewBot {
    pub application_id: String,
    pub bot_user_id: String,
    pub bot_name: String,
    pub token: SecretString,
}

/// Connection state of a tenant's bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotStatus {
    Active,
    /// Discord rejected the token (close code 4004); needs re-registration.
    Invalid,
    /// The application has the Message Content Intent disabled (application
    /// flags at registration, or gateway close code 4014).
    IntentMissing,
}

impl BotStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Invalid => "invalid",
            Self::IntentMissing => "intent_missing",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "active" => Ok(Self::Active),
            "invalid" => Ok(Self::Invalid),
            "intent_missing" => Ok(Self::IntentMissing),
            other => Err(StoreError::Corrupt(format!("unknown bot status {other:?}"))),
        }
    }
}

/// What may be shown about a registered bot: never the token itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotInfo {
    pub application_id: String,
    pub bot_user_id: String,
    pub bot_name: String,
    /// e.g. `••••••••AbCd`: only the last four characters of the token.
    pub masked_token: String,
    pub status: BotStatus,
    pub updated_at: DateTime<Utc>,
}

/// A Discord role whose members may run management commands.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AdminRole {
    pub guild_id: String,
    pub role_id: String,
}

/// Result of [`TenantStore::delete_tenant`]: what the caller still has to
/// clean up outside the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedTenant {
    pub tenant_id: TenantId,
    /// Keys of the agents that existed; their directories (under
    /// `<data_dir>/tenants/<tenant_id>/`) and containers must be removed.
    pub agent_keys: Vec<AgentKey>,
}

/// Associated data binding a bot token ciphertext to its tenant.
pub(crate) fn bot_aad(tenant: &str) -> Vec<u8> {
    format!("tenant_bots:{tenant}").into_bytes()
}

fn mask(token: &str) -> (String, String) {
    let chars: Vec<char> = token.chars().collect();
    let last4: String = if chars.len() > 8 {
        chars[chars.len() - 4..].iter().collect()
    } else {
        // Too short to reveal anything.
        String::new()
    };
    (last4.clone(), format!("••••••••{last4}"))
}

#[derive(sqlx::FromRow)]
struct BotRow {
    application_id: String,
    bot_user_id: String,
    bot_name: String,
    token_last4: String,
    status: String,
    updated_at: DateTime<Utc>,
}

impl TenantStore {
    pub(crate) fn new(pool: SqlitePool, tenant_id: TenantId) -> Self {
        Self {
            pool,
            tenant_id,
            tid: tenant_id.to_string(),
        }
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    /// The tenant's own record (status, payer, sub-limit), if it exists.
    pub async fn info(&self) -> Result<Option<Tenant>> {
        let sql = format!(
            "SELECT {} FROM tenants WHERE id = ?",
            crate::operator::TENANT_COLUMNS
        );
        sqlx::query_as::<_, TenantRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .fetch_optional(&self.pool)
            .await?
            .map(Tenant::try_from)
            .transpose()
    }

    // ----- members -----------------------------------------------------

    pub async fn members(&self) -> Result<Vec<Member>> {
        let rows: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT user_id, role, created_at FROM tenant_members
             WHERE tenant_id = ? ORDER BY created_at, user_id",
        )
        .bind(&self.tid)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(member_from_row).collect()
    }

    /// The member's record, or `None` if `user_id` is not a member of this
    /// tenant (the console re-checks this on every request).
    pub async fn member(&self, user_id: &str) -> Result<Option<Member>> {
        let row: Option<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT user_id, role, created_at FROM tenant_members
             WHERE tenant_id = ? AND user_id = ?",
        )
        .bind(&self.tid)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(member_from_row).transpose()
    }

    /// The member whose person is bound to this Discord or LINE identity
    /// (console-line-login D5): how chat platforms find out whether a
    /// message comes from a member. `None` when the identity belongs to no
    /// person or the person is not a member.
    pub async fn member_by_identity(
        &self,
        kind: crate::IdentityKind,
        ext_id: &str,
    ) -> Result<Option<Member>> {
        let row: Option<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT m.user_id, m.role, m.created_at FROM tenant_members m
             JOIN identities i ON i.person_id = m.user_id
             WHERE m.tenant_id = ? AND i.kind = ? AND i.ext_id = ?",
        )
        .bind(&self.tid)
        .bind(kind.as_str())
        .bind(ext_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(member_from_row).transpose()
    }

    /// Adds a member. [`StoreError::Conflict`] if already a member.
    pub async fn add_member(&self, user_id: &str, role: TenantRole) -> Result<Member> {
        let member = Member {
            user_id: user_id.to_owned(),
            role,
            created_at: now(),
        };
        let mut tx = crate::begin_write(&self.pool).await?;
        let res = sqlx::query(
            "INSERT INTO tenant_members (tenant_id, user_id, role, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(&self.tid)
        .bind(user_id)
        .bind(role.as_str())
        .bind(member.created_at)
        .execute(&mut *tx)
        .await;
        match res {
            Ok(_) => {
                crate::accounts::ensure_member_person(&mut tx, user_id, member.created_at).await?;
                tx.commit().await?;
                Ok(member)
            }
            Err(e) if crate::is_unique_violation(&e) => Err(StoreError::Conflict(
                "the user is already a member of this tenant".into(),
            )),
            Err(e) if crate::is_foreign_key_violation(&e) => {
                Err(StoreError::NotFound("tenant".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Changes a member's role. Returns false if `user_id` is not a member;
    /// [`StoreError::LastOwner`] if it would leave the tenant without an
    /// owner; [`StoreError::PayingMember`] when demoting the member whose
    /// billing account pays for the tenant.
    pub async fn set_member_role(&self, user_id: &str, role: TenantRole) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done =
            sqlx::query("UPDATE tenant_members SET role = ? WHERE tenant_id = ? AND user_id = ?")
                .bind(role.as_str())
                .bind(&self.tid)
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        ensure_owner_left(&mut tx, &self.tid).await?;
        // Dropping the transaction rolls the change back.
        if role != TenantRole::Owner
            && crate::billing::is_payer_tx(&mut *tx, &self.tid, user_id).await?
        {
            return Err(StoreError::PayingMember);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Removes a member. Returns false if `user_id` is not a member;
    /// [`StoreError::LastOwner`] if it is the last owner;
    /// [`StoreError::PayingMember`] if its billing account pays for the
    /// tenant.
    pub async fn remove_member(&self, user_id: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let payer = crate::billing::is_payer_tx(&mut *tx, &self.tid, user_id).await?;
        let done = sqlx::query("DELETE FROM tenant_members WHERE tenant_id = ? AND user_id = ?")
            .bind(&self.tid)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        ensure_owner_left(&mut tx, &self.tid).await?;
        if payer {
            return Err(StoreError::PayingMember);
        }
        // console-webchat D12: their console DMs go with them.
        self.delete_console_dms_in(&mut tx, user_id).await?;
        tx.commit().await?;
        Ok(true)
    }

    // ----- bot ---------------------------------------------------------

    /// Registers (or replaces) the tenant's bot, storing the token encrypted.
    /// [`StoreError::BotAlreadyRegistered`] if another tenant has the same
    /// bot user id; the previous registration (if any) is then unchanged.
    pub async fn set_bot(&self, key: &MasterKey, bot: &NewBot) -> Result<BotInfo> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let info = self.set_bot_in(&mut tx, key, bot).await?;
        tx.commit().await?;
        Ok(info)
    }

    /// [`TenantStore::set_bot`] on an existing transaction (the caller
    /// commits). Used to register a bot atomically with other changes.
    pub(crate) async fn set_bot_in(
        &self,
        conn: &mut sqlx::SqliteConnection,
        key: &MasterKey,
        bot: &NewBot,
    ) -> Result<BotInfo> {
        let encrypted = key.encrypt(bot.token.expose().as_bytes(), &bot_aad(&self.tid))?;
        let (last4, masked) = mask(bot.token.expose());
        let at = now();
        let res = sqlx::query(
            "INSERT INTO tenant_bots (tenant_id, application_id, bot_user_id, bot_name,
                encrypted_token, token_last4, status, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, 'active', ?)
             ON CONFLICT (tenant_id) DO UPDATE SET
                application_id = excluded.application_id,
                bot_user_id = excluded.bot_user_id,
                bot_name = excluded.bot_name,
                encrypted_token = excluded.encrypted_token,
                token_last4 = excluded.token_last4,
                status = 'active',
                updated_at = excluded.updated_at",
        )
        .bind(&self.tid)
        .bind(&bot.application_id)
        .bind(&bot.bot_user_id)
        .bind(&bot.bot_name)
        .bind(encrypted)
        .bind(last4)
        .bind(at)
        .execute(conn)
        .await;
        match res {
            Ok(_) => Ok(BotInfo {
                application_id: bot.application_id.clone(),
                bot_user_id: bot.bot_user_id.clone(),
                bot_name: bot.bot_name.clone(),
                masked_token: masked,
                status: BotStatus::Active,
                updated_at: at,
            }),
            Err(e) if unique_violation_on(&e, "bot_user_id") => {
                Err(StoreError::BotAlreadyRegistered)
            }
            Err(e) if crate::is_foreign_key_violation(&e) => {
                Err(StoreError::NotFound("tenant".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// The registered bot, without its token.
    pub async fn bot(&self) -> Result<Option<BotInfo>> {
        let row: Option<BotRow> = sqlx::query_as(
            "SELECT application_id, bot_user_id, bot_name, token_last4, status, updated_at
             FROM tenant_bots WHERE tenant_id = ?",
        )
        .bind(&self.tid)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| {
            Ok(BotInfo {
                application_id: r.application_id,
                bot_user_id: r.bot_user_id,
                bot_name: r.bot_name,
                masked_token: format!("••••••••{}", r.token_last4),
                status: BotStatus::parse(&r.status)?,
                updated_at: r.updated_at,
            })
        })
        .transpose()
    }

    /// The decrypted bot token. **Platform use only** (connecting to the
    /// gateway); never show or log it.
    pub async fn bot_token(&self, key: &MasterKey) -> Result<Option<SecretString>> {
        let blob: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT encrypted_token FROM tenant_bots WHERE tenant_id = ?")
                .bind(&self.tid)
                .fetch_optional(&self.pool)
                .await?;
        let Some(blob) = blob else {
            return Ok(None);
        };
        let plaintext = key.decrypt(&blob, &bot_aad(&self.tid))?;
        let token = String::from_utf8(plaintext)
            .map_err(|_| StoreError::Corrupt("bot token is not UTF-8".into()))?;
        Ok(Some(SecretString::from(token)))
    }

    /// Returns false if no bot is registered.
    pub async fn set_bot_status(&self, status: BotStatus) -> Result<bool> {
        let done =
            sqlx::query("UPDATE tenant_bots SET status = ?, updated_at = ? WHERE tenant_id = ?")
                .bind(status.as_str())
                .bind(now())
                .bind(&self.tid)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Removes the bot registration. Returns whether one existed.
    pub async fn remove_bot(&self) -> Result<bool> {
        let done = sqlx::query("DELETE FROM tenant_bots WHERE tenant_id = ?")
            .bind(&self.tid)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    // ----- guilds and admin roles --------------------------------------

    /// Guild ids the tenant's bot serves, sorted.
    pub async fn guilds(&self) -> Result<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT guild_id FROM tenant_guilds WHERE tenant_id = ? ORDER BY guild_id",
        )
        .bind(&self.tid)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn is_guild_allowed(&self, guild_id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tenant_guilds WHERE tenant_id = ? AND guild_id = ?)",
        )
        .bind(&self.tid)
        .bind(guild_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Allows a guild. Returns false if it was already allowed.
    pub async fn allow_guild(&self, guild_id: &str) -> Result<bool> {
        let res = sqlx::query(
            "INSERT INTO tenant_guilds (tenant_id, guild_id, added_at) VALUES (?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(&self.tid)
        .bind(guild_id)
        .bind(now())
        .execute(&self.pool)
        .await;
        match res {
            Ok(done) => Ok(done.rows_affected() > 0),
            Err(e) if crate::is_foreign_key_violation(&e) => {
                Err(StoreError::NotFound("tenant".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Removes a guild (and its admin roles). Returns whether it was allowed.
    pub async fn disallow_guild(&self, guild_id: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query("DELETE FROM tenant_guilds WHERE tenant_id = ? AND guild_id = ?")
            .bind(&self.tid)
            .bind(guild_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM tenant_admin_roles WHERE tenant_id = ? AND guild_id = ?")
            .bind(&self.tid)
            .bind(guild_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn admin_roles(&self) -> Result<Vec<AdminRole>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT guild_id, role_id FROM tenant_admin_roles
             WHERE tenant_id = ? ORDER BY guild_id, role_id",
        )
        .bind(&self.tid)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(guild_id, role_id)| AdminRole { guild_id, role_id })
            .collect())
    }

    /// Adds an admin role. Returns false if it already existed.
    pub async fn add_admin_role(&self, guild_id: &str, role_id: &str) -> Result<bool> {
        let res = sqlx::query(
            "INSERT INTO tenant_admin_roles (tenant_id, guild_id, role_id, added_at)
             VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(&self.tid)
        .bind(guild_id)
        .bind(role_id)
        .bind(now())
        .execute(&self.pool)
        .await;
        match res {
            Ok(done) => Ok(done.rows_affected() > 0),
            Err(e) if crate::is_foreign_key_violation(&e) => {
                Err(StoreError::NotFound("tenant".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Returns whether the role existed.
    pub async fn remove_admin_role(&self, guild_id: &str, role_id: &str) -> Result<bool> {
        let done = sqlx::query(
            "DELETE FROM tenant_admin_roles WHERE tenant_id = ? AND guild_id = ? AND role_id = ?",
        )
        .bind(&self.tid)
        .bind(guild_id)
        .bind(role_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    // ----- deletion ----------------------------------------------------

    /// Deletes the tenant and everything it owns (members, bot, model keys, guilds,
    /// admin roles, agents and their bindings, schedules, conversations,
    /// messages and Drive data) in one transaction, and appends a
    /// [`TenantEventKind::Deleted`] event. `model_usage` is kept.
    ///
    /// Returns what to clean up outside the database, or
    /// [`StoreError::NotFound`] if the tenant does not exist.
    pub async fn delete_tenant(self) -> Result<DeletedTenant> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let keys: Vec<String> = sqlx::query_scalar(
            "SELECT agent_key FROM agents WHERE tenant_id = ? ORDER BY agent_key",
        )
        .bind(&self.tid)
        .fetch_all(&mut *tx)
        .await?;
        let done = sqlx::query("DELETE FROM tenants WHERE id = ?")
            .bind(&self.tid)
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("tenant {}", self.tid)));
        }
        // No foreign key on security_events: delete the tenant's rows here.
        sqlx::query("DELETE FROM security_events WHERE tenant_id = ?")
            .bind(&self.tid)
            .execute(&mut *tx)
            .await?;
        insert_event(&mut tx, &self.tid, TenantEventKind::Deleted).await?;
        tx.commit().await?;
        Ok(DeletedTenant {
            tenant_id: self.tenant_id,
            agent_keys: keys
                .iter()
                .map(|k| parse_agent_key(k))
                .collect::<Result<_>>()?,
        })
    }
}

fn member_from_row((user_id, role, created_at): (String, String, DateTime<Utc>)) -> Result<Member> {
    Ok(Member {
        user_id,
        role: TenantRole::from_str(&role).map_err(|e| StoreError::Corrupt(e.to_string()))?,
        created_at,
    })
}

async fn ensure_owner_left(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, tid: &str) -> Result<()> {
    let owners: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tenant_members WHERE tenant_id = ? AND role = 'owner'",
    )
    .bind(tid)
    .fetch_one(&mut **tx)
    .await?;
    if owners == 0 {
        // Dropping `tx` rolls the change back.
        return Err(StoreError::LastOwner);
    }
    Ok(())
}

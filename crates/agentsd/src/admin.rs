//! Operator CLI (`agentsd invite | tenant | usage | admin`): works directly against
//! the database. Unlike `agentsd run` it needs neither `[[agent]]` /
//! `[discord]` nor any bot token or other secret; only `data_dir` is read
//! from the configuration file. Every state change appends a `tenant_events`
//! row (done by the store) so a running daemon picks it up. The exceptions
//! are `admin shared-guilds` / `admin shared-leave`, which call Discord with
//! the shared bot's token from `DISCORD_BOT_TOKEN` (never printed).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use agents_channel_discord::{DiscordRest, RestError};
use agents_core::config::usd_to_micros;
use agents_core::{AgentId, AgentKey, BillingAccountId, TenantId, TenantStatus};
use agents_store::{
    BillingAccount, CredentialSource, EventDetail, PersonId, QuotaEntryKind, SecurityEvent,
    SecurityEventFilter, SecurityEventKind, Store, Tenant, UsageSummary,
};
use anyhow::{Context, bail};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::Deserialize;

use crate::usage::{date_range, format_usd};

/// The only part of the configuration file the operator CLI reads.
#[derive(Deserialize)]
struct DataDirOnly {
    data_dir: PathBuf,
}

/// Resolves `data_dir` the way `Config::load` does (relative to the config
/// file's directory) without validating the rest of the file.
pub fn database_path(config_path: &Path) -> anyhow::Result<PathBuf> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("cannot read configuration file {}", config_path.display()))?;
    let parsed: DataDirOnly = toml::from_str(&text).map_err(|e| {
        anyhow::anyhow!(
            "{}: `data_dir` is required ({})",
            config_path.display(),
            e.message()
        )
    })?;
    let base = config_path.parent().unwrap_or(Path::new("."));
    let dir = if parsed.data_dir.is_absolute() {
        parsed.data_dir
    } else {
        base.join(parsed.data_dir)
    };
    Ok(dir.join("agents.db"))
}

/// The configured `[tenants] default_monthly_quota_usd` in micro-USD (the
/// built-in default when unset), `None` when the file cannot be read; for
/// display in `agentsd billing list` only.
pub fn default_quota_micros(config_path: &Path) -> Option<u64> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        tenants: Option<toml::Value>,
    }
    let text = std::fs::read_to_string(config_path).ok()?;
    let parsed: Partial = toml::from_str(&text).ok()?;
    let usd = parsed
        .tenants
        .as_ref()
        .and_then(|t| t.get("default_monthly_quota_usd"))
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
        .unwrap_or_else(|| agents_core::config::TenantsConfig::default().default_monthly_quota_usd);
    u64::try_from(usd_to_micros(usd).ok()?).ok()
}

pub(crate) async fn open_existing(config_path: &Path) -> anyhow::Result<Store> {
    let db = database_path(config_path)?;
    if !db.exists() {
        bail!(
            "no database at {}; the platform has not run yet",
            db.display()
        );
    }
    Store::open(&db)
        .await
        .with_context(|| format!("cannot open {}", db.display()))
}

/// Parses `30m`, `12h`, `7d`, `2w` (a positive integer plus one unit).
pub fn parse_duration(raw: &str) -> anyhow::Result<Duration> {
    let raw = raw.trim();
    let bad = || {
        anyhow::anyhow!(
            "invalid duration `{raw}`: use a positive number and a unit, e.g. 30m, 12h, 7d, 2w"
        )
    };
    let unit = raw.chars().last().ok_or_else(bad)?;
    let digits = &raw[..raw.len() - unit.len_utf8()];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: i64 = digits.parse().map_err(|_| bad())?;
    if n <= 0 {
        return Err(bad());
    }
    let d = match unit {
        'm' => Duration::try_minutes(n),
        'h' => Duration::try_hours(n),
        'd' => Duration::try_days(n),
        'w' => Duration::try_weeks(n),
        _ => return Err(bad()),
    };
    d.ok_or_else(|| anyhow::anyhow!("duration `{raw}` is too large"))
}

/// Replace control characters so tenant names cannot inject terminal escapes.
fn printable(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

pub fn parse_tenant_id(raw: &str) -> anyhow::Result<TenantId> {
    TenantId::from_str(raw.trim())
        .map_err(|_| anyhow::anyhow!("invalid tenant id `{raw}`: expected a UUID"))
}

async fn existing_tenant(store: &Store, id: TenantId) -> anyhow::Result<Tenant> {
    store
        .operator()
        .tenant(id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("unknown tenant `{id}`"))
}

/// `agentsd invite create`: the code is returned to the caller exactly once.
pub async fn invite_create(
    config_path: &Path,
    expires_in: Option<&str>,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let expires_at = expires_in
        .map(|raw| {
            parse_duration(raw).and_then(|d| {
                now.checked_add_signed(d)
                    .context("--expires-in is too large")
            })
        })
        .transpose()?;
    let db = database_path(config_path)?;
    if let Some(dir) = db.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let store = Store::open(&db)
        .await
        .with_context(|| format!("cannot open {}", db.display()))?;
    let invite = store
        .operator()
        .create_invite_with(expires_at, Some(agents_store::INVITE_CREATOR_CLI), note)
        .await?;
    store
        .security_events()
        .record(
            &agents_store::NewSecurityEvent::new(SecurityEventKind::InviteCreated)
                .actor(crate::account_cli::CLI_ACTOR)
                .subject(invite.id.to_string()),
            now,
        )
        .await?;
    let mut out = String::new();
    let _ = writeln!(out, "invite code: {}", invite.code.expose());
    match invite.expires_at {
        Some(t) => {
            let _ = writeln!(out, "expires (UTC): {}", t.format("%Y-%m-%d %H:%M:%S"));
        }
        None => {
            let _ = writeln!(out, "expires: never");
        }
    }
    let _ = writeln!(
        out,
        "This code is shown only once and cannot be recovered. It works for a single sign-up."
    );
    Ok(out)
}

/// The billing account `raw` names: an account id, or a tenant id (its
/// payer). Returns the account and the tenant when a tenant was named.
async fn resolve_account(
    store: &Store,
    raw: &str,
) -> anyhow::Result<(BillingAccount, Option<TenantId>)> {
    let billing = store.billing();
    if let Ok(id) = raw.trim().parse::<BillingAccountId>()
        && let Some(a) = billing.account(id).await?
    {
        return Ok((a, None));
    }
    let tenant = parse_tenant_id(raw).map_err(|_| {
        anyhow::anyhow!("unknown billing account or tenant `{raw}`: expected an id (UUID)")
    })?;
    let Some(payer) = billing.payer(tenant).await? else {
        bail!("unknown billing account or tenant `{raw}`");
    };
    Ok((payer.account, Some(tenant)))
}

/// Who owns an account, for listings: the person's name (and id), or the
/// ownerless tenant it was created for.
async fn owner_text(store: &Store, a: &BillingAccount) -> anyhow::Result<String> {
    if let Some(t) = a.owner_person_id.strip_prefix("tenant:") {
        return Ok(format!("(tenant {t})"));
    }
    let person = PersonId::from_stored(a.owner_person_id.as_str());
    Ok(match store.accounts().person(&person).await? {
        Some(p) => format!("{} ({})", printable(&p.display_name), a.owner_person_id),
        None => a.owner_person_id.clone(),
    })
}

fn quota_text(a: &BillingAccount) -> String {
    a.monthly_quota_micros
        .map_or_else(|| "default".to_owned(), format_usd)
}

fn runs_text(a: &BillingAccount) -> String {
    a.max_concurrent_runs
        .map_or_else(|| "default".to_owned(), |n| n.to_string())
}

/// `agentsd tenant list`.
pub async fn tenant_list(config_path: &Path) -> anyhow::Result<String> {
    let store = open_existing(config_path).await?;
    let tenants = store.operator().list_tenants().await?;
    if tenants.is_empty() {
        return Ok("no tenants\n".to_owned());
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<36}  {:<9}  {:<36}  {:>16}  {:>16}  {:>11}  NAME",
        "ID", "STATUS", "BILLING ACCOUNT", "QUOTA (USD/MO)", "TOPUP (USD)", "CONCURRENCY"
    );
    let billing = store.billing();
    for t in &tenants {
        let payer = billing.payer(t.id).await?;
        let (account, quota, topup, runs) = match &payer {
            Some(p) => {
                let topup = billing.topup_balance(p.account.id).await?;
                (
                    p.account.id.to_string(),
                    quota_text(&p.account),
                    if topup.has_entries {
                        format_usd(topup.balance_micros)
                    } else {
                        "-".to_owned()
                    },
                    runs_text(&p.account),
                )
            }
            None => (
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
                "-".to_owned(),
            ),
        };
        let _ = writeln!(
            out,
            "{:<36}  {:<9}  {:<36}  {:>16}  {:>16}  {:>11}  {}",
            t.id,
            t.status.as_str(),
            account,
            quota,
            topup,
            runs,
            printable(&t.name)
        );
    }
    let _ = writeln!(
        out,
        "QUOTA, TOPUP and CONCURRENCY belong to the billing account and are shared by the tenants it pays for; see `agentsd billing list`."
    );
    Ok(out)
}

/// `agentsd tenant suspend <id>` / `resume <id>`.
pub async fn tenant_set_suspended(
    config_path: &Path,
    id: &str,
    suspend: bool,
) -> anyhow::Result<String> {
    let id = parse_tenant_id(id)?;
    let store = open_existing(config_path).await?;
    let tenant = existing_tenant(&store, id).await?;
    if tenant.status == TenantStatus::Deleting {
        bail!("tenant `{id}` is being deleted");
    }
    let (want, verb, done) = if suspend {
        (TenantStatus::Suspended, "suspend", "suspended")
    } else {
        (TenantStatus::Active, "resume", "active")
    };
    if tenant.status == want {
        return Ok(format!("tenant {id} is already {done}\n"));
    }
    let op = store.operator();
    let changed = if suspend {
        op.suspend(id).await?
    } else {
        op.resume(id).await?
    };
    if !changed {
        // Lost a race with another operator: report idempotently when the
        // tenant already reached the wanted state.
        let now = existing_tenant(&store, id).await?;
        if now.status == want {
            return Ok(format!("tenant {id} is already {done}\n"));
        }
        bail!("cannot {verb} tenant `{id}`: its status changed, try again");
    }
    Ok(format!("tenant {id} is now {done}\n"))
}

fn parse_quota(usd: &str) -> anyhow::Result<Option<u64>> {
    if usd == "default" {
        return Ok(None);
    }
    let value: f64 = usd.parse().map_err(|_| {
        anyhow::anyhow!("invalid quota `{usd}`: expected USD such as 25 or 12.5 (or `default`)")
    })?;
    let micros = usd_to_micros(value).map_err(|e| anyhow::anyhow!("invalid quota: {e}"))?;
    Ok(Some(u64::try_from(micros).context("invalid quota")?))
}

fn parse_runs(runs: &str) -> anyhow::Result<Option<u32>> {
    if runs == "default" {
        return Ok(None);
    }
    let n: u32 = runs.parse().map_err(|_| {
        anyhow::anyhow!("invalid concurrency `{runs}`: expected a whole number >= 1 (or `default`)")
    })?;
    if n == 0 {
        bail!("invalid concurrency `0`: must be at least 1");
    }
    Ok(Some(n))
}

/// "tenant X (billing account A)" or "billing account A".
fn target_text(account: &BillingAccount, tenant: Option<TenantId>) -> String {
    match tenant {
        Some(t) => format!("tenant {t} (billing account {})", account.id),
        None => format!("billing account {}", account.id),
    }
}

/// `agentsd billing set-quota <account|tenant> <usd|default>` and
/// `agentsd tenant set-quota` (applies to the tenant's payer).
pub async fn billing_set_quota(config_path: &Path, id: &str, usd: &str) -> anyhow::Result<String> {
    let micros = parse_quota(usd)?;
    let store = open_existing(config_path).await?;
    let (account, tenant) = resolve_account(&store, id).await?;
    if !store
        .billing()
        .set_monthly_quota(account.id, micros)
        .await?
    {
        bail!("unknown billing account `{}`", account.id);
    }
    let target = target_text(&account, tenant);
    Ok(match micros {
        Some(m) => format!(
            "{target}: monthly quota set to {} USD (shared by the account's tenants)\n",
            format_usd(m)
        ),
        None => format!("{target}: monthly quota reset to the platform default\n"),
    })
}

/// `agentsd tenant set-quota <id> <usd|default>`.
pub async fn tenant_set_quota(config_path: &Path, id: &str, usd: &str) -> anyhow::Result<String> {
    let tid = parse_tenant_id(id)?;
    let store = open_existing(config_path).await?;
    existing_tenant(&store, tid).await?;
    drop(store);
    billing_set_quota(config_path, id, usd).await
}

/// `agentsd billing set-concurrency <account|tenant> <n|default>`.
pub async fn billing_set_concurrency(
    config_path: &Path,
    id: &str,
    runs: &str,
) -> anyhow::Result<String> {
    let runs = parse_runs(runs)?;
    let store = open_existing(config_path).await?;
    let (account, tenant) = resolve_account(&store, id).await?;
    if !store
        .billing()
        .set_max_concurrent_runs(account.id, runs)
        .await?
    {
        bail!("unknown billing account `{}`", account.id);
    }
    let target = target_text(&account, tenant);
    Ok(match runs {
        Some(n) => format!("{target}: max concurrent runs set to {n}\n"),
        None => format!("{target}: max concurrent runs reset to the platform default\n"),
    })
}

/// `agentsd tenant set-concurrency <id> <n|default>`.
pub async fn tenant_set_concurrency(
    config_path: &Path,
    id: &str,
    runs: &str,
) -> anyhow::Result<String> {
    let tid = parse_tenant_id(id)?;
    let store = open_existing(config_path).await?;
    existing_tenant(&store, tid).await?;
    drop(store);
    billing_set_concurrency(config_path, id, runs).await
}

/// `agentsd billing set-anchor <account|tenant> <day>`: the current cycle
/// ends at the new day's next occurrence.
pub async fn billing_set_anchor(
    config_path: &Path,
    id: &str,
    day: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let day: u32 = day
        .parse()
        .ok()
        .filter(|d| (1..=31).contains(d))
        .ok_or_else(|| anyhow::anyhow!("invalid anchor day `{day}`: expected 1-31"))?;
    let store = open_existing(config_path).await?;
    let (account, tenant) = resolve_account(&store, id).await?;
    let billing = store.billing();
    if !billing.set_anchor(account.id, day, now).await? {
        bail!("unknown billing account `{}`", account.id);
    }
    let cycle = billing.current_cycle(account.id, now).await?;
    Ok(format!(
        "{}: anchor day set to {day}; the current cycle now ends {} (UTC)\n",
        target_text(&account, tenant),
        cycle.ends_at.format("%Y-%m-%d %H:%M")
    ))
}

/// Parses a signed USD amount (`10`, `12.5`, `-3`) into micro-USD.
fn parse_signed_usd(raw: &str) -> anyhow::Result<i64> {
    let raw = raw.trim();
    let (negative, digits) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let value: f64 = digits
        .parse()
        .ok()
        .filter(|v: &f64| v.is_finite())
        .ok_or_else(|| {
            anyhow::anyhow!("invalid amount `{raw}`: expected USD such as 10, 12.5 or -3")
        })?;
    let micros = usd_to_micros(value).map_err(|e| anyhow::anyhow!("invalid amount: {e}"))?;
    Ok(if negative { -micros } else { micros })
}

fn format_signed_usd(micros: i64) -> String {
    let abs = format_usd(micros.unsigned_abs());
    if micros < 0 { format!("-{abs}") } else { abs }
}

/// `agentsd billing topup <account|tenant> <usd> --note <text>` (and
/// `agentsd tenant topup`): a positive amount is a top-up, a negative one a
/// correction (which cannot take the balance below 0). Applies to a running
/// daemon through the `quota_changed` events of the account's tenants.
pub async fn billing_topup(
    config_path: &Path,
    id: &str,
    usd: &str,
    note: &str,
) -> anyhow::Result<String> {
    let micros = parse_signed_usd(usd)?;
    if micros == 0 {
        bail!("invalid amount `{usd}`: must not be 0");
    }
    if note.trim().is_empty() {
        bail!("a note is required (--note), e.g. the order or reason");
    }
    let store = open_existing(config_path).await?;
    let (account, tenant) = resolve_account(&store, id).await?;
    let balance = match store
        .billing()
        .add_quota_entry(account.id, micros, note)
        .await
    {
        Ok(Some((_, b))) => b,
        Ok(None) => bail!("unknown billing account `{}`", account.id),
        Err(agents_store::StoreError::InvalidArgument(msg)) => bail!("{msg}"),
        Err(e) => return Err(e.into()),
    };
    let what = if micros > 0 { "top-up" } else { "correction" };
    Ok(format!(
        "{}: {what} of {} USD recorded; top-up balance is now {} USD\n",
        target_text(&account, tenant),
        format_signed_usd(micros),
        format_usd(balance)
    ))
}

/// `agentsd tenant topup <id> <usd> --note <text>`.
pub async fn tenant_topup(
    config_path: &Path,
    id: &str,
    usd: &str,
    note: &str,
) -> anyhow::Result<String> {
    let tid = parse_tenant_id(id)?;
    if parse_signed_usd(usd)? == 0 {
        bail!("invalid amount `{usd}`: must not be 0");
    }
    if note.trim().is_empty() {
        bail!("a note is required (--note), e.g. the order or reason");
    }
    let store = open_existing(config_path).await?;
    existing_tenant(&store, tid).await?;
    drop(store);
    billing_topup(config_path, id, usd, note).await
}

/// `agentsd billing topups <account|tenant>`: the account's top-up ledger
/// and balance.
pub async fn billing_topups(config_path: &Path, id: &str) -> anyhow::Result<String> {
    let store = open_existing(config_path).await?;
    let (account, tenant) = resolve_account(&store, id).await?;
    let billing = store.billing();
    let entries = billing.ledger(account.id).await?;
    let balance = billing.topup_balance(account.id).await?;
    let target = target_text(&account, tenant);
    let mut out = String::new();
    if entries.is_empty() {
        let _ = writeln!(out, "{target} has no top-ups");
        return Ok(out);
    }
    let _ = writeln!(out, "{target}");
    let _ = writeln!(
        out,
        "{:<20}  {:<10}  {:>16}  DETAIL",
        "TIME (UTC)", "KIND", "AMOUNT (USD)"
    );
    for e in &entries {
        let mut detail = match e.kind {
            QuotaEntryKind::Settlement => format!(
                "cycle from {}",
                e.cycle_start
                    .map_or_else(|| "?".to_owned(), |c| c.format("%Y-%m-%d").to_string())
            ),
            _ => printable(e.note.as_deref().unwrap_or("")),
        };
        if let Some(src) = &e.source_tenant_id {
            let _ = write!(detail, " [from tenant {src}]");
        }
        let _ = writeln!(
            out,
            "{:<20}  {:<10}  {:>16}  {}",
            e.created_at.format("%Y-%m-%d %H:%M:%S"),
            e.kind.as_str(),
            format_signed_usd(e.amount_micros),
            detail
        );
    }
    let _ = writeln!(
        out,
        "balance: {} USD (settled; this cycle's spend above the quota is not yet taken out)",
        format_usd(balance.balance_micros)
    );
    Ok(out)
}

/// `agentsd tenant topups <id>`.
pub async fn tenant_topups(config_path: &Path, id: &str) -> anyhow::Result<String> {
    let tid = parse_tenant_id(id)?;
    let store = open_existing(config_path).await?;
    existing_tenant(&store, tid).await?;
    drop(store);
    billing_topups(config_path, id).await
}

/// `agentsd billing list`: every billing account with its owner, cycle,
/// spend, quota, top-up balance, concurrency and the tenants it pays for.
pub async fn billing_list(
    config_path: &Path,
    default_quota_micros: Option<u64>,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let store = open_existing(config_path).await?;
    let billing = store.billing();
    let accounts = billing.list_accounts().await?;
    if accounts.is_empty() {
        return Ok("no billing accounts\n".to_owned());
    }
    let names: HashMap<TenantId, String> = store
        .operator()
        .list_tenants()
        .await?
        .into_iter()
        .map(|t| (t.id, t.name))
        .collect();
    let mut out = String::new();
    for a in &accounts {
        let cycle = billing.current_cycle(a.id, now).await?;
        let spent = billing.spend(a.id, cycle.starts_at, cycle.ends_at).await?;
        let topup = billing.topup_balance(a.id).await?;
        let quota = match (a.monthly_quota_micros, default_quota_micros) {
            (Some(q), _) => format!("{} USD", format_usd(q)),
            (None, Some(d)) => format!("{} USD (default)", format_usd(d)),
            (None, None) => "default".to_owned(),
        };
        let _ = writeln!(out, "billing account {}", a.id);
        let _ = writeln!(out, "  owner:       {}", owner_text(&store, a).await?);
        let _ = writeln!(
            out,
            "  cycle:       {} – {} (UTC, anchor day {})",
            cycle.starts_at.format("%Y-%m-%d"),
            cycle.ends_at.format("%Y-%m-%d"),
            a.cycle_anchor_day
        );
        let _ = writeln!(out, "  spent/quota: {} USD / {quota}", format_usd(spent));
        let _ = writeln!(
            out,
            "  top-up:      {}",
            if topup.has_entries {
                format!("{} USD", format_usd(topup.balance_micros))
            } else {
                "-".to_owned()
            }
        );
        let _ = writeln!(out, "  concurrency: {}", runs_text(a));
        let tenants = billing.tenants_of(a.id).await?;
        let spend: HashMap<TenantId, u64> = billing
            .spend_by_tenant(a.id, cycle.starts_at, cycle.ends_at)
            .await?
            .into_iter()
            .map(|s| (s.tenant, s.spent_micros))
            .collect();
        for t in tenants {
            let _ = writeln!(
                out,
                "  - tenant {t}  {:>12} USD  {}",
                format_usd(spend.get(&t).copied().unwrap_or(0)),
                printable(names.get(&t).map_or("", String::as_str))
            );
        }
    }
    Ok(out)
}

/// `agentsd billing show <account|tenant>`: one account (`billing list`
/// format), found by its id or by a tenant it pays for.
pub async fn billing_show(
    config_path: &Path,
    id: &str,
    default_quota_micros: Option<u64>,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let store = open_existing(config_path).await?;
    let (account, _) = resolve_account(&store, id).await?;
    let all = billing_list(config_path, default_quota_micros, now).await?;
    // Reuse the list formatting: keep only this account's block.
    let header = format!("billing account {}", account.id);
    let mut out = String::new();
    let mut keep = false;
    for line in all.lines() {
        if line.starts_with("billing account ") {
            keep = line == header;
        }
        if keep {
            out.push_str(line);
            out.push('\n');
        }
    }
    Ok(out)
}

/// `agentsd billing verify-upgrade`: after the billing upgrade, lists the
/// accounts paying for several tenants or whose tenants have several owners,
/// and compares each account's top-up balance with the sum of its tenants'
/// pre-upgrade balances.
pub async fn billing_verify_upgrade(config_path: &Path) -> anyhow::Result<String> {
    let store = open_existing(config_path).await?;
    let billing = store.billing();
    let mut out = String::new();
    if !billing.upgraded().await? {
        let _ = writeln!(
            out,
            "the billing upgrade has not run yet (it runs when `agentsd run` starts)"
        );
        return Ok(out);
    }
    let mut problems = 0;
    for a in billing.list_accounts().await? {
        let tenants = billing.tenants_of(a.id).await?;
        let mut owners = 0;
        let mut legacy_balance: i64 = 0;
        for t in &tenants {
            let members = store.tenant(*t).members().await?;
            owners = owners.max(
                members
                    .iter()
                    .filter(|m| m.role == agents_core::TenantRole::Owner)
                    .count(),
            );
            legacy_balance += store.tenant(*t).legacy_topup_balance().await?;
        }
        let balance = billing.topup_balance(a.id).await?;
        let native: i64 = billing
            .ledger(a.id)
            .await?
            .iter()
            .filter(|e| e.source_tenant_id.is_none())
            .map(|e| e.amount_micros)
            .sum();
        let copied = i64::try_from(balance.balance_micros).unwrap_or(i64::MAX) - native;
        let mismatch = copied != legacy_balance;
        if tenants.len() > 1 || owners > 1 || mismatch {
            let _ = writeln!(
                out,
                "billing account {} ({}): {} tenants, up to {owners} owners per tenant{}",
                a.id,
                owner_text(&store, &a).await?,
                tenants.len(),
                if mismatch {
                    format!(
                        "; MISMATCH: copied top-ups {} USD vs tenants' {} USD",
                        format_signed_usd(copied),
                        format_signed_usd(legacy_balance)
                    )
                } else {
                    String::new()
                }
            );
        }
        if mismatch {
            problems += 1;
        }
    }
    let _ = writeln!(
        out,
        "{}",
        if problems == 0 {
            "top-up balances match the pre-upgrade ledgers".to_owned()
        } else {
            format!("{problems} account(s) with mismatching top-up balances")
        }
    );
    Ok(out)
}

/// `agentsd usage --tenant <id> [--agent <slug-or-key>] [--source <source>]
/// --from --to`.
///
/// Totals are split by credential source (platform credentials, which count
/// toward the tenant's quota, and the tenant's own API keys, whose cost is
/// an estimate billed by the provider); `source` limits the report to one.
pub async fn usage_report(
    config_path: &Path,
    tenant: &str,
    agent: Option<&str>,
    source: Option<CredentialSource>,
    from: NaiveDate,
    to: NaiveDate,
) -> anyhow::Result<String> {
    let tenant_id = parse_tenant_id(tenant)?;
    let (start, end) = date_range(from, to)?;
    let store = open_existing(config_path).await?;
    let t = existing_tenant(&store, tenant_id).await?;
    let mut out = String::new();
    let _ = writeln!(out, "tenant: {} ({})", t.id, printable(&t.name));
    let _ = writeln!(out, "period (UTC): {from} .. {to} (inclusive)");
    if let Some(src) = source {
        let _ = writeln!(out, "credential source: {}", src.as_str());
    }
    let agent_key = match agent {
        Some(raw) => {
            let (key, label) = resolve_agent(&store, tenant_id, raw, start, end).await?;
            let _ = writeln!(out, "agent: {label}");
            Some(key)
        }
        None => None,
    };
    let rows: Vec<_> = store
        .tenant(tenant_id)
        .usage_by_agent_and_source(start, end)
        .await?
        .into_iter()
        .filter(|r| agent_key.is_none_or(|k| r.usage.agent_key == k))
        .filter(|r| source.is_none_or(|s| r.source == s))
        .collect();
    let mut total = UsageSummary::default();
    for r in &rows {
        add_summary(&mut total, &r.usage.summary);
    }
    // Only platform calls have a cost: tenant-key calls are billed by the
    // provider (platform-fixed-model D4), older estimates included.
    total.cost_micros = rows
        .iter()
        .filter(|r| r.source == CredentialSource::Platform)
        .map(|r| r.usage.summary.cost_micros)
        .sum();
    write_summary(&mut out, &total);
    let _ = writeln!(out, "by credential source:");
    for src in [CredentialSource::Platform, CredentialSource::Tenant] {
        if source.is_some_and(|s| s != src) {
            continue;
        }
        let mut sum = UsageSummary::default();
        for r in rows.iter().filter(|r| r.source == src) {
            add_summary(&mut sum, &r.usage.summary);
        }
        let _ = match src {
            CredentialSource::Platform => writeln!(
                out,
                "  platform: calls {}, cost (USD) {} (counts toward the quota)",
                sum.calls,
                format_usd(sum.cost_micros)
            ),
            CredentialSource::Tenant => writeln!(
                out,
                "  tenant: calls {}, input tokens {}, output tokens {} (billed by the provider: check its console; not counted toward the quota)",
                sum.calls, sum.input_tokens, sum.output_tokens
            ),
        };
    }
    if agent_key.is_none() && !rows.is_empty() {
        let _ = writeln!(out, "by agent:");
        for r in &rows {
            let slug = r
                .usage
                .agent_slug
                .as_ref()
                .map_or_else(|| "-".to_owned(), ToString::to_string);
            let _ = match r.source {
                CredentialSource::Platform => writeln!(
                    out,
                    "  {slug} ({}) [{}]: calls {}, cost (USD) {}",
                    r.usage.agent_key,
                    r.source.as_str(),
                    r.usage.summary.calls,
                    format_usd(r.usage.summary.cost_micros)
                ),
                CredentialSource::Tenant => writeln!(
                    out,
                    "  {slug} ({}) [{}]: calls {}, input tokens {}, output tokens {}",
                    r.usage.agent_key,
                    r.source.as_str(),
                    r.usage.summary.calls,
                    r.usage.summary.input_tokens,
                    r.usage.summary.output_tokens
                ),
            };
        }
    }
    Ok(out)
}

fn add_summary(a: &mut UsageSummary, b: &UsageSummary) {
    a.calls += b.calls;
    a.input_tokens += b.input_tokens;
    a.output_tokens += b.output_tokens;
    a.cache_creation_tokens += b.cache_creation_tokens;
    a.cache_read_tokens += b.cache_read_tokens;
    a.cost_micros += b.cost_micros;
}

fn write_summary(out: &mut String, s: &UsageSummary) {
    let _ = writeln!(out, "model calls: {}", s.calls);
    let _ = writeln!(out, "input tokens: {}", s.input_tokens);
    let _ = writeln!(out, "output tokens: {}", s.output_tokens);
    let _ = writeln!(out, "cache write tokens: {}", s.cache_creation_tokens);
    let _ = writeln!(out, "cache read tokens: {}", s.cache_read_tokens);
    let _ = writeln!(out, "cost (USD): {}", format_usd(s.cost_micros));
}

/// A key (UUID) is taken as is; a slug is looked up among the tenant's
/// current agents, then among agents that had usage in the period (deleted
/// since). Looking only inside `tenant` keeps other tenants' agents (even
/// with the same slug) out of the report; usage queries are tenant-scoped.
async fn resolve_agent(
    store: &Store,
    tenant: TenantId,
    raw: &str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> anyhow::Result<(AgentKey, String)> {
    if let Ok(key) = AgentKey::from_str(raw.trim()) {
        return Ok((key, key.to_string()));
    }
    let slug = AgentId::new(raw.trim()).map_err(|e| anyhow::anyhow!("--agent: {e}"))?;
    if let Some(rec) = store.tenant(tenant).agent_record_by_slug(&slug).await? {
        let key = rec.key;
        return Ok((key, format!("{slug} ({key})")));
    }
    let used = store.operator().usage_by_agent(tenant, start, end).await?;
    if let Some(a) = used
        .into_iter()
        .find(|a| a.agent_slug.as_ref() == Some(&slug))
    {
        return Ok((a.agent_key, format!("{slug} ({})", a.agent_key)));
    }
    bail!("unknown agent `{slug}` in tenant `{tenant}`")
}

/// Filters of `agentsd admin security-events` as given on the command line.
#[derive(Debug, Clone, Default)]
pub struct SecurityEventsArgs {
    /// How far back, e.g. `30m`, `24h`, `7d` (default `24h`).
    pub since: Option<String>,
    pub tenant: Option<String>,
    pub kind: Option<String>,
    pub ip: Option<String>,
    /// Most rows printed (default 100).
    pub limit: Option<u32>,
    /// A JSON array instead of a table.
    pub json: bool,
}

/// Default and largest `--limit` of `admin security-events`.
const SECURITY_EVENTS_DEFAULT_LIMIT: u32 = 100;
const SECURITY_EVENTS_MAX_LIMIT: u32 = 10_000;

/// `agentsd admin security-events`: security events of all tenants, newest
/// first, including events without a tenant (failed sign-ins, rate limits).
pub async fn security_events(
    config_path: &Path,
    args: &SecurityEventsArgs,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let since = parse_duration(args.since.as_deref().unwrap_or("24h"))
        .map_err(|e| anyhow::anyhow!("--since: {e}"))?;
    let since = now
        .checked_sub_signed(since)
        .context("--since is too large")?;
    let tenant = args.tenant.as_deref().map(parse_tenant_id).transpose()?;
    let kind = args
        .kind
        .as_deref()
        .map(|raw| {
            SecurityEventKind::parse(raw.trim()).ok_or_else(|| {
                let valid: Vec<&str> = SecurityEventKind::ALL.iter().map(|k| k.as_str()).collect();
                anyhow::anyhow!(
                    "unknown event kind `{raw}`; valid kinds: {}",
                    valid.join(", ")
                )
            })
        })
        .transpose()?;
    let client_ip = args
        .ip
        .as_deref()
        .map(|raw| {
            raw.trim()
                .parse::<IpAddr>()
                .map_err(|_| anyhow::anyhow!("invalid IP address `{raw}`"))
        })
        .transpose()?;
    let limit = args.limit.unwrap_or(SECURITY_EVENTS_DEFAULT_LIMIT);
    if !(1..=SECURITY_EVENTS_MAX_LIMIT).contains(&limit) {
        bail!("--limit must be between 1 and {SECURITY_EVENTS_MAX_LIMIT}");
    }
    let store = open_existing(config_path).await?;
    let events = store
        .security_events()
        .query(&SecurityEventFilter {
            since: Some(since),
            tenant,
            kind,
            client_ip,
            limit: Some(limit),
        })
        .await?;
    if args.json {
        let rows: Vec<serde_json::Value> = events.iter().map(event_json).collect();
        let mut out = serde_json::to_string_pretty(&rows)?;
        out.push('\n');
        return Ok(out);
    }
    if events.is_empty() {
        return Ok("no security events\n".to_owned());
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<19}  {:<19}  {:<36}  {:<20}  {:<28}  {:<15}  DETAIL",
        "TIME (UTC)", "KIND", "TENANT", "ACTOR", "SUBJECT", "IP"
    );
    let dash = |v: Option<String>| v.map_or_else(|| "-".to_owned(), |s| printable(&s));
    for e in &events {
        let detail = detail_json(&e.detail);
        let _ = writeln!(
            out,
            "{:<19}  {:<19}  {:<36}  {:<20}  {:<28}  {:<15}  {}",
            e.at.format("%Y-%m-%d %H:%M:%S"),
            e.kind.as_str(),
            dash(e.tenant.map(|t| t.to_string())),
            dash(e.actor_user_id.clone()),
            dash(e.subject.clone()),
            dash(e.client_ip.map(|i| i.to_string())),
            if detail.is_empty() {
                "-".to_owned()
            } else {
                printable(&serde_json::Value::Object(detail).to_string())
            }
        );
    }
    Ok(out)
}

/// The set fields of `d`, with the keys the store uses for `detail`.
fn detail_json(d: &EventDetail) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    let mut put = |k: &str, v: &str| {
        m.insert(k.to_owned(), serde_json::Value::String(v.to_owned()));
    };
    if let Some(v) = d.login_failure {
        put("reason", v.as_str());
    }
    if let Some(v) = d.google_service {
        put("service", v.as_str());
    }
    if let Some(v) = &d.agent {
        put("agent", v);
    }
    if let Some(v) = d.role {
        put("role", v.as_str());
    }
    if let Some(v) = d.rate_limit_scope {
        put("scope", v.as_str());
    }
    if let Some(v) = &d.path {
        put("path", v);
    }
    m
}

fn event_json(e: &SecurityEvent) -> serde_json::Value {
    serde_json::json!({
        "id": e.id,
        "at": e.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "kind": e.kind.as_str(),
        "tenant": e.tenant.map(|t| t.to_string()),
        "actor": e.actor_user_id,
        "subject": e.subject,
        "ip": e.client_ip.map(|i| i.to_string()),
        "detail": detail_json(&e.detail),
    })
}

/// The UTC month `raw` (`YYYY-MM`) as `[first day 00:00, next month's first
/// day 00:00)`; `None`: the month of `now`.
pub fn month_range(
    raw: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<(NaiveDate, DateTime<Utc>, DateTime<Utc>)> {
    let first = match raw.map(str::trim) {
        Some(raw) => NaiveDate::parse_from_str(&format!("{raw}-01"), "%Y-%m-%d")
            .ok()
            .filter(|_| raw.len() == 7)
            .ok_or_else(|| {
                anyhow::anyhow!("invalid month `{raw}`: expected YYYY-MM, e.g. 2026-11")
            })?,
        None => now
            .date_naive()
            .with_day(1)
            .context("invalid current date")?,
    };
    let next = first
        .checked_add_months(chrono::Months::new(1))
        .context("month is out of range")?;
    let at = |d: NaiveDate| d.and_hms_opt(0, 0, 0).map(|t| t.and_utc());
    Ok((
        first,
        at(first).context("invalid month")?,
        at(next).context("invalid month")?,
    ))
}

/// `agentsd admin line-push [--month YYYY-MM]`: LINE push usage of every
/// tenant for one UTC month (default: the current one), per tenant and
/// agent: push requests, message objects, and estimated recipient-messages
/// (message objects times the group's member count; LINE bills groups per
/// recipient). Deleted tenants keep their usage and are shown as such.
pub async fn line_push_report(
    config_path: &Path,
    month: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let (first, start, end) = month_range(month, now)?;
    let store = open_existing(config_path).await?;
    let rows = store
        .operator()
        .line_push_usage_by_tenant(start, end)
        .await?;
    let label = first.format("%Y-%m");
    if rows.is_empty() {
        return Ok(format!("no LINE push usage in {label} (UTC)\n"));
    }
    let mut out = String::new();
    let _ = writeln!(out, "LINE push usage, {label} (UTC)");
    let _ = writeln!(
        out,
        "{:<36}  {:<24}  {:>8}  {:>9}  {:>15}  WORKSPACE",
        "TENANT", "AGENT", "PUSHES", "MESSAGES", "EST. RECIPIENTS"
    );
    let mut names: HashMap<TenantId, String> = HashMap::new();
    let (mut pushes, mut messages, mut recipients) = (0u64, 0u64, 0u64);
    for (tenant, row) in &rows {
        if !names.contains_key(tenant) {
            let name = match store.operator().tenant(*tenant).await? {
                Some(t) => printable(&t.name),
                None => "(deleted)".to_owned(),
            };
            names.insert(*tenant, name);
        }
        let agent = match row.agent_key {
            None => "-".to_owned(),
            Some(key) => match store.tenant(*tenant).agent_record(key).await? {
                Some(rec) => rec.slug().to_string(),
                None => key.to_string(),
            },
        };
        let _ = writeln!(
            out,
            "{:<36}  {:<24}  {:>8}  {:>9}  {:>15}  {}",
            tenant, agent, row.pushes, row.message_objects, row.estimated_recipients, names[tenant]
        );
        pushes += row.pushes;
        messages += row.message_objects;
        recipients += row.estimated_recipients;
    }
    let _ = writeln!(
        out,
        "total: pushes {pushes}, messages {messages}, estimated recipients {recipients}"
    );
    Ok(out)
}

/// Environment variable with the shared bot's token (as for `agentsd run`).
pub const SHARED_BOT_TOKEN_VAR: &str = agents_core::config::SharedBotSettings::DISCORD_BOT_TOKEN;

/// The shared bot's token from the environment; the CLI never prints it.
pub fn shared_bot_token_from_env() -> anyhow::Result<String> {
    match std::env::var(SHARED_BOT_TOKEN_VAR) {
        Ok(token) if !token.trim().is_empty() => Ok(token.trim().to_owned()),
        _ => bail!("{SHARED_BOT_TOKEN_VAR} is not set: it must hold the shared bot's token"),
    }
}

fn shared_rest_error(e: RestError) -> anyhow::Error {
    match e {
        RestError::Unauthorized => {
            anyhow::anyhow!("Discord rejected the shared bot token ({SHARED_BOT_TOKEN_VAR})")
        }
        RestError::NotFound => anyhow::anyhow!("Discord reported: not found"),
        RestError::Unavailable => anyhow::anyhow!("cannot reach Discord; try again later"),
    }
}

/// `agentsd admin shared-guilds [--all]`: the guilds the shared bot is in
/// that no tenant has claimed (shared-discord-bot design D5: they are
/// ignored, never left automatically); with `all`, every guild it is in
/// with the claiming tenant.
pub async fn shared_guilds(
    config_path: &Path,
    token: &str,
    rest: &DiscordRest,
    all: bool,
) -> anyhow::Result<String> {
    let store = open_existing(config_path).await?;
    let claims: HashMap<String, TenantId> = store
        .operator()
        .all_guild_claims()
        .await?
        .into_iter()
        .map(|(tenant, claim)| (claim.guild_id, tenant))
        .collect();
    let guilds = rest.guilds(token).await.map_err(shared_rest_error)?;
    let rows: Vec<_> = guilds
        .iter()
        .map(|g| (g, claims.get(&g.id)))
        .filter(|(_, claim)| all || claim.is_none())
        .collect();
    let mut out = String::new();
    if rows.is_empty() {
        let _ = writeln!(
            out,
            "{}",
            if all {
                "the shared bot is in no guild"
            } else {
                "no unclaimed guilds"
            }
        );
        return Ok(out);
    }
    let _ = writeln!(out, "{:<20}  {:<36}  NAME", "GUILD ID", "CLAIMED BY");
    for (g, claim) in rows {
        let _ = writeln!(
            out,
            "{:<20}  {:<36}  {}",
            printable(&g.id),
            claim.map_or_else(|| "-".to_owned(), ToString::to_string),
            printable(&g.name)
        );
    }
    Ok(out)
}

/// `agentsd admin shared-leave <guild id>`: makes the shared bot leave an
/// unclaimed guild. A claimed guild is refused (the tenant releases it in
/// the console).
pub async fn shared_leave(
    config_path: &Path,
    token: &str,
    rest: &DiscordRest,
    guild_id: &str,
) -> anyhow::Result<String> {
    let guild = guild_id.trim();
    if guild.is_empty() || !guild.bytes().all(|b| b.is_ascii_digit()) {
        bail!(
            "invalid guild id `{}`: expected a number",
            printable(guild_id)
        );
    }
    let store = open_existing(config_path).await?;
    if let Some(tenant) = store.operator().guild_claim_tenant(guild).await? {
        bail!(
            "guild {guild} is claimed by tenant {tenant}; it is released from that workspace's console (Servers page)"
        );
    }
    match rest.leave_guild(token, guild).await {
        Ok(()) => Ok(format!("the shared bot left guild {guild}\n")),
        Err(RestError::NotFound) => bail!("the shared bot is not in guild {guild}"),
        Err(e) => Err(shared_rest_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_parse() {
        let now: DateTime<Utc> = "2026-11-08T10:00:00Z".parse().unwrap();
        let (first, a, b) = month_range(None, now).unwrap();
        assert_eq!(first.to_string(), "2026-11-01");
        assert_eq!(a.to_rfc3339(), "2026-11-01T00:00:00+00:00");
        assert_eq!(b.to_rfc3339(), "2026-12-01T00:00:00+00:00");
        let (_, a, b) = month_range(Some("2026-12"), now).unwrap();
        assert_eq!(a.to_rfc3339(), "2026-12-01T00:00:00+00:00");
        assert_eq!(b.to_rfc3339(), "2027-01-01T00:00:00+00:00");
        for bad in [
            "",
            "2026",
            "2026-13",
            "2026-1",
            "26-11",
            "2026-11-01",
            "abc",
        ] {
            assert!(month_range(Some(bad), now).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("30m").unwrap(), Duration::minutes(30));
        assert_eq!(parse_duration("12h").unwrap(), Duration::hours(12));
        assert_eq!(parse_duration("7d").unwrap(), Duration::days(7));
        assert_eq!(parse_duration("2w").unwrap(), Duration::weeks(2));
        for bad in ["", "d", "0d", "-1d", "1.5h", "7", "7x", "abc", "+7d"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }
}

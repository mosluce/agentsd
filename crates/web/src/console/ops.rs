//! The console's operator area (console-operator-tools, platform-operators
//! spec): `/console/ops` for persons holding the platform operator role,
//! which only the CLI grants.
//!
//! * [`operator`] decides every request: a full session (never a 2FA
//!   challenge, which the session layer keeps out of here anyway), the
//!   operator role and 2FA turned on, all read fresh, so a revoke takes
//!   effect on the next request (D2). Anyone else gets the ordinary 404.
//! * `GET /console/ops`: every billing account with its owner, current
//!   cycle, platform spend against its quota, top-up balance and
//!   concurrency, expandable to the workspaces it pays for (each with its
//!   cycle spend and sub-limit); `?q=` finds accounts by workspace name or
//!   id (platform-operators delta, billing-accounts). No link into a
//!   workspace: an operator is no member.
//! * `GET|POST /console/ops/invites`: create invites (shown once in the
//!   response, never stored or flashed) and list them with their use.
//! * `GET|POST /console/ops/accounts/{id}/topup`: add a top-up to a billing
//!   account after re-entering a 2FA code (step-up), and its ledger.
//!   `GET /console/ops/tenants/{id}/topup` redirects to the tenant's payer.

use std::collections::HashMap;

use agents_core::{BillingAccountId, TenantId, TenantStatus};
use agents_store::{
    BillingAccount, EventDetail, Guarded, NewSecurityEvent, PersonId, QuotaEntryKind,
    SecurityEventKind, StoreError, Tenant,
};
use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;

use super::session::{ReqCtx, Session};
use super::view::{self, Flash, FormErrors, Shell, render, set_flash};
use super::{App, Message};

/// Largest top-up accepted in the console, in USD (a typo guard, D5).
pub const MAX_TOPUP_USD: f64 = 1_000_000.0;

/// Whether `person` may use the operator area: the role and 2FA turned on
/// (a session that exists for a person with 2FA passed the second step).
pub(crate) async fn is_operator(app: &App, person: &str) -> Result<bool, StoreError> {
    let person = PersonId::from_stored(person);
    Ok(app.store().operators().is_operator(&person).await?
        && app.store().mfa().is_enabled(&person).await?)
}

/// The session of an operator, or the 404 page for everyone else.
async fn operator<'a>(app: &App, ctx: &'a ReqCtx) -> Result<&'a Session, Box<Response>> {
    let Some(session) = ctx.session() else {
        return Err(Box::new(view::not_found(app, ctx).await));
    };
    match is_operator(app, &session.user_id).await {
        Ok(true) => Ok(session),
        Ok(false) => Err(Box::new(view::not_found(app, ctx).await)),
        Err(e) => Err(Box::new(view::internal_error(app, ctx, &e).await)),
    }
}

fn status_key(status: TenantStatus) -> &'static str {
    match status {
        TenantStatus::Active => "ops-status-active",
        TenantStatus::Suspended => "ops-status-suspended",
        TenantStatus::Deleting => "ops-status-deleting",
    }
}

// ----- billing accounts --------------------------------------------------------

pub struct TenantRow {
    pub id: String,
    pub name: String,
    pub status: String,
    /// `active`, `suspended` or `deleting` (for styling and tests).
    pub status_code: &'static str,
    /// This cycle's platform spend under the account.
    pub spend: String,
    /// `-` without a sub-limit.
    pub sublimit: String,
    pub created: String,
}

pub struct AccountRow {
    pub id: String,
    pub owner: String,
    pub anchor: u32,
    pub cycle: String,
    pub spend: String,
    pub quota: String,
    pub quota_is_default: bool,
    /// `-` when the account never had a top-up.
    pub topup: String,
    pub concurrency: String,
    pub concurrency_is_default: bool,
    pub tenants: Vec<TenantRow>,
    /// Expanded (a search matched one of its workspaces).
    pub open: bool,
}

#[derive(Template)]
#[template(path = "console/ops_tenants.html")]
pub struct TenantsPage {
    pub shell: Shell,
    pub tab: &'static str,
    pub q: String,
    pub rows: Vec<AccountRow>,
}

#[derive(Deserialize, Default)]
pub(crate) struct AccountsQuery {
    #[serde(default)]
    q: String,
}

/// Display name of an account's owner: the person's name, or the name of
/// the ownerless tenant it was created for.
async fn owner_name(
    app: &App,
    account: &BillingAccount,
    tenants: &[Tenant],
) -> Result<String, StoreError> {
    if account.owner_person_id.starts_with("tenant:") {
        return Ok(tenants.first().map(|t| t.name.clone()).unwrap_or_default());
    }
    let person = PersonId::from_stored(account.owner_person_id.as_str());
    Ok(app
        .store()
        .accounts()
        .person(&person)
        .await?
        .map_or_else(|| account.owner_person_id.clone(), |p| p.display_name))
}

async fn account_row(
    app: &App,
    ctx: &ReqCtx,
    account: &BillingAccount,
    tenants: Vec<Tenant>,
    q: &str,
) -> Result<AccountRow, StoreError> {
    let billing = app.store().billing();
    let now = app.now();
    let cfg = &app.deps.tenants;
    let default_quota = super::workspace::default_quota(cfg);
    let quota = account.monthly_quota_micros.unwrap_or(default_quota);
    let cycle = billing.current_cycle(account.id, now).await?;
    billing.settle_closed_cycles(account.id, now, quota).await?;
    let spend: HashMap<TenantId, u64> = billing
        .spend_by_tenant(account.id, cycle.starts_at, cycle.ends_at)
        .await?
        .into_iter()
        .map(|s| (s.tenant, s.spent_micros))
        .collect();
    let topup = billing.topup_balance(account.id).await?;
    let needle = q.trim().to_lowercase();
    let open = !needle.is_empty()
        && tenants
            .iter()
            .any(|t| t.name.to_lowercase().contains(&needle) || t.id.to_string() == needle);
    let owner = owner_name(app, account, &tenants).await?;
    Ok(AccountRow {
        id: account.id.to_string(),
        owner,
        anchor: account.cycle_anchor_day,
        cycle: format!(
            "{} – {}",
            view::date(cycle.starts_at),
            view::date(cycle.ends_at)
        ),
        spend: view::usd(spend.values().sum()),
        quota: view::usd(quota),
        quota_is_default: account.monthly_quota_micros.is_none(),
        topup: if topup.has_entries {
            view::usd(topup.balance_micros)
        } else {
            "-".to_owned()
        },
        concurrency: account
            .max_concurrent_runs
            .unwrap_or(cfg.default_max_concurrent_runs)
            .to_string(),
        concurrency_is_default: account.max_concurrent_runs.is_none(),
        tenants: tenants
            .iter()
            .map(|t| TenantRow {
                id: t.id.to_string(),
                name: t.name.clone(),
                status: ctx.tr.t(status_key(t.status)),
                status_code: t.status.as_str(),
                spend: view::usd(spend.get(&t.id).copied().unwrap_or(0)),
                sublimit: t
                    .cycle_sublimit_micros
                    .map_or_else(|| "-".to_owned(), view::usd),
                created: view::date(t.created_at),
            })
            .collect(),
        open,
    })
}

/// `GET /console/ops`.
pub(crate) async fn tenants(
    State(app): State<App>,
    ctx: ReqCtx,
    Query(query): Query<AccountsQuery>,
) -> Response {
    let session = match operator(&app, &ctx).await {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    let rows = match account_rows(&app, &ctx, &query.q).await {
        Ok(r) => r,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let shell = Shell::signed_in(&app, &ctx, session).await;
    render(
        StatusCode::OK,
        &TenantsPage {
            shell,
            tab: "tenants",
            q: query.q,
            rows,
        },
    )
}

/// Every account with its tenants; with a search, only the accounts paying
/// for a matching workspace.
async fn account_rows(app: &App, ctx: &ReqCtx, q: &str) -> Result<Vec<AccountRow>, StoreError> {
    let tenants = app.store().operator().list_tenants().await?;
    let mut by_account: HashMap<BillingAccountId, Vec<Tenant>> = HashMap::new();
    for t in tenants {
        if let Some(a) = t.billing_account_id {
            by_account.entry(a).or_default().push(t);
        }
    }
    let mut rows = Vec::new();
    for account in app.store().billing().list_accounts().await? {
        let tenants = by_account.remove(&account.id).unwrap_or_default();
        let row = account_row(app, ctx, &account, tenants, q).await?;
        if q.trim().is_empty() || row.open {
            rows.push(row);
        }
    }
    Ok(rows)
}

// ----- invites -----------------------------------------------------------------

pub struct InviteRow {
    pub id: i64,
    pub created: String,
    pub creator: String,
    pub note: String,
    pub expires: String,
    /// `unused`, `used` or `expired`.
    pub state_code: &'static str,
    pub state: String,
    pub used: String,
    pub user: String,
    pub tenant: String,
}

/// A just-created invite, shown once.
pub struct NewInvite {
    pub code: String,
    pub expires: String,
}

#[derive(Template)]
#[template(path = "console/ops_invites.html")]
pub struct InvitesPage {
    pub shell: Shell,
    pub tab: &'static str,
    pub created: Option<NewInvite>,
    pub errors: FormErrors,
    pub note: String,
    pub expiry: String,
    pub rows: Vec<InviteRow>,
}

/// Expiry choices of the create form: (form value, message id, lifetime).
const EXPIRIES: &[(&str, &str, Option<i64>)] = &[
    ("7d", "ops-invite-expiry-7d", Some(7)),
    ("1d", "ops-invite-expiry-1d", Some(1)),
    ("30d", "ops-invite-expiry-30d", Some(30)),
    ("never", "ops-invite-expiry-never", None),
];

fn when(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M").to_string()
}

async fn invite_rows(app: &App, ctx: &ReqCtx) -> Result<Vec<InviteRow>, StoreError> {
    let op = app.store().operator();
    let invites = op.list_invites().await?;
    let mut ids: Vec<String> = invites
        .iter()
        .flat_map(|i| [i.created_by.clone(), i.used_by.clone()])
        .flatten()
        .collect();
    ids.sort();
    ids.dedup();
    let persons = app.store().accounts().persons(&ids).await?;
    let tenants: HashMap<String, Tenant> = op
        .list_tenants()
        .await?
        .into_iter()
        .map(|t| (t.id.to_string(), t))
        .collect();
    let name = |id: &Option<String>| -> String {
        match id.as_deref() {
            None => "-".to_owned(),
            Some(agents_store::INVITE_CREATOR_CLI) => ctx.tr.t("ops-invite-creator-cli"),
            Some(p) => persons
                .get(p)
                .map_or_else(|| p.to_owned(), |x| x.display_name.clone()),
        }
    };
    let now = app.now();
    Ok(invites
        .iter()
        .map(|i| {
            let state_code = if i.used_at.is_some() {
                "used"
            } else if i.expires_at.is_some_and(|e| e <= now) {
                "expired"
            } else {
                "unused"
            };
            InviteRow {
                id: i.id,
                created: when(i.created_at),
                creator: name(&i.created_by),
                note: i.note.clone().unwrap_or_default(),
                expires: i
                    .expires_at
                    .map_or_else(|| ctx.tr.t("ops-invite-expires-never"), when),
                state_code,
                state: ctx.tr.t(match state_code {
                    "used" => "ops-invite-state-used",
                    "expired" => "ops-invite-state-expired",
                    _ => "ops-invite-state-unused",
                }),
                used: i.used_at.map(when).unwrap_or_default(),
                user: if i.used_by.is_some() {
                    name(&i.used_by)
                } else {
                    String::new()
                },
                tenant: i
                    .tenant_id
                    .as_ref()
                    .map(|t| tenants.get(t).map_or_else(|| t.clone(), |x| x.name.clone()))
                    .unwrap_or_default(),
            }
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
async fn invites_page(
    app: &App,
    ctx: &ReqCtx,
    session: &Session,
    status: StatusCode,
    created: Option<NewInvite>,
    errors: FormErrors,
    note: String,
    expiry: String,
) -> Response {
    let rows = match invite_rows(app, ctx).await {
        Ok(r) => r,
        Err(e) => return view::internal_error(app, ctx, &e).await,
    };
    let shell = Shell::signed_in(app, ctx, session).await;
    let mut resp = render(
        status,
        &InvitesPage {
            shell,
            tab: "invites",
            created,
            errors,
            note,
            expiry,
            rows,
        },
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// `GET /console/ops/invites`.
pub(crate) async fn invites(State(app): State<App>, ctx: ReqCtx) -> Response {
    let session = match operator(&app, &ctx).await {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    invites_page(
        &app,
        &ctx,
        session,
        StatusCode::OK,
        None,
        FormErrors::default(),
        String::new(),
        "7d".to_owned(),
    )
    .await
}

#[derive(Deserialize)]
pub(crate) struct InviteForm {
    #[serde(default)]
    expiry: String,
    #[serde(default)]
    note: String,
}

/// `POST /console/ops/invites`: creates an invite and shows its code once.
pub(crate) async fn create_invite(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<InviteForm>,
) -> Response {
    let session = match operator(&app, &ctx).await {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    let now = app.now();
    let mut errors = FormErrors::default();
    let lifetime = EXPIRIES
        .iter()
        .find(|(v, _, _)| *v == form.expiry)
        .map(|(_, _, d)| *d);
    if lifetime.is_none() {
        errors.add("invite-expiry", Message::new("ops-invite-error-expiry"));
    }
    let note = form.note.trim();
    if note.chars().count() > agents_store::MAX_INVITE_NOTE_CHARS
        || note.chars().any(char::is_control)
    {
        errors.add(
            "invite-note",
            Message::new("ops-invite-error-note")
                .num("max", agents_store::MAX_INVITE_NOTE_CHARS as i64),
        );
    }
    let (Some(lifetime), true) = (lifetime, errors.is_empty()) else {
        return invites_page(
            &app,
            &ctx,
            session,
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
            errors,
            form.note,
            form.expiry,
        )
        .await;
    };
    let expires_at = lifetime.map(|d| now + Duration::days(d));
    let invite = match app
        .store()
        .operator()
        .create_invite_with(expires_at, Some(&session.user_id), Some(note))
        .await
    {
        Ok(i) => i,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    tracing::info!(invite = invite.id, operator = %session.user_id, "invite created in the console");
    app.security_event(
        NewSecurityEvent::new(SecurityEventKind::InviteCreated)
            .actor(session.user_id.clone())
            .subject(invite.id.to_string())
            .ip(ctx.client_ip),
    );
    let created = NewInvite {
        code: invite.code.expose().to_owned(),
        expires: invite
            .expires_at
            .map_or_else(|| ctx.tr.t("ops-invite-expires-never"), when),
    };
    invites_page(
        &app,
        &ctx,
        session,
        StatusCode::OK,
        Some(created),
        FormErrors::default(),
        String::new(),
        "7d".to_owned(),
    )
    .await
}

// ----- top-up ------------------------------------------------------------------

pub struct LedgerRow {
    pub at: String,
    pub kind: String,
    pub amount: String,
    /// The settled cycle's start (settlements).
    pub month: String,
    pub note: String,
    /// The workspace a pre-upgrade row came from.
    pub source: String,
}

#[derive(Template)]
#[template(path = "console/ops_topup.html")]
pub struct TopupPage {
    pub shell: Shell,
    pub tab: &'static str,
    pub account_id: String,
    pub owner: String,
    /// Names of the workspaces the account pays for.
    pub workspaces: String,
    pub balance: String,
    pub errors: FormErrors,
    pub amount: String,
    pub note: String,
    pub max_note: usize,
    pub ledger: Vec<LedgerRow>,
}

/// Signed micro-USD as `+$1.00` / `-$1.00`.
fn signed_usd(micros: i64) -> String {
    let abs = view::usd(micros.unsigned_abs());
    if micros < 0 {
        format!("-{abs}")
    } else {
        format!("+{abs}")
    }
}

/// An account with its tenants and owner name.
struct AccountInfo {
    account: BillingAccount,
    tenants: Vec<Tenant>,
    owner: String,
}

#[allow(clippy::too_many_arguments)]
async fn topup_page(
    app: &App,
    ctx: &ReqCtx,
    session: &Session,
    info: &AccountInfo,
    status: StatusCode,
    errors: FormErrors,
    amount: String,
    note: String,
) -> Response {
    let billing = app.store().billing();
    let (ledger, balance) = match (
        billing.ledger(info.account.id).await,
        billing.topup_balance(info.account.id).await,
    ) {
        (Ok(l), Ok(b)) => (l, b),
        (Err(e), _) | (_, Err(e)) => return view::internal_error(app, ctx, &e).await,
    };
    let names: HashMap<String, String> = match app.store().operator().list_tenants().await {
        Ok(ts) => ts.into_iter().map(|t| (t.id.to_string(), t.name)).collect(),
        Err(e) => return view::internal_error(app, ctx, &e).await,
    };
    let ledger = ledger
        .into_iter()
        .rev()
        .map(|e| LedgerRow {
            at: when(e.created_at),
            kind: ctx.tr.t(match e.kind {
                QuotaEntryKind::Topup => "ops-ledger-topup",
                QuotaEntryKind::Adjust => "ops-ledger-adjust",
                QuotaEntryKind::Settlement => "ops-ledger-settlement",
            }),
            amount: signed_usd(e.amount_micros),
            month: e.cycle_start.map(view::date).unwrap_or_default(),
            note: e.note.unwrap_or_default(),
            source: e
                .source_tenant_id
                .map(|t| names.get(&t).cloned().unwrap_or(t))
                .unwrap_or_default(),
        })
        .collect();
    let shell = Shell::signed_in(app, ctx, session).await;
    render(
        status,
        &TopupPage {
            shell,
            tab: "tenants",
            account_id: info.account.id.to_string(),
            owner: info.owner.clone(),
            workspaces: info
                .tenants
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            balance: view::usd(balance.balance_micros),
            errors,
            amount,
            note,
            max_note: agents_store::MAX_QUOTA_NOTE_CHARS,
            ledger,
        },
    )
}

async fn account_of(app: &App, ctx: &ReqCtx, id: &str) -> Result<AccountInfo, Box<Response>> {
    let Ok(id) = id.parse::<BillingAccountId>() else {
        return Err(Box::new(view::not_found(app, ctx).await));
    };
    let load = async {
        let Some(account) = app.store().billing().account(id).await? else {
            return Ok(None);
        };
        let tenants: Vec<Tenant> = app
            .store()
            .operator()
            .list_tenants()
            .await?
            .into_iter()
            .filter(|t| t.billing_account_id == Some(id))
            .collect();
        let owner = owner_name(app, &account, &tenants).await?;
        Ok::<_, StoreError>(Some(AccountInfo {
            account,
            tenants,
            owner,
        }))
    };
    match load.await {
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err(Box::new(view::not_found(app, ctx).await)),
        Err(e) => Err(Box::new(view::internal_error(app, ctx, &e).await)),
    }
}

/// `GET /console/ops/tenants/{id}/topup`: the tenant's payer's top-up page.
pub(crate) async fn tenant_topup_redirect(
    State(app): State<App>,
    ctx: ReqCtx,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = operator(&app, &ctx).await {
        return *resp;
    }
    let Ok(id) = id.parse::<TenantId>() else {
        return view::not_found(&app, &ctx).await;
    };
    match app.store().operator().payer_account(id).await {
        Ok(Some(a)) => Redirect::to(&format!("/console/ops/accounts/{a}/topup")).into_response(),
        Ok(None) => view::not_found(&app, &ctx).await,
        Err(e) => view::internal_error(&app, &ctx, &e).await,
    }
}

/// `GET /console/ops/accounts/{id}/topup`.
pub(crate) async fn topup_form(
    State(app): State<App>,
    ctx: ReqCtx,
    Path(id): Path<String>,
) -> Response {
    let session = match operator(&app, &ctx).await {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    let info = match account_of(&app, &ctx, &id).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    topup_page(
        &app,
        &ctx,
        session,
        &info,
        StatusCode::OK,
        FormErrors::default(),
        String::new(),
        String::new(),
    )
    .await
}

#[derive(Deserialize)]
pub(crate) struct TopupForm {
    #[serde(default)]
    amount: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    code: String,
}

/// The amount in micro-USD: a positive number of at most [`MAX_TOPUP_USD`].
fn parse_amount(raw: &str) -> Option<i64> {
    let raw = raw.trim().trim_start_matches('$');
    let usd: f64 = raw.parse().ok()?;
    if !(usd > 0.0 && usd <= MAX_TOPUP_USD) {
        return None;
    }
    agents_core::config::usd_to_micros(usd)
        .ok()
        .filter(|m| *m > 0)
}

/// `POST /console/ops/accounts/{id}/topup`.
pub(crate) async fn topup(
    State(app): State<App>,
    ctx: ReqCtx,
    Path(id): Path<String>,
    axum::Form(form): axum::Form<TopupForm>,
) -> Response {
    let session = match operator(&app, &ctx).await {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    let info = match account_of(&app, &ctx, &id).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let mut errors = FormErrors::default();
    let amount = parse_amount(&form.amount);
    if amount.is_none() {
        errors.add(
            "topup-amount",
            Message::new("ops-topup-error-amount").num("max", MAX_TOPUP_USD as i64),
        );
    }
    let note = form.note.trim();
    if note.is_empty() || note.chars().count() > agents_store::MAX_QUOTA_NOTE_CHARS {
        errors.add(
            "topup-note",
            Message::new("ops-topup-error-note")
                .num("max", agents_store::MAX_QUOTA_NOTE_CHARS as i64),
        );
    }
    let back = |errors: FormErrors, status: StatusCode| {
        let (amount, note) = (form.amount.clone(), form.note.clone());
        let (app, ctx, info) = (&app, &ctx, &info);
        async move { topup_page(app, ctx, session, info, status, errors, amount, note).await }
    };
    let Some(amount) = amount.filter(|_| errors.is_empty()) else {
        return back(errors, StatusCode::UNPROCESSABLE_ENTITY).await;
    };
    // Step-up (D5): a money operation needs a fresh 2FA code.
    let person = PersonId::from_stored(session.user_id.as_str());
    let now = app.now();
    let check = match app
        .store()
        .mfa()
        .verify_login(&app.deps.master_key, &person, &form.code, now)
        .await
    {
        Ok(c) => c,
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    let locked = match check {
        Guarded::Done(_) => None,
        Guarded::Failed { locked_until } => {
            super::mfa::failed_events(&app, &ctx, person.as_str(), None, locked_until);
            Some(locked_until)
        }
        Guarded::Locked(until) => Some(Some(until)),
        // Not reachable for an operator (checked above); refuse anyway.
        Guarded::NotEnabled => return view::not_found(&app, &ctx).await,
    };
    if let Some(locked) = locked {
        errors.add(
            "topup-code",
            match locked {
                Some(until) => Message::new("mfa-error-locked")
                    .num("minutes", super::mfa::minutes_left(now, until)),
                None => Message::new("mfa-error-wrong"),
            },
        );
        return back(errors, StatusCode::UNPROCESSABLE_ENTITY).await;
    }
    let (entry, balance) = match app
        .store()
        .billing()
        .add_quota_entry(info.account.id, amount, note)
        .await
    {
        Ok(Some(v)) => v,
        Ok(None) => return view::not_found(&app, &ctx).await,
        Err(StoreError::InvalidArgument(_)) => {
            errors.add(
                "topup-amount",
                Message::new("ops-topup-error-amount").num("max", MAX_TOPUP_USD as i64),
            );
            return back(errors, StatusCode::UNPROCESSABLE_ENTITY).await;
        }
        Err(e) => return view::internal_error(&app, &ctx, &e).await,
    };
    tracing::info!(account = %info.account.id, entry, operator = %session.user_id, "top-up added in the console");
    let mut event = NewSecurityEvent::new(SecurityEventKind::QuotaTopup);
    if let Some(t) = info.tenants.first() {
        event = event.tenant(t.id);
    }
    app.security_event(
        event
            .actor(session.user_id.clone())
            .subject(entry.to_string())
            .ip(ctx.client_ip)
            .detail(EventDetail::default()),
    );
    set_flash(
        &app,
        session,
        &Flash::success(
            Message::new("ops-topup-flash-done")
                .text(
                    "name",
                    info.tenants
                        .iter()
                        .map(|t| t.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                )
                .text("amount", view::usd(amount.unsigned_abs()))
                .text("balance", view::usd(balance)),
        ),
    )
    .await;
    Redirect::to(&format!("/console/ops/accounts/{}/topup", info.account.id)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_must_be_positive_and_bounded() {
        assert_eq!(parse_amount("10"), Some(10_000_000));
        assert_eq!(parse_amount(" $12.5 "), Some(12_500_000));
        for bad in ["", "0", "-5", "abc", "1000000.01", "NaN", "inf"] {
            assert_eq!(parse_amount(bad), None, "{bad:?}");
        }
        assert!(parse_amount("1000000").is_some());
    }

    #[test]
    fn signed_amounts() {
        assert_eq!(signed_usd(1_000_000), "+$1.00");
        assert_eq!(signed_usd(-2_500_000), "-$2.50");
    }
}

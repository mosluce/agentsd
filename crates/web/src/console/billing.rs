//! Billing page (billing-accounts "計費頁"): the signed-in person's billing
//! account — current cycle, quota, spend, top-up balance and concurrency —
//! and every workspace it pays for with its cycle spend and sub-limit, which
//! the owner sets here. A person without an account sees that they pay for
//! no workspace. No payment details are ever shown.

use std::collections::HashMap;

use agents_core::TenantId;
use agents_store::PersonId;
use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;

use super::session::{ReqCtx, Session};
use super::view::{self, Flash, FormErrors, Shell, render, set_flash};
use super::{App, Message};

pub struct WorkspaceRow {
    pub id: String,
    pub name: String,
    pub spend: String,
    /// The sub-limit in USD for the input (empty: none).
    pub sublimit: String,
}

pub struct AccountView {
    pub cycle: String,
    pub resets: String,
    pub quota: String,
    pub spend: String,
    pub topup: Option<String>,
    pub concurrency: u32,
    pub workspaces: Vec<WorkspaceRow>,
}

#[derive(Template)]
#[template(path = "console/billing.html")]
pub struct BillingPage {
    pub shell: Shell,
    pub errors: FormErrors,
    pub account: Option<AccountView>,
}

async fn account_view(
    app: &App,
    person: &PersonId,
) -> Result<Option<AccountView>, agents_store::StoreError> {
    let billing = app.store().billing();
    let Some(account) = billing.account_of_person(person).await? else {
        return Ok(None);
    };
    let now = app.now();
    let cfg = &app.deps.tenants;
    let quota = account
        .monthly_quota_micros
        .unwrap_or_else(|| super::workspace::default_quota(cfg));
    let cycle = billing.current_cycle(account.id, now).await?;
    billing.settle_closed_cycles(account.id, now, quota).await?;
    let topup = billing.topup_balance(account.id).await?;
    let spend: HashMap<TenantId, u64> = billing
        .spend_by_tenant(account.id, cycle.starts_at, cycle.ends_at)
        .await?
        .into_iter()
        .map(|s| (s.tenant, s.spent_micros))
        .collect();
    let total: u64 = spend.values().sum();
    let op = app.store().operator();
    let mut workspaces = Vec::new();
    for id in billing.tenants_of(account.id).await? {
        let Some(t) = op.tenant(id).await? else {
            continue;
        };
        if t.status == agents_core::TenantStatus::Deleting {
            continue;
        }
        workspaces.push(WorkspaceRow {
            id: t.id.to_string(),
            name: t.name,
            spend: view::usd(spend.get(&id).copied().unwrap_or(0)),
            sublimit: t
                .cycle_sublimit_micros
                .map(|m| format!("{:.2}", m as f64 / 1_000_000.0))
                .unwrap_or_default(),
        });
    }
    let over = total.saturating_sub(quota);
    Ok(Some(AccountView {
        cycle: format!(
            "{} – {}",
            view::date(cycle.starts_at),
            view::date(cycle.ends_at)
        ),
        resets: view::date(cycle.ends_at),
        quota: view::usd(quota),
        spend: view::usd(total),
        topup: topup
            .has_entries
            .then(|| view::usd(topup.balance_micros.saturating_sub(over))),
        concurrency: account
            .max_concurrent_runs
            .unwrap_or(cfg.default_max_concurrent_runs),
        workspaces,
    }))
}

async fn render_page(
    app: &App,
    ctx: &ReqCtx,
    session: &Session,
    status: StatusCode,
    errors: FormErrors,
) -> Response {
    let person = PersonId::from_stored(session.user_id.as_str());
    let account = match account_view(app, &person).await {
        Ok(a) => a,
        Err(e) => return view::internal_error(app, ctx, &e).await,
    };
    let shell = Shell::signed_in(app, ctx, session).await;
    render(
        status,
        &BillingPage {
            shell,
            errors,
            account,
        },
    )
}

/// `GET /console/account/billing`.
pub(crate) async fn page(State(app): State<App>, ctx: ReqCtx) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    render_page(&app, &ctx, session, StatusCode::OK, FormErrors::default()).await
}

#[derive(Deserialize)]
pub(crate) struct SublimitForm {
    #[serde(default)]
    workspace: String,
    /// USD; empty clears the sub-limit.
    #[serde(default)]
    sublimit: String,
}

/// A sub-limit in micro-USD: empty → `Some(None)`, a non-negative number →
/// `Some(Some(_))`, anything else → `None`.
fn parse_sublimit(raw: &str) -> Option<Option<u64>> {
    let raw = raw.trim().trim_start_matches('$');
    if raw.is_empty() {
        return Some(None);
    }
    let usd: f64 = raw.parse().ok()?;
    if !(usd.is_finite() && (0.0..=1_000_000.0).contains(&usd)) {
        return None;
    }
    let micros = agents_core::config::usd_to_micros(usd).ok()?;
    Some(Some(u64::try_from(micros).ok()?))
}

/// `POST /console/account/billing`: sets or clears one workspace's
/// sub-limit (only the paying account's owner may).
pub(crate) async fn set_sublimit(
    State(app): State<App>,
    ctx: ReqCtx,
    axum::Form(form): axum::Form<SublimitForm>,
) -> Response {
    let Some(session) = ctx.session() else {
        return ctx.login_redirect();
    };
    let Ok(tenant) = form.workspace.parse::<TenantId>() else {
        return view::not_found(&app, &ctx).await;
    };
    let Some(value) = parse_sublimit(&form.sublimit) else {
        let mut errors = FormErrors::default();
        errors.add(
            &format!("sublimit-{tenant}"),
            Message::new("billing-error-sublimit"),
        );
        return render_page(
            &app,
            &ctx,
            session,
            StatusCode::UNPROCESSABLE_ENTITY,
            errors,
        )
        .await;
    };
    let person = PersonId::from_stored(session.user_id.as_str());
    match app
        .store()
        .billing()
        .set_sublimit(tenant, &person, value)
        .await
    {
        Ok(Ok(())) => {
            tracing::info!(tenant = %tenant, "console set workspace sub-limit");
            set_flash(
                &app,
                session,
                &Flash::success(Message::new("billing-flash-sublimit-saved")),
            )
            .await;
            Redirect::to("/console/account/billing").into_response()
        }
        // Not the payer (or not a member at all): like a missing page.
        Ok(Err(_)) => view::not_found(&app, &ctx).await,
        Err(e) => view::internal_error(&app, &ctx, &e).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sublimits() {
        assert_eq!(parse_sublimit(""), Some(None));
        assert_eq!(parse_sublimit(" 5 "), Some(Some(5_000_000)));
        assert_eq!(parse_sublimit("$0"), Some(Some(0)));
        for bad in ["-1", "abc", "NaN", "inf", "1000000.01"] {
            assert_eq!(parse_sublimit(bad), None, "{bad:?}");
        }
    }
}

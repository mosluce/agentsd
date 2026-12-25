//! Page chrome (header, navigation, flash), form errors, rendering helpers
//! and the shared error pages.

use askama::Template;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::i18n::{Lang, Message, Tr};
use super::session::{ReqCtx, Session};
use super::{App, PRODUCT_NAME};

/// Link target of the footer's documentation link.
pub const DOCS_URL: &str = "https://github.com/your-org/agents-hosting/blob/main/docs/console.md";

/// The signed-in user as shown in the account menu.
#[derive(Debug, Clone)]
pub struct UserView {
    pub id: String,
    pub name: String,
    pub initials: String,
}

impl UserView {
    pub fn new(id: &str, name: Option<&str>) -> Self {
        let name = name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(id)
            .to_owned();
        Self {
            id: id.to_owned(),
            initials: initials(&name),
            name,
        }
    }
}

/// Up to two initials of a display name ("Mei Chen" → "MC").
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut out: String = match words.as_slice() {
        [] => "?".into(),
        [one] => one.chars().take(1).collect(),
        [first, .., last] => first.chars().take(1).chain(last.chars().take(1)).collect(),
    };
    out = out.to_uppercase();
    out
}

/// One sidebar entry.
#[derive(Debug, Clone)]
pub struct NavItem {
    pub href: String,
    pub label: String,
    pub current: bool,
    /// Setup progress badge text (`3/6`).
    pub progress: Option<String>,
    /// Bot status dot: tone class and screen-reader label.
    pub dot: Option<(&'static str, String)>,
    /// Usage warning marker.
    pub alert: bool,
    /// Listed after the separator (members, settings).
    pub secondary: bool,
}

/// Workspace part of the chrome.
#[derive(Debug, Clone)]
pub struct WsNav {
    pub id: String,
    pub name: String,
    /// The user's role in this workspace, translated.
    pub role: String,
    /// Other workspaces of the user (id, name).
    pub others: Vec<(String, String)>,
    /// Sidebar entries; empty for a suspended workspace.
    pub items: Vec<NavItem>,
}

/// A one-time message shown at the top of the page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Flash {
    /// `success`, `info`, `warning` or `danger`.
    pub tone: String,
    pub message: Message,
}

impl Flash {
    pub fn success(message: Message) -> Self {
        Self {
            tone: "success".into(),
            message,
        }
    }

    pub fn danger(message: Message) -> Self {
        Self {
            tone: "danger".into(),
            message,
        }
    }

    pub fn info(message: Message) -> Self {
        Self {
            tone: "info".into(),
            message,
        }
    }

    pub fn warning(message: Message) -> Self {
        Self {
            tone: "warning".into(),
            message,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FlashView {
    pub tone: String,
    pub icon: &'static str,
    pub text: String,
}

pub fn tone_icon(tone: &str) -> &'static str {
    match tone {
        "success" => "✓",
        "info" => "i",
        _ => "!",
    }
}

/// An entry of the language switcher.
#[derive(Debug, Clone)]
pub struct LangOption {
    pub code: &'static str,
    pub name: &'static str,
    pub current: bool,
}

/// Everything the base template needs.
#[derive(Debug, Clone)]
pub struct Shell {
    pub tr: Tr,
    pub langs: Vec<LangOption>,
    /// CSRF token for forms (empty if none can be issued).
    pub csrf: String,
    /// Current path, the language switcher's `next`.
    pub path: String,
    pub user: Option<UserView>,
    pub ws: Option<WsNav>,
    pub flash: Option<FlashView>,
    pub product: &'static str,
    pub version: &'static str,
    /// Cache-busting `?v=` of the static files ([`super::asset_version`]).
    pub assets: &'static str,
    pub docs_url: &'static str,
    /// The signed-in person may use the operator area: the account menu
    /// links to it (console-operator-tools D2).
    pub operator: bool,
}

impl Shell {
    pub fn new(ctx: &ReqCtx, user: Option<UserView>) -> Self {
        Self {
            tr: ctx.tr,
            langs: Lang::ALL
                .into_iter()
                .map(|l| LangOption {
                    code: l.code(),
                    name: l.native_name(),
                    current: l == ctx.tr.lang,
                })
                .collect(),
            csrf: ctx.csrf().unwrap_or_default(),
            path: ctx.path.clone(),
            user,
            ws: None,
            flash: None,
            product: PRODUCT_NAME,
            version: env!("CARGO_PKG_VERSION"),
            assets: super::asset_version(),
            docs_url: DOCS_URL,
            operator: false,
        }
    }

    /// The chrome of a signed-in page, with the user's name and the pending
    /// flash message (taken, so it shows once).
    pub async fn signed_in(app: &App, ctx: &ReqCtx, session: &Session) -> Self {
        let name = app.person_name(&session.user_id).await;
        let mut shell = Self::new(ctx, Some(UserView::new(&session.user_id, name.as_deref())));
        shell.flash = take_flash(app, session, ctx.tr).await;
        shell.operator = super::ops::is_operator(app, &session.user_id)
            .await
            .unwrap_or(false);
        shell
    }

    /// The wordmark's accented first word ("oh" of "oh my agent").
    pub fn wordmark_head(&self) -> &'static str {
        self.product
            .split_once(' ')
            .map_or(self.product, |(h, _)| h)
    }

    /// The rest of the wordmark after the accented first word.
    pub fn wordmark_tail(&self) -> &'static str {
        self.product.split_once(' ').map_or("", |(_, t)| t)
    }

    /// The current language's own name (language switcher summary).
    pub fn lang_name(&self) -> &'static str {
        self.tr.lang.native_name()
    }
}

/// Stores a flash message for the next page of this session.
pub async fn set_flash(app: &App, session: &Session, flash: &Flash) {
    let Ok(json) = serde_json::to_string(flash) else {
        return;
    };
    if let Err(e) = app
        .store()
        .console()
        .set_flash(&session.id_hash, Some(&json))
        .await
    {
        tracing::warn!(error = %e, "cannot store flash message");
    }
}

async fn take_flash(app: &App, session: &Session, tr: Tr) -> Option<FlashView> {
    let json = app
        .store()
        .console()
        .take_flash(&session.id_hash)
        .await
        .ok()
        .flatten()?;
    let flash: Flash = serde_json::from_str(&json).ok()?;
    Some(FlashView {
        icon: tone_icon(&flash.tone),
        text: tr.msg(&flash.message),
        tone: flash.tone,
    })
}

/// A validation error of one form field.
#[derive(Debug, Clone)]
pub struct FieldError {
    /// The field's element id (the error summary links to it).
    pub field: String,
    pub message: Message,
}

/// Validation errors of a form, translated at render time.
#[derive(Debug, Clone, Default)]
pub struct FormErrors {
    pub items: Vec<FieldError>,
}

impl FormErrors {
    pub fn add(&mut self, field: &str, message: Message) {
        self.items.push(FieldError {
            field: field.to_owned(),
            message,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// The first error of `field`.
    pub fn get(&self, field: &str) -> Option<&Message> {
        self.items
            .iter()
            .find(|e| e.field == field)
            .map(|e| &e.message)
    }
}

/// Renders a template with a status code. A rendering failure is a bug;
/// it is logged and answered with a bare 500.
pub fn render(status: StatusCode, page: &impl Template) -> Response {
    match page.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "console template failed to render");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Generic message page (404, 400, 403, 500).
#[derive(Template)]
#[template(path = "console/message.html")]
pub struct MessagePage {
    pub shell: Shell,
    pub title: String,
    pub body: String,
    /// Primary action (label, href).
    pub action: Option<(String, String)>,
}

/// Chrome for error pages: signed-in user if any, no workspace navigation
/// (so a 404 never depends on which workspace was asked for).
async fn error_shell(app: &App, ctx: &ReqCtx) -> Shell {
    match ctx.session() {
        Some(s) => {
            let name = app.person_name(&s.user_id).await;
            Shell::new(ctx, Some(UserView::new(&s.user_id, name.as_deref())))
        }
        None => Shell::new(ctx, None),
    }
}

/// The 404 page. Identical for missing resources and resources of other
/// workspaces.
pub async fn not_found(app: &App, ctx: &ReqCtx) -> Response {
    let tr = ctx.tr;
    let mut shell = error_shell(app, ctx).await;
    // The language switcher returns to the console home rather than echoing
    // the requested path, keeping the body independent of it.
    shell.path = "/console".into();
    render(
        StatusCode::NOT_FOUND,
        &MessagePage {
            shell,
            title: tr.t("error-404-title"),
            body: tr.t("error-404-body"),
            action: Some((tr.t("error-404-action"), "/console".into())),
        },
    )
}

pub(crate) async fn not_found_handler(
    axum::extract::State(app): axum::extract::State<App>,
    ctx: ReqCtx,
) -> Response {
    not_found(&app, &ctx).await
}

/// A message page without workspace navigation (e.g. a refused install
/// callback). The language switcher returns to the console home.
pub async fn message(
    app: &App,
    ctx: &ReqCtx,
    status: StatusCode,
    title: String,
    body: String,
    action: Option<(String, String)>,
) -> Response {
    let mut shell = error_shell(app, ctx).await;
    shell.path = "/console".into();
    render(
        status,
        &MessagePage {
            shell,
            title,
            body,
            action,
        },
    )
}

/// The 403 page for what test accounts may not do (staging-e2e-session
/// D5): binding identities, two-step verification, redeeming invites.
pub async fn test_account_refused(app: &App, ctx: &ReqCtx) -> Response {
    let tr = ctx.tr;
    message(
        app,
        ctx,
        StatusCode::FORBIDDEN,
        tr.t("test-account-refused-title"),
        tr.t("test-account-refused-body"),
        Some((tr.t("common-back"), "/console".into())),
    )
    .await
}

/// Whether the request's signed-in account is a test account.
pub fn is_test_session(ctx: &ReqCtx) -> bool {
    ctx.session()
        .is_some_and(|s| agents_store::is_test_person(&s.user_id))
}

/// The 400 page for failed CSRF / Origin checks.
pub async fn csrf_failure(app: &App, ctx: &ReqCtx) -> Response {
    let tr = ctx.tr;
    let mut shell = error_shell(app, ctx).await;
    shell.path = "/console".into();
    render(
        StatusCode::BAD_REQUEST,
        &MessagePage {
            shell,
            title: tr.t("error-csrf-title"),
            body: tr.t("error-csrf-body"),
            action: Some((tr.t("error-404-action"), "/console".into())),
        },
    )
}

/// The 429 page of the per-session rate limit (security-hardening D3),
/// with `Retry-After`. Nothing was changed.
pub async fn rate_limited(app: &App, ctx: &ReqCtx, retry_after: std::time::Duration) -> Response {
    let tr = ctx.tr;
    let mut shell = error_shell(app, ctx).await;
    shell.path = "/console".into();
    let mut resp = render(
        StatusCode::TOO_MANY_REQUESTS,
        &MessagePage {
            shell,
            title: tr.t("error-rate-limited-title"),
            body: tr.t("error-rate-limited"),
            action: Some((tr.t("error-404-action"), "/console".into())),
        },
    );
    let secs = agents_core::rate_limit::retry_after_secs(retry_after);
    resp.headers_mut().insert(
        axum::http::header::RETRY_AFTER,
        axum::http::HeaderValue::from(secs),
    );
    resp
}

/// The 500 page with a request id that is also logged.
pub async fn internal_error(
    app: &App,
    ctx: &ReqCtx,
    error: &(dyn std::fmt::Display + Send + Sync),
) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    let error = error.to_string();
    tracing::error!(%request_id, %error, "console request failed");
    let tr = ctx.tr;
    let shell = error_shell(app, ctx).await;
    render(
        StatusCode::INTERNAL_SERVER_ERROR,
        &MessagePage {
            shell,
            title: tr.t("error-500-title"),
            body: tr.t1("error-500-body", "requestId", &request_id),
            action: Some((tr.t("error-404-action"), "/console".into())),
        },
    )
}

/// Formats micro-dollars as `$1,234.56` (cents rounded half up; amounts
/// above zero but below a cent as `< $0.01`).
pub fn usd(micros: u64) -> String {
    if micros > 0 && micros < 5_000 {
        return "< $0.01".into();
    }
    let cents = (micros + 5_000) / 10_000;
    let dollars = cents / 100;
    let digits = dollars.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("${grouped}.{:02}", cents % 100)
}

/// An integer with thousands separators (`1,204,331`).
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A token count abbreviated to at most one decimal (`1.2M`, `210K`, `410`).
pub fn compact(n: u64) -> String {
    fn scaled(n: u64, unit: u64, suffix: &str) -> String {
        // One decimal below 100 units, none above (`1.2M`, `210K`).
        let tenths = (u128::from(n) * 10 + u128::from(unit) / 2) / u128::from(unit);
        if tenths >= 1000 {
            let whole = (u128::from(n) + u128::from(unit) / 2) / u128::from(unit);
            format!("{whole}{suffix}")
        } else if tenths % 10 == 0 {
            format!("{}{suffix}", tenths / 10)
        } else {
            format!("{}.{}{suffix}", tenths / 10, tenths % 10)
        }
    }
    match n {
        0..1_000 => n.to_string(),
        1_000..999_500 => scaled(n, 1_000, "K"),
        999_500..999_500_000 => scaled(n, 1_000_000, "M"),
        _ => scaled(n, 1_000_000_000, "B"),
    }
}

/// UTC ISO date.
pub fn date(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usd_formatting() {
        assert_eq!(usd(0), "$0.00");
        assert_eq!(usd(4_999), "< $0.01");
        assert_eq!(usd(5_000), "$0.01");
        assert_eq!(usd(37_420_000), "$37.42");
        assert_eq!(usd(1_234_567_890_000), "$1,234,567.89");
        assert_eq!(usd(50_000_000), "$50.00");
    }

    #[test]
    fn number_formatting() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(1_204_331), "1,204,331");
        assert_eq!(compact(410), "410");
        assert_eq!(compact(2_104), "2.1K");
        assert_eq!(compact(210_448), "210K");
        assert_eq!(compact(90_000), "90K");
        assert_eq!(compact(1_204_331), "1.2M");
        assert_eq!(compact(999_999), "1M");
        assert_eq!(compact(999_499), "999K");
        assert_eq!(compact(3_000_000_000), "3B");
    }

    #[test]
    fn initials_of_names() {
        assert_eq!(initials("Mei Chen"), "MC");
        assert_eq!(initials("ken"), "K");
        assert_eq!(initials("  "), "?");
        assert_eq!(initials("A B C"), "AC");
    }
}

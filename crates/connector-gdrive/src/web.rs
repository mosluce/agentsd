//! Public pages: OAuth start and callback, the Picker page and the endpoint
//! the Picker posts the selected files to (design D8).
//!
//! Flow: console "Connect Google Drive" → signed link → [`CONNECT_PATH`]
//! (verifies the signed link, redirects to Google with PKCE) →
//! [`CALLBACK_PATH`] (exchanges the code, stores the encrypted refresh token
//! for the link's agent) → [`PICKER_PATH`] (Picker with a short-lived access
//! token) → POST [`PICKER_FILES_PATH`]. The console's "Add files" links go
//! straight to [`PICKER_PATH`]. A link's `return_to` (a console page) is
//! where the flow ends, with the outcome in `?google=` (connectors-to-console
//! D3).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use agents_core::{AgentKey, TenantId};
use agents_store::{AgentStore, DriveFileSource};
use agents_store::{EventDetail, GoogleService, NewSecurityEvent, SecurityEventKind};
use agents_web::ClientIp;
use agents_web::LinkPayload;
use agents_web::signed_link::{self, LinkError};
use axum::Extension;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use serde_json::json;

use crate::Inner;
use crate::settings::{CONNECTOR_ID, DRIVE_FILE_SCOPE};
use crate::tokens::TokenError;
use agents_google_oauth::{PendingAuthorization, pkce_pair};

pub const CONNECT_PATH: &str = "/drive/connect";
pub const CALLBACK_PATH: &str = "/drive/callback";
pub const PICKER_PATH: &str = "/drive/picker";
pub const PICKER_FILES_PATH: &str = "/drive/picker/files";

pub(crate) const PURPOSE_CONNECT: &str = "gdrive-connect";
pub(crate) const PURPOSE_PICK: &str = "gdrive-pick";

const STATE_COOKIE: &str = "gdrive_oauth_state";
const MAX_PICKED_FILES: usize = 500;

pub(crate) fn router(inner: Arc<Inner>) -> Router {
    Router::new()
        .route(CONNECT_PATH, get(connect))
        .route(CALLBACK_PATH, get(callback))
        .route(PICKER_PATH, get(picker))
        .route(PICKER_FILES_PATH, post(picker_files))
        .with_state(inner)
}

#[derive(Deserialize)]
struct LinkQuery {
    #[serde(default)]
    t: String,
}

/// Verify a signed link for `purpose`, then that its agent belongs to the
/// link's tenant and has the connector enabled; the error is a user-facing
/// reason. Returns the agent's own store.
async fn verify_link(
    inner: &Inner,
    token: &str,
    purpose: &str,
) -> Result<(LinkPayload, AgentStore), &'static str> {
    let payload = signed_link::verify(token, inner.settings.link_key(), SystemTime::now())
        .map_err(|e| match e {
            LinkError::Expired => "This link has expired.",
            LinkError::Malformed | LinkError::BadSignature => "This link is not valid.",
        })?;
    if payload.purpose != purpose {
        return Err("This link is not valid here.");
    }
    let agent = resolve_agent(inner, payload.tenant_id, payload.agent_key).await?;
    Ok((payload, agent))
}

/// The agent `key` of `tenant` (never an agent of another tenant), if the
/// `gdrive` connector is enabled for it.
async fn resolve_agent(
    inner: &Inner,
    tenant: TenantId,
    key: AgentKey,
) -> Result<AgentStore, &'static str> {
    const INTERNAL: &str = "Something went wrong. Please try again later.";
    let tenant_store = inner.store.tenant(tenant);
    let record = tenant_store
        .agent_record(key)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "store error while resolving link agent");
            INTERNAL
        })?
        .ok_or("This link is not valid.")?;
    if !record
        .definition
        .connectors
        .iter()
        .any(|c| c == CONNECTOR_ID)
    {
        return Err("Google Drive is not enabled for this agent.");
    }
    inner
        .agent_store(tenant, key)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "store error while resolving link agent");
            INTERNAL
        })?
        .ok_or("This link is not valid.")
}

fn invalid_link_page(why: &str) -> Response {
    page(
        StatusCode::FORBIDDEN,
        "Link invalid",
        &format!("{why} {RESTART}"),
    )
}

/// How to start over; never mentions Discord commands or URLs.
const RESTART: &str = "Open the agent's Google services page in the web console and start again.";

/// Redirect to the console page `return_to` with `result`.
fn back_to_console(return_to: &str, result: &str) -> Response {
    no_store(Redirect::to(&signed_link::with_result(return_to, result)).into_response())
}

/// Verify the connect link and redirect to Google's consent screen.
async fn connect(State(inner): State<Arc<Inner>>, Query(q): Query<LinkQuery>) -> Response {
    let link = match verify_link(&inner, &q.t, PURPOSE_CONNECT).await {
        Ok((l, _)) => l,
        Err(why) => return invalid_link_page(why),
    };
    let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let (verifier, challenge) = pkce_pair();
    let ttl = inner.pending.ttl();
    let stored = inner.pending.insert(
        state.clone(),
        PendingAuthorization {
            tenant: link.tenant_id,
            agent: link.agent_key,
            discord_user_id: link.discord_user_id,
            verifier,
            return_to: link.return_to,
            calendar_name: None,
        },
    );
    if !stored {
        return page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Try again later",
            "Too many authorizations are in progress. Please try again in a few minutes.",
        );
    }
    let url = inner.oauth.authorize_url(
        &inner.settings.redirect_uri(),
        &[DRIVE_FILE_SCOPE],
        &state,
        &challenge,
    );
    let mut resp = Redirect::to(url.as_str()).into_response();
    let cookie = state_cookie(&inner, &state, ttl);
    resp.headers_mut().insert(header::SET_COOKIE, cookie);
    no_store(resp)
}

#[derive(Deserialize)]
struct CallbackQuery {
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// Google's redirect back: exchange the code and store the credential for
/// the agent the original signed link named.
async fn callback(
    State(inner): State<Arc<Inner>>,
    client_ip: Option<Extension<ClientIp>>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let restart = RESTART;
    let Some(state) = q.state.filter(|s| !s.is_empty()) else {
        return page(StatusCode::BAD_REQUEST, "Invalid request", restart);
    };
    // The state must come back to the browser that started the flow.
    if cookie(&headers, STATE_COOKIE).as_deref() != Some(state.as_str()) {
        return page(
            StatusCode::FORBIDDEN,
            "Authorization failed",
            &format!("This authorization was started in another browser or has expired. {restart}"),
        );
    }
    let Some(pending) = inner.pending.take(&state) else {
        return page(
            StatusCode::FORBIDDEN,
            "Authorization expired",
            &format!("This authorization has expired or was already used. {restart}"),
        );
    };
    let finish = |resp: Response| clear_state_cookie(&inner, resp);
    // With a console page to return to, every failure goes back there; the
    // console explains it in the member's language.
    let return_to = pending.return_to.clone();
    let fail = |status: StatusCode, title: &str, message: &str| match &return_to {
        Some(r) => finish(back_to_console(r, signed_link::results::DRIVE_ERROR)),
        None => finish(page(status, title, message)),
    };
    if q.error.is_some() {
        return match &return_to {
            Some(r) => finish(back_to_console(r, signed_link::results::DRIVE_CANCELLED)),
            None => finish(page(
                StatusCode::OK,
                "Authorization cancelled",
                "Google Drive was not connected. You can close this page.",
            )),
        };
    }
    let Some(code) = q.code.filter(|c| !c.is_empty()) else {
        return fail(StatusCode::BAD_REQUEST, "Invalid request", restart);
    };
    // The agent must still exist in the tenant the signed link named.
    let agent = match resolve_agent(&inner, pending.tenant, pending.agent).await {
        Ok(a) => a,
        Err(why) => {
            return match &return_to {
                Some(r) => finish(back_to_console(r, signed_link::results::DRIVE_ERROR)),
                None => finish(invalid_link_page(why)),
            };
        }
    };
    let tokens = match inner
        .oauth
        .exchange_code(&code, &pending.verifier, &inner.settings.redirect_uri())
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(agent = %agent.key(), error = %e, "Google code exchange failed");
            return fail(
                StatusCode::BAD_GATEWAY,
                "Authorization failed",
                &format!("Google did not accept the authorization. {restart}"),
            );
        }
    };
    if !tokens.scopes.is_empty() && !tokens.scopes.iter().any(|s| s == DRIVE_FILE_SCOPE) {
        return fail(
            StatusCode::FORBIDDEN,
            "Drive access not granted",
            &format!("Access to Google Drive files was not granted. {restart}"),
        );
    }
    let Some(refresh_token) = tokens.refresh_token else {
        return fail(
            StatusCode::BAD_GATEWAY,
            "Authorization failed",
            &format!("Google did not return a long-lived authorization. {restart}"),
        );
    };
    let scopes = if tokens.scopes.is_empty() {
        vec![DRIVE_FILE_SCOPE.to_owned()]
    } else {
        tokens.scopes
    };
    if let Err(e) = agent
        .save_drive_credential(&inner.settings.master_key, &refresh_token, &scopes)
        .await
    {
        tracing::error!(agent = %agent.key(), error = %e, "cannot save Drive credential");
        return fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Authorization failed",
            "The authorization could not be saved. Please try again later.",
        );
    }
    inner
        .tokens
        .put(&agent, tokens.access_token, tokens.expires_in)
        .await;
    tracing::info!(agent = %agent.key(), user = %pending.discord_user_id, "Google Drive connected");
    if let Some(log) = inner.security_log.get() {
        log.record(
            NewSecurityEvent::new(SecurityEventKind::GoogleConnected)
                .tenant(pending.tenant)
                .actor(pending.discord_user_id.clone())
                .ip(client_ip.map(|Extension(ip)| ip.0))
                .detail(EventDetail {
                    google_service: Some(GoogleService::Drive),
                    agent: Some(agent.slug().to_string()),
                    ..EventDetail::default()
                }),
        );
    }

    let mut session = LinkPayload::new(
        pending.tenant,
        pending.agent,
        pending.discord_user_id,
        PURPOSE_PICK,
        SystemTime::now(),
        inner.settings.link_ttl,
    );
    // Already validated when the connect link was verified.
    session.return_to = return_to;
    let mut picker = inner.settings.public(PICKER_PATH);
    picker
        .query_pairs_mut()
        .append_pair("t", &signed_link::sign(&session, inner.settings.link_key()));
    finish(no_store(Redirect::to(picker.as_str()).into_response()))
}

/// The Picker page, authorised by a `gdrive-pick` signed session.
async fn picker(State(inner): State<Arc<Inner>>, Query(q): Query<LinkQuery>) -> Response {
    let (link, agent) = match verify_link(&inner, &q.t, PURPOSE_PICK).await {
        Ok(v) => v,
        Err(why) => return invalid_link_page(why),
    };
    let token = match inner.access_token(&agent).await {
        Ok(t) => t,
        Err(e @ (TokenError::NotConnected | TokenError::Reauthorize)) => {
            return page(
                StatusCode::CONFLICT,
                "Reconnect Google Drive",
                &format!("{e}. {RESTART}"),
            );
        }
        Err(TokenError::Other(m)) => {
            tracing::warn!(agent = %agent.key(), error = %m, "cannot mint access token for Picker");
            return page(
                StatusCode::BAD_GATEWAY,
                "Google unavailable",
                "Could not reach Google. Please try again later.",
            );
        }
    };
    let s = &inner.settings;
    let config = json!({
        "developerKey": s.api_key,
        "appId": s.project_number,
        "oauthToken": token.expose(),
        "session": q.t,
        "postUrl": s.public(PICKER_FILES_PATH).as_str(),
        // Where "Back to the console" leads, per outcome (none for links
        // issued without a console page).
        "backDone": link.return_to.as_deref().map(|r| signed_link::with_result(r, signed_link::results::DRIVE_FILES_ADDED)),
        "backCancel": link.return_to.as_deref().map(|r| signed_link::with_result(r, signed_link::results::DRIVE_CONNECTED)),
    });
    let mut resp = no_store(Html(picker_html(agent.slug().as_str(), &config)).into_response());
    // The Picker API key is restricted to the platform's website (HTTP
    // referrer, docs/google-drive-setup.md step 4). With `no-referrer`
    // Google sees no referrer and rejects the key ("The API developer key
    // is invalid"). `strict-origin` sends only the origin
    // (`https://<public host>/`), never this page's path or the signed
    // link token in its query, and nothing at all over plain HTTP.
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin"),
    );
    resp
}

#[derive(Deserialize)]
struct PickedBody {
    t: String,
    files: Vec<PickedFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PickedFile {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mime_type: String,
}

fn valid_file_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Add the files selected in the Picker to the session agent's allow-list.
/// Existing entries are kept.
async fn picker_files(State(inner): State<Arc<Inner>>, Json(body): Json<PickedBody>) -> Response {
    let link = match signed_link::verify(&body.t, inner.settings.link_key(), SystemTime::now()) {
        Ok(l) if l.purpose == PURPOSE_PICK => l,
        Ok(_) | Err(LinkError::Malformed | LinkError::BadSignature) => {
            return json_error(StatusCode::FORBIDDEN, "invalid session");
        }
        Err(LinkError::Expired) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "session expired; open the agent's Google services page in the web console again",
            );
        }
    };
    let agent = match resolve_agent(&inner, link.tenant_id, link.agent_key).await {
        Ok(a) => a,
        Err(_) => return json_error(StatusCode::FORBIDDEN, "invalid session"),
    };
    if body.files.is_empty() || body.files.len() > MAX_PICKED_FILES {
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!("select between 1 and {MAX_PICKED_FILES} files"),
        );
    }
    if let Some(bad) = body.files.iter().find(|f| !valid_file_id(&f.id)) {
        let shown: String = bad.id.chars().take(64).collect();
        return json_error(
            StatusCode::BAD_REQUEST,
            &format!("invalid file id {shown:?}"),
        );
    }
    match agent.has_drive_credential().await {
        Ok(true) => {}
        Ok(false) => {
            return json_error(
                StatusCode::CONFLICT,
                "Google Drive is not connected for this agent; connect it on the agent's Google services page in the web console",
            );
        }
        Err(e) => {
            tracing::error!(agent = %agent.key(), error = %e, "store error");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    }
    for f in &body.files {
        let name: String = f.name.chars().take(1024).collect();
        let mime: String = f.mime_type.chars().take(255).collect();
        if let Err(e) = agent
            .add_drive_file(&f.id, &name, &mime, DriveFileSource::Picked)
            .await
        {
            tracing::error!(agent = %agent.key(), error = %e, "cannot add picked file");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    }
    tracing::info!(agent = %agent.key(), user = %link.discord_user_id, count = body.files.len(), "Drive files picked");
    Json(json!({ "added": body.files.len() })).into_response()
}

// ---- helpers -------------------------------------------------------------

fn no_store(mut resp: Response) -> Response {
    let h = resp.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

fn page(status: StatusCode, title: &str, message: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{t}</title><style>{STYLE}</style></head>\
         <body><h1>{t}</h1><p>{m}</p></body></html>",
        t = escape_html(title),
        m = escape_html(message),
    );
    no_store((status, Html(html)).into_response())
}

fn cookie_attrs(inner: &Inner) -> &'static str {
    if inner.settings.public_url.scheme() == "https" {
        "; Path=/drive; HttpOnly; SameSite=Lax; Secure"
    } else {
        "; Path=/drive; HttpOnly; SameSite=Lax"
    }
}

fn state_cookie(inner: &Inner, state: &str, ttl: Duration) -> HeaderValue {
    HeaderValue::from_str(&format!(
        "{STATE_COOKIE}={state}; Max-Age={}{}",
        ttl.as_secs(),
        cookie_attrs(inner)
    ))
    .expect("cookie value is ASCII")
}

fn clear_state_cookie(inner: &Inner, mut resp: Response) -> Response {
    let value = HeaderValue::from_str(&format!(
        "{STATE_COOKIE}=; Max-Age=0{}",
        cookie_attrs(inner)
    ))
    .expect("cookie value is ASCII");
    resp.headers_mut().append(header::SET_COOKIE, value);
    resp
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// JSON safe to embed inside a `<script>` element.
fn script_json(v: &serde_json::Value) -> String {
    v.to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

const STYLE: &str = "body{font-family:system-ui,sans-serif;max-width:40rem;margin:3rem auto;\
                     padding:0 1rem;line-height:1.5}button{font-size:1rem;padding:.5rem 1rem}";

fn picker_html(agent: &str, config: &serde_json::Value) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Choose Google Drive files or folders</title>
<style>{STYLE}</style>
</head>
<body>
<h1>Choose files or folders for agent {agent}</h1>
<p id="status">Loading Google Picker…</p>
<button id="open" hidden>Choose files or folders</button>
<p><a id="back" hidden>Back to the console</a></p>
<script type="application/json" id="cfg">{config}</script>
<script>
(function () {{
  var cfg = JSON.parse(document.getElementById("cfg").textContent);
  var status = document.getElementById("status");
  var btn = document.getElementById("open");
  function say(t) {{ status.textContent = t; }}
  var back = document.getElementById("back");
  function offerBack(url) {{
    if (!url) return;
    back.href = url;
    back.hidden = false;
  }}
  function show() {{
    // One tab per place, each browsable folder by folder and each letting a
    // folder be picked (a single flat DOCS view mixes every folder).
    function docs(label) {{
      return new google.picker.DocsView(google.picker.ViewId.DOCS)
        .setIncludeFolders(true)
        .setSelectFolderEnabled(true)
        .setLabel(label);
    }}
    new google.picker.PickerBuilder()
      .addView(docs("My Drive").setParent("root"))
      .addView(docs("Shared with me").setOwnedByMe(false))
      .addView(docs("Shared drives").setEnableDrives(true))
      .enableFeature(google.picker.Feature.MULTISELECT_ENABLED)
      .setOAuthToken(cfg.oauthToken)
      .setDeveloperKey(cfg.developerKey)
      .setAppId(cfg.appId)
      .setCallback(onPicked)
      .build()
      .setVisible(true);
  }}
  function onPicked(data) {{
    var action = data[google.picker.Response.ACTION];
    if (action === google.picker.Action.CANCEL) {{
      say(cfg.backCancel
        ? "Nothing was selected. You can choose again or go back to the console."
        : "Nothing was selected. You can choose again or close this page.");
      offerBack(cfg.backCancel);
      btn.hidden = false;
      return;
    }}
    if (action !== google.picker.Action.PICKED) return;
    var files = data[google.picker.Response.DOCUMENTS].map(function (d) {{
      return {{
        id: d[google.picker.Document.ID],
        name: d[google.picker.Document.NAME],
        mimeType: d[google.picker.Document.MIME_TYPE]
      }};
    }});
    say("Saving…");
    fetch(cfg.postUrl, {{
      method: "POST",
      headers: {{ "Content-Type": "application/json" }},
      body: JSON.stringify({{ t: cfg.session, files: files }})
    }}).then(function (r) {{
      return r.json().catch(function () {{ return {{}}; }}).then(function (b) {{
        if (!r.ok) throw new Error(b.error || ("HTTP " + r.status));
        say(cfg.backDone
          ? "Done: " + files.length + " item(s) added. You can go back to the console."
          : "Done: " + files.length + " item(s) added. You can close this page.");
        offerBack(cfg.backDone);
        btn.textContent = "Add more files or folders";
        btn.hidden = false;
      }});
    }}).catch(function (e) {{
      say("Saving failed: " + e.message);
      btn.hidden = false;
    }});
  }}
  btn.addEventListener("click", show);
  window.onGapiLoad = function () {{
    gapi.load("picker", {{ callback: function () {{
      say("Choose the files or folders this agent may access. Choosing a folder lets the agent save new files into it; it does not let the agent read the files already in it.");
      show();
    }} }});
  }};
}})();
</script>
<script src="https://apis.google.com/js/api.js" async defer onload="onGapiLoad()"></script>
</body>
</html>
"#,
        agent = escape_html(agent),
        config = script_json(config),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_json_cannot_close_the_script_element() {
        let s = script_json(&json!({ "x": "</script><b>&" }));
        assert!(
            !s.contains('<') && !s.contains('>') && !s.contains('&'),
            "{s}"
        );
        let back: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back["x"], "</script><b>&");
    }

    #[test]
    fn file_id_validation() {
        assert!(valid_file_id("1AbC_d-9"));
        for bad in ["", "a/b", "a b", "a?x", &"x".repeat(257)] {
            assert!(!valid_file_id(bad), "{bad}");
        }
    }

    #[test]
    fn cookie_lookup() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; gdrive_oauth_state=xyz; b=2"),
        );
        assert_eq!(cookie(&h, STATE_COOKIE).as_deref(), Some("xyz"));
        assert_eq!(cookie(&h, "c"), None);
    }
}

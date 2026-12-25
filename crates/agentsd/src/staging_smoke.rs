//! The staging smoke check (staging-e2e-session D7): drives a running
//! platform's console with sessions issued by `agentsd testing session`
//! and reports one PASS/FAIL line per scenario.
//!
//! Run it with `cargo run -p agentsd --example staging_smoke` (see
//! `scripts/staging-smoke.sh`). The checks use the real model, so they only
//! look at whether replies and statuses arrive, never at the reply text.
//! The HTTP and SSE helpers mirror `tests/acceptance_console_chat.rs`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use agents_web::console::security::SESSION_COOKIE;
use anyhow::{Context, anyhow, bail};
use reqwest::StatusCode;

/// The test agent the smoke check talks to (created through the console
/// when missing).
pub const SMOKE_AGENT: &str = "e2e";

/// What the smoke check needs.
#[derive(Clone)]
pub struct SmokeConfig {
    /// Where the console is reached, e.g. `http://127.0.0.1:18090`.
    pub base: String,
    /// The platform's `public_url` origin, sent as `Origin` on POSTs.
    pub origin: String,
    pub workspace: String,
    pub owner_cookie: String,
    pub admin_cookie: String,
    pub outsider_cookie: String,
    /// Longest wait for one reply.
    pub timeout: Duration,
    /// How long a message without a mention must stay unanswered.
    pub quiet_wait: Duration,
}

impl std::fmt::Debug for SmokeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmokeConfig")
            .field("base", &self.base)
            .field("origin", &self.origin)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

/// One scenario's result.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub name: &'static str,
    pub error: Option<String>,
    pub elapsed: Duration,
}

impl Outcome {
    pub fn passed(&self) -> bool {
        self.error.is_none()
    }

    /// `PASS name (1.2s)` or `FAIL name: why`.
    pub fn line(&self) -> String {
        match &self.error {
            None => format!("PASS {} ({:.1}s)", self.name, self.elapsed.as_secs_f64()),
            Some(e) => format!("FAIL {}: {e}", self.name),
        }
    }
}

// ----- HTTP ------------------------------------------------------------

struct Resp {
    status: StatusCode,
    location: String,
    body: String,
}

impl Resp {
    fn csrf(&self) -> anyhow::Result<String> {
        attr_after(&self.body, "name=\"csrf\" value=\"")
            .ok_or_else(|| anyhow!("no CSRF field on the page (status {})", self.status))
    }
}

/// The text between `marker` and the next `"`.
fn attr_after(body: &str, marker: &str) -> Option<String> {
    let s = body.find(marker)? + marker.len();
    let e = body[s..].find('"')?;
    Some(body[s..s + e].to_owned())
}

/// A console client signed in with one session cookie.
#[derive(Clone)]
struct Client {
    http: reqwest::Client,
    base: String,
    origin: String,
    cookie: String,
}

impl Client {
    fn new(cfg: &SmokeConfig, cookie: &str) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            base: cfg.base.trim_end_matches('/').to_owned(),
            origin: cfg.origin.trim_end_matches('/').to_owned(),
            cookie: format!("{SESSION_COOKIE}={cookie}"),
        })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> anyhow::Result<Resp> {
        let r = req.header("cookie", &self.cookie).send().await?;
        let status = r.status();
        let location = r
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let body = r.text().await?;
        Ok(Resp {
            status,
            location,
            body,
        })
    }

    async fn get(&self, path: &str) -> anyhow::Result<Resp> {
        self.send(self.http.get(format!("{}{path}", self.base)))
            .await
    }

    async fn post(&self, path: &str, csrf: &str, fields: &[(&str, &str)]) -> anyhow::Result<Resp> {
        let mut all = vec![("csrf", csrf)];
        all.extend_from_slice(fields);
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(all)
            .finish();
        self.send(
            self.http
                .post(format!("{}{path}", self.base))
                .header("content-type", "application/x-www-form-urlencoded")
                .header("origin", &self.origin)
                .body(body),
        )
        .await
    }

    /// GETs `page` for a CSRF token, then POSTs `fields` to `path`.
    async fn submit(
        &self,
        page: &str,
        path: &str,
        fields: &[(&str, &str)],
    ) -> anyhow::Result<Resp> {
        let csrf = self.get(page).await?.csrf()?;
        self.post(path, &csrf, fields).await
    }

    async fn events(&self, path: &str) -> anyhow::Result<Sse> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base))
            .header("cookie", &self.cookie)
            .header("accept", "text/event-stream")
            .send()
            .await?;
        if resp.status() != StatusCode::OK {
            bail!("live updates answered {}", resp.status());
        }
        Ok(Sse {
            resp,
            buf: String::new(),
        })
    }
}

// ----- SSE -------------------------------------------------------------

#[derive(Debug, Clone)]
struct Ev {
    event: String,
    data: String,
}

struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    /// The next event before `deadline`; `None` at the end of the stream
    /// or the deadline.
    async fn next(&mut self, deadline: Instant) -> Option<Ev> {
        loop {
            if let Some(end) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..end + 2).collect();
                let mut ev = Ev {
                    event: "message".into(),
                    data: String::new(),
                };
                let mut data = Vec::new();
                let mut any = false;
                for line in block.lines() {
                    if line.is_empty() || line.starts_with(':') {
                        continue;
                    }
                    any = true;
                    let (k, v) = line.split_once(':').unwrap_or((line, ""));
                    let v = v.strip_prefix(' ').unwrap_or(v);
                    match k {
                        "event" => ev.event = v.to_owned(),
                        "data" => data.push(v.to_owned()),
                        _ => {}
                    }
                }
                if any {
                    ev.data = data.join("\n");
                    return Some(ev);
                }
                continue;
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            match tokio::time::timeout(left, self.resp.chunk()).await {
                Ok(Ok(Some(bytes))) => self.buf.push_str(&String::from_utf8_lossy(&bytes)),
                _ => return None,
            }
        }
    }

    /// Waits for an `entry` event whose HTML satisfies `ok`. A platform
    /// notice (refusal, failure) ends the wait with its text.
    async fn entry_where(
        &mut self,
        deadline: Instant,
        ok: impl Fn(&str) -> bool,
    ) -> anyhow::Result<String> {
        while let Some(ev) = self.next(deadline).await {
            if ev.event != "entry" {
                continue;
            }
            if ok(&ev.data) {
                return Ok(ev.data);
            }
            if ev.data.contains("cw-msg--notice") {
                bail!("platform notice instead: {}", plain_text(&ev.data));
            }
        }
        bail!("timed out")
    }
}

fn is_reply(html: &str) -> bool {
    html.contains("cw-msg--reply")
}

/// The visible text of an HTML fragment (tags dropped), shortened.
fn plain_text(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let text = out.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(300).collect()
}

// ----- scenarios ---------------------------------------------------------

struct Ctx {
    cfg: SmokeConfig,
    owner: Client,
    admin: Client,
    outsider: Client,
    ws: String,
    /// The owner's direct-message thread (set by the first scenario).
    dm_thread: Option<String>,
    /// The session the run creates (removed at the end).
    session: Option<String>,
}

impl Ctx {
    fn deadline(&self) -> Instant {
        Instant::now() + self.cfg.timeout
    }

    async fn ensure_agent(&mut self) -> anyhow::Result<()> {
        let ws = &self.ws;
        let r = self
            .owner
            .get(&format!("{ws}/agents/{SMOKE_AGENT}"))
            .await?;
        match r.status {
            StatusCode::OK => return Ok(()),
            StatusCode::NOT_FOUND => {}
            s => bail!(
                "the agent page answered {s}; is the session valid? (run `agentsd testing session` again)"
            ),
        }
        let form = self.owner.get(&format!("{ws}/agents/new")).await?;
        let model = selected_option(&form.body)
            .ok_or_else(|| anyhow!("no preselected model on the new agent form"))?;
        let csrf = form.csrf()?;
        let r = self
            .owner
            .post(
                &format!("{ws}/agents"),
                &csrf,
                &[
                    ("name", "E2E"),
                    ("slug", SMOKE_AGENT),
                    ("model", &model),
                    (
                        "instructions",
                        "You are a test agent. Answer in one short sentence.",
                    ),
                ],
            )
            .await?;
        if r.status != StatusCode::SEE_OTHER {
            bail!(
                "creating the agent answered {}: {}",
                r.status,
                plain_text(&r.body)
            );
        }
        Ok(())
    }

    async fn direct_message(&mut self) -> anyhow::Result<()> {
        let ws = self.ws.clone();
        let page = self
            .owner
            .get(&format!("{ws}/chat/dm/{SMOKE_AGENT}"))
            .await?;
        if page.status != StatusCode::OK {
            bail!("the direct message page answered {}", page.status);
        }
        let thread = attr_after(&page.body, "data-thread=\"")
            .ok_or_else(|| anyhow!("no thread on the page"))?;
        let after = attr_after(&page.body, "data-after=\"").unwrap_or_else(|| "0".into());
        let mut live = self
            .owner
            .events(&format!("{ws}/chat/t/{thread}/events?after={after}"))
            .await?;
        let csrf = page.csrf()?;
        let r = self
            .owner
            .post(
                &format!("{ws}/chat/t/{thread}/messages"),
                &csrf,
                &[
                    ("text", "Smoke test: reply with one short sentence."),
                    ("js", "1"),
                ],
            )
            .await?;
        if r.status != StatusCode::ACCEPTED {
            bail!("sending answered {}: {}", r.status, plain_text(&r.body));
        }
        let deadline = self.deadline();
        live.entry_where(deadline, is_reply).await?;
        // The triggering message is marked done.
        loop {
            match live.next(deadline).await {
                Some(ev) if ev.event == "status" && ev.data.contains("\"done\"") => break,
                Some(ev) if ev.event == "status" && ev.data.contains("\"failed\"") => {
                    bail!("the message was marked failed")
                }
                Some(_) => {}
                None => bail!("no done status"),
            }
        }
        self.dm_thread = Some(thread);
        Ok(())
    }

    async fn create_session(&mut self) -> anyhow::Result<String> {
        let ws = &self.ws;
        let name = format!("smoke {}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S"));
        let r = self
            .owner
            .submit(
                &format!("{ws}/chat/sessions/new"),
                &format!("{ws}/chat/sessions"),
                &[("name", &name), ("agent", SMOKE_AGENT)],
            )
            .await?;
        if r.status != StatusCode::SEE_OTHER {
            bail!("creating a session answered {}", r.status);
        }
        let id = r
            .location
            .rsplit('/')
            .next()
            .filter(|s| s.starts_with("s_"))
            .ok_or_else(|| anyhow!("unexpected location {}", r.location))?
            .to_owned();
        self.session = Some(id.clone());
        Ok(id)
    }

    async fn say(&self, who: &Client, thread: &str, page: &str, text: &str) -> anyhow::Result<()> {
        let ws = &self.ws;
        let csrf = who.get(page).await?.csrf()?;
        let r = who
            .post(
                &format!("{ws}/chat/t/{thread}/messages"),
                &csrf,
                &[("text", text), ("js", "1")],
            )
            .await?;
        if r.status != StatusCode::ACCEPTED {
            bail!("sending answered {}: {}", r.status, plain_text(&r.body));
        }
        Ok(())
    }

    async fn unmentioned_message_stays_unanswered(&mut self) -> anyhow::Result<()> {
        let id = self.create_session().await?;
        let ws = self.ws.clone();
        let page = format!("{ws}/chat/s/{id}");
        let mut live = self
            .owner
            .events(&format!("{ws}/chat/t/{id}/events?after=0"))
            .await?;
        self.say(&self.owner, &id, &page, "smoke: no mention here")
            .await?;
        live.entry_where(self.deadline(), |h| h.contains("no mention here"))
            .await?;
        let quiet_until = Instant::now() + self.cfg.quiet_wait;
        while let Some(ev) = live.next(quiet_until).await {
            if ev.event == "entry" && is_reply(&ev.data) {
                bail!("the agent answered a message without a mention");
            }
            if ev.event == "status" {
                bail!("a message without a mention started a run");
            }
        }
        Ok(())
    }

    async fn mention_reaches_both_members(&mut self) -> anyhow::Result<()> {
        let id = self
            .session
            .clone()
            .ok_or_else(|| anyhow!("no session from the previous step"))?;
        let ws = self.ws.clone();
        let page = format!("{ws}/chat/s/{id}");
        let path = format!("{ws}/chat/t/{id}/events?after=0");
        let mut by_owner = self.owner.events(&path).await?;
        let mut by_admin = self.admin.events(&path).await?;
        let text = format!("@{SMOKE_AGENT} smoke: say hi");
        self.say(&self.admin, &id, &page, &text).await?;
        let deadline = self.deadline();
        by_admin
            .entry_where(deadline, |h| h.contains("smoke: say hi"))
            .await
            .context("the admin's own view")?;
        by_owner
            .entry_where(deadline, |h| h.contains("smoke: say hi"))
            .await
            .context("the owner's view of the admin's message")?;
        by_owner
            .entry_where(deadline, is_reply)
            .await
            .context("the reply")?;
        Ok(())
    }

    async fn strangers_get_404(&mut self) -> anyhow::Result<()> {
        let ws = &self.ws;
        let r = self.outsider.get(&format!("{ws}/chat")).await?;
        if r.status != StatusCode::NOT_FOUND {
            bail!("a non-member opened the Chat page: {}", r.status);
        }
        let dm = self
            .dm_thread
            .clone()
            .ok_or_else(|| anyhow!("no direct message from the first step"))?;
        let r = self.admin.get(&format!("{ws}/chat/t/{dm}/events")).await?;
        if r.status != StatusCode::NOT_FOUND {
            bail!(
                "a member opened another member's direct message: {}",
                r.status
            );
        }
        Ok(())
    }

    async fn usage_shows_console(&mut self) -> anyhow::Result<()> {
        let r = self.owner.get(&format!("{}/usage", self.ws)).await?;
        if r.status != StatusCode::OK || !r.body.contains("Console") {
            bail!("the usage page (status {}) does not list Console", r.status);
        }
        Ok(())
    }

    /// Whether the agent page has the "GitHub" tab (`[github]`
    /// configured, github-connector).
    async fn github_configured(&self) -> anyhow::Result<bool> {
        let r = self
            .owner
            .get(&format!("{}/agents/{SMOKE_AGENT}/github", self.ws))
            .await?;
        match r.status {
            StatusCode::OK => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            s => bail!("the GitHub tab answered {s}"),
        }
    }

    /// The GitHub tab is the owner's only, and the connect flow's public
    /// routes are mounted (a callback without state is refused, not 404).
    async fn github_routes(&mut self) -> anyhow::Result<()> {
        let tab = format!("{}/agents/{SMOKE_AGENT}/github", self.ws);
        let r = self.outsider.get(&tab).await?;
        if r.status != StatusCode::NOT_FOUND {
            bail!("a non-member opened the GitHub tab: {}", r.status);
        }
        let r = self.owner.get("/github/callback").await?;
        if r.status != StatusCode::BAD_REQUEST {
            bail!(
                "/github/callback without state answered {} (expected 400; is the \
                 public router mounted?)",
                r.status
            );
        }
        let r = self.owner.get("/github/connect").await?;
        if r.status == StatusCode::NOT_FOUND || r.status.is_success() {
            bail!("/github/connect without a link answered {}", r.status);
        }
        Ok(())
    }

    /// Deletes the session this run created (best effort).
    async fn clean_up(&mut self) -> anyhow::Result<()> {
        let Some(id) = self.session.take() else {
            return Ok(());
        };
        let path = format!("{}/chat/s/{id}/delete", self.ws);
        let r = self.owner.submit(&path, &path, &[]).await?;
        if r.status != StatusCode::SEE_OTHER {
            bail!("deleting the session answered {}", r.status);
        }
        Ok(())
    }
}

/// The selected `<option>`'s value on a form page.
fn selected_option(body: &str) -> Option<String> {
    let at = body.find("\" selected>")?;
    let start = body[..at].rfind("value=\"")? + "value=\"".len();
    Some(body[start..at].to_owned())
}

async fn timed<F>(name: &'static str, out: &mut Vec<Outcome>, f: F)
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let started = Instant::now();
    let error = f.await.err().map(|e| format!("{e:#}"));
    out.push(Outcome {
        name,
        error,
        elapsed: started.elapsed(),
    });
}

/// Runs every scenario in order and returns their outcomes.
pub async fn run(cfg: SmokeConfig) -> anyhow::Result<Vec<Outcome>> {
    let mut ctx = Ctx {
        owner: Client::new(&cfg, &cfg.owner_cookie)?,
        admin: Client::new(&cfg, &cfg.admin_cookie)?,
        outsider: Client::new(&cfg, &cfg.outsider_cookie)?,
        ws: format!("/console/w/{}", cfg.workspace),
        cfg,
        dm_thread: None,
        session: None,
    };
    let mut out = Vec::new();
    timed("test agent", &mut out, ctx.ensure_agent()).await;
    if !out[0].passed() {
        return Ok(out);
    }
    timed("direct message is answered", &mut out, ctx.direct_message()).await;
    timed(
        "session: no mention, no run",
        &mut out,
        ctx.unmentioned_message_stays_unanswered(),
    )
    .await;
    timed(
        "session: mention answered, both members see it",
        &mut out,
        ctx.mention_reaches_both_members(),
    )
    .await;
    timed("strangers get 404", &mut out, ctx.strangers_get_404()).await;
    timed("usage lists Console", &mut out, ctx.usage_shows_console()).await;
    match ctx.github_configured().await {
        Ok(true) => {
            timed(
                "github: tab and connect routes",
                &mut out,
                ctx.github_routes(),
            )
            .await
        }
        Ok(false) => out.push(Outcome {
            name: "github: not configured (skipped)",
            error: None,
            elapsed: Duration::ZERO,
        }),
        Err(e) => out.push(Outcome {
            name: "github: tab and connect routes",
            error: Some(format!("{e:#}")),
            elapsed: Duration::ZERO,
        }),
    }
    timed("clean up", &mut out, ctx.clean_up()).await;
    Ok(out)
}

/// The configuration from the environment (`E2E_WORKSPACE`,
/// `E2E_COOKIE_OWNER`, `E2E_COOKIE_ADMIN`, `E2E_COOKIE_OUTSIDER`) and the
/// given URLs.
pub fn config_from_env(
    base: String,
    origin: Option<String>,
    timeout: Duration,
) -> anyhow::Result<SmokeConfig> {
    let vars: BTreeMap<&str, String> = [
        "E2E_WORKSPACE",
        "E2E_COOKIE_OWNER",
        "E2E_COOKIE_ADMIN",
        "E2E_COOKIE_OUTSIDER",
    ]
    .into_iter()
    .map(|k| {
        std::env::var(k)
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| (k, v))
            .ok_or_else(|| anyhow!("{k} is not set (see `agentsd testing setup` / `session`)"))
    })
    .collect::<anyhow::Result<_>>()?;
    Ok(SmokeConfig {
        origin: origin.unwrap_or_else(|| base.clone()),
        base,
        workspace: vars["E2E_WORKSPACE"].clone(),
        owner_cookie: vars["E2E_COOKIE_OWNER"].clone(),
        admin_cookie: vars["E2E_COOKIE_ADMIN"].clone(),
        outsider_cookie: vars["E2E_COOKIE_OUTSIDER"].clone(),
        timeout,
        quiet_wait: Duration::from_secs(10),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(
            selected_option(
                r#"<option value="a">A</option><option value="m-1" selected>M</option>"#
            ),
            Some("m-1".into())
        );
        assert_eq!(
            plain_text("<li class=\"x\"><b>hi</b>  there</li>"),
            "hi there"
        );
        let o = Outcome {
            name: "x",
            error: Some("boom".into()),
            elapsed: Duration::ZERO,
        };
        assert_eq!(o.line(), "FAIL x: boom");
    }
}

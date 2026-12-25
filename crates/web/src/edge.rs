//! Edge protection applied by [`crate::WebServer`] to every public route
//! (security-hardening D1, D3, D4).
//!
//! Layers, outermost first:
//!
//! 1. **Security headers** on every response, including 404, 413, 429 and
//!    timeouts: `Strict-Transport-Security`, `X-Content-Type-Options`,
//!    `Referrer-Policy` (kept when a route set one) and a CSP with
//!    `frame-ancestors 'none'` (appended to a route's own CSP when it lacks
//!    the directive; an existing CSP is never loosened).
//! 2. **Client IP** ([`ClientIp`]): the TCP peer address, or the configured
//!    proxy header when the peer is loopback (D4).
//! 3. **Unauthenticated rate limit**: per client IP for paths under the
//!    configured prefixes (sign-in, Google connect / callback / Picker).
//!    Refused requests get a plain-text 429 with `Retry-After`; the handler
//!    never runs.
//! 4. **Request timeout**: 503 once a request takes longer than allowed.
//! 5. **Body limit**: 413 for bodies over the limit, by `Content-Length`
//!    ([`RequestBodyLimitLayer`]) or while streaming (the same layer limits
//!    the body; [`DefaultBodyLimit`] sets axum extractors to the same cap).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_core::config::{RateLimitsConfig, ServerConfig};
use agents_core::rate_limit::{Decision, Gcra, ip_key, retry_after_secs};
use agents_store::{EventDetail, NewSecurityEvent, RateLimitScope, SecurityEventKind, SecurityLog};
use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;

/// `Strict-Transport-Security` sent on every response.
pub const HSTS: &str = "max-age=31536000; includeSubDomains";
/// CSP directive every response carries.
const FRAME_ANCESTORS: &str = "frame-ancestors 'none'";

/// Monotonic clock of the edge rate limiter, injectable for tests.
pub type InstantClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The client address of a request, inserted into the request extensions by
/// the edge layer. Rate limits and security events read only this, never a
/// raw header. Handlers can extract it with `Extension<ClientIp>` or read it
/// with [`ClientIp::of`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl ClientIp {
    /// The client IP stored in `extensions`, if the edge layer ran.
    pub fn of(extensions: &axum::http::Extensions) -> Option<IpAddr> {
        extensions.get::<ClientIp>().map(|c| c.0)
    }
}

/// Settings of the public listener and its edge layers.
#[derive(Clone)]
pub struct WebSettings {
    /// Time a connection may take to send a request's headers.
    pub header_read_timeout: Duration,
    /// Time one request may take to be handled.
    pub request_timeout: Duration,
    /// Largest accepted request body.
    pub max_body_bytes: usize,
    /// Proxy header carrying the real client IP (e.g. `CF-Connecting-IP`),
    /// honoured only from a loopback peer.
    pub client_ip_header: Option<HeaderName>,
    pub rate_limits: RateLimitsConfig,
    /// Paths starting with one of these get the per-IP unauthenticated
    /// rate limit.
    pub unauth_prefixes: Vec<String>,
    /// Where rate-limit hits are recorded; `None` records nothing.
    pub security_log: Option<SecurityLog>,
    /// Clock of the rate limiter (tests advance it instead of sleeping).
    pub now: InstantClock,
}

impl Default for WebSettings {
    /// The defaults of `[server]` and `[rate_limits]`, no limited prefixes.
    fn default() -> Self {
        Self::from_config(&ServerConfig::default(), &RateLimitsConfig::default())
    }
}

impl fmt::Debug for WebSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSettings")
            .field("header_read_timeout", &self.header_read_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("client_ip_header", &self.client_ip_header)
            .field("rate_limits", &self.rate_limits)
            .field("unauth_prefixes", &self.unauth_prefixes)
            .field("security_log", &self.security_log.is_some())
            .finish_non_exhaustive()
    }
}

impl WebSettings {
    /// Settings from `[server]` and `[rate_limits]`; no rate-limited
    /// prefixes and no security log yet.
    pub fn from_config(server: &ServerConfig, rate_limits: &RateLimitsConfig) -> Self {
        let client_ip_header = server.client_ip_header.as_deref().and_then(|h| {
            HeaderName::from_bytes(h.trim().as_bytes())
                .inspect_err(|_| {
                    // Rejected by config validation; never silently trusted.
                    tracing::warn!(header = h, "invalid [server] client_ip_header ignored");
                })
                .ok()
        });
        Self {
            header_read_timeout: server.header_read_timeout(),
            request_timeout: server.request_timeout(),
            max_body_bytes: server.max_body_bytes,
            client_ip_header,
            rate_limits: rate_limits.clone(),
            unauth_prefixes: Vec::new(),
            security_log: None,
            now: Arc::new(Instant::now),
        }
    }
}

/// The client IP of a request from `peer` (security-hardening D4): the
/// value of `header` when it is configured, the peer is loopback (a local
/// reverse proxy or tunnel) and its first comma-separated value parses as
/// an IP address; the peer address otherwise.
pub fn resolve_client_ip(peer: IpAddr, headers: &HeaderMap, header: Option<&HeaderName>) -> IpAddr {
    let Some(header) = header else {
        return peer;
    };
    if !is_loopback(peer) {
        return peer;
    }
    headers
        .get(header)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .unwrap_or(peer)
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Shared state of the client-IP and rate-limit layers.
#[derive(Clone)]
struct Edge {
    client_ip_header: Option<HeaderName>,
    unauth: Arc<Gcra<IpAddr>>,
    unauth_prefixes: Arc<[String]>,
    security_log: Option<SecurityLog>,
    now: InstantClock,
}

/// Wrap `router` in the edge layers (see the module docs).
/// [`crate::WebServer::bind`] does this; tests can call it directly and
/// insert `ConnectInfo<SocketAddr>` themselves.
pub fn layers(router: Router, settings: &WebSettings) -> Router {
    let rl = &settings.rate_limits;
    let edge = Edge {
        client_ip_header: settings.client_ip_header.clone(),
        unauth: Arc::new(Gcra::new(
            rl.unauth_per_minute,
            rl.unauth_burst,
            rl.max_keys,
        )),
        unauth_prefixes: settings.unauth_prefixes.clone().into(),
        security_log: settings.security_log.clone(),
        now: settings.now.clone(),
    };
    router
        .layer(DefaultBodyLimit::max(settings.max_body_bytes))
        .layer(RequestBodyLimitLayer::new(settings.max_body_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::SERVICE_UNAVAILABLE,
            settings.request_timeout,
        ))
        .layer(middleware::from_fn_with_state(edge.clone(), unauth_limit))
        .layer(middleware::from_fn_with_state(edge, client_ip))
        .layer(middleware::from_fn(security_headers))
}

async fn client_ip(State(edge): State<Edge>, mut req: Request, next: Next) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    match peer {
        Some(peer) => {
            let ip = resolve_client_ip(peer, req.headers(), edge.client_ip_header.as_ref());
            req.extensions_mut().insert(ClientIp(ip));
        }
        None => tracing::debug!("request without a peer address: no client IP"),
    }
    next.run(req).await
}

async fn unauth_limit(State(edge): State<Edge>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if !edge
        .unauth_prefixes
        .iter()
        .any(|p| path.starts_with(p.as_str()))
    {
        return next.run(req).await;
    }
    // Without a peer address (never on the real listener) all such requests
    // share one bucket rather than going unlimited.
    let ip = ClientIp::of(req.extensions());
    let key = ip_key(ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
    match edge.unauth.check(&key, (edge.now)()) {
        Decision::Allowed => next.run(req).await,
        Decision::Limited {
            retry_after,
            first_in_window,
        } => {
            if first_in_window {
                tracing::info!(path, "unauthenticated request rate limited");
                if let Some(log) = &edge.security_log {
                    log.record(
                        NewSecurityEvent::new(SecurityEventKind::RateLimited)
                            .ip(ip)
                            .detail(EventDetail {
                                rate_limit_scope: Some(RateLimitScope::Unauth),
                                path: Some(path.to_owned()),
                                ..EventDetail::default()
                            }),
                    );
                }
            }
            too_many_requests(retry_after)
        }
    }
}

/// Plain-text 429 with `Retry-After`.
pub fn too_many_requests(retry_after: Duration) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (
                header::RETRY_AFTER,
                retry_after_secs(retry_after).to_string(),
            ),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        "Too many requests. Please wait a moment and try again.\n",
    )
        .into_response()
}

async fn security_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    apply_security_headers(resp.headers_mut());
    resp
}

/// Add the edge security headers to `headers` without loosening what a
/// route already set.
pub fn apply_security_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        HeaderValue::from_static(HSTS),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !headers.contains_key(header::REFERRER_POLICY) {
        headers.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
        );
    }
    let csp: Vec<HeaderValue> = headers
        .get_all(header::CONTENT_SECURITY_POLICY)
        .iter()
        .cloned()
        .collect();
    if csp.is_empty() {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(FRAME_ANCESTORS),
        );
        return;
    }
    // Browsers enforce every CSP header; one with frame-ancestors suffices.
    let has_frame_ancestors = csp.iter().any(|v| {
        v.to_str().is_ok_and(|v| {
            v.split(';')
                .any(|d| d.trim().to_ascii_lowercase().starts_with("frame-ancestors"))
        })
    });
    if has_frame_ancestors {
        return;
    }
    let extended = csp[0].to_str().ok().and_then(|first| {
        let first = first.trim().trim_end_matches(';').trim_end();
        let value = if first.is_empty() {
            FRAME_ANCESTORS.to_owned()
        } else {
            format!("{first}; {FRAME_ANCESTORS}")
        };
        HeaderValue::from_str(&value).ok()
    });
    match extended {
        // Extend the first value; any others stay enforced as they are.
        Some(v) => {
            headers.insert(header::CONTENT_SECURITY_POLICY, v);
            for other in csp.into_iter().skip(1) {
                headers.append(header::CONTENT_SECURITY_POLICY, other);
            }
        }
        // An unreadable CSP stays as it is; a second header adds the
        // directive (browsers enforce both).
        None => {
            headers.append(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(FRAME_ANCESTORS),
            );
        }
    }
}

#[cfg(test)]
mod tests;

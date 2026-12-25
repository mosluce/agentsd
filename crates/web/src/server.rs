//! The platform's HTTP server: one public listener (`[server] listen`,
//! usually behind a reverse proxy) serving browser-facing routes such as OAuth
//! callbacks and the Picker page. Other crates contribute routes through
//! [`PublicRouter`]. Nothing is reachable from the agents' sandbox containers.
//!
//! The accept loop is hyper-util's (security-hardening D2) rather than
//! `axum::serve`, which has no header read timeout: every connection must
//! send its request headers within `header_read_timeout` or is closed, and
//! the whole router is wrapped in the [`crate::edge`] layers. Each request
//! carries the peer address as `ConnectInfo<SocketAddr>`.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::Notify;
use tower::ServiceExt;

use crate::edge::{self, WebSettings};

#[derive(Debug, thiserror::Error)]
pub enum WebError {
    #[error("cannot bind {listener} listener on {addr}: {source}")]
    Bind {
        listener: &'static str,
        addr: String,
        source: io::Error,
    },
    #[error("{listener} listener failed: {source}")]
    Serve {
        listener: &'static str,
        source: io::Error,
    },
}

/// Builder for the public router. Other crates merge their routes in.
#[derive(Default)]
pub struct PublicRouter {
    router: Router,
}

impl PublicRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Merge another crate's routes into the public router.
    #[must_use]
    pub fn merge(mut self, routes: Router) -> Self {
        self.router = self.router.merge(routes);
        self
    }

    /// Finish the router.
    pub fn into_router(self) -> Router {
        self.router
    }
}

/// The public listener, bound and ready to serve.
pub struct WebServer {
    listener: TcpListener,
    router: Router,
    header_read_timeout: Duration,
}

impl WebServer {
    /// Bind the public listener. `public_listen` is the configured
    /// `[server] listen` value; port 0 picks a free port (see
    /// [`WebServer::public_addr`]). The routes of `public` are wrapped in
    /// the edge layers configured by `settings`.
    pub async fn bind(
        public_listen: impl ToSocketAddrs + ToString,
        public: PublicRouter,
        settings: WebSettings,
    ) -> Result<Self, WebError> {
        let addr = public_listen.to_string();
        let listener = TcpListener::bind(public_listen)
            .await
            .map_err(|source| WebError::Bind {
                listener: "public",
                addr,
                source,
            })?;
        Ok(Self {
            listener,
            router: edge::layers(public.into_router(), &settings),
            header_read_timeout: settings.header_read_timeout,
        })
    }

    pub fn public_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Serve until `shutdown` completes, then stop accepting, drain
    /// in-flight requests and return.
    pub async fn run(
        self,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), WebError> {
        if let Ok(addr) = self.listener.local_addr() {
            tracing::info!(listener = "public", %addr, "web listener started");
        }
        let mut builder = auto::Builder::new(TokioExecutor::new());
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(self.header_read_timeout);
        builder.http2().timer(TokioTimer::new());
        let builder = Arc::new(builder);
        let graceful = GracefulShutdown::new();
        let header_read_timeout = self.header_read_timeout;
        tokio::pin!(shutdown);
        loop {
            let (stream, peer) = tokio::select! {
                accepted = self.listener.accept() => match accepted {
                    Ok(v) => v,
                    Err(e) => {
                        accept_error(e).await;
                        continue;
                    }
                },
                () = &mut shutdown => break,
            };
            let router = self.router.clone();
            // Signalled by every request; the first one ends the
            // connection's initial deadline (see `drive_connection`).
            let seen = Arc::new(Notify::new());
            let service = {
                let seen = seen.clone();
                hyper::service::service_fn(move |mut req: hyper::Request<Incoming>| {
                    seen.notify_one();
                    req.extensions_mut().insert(ConnectInfo(peer));
                    router.clone().oneshot(req)
                })
            };
            let watcher = graceful.watcher();
            let builder = builder.clone();
            tokio::spawn(async move {
                let conn = watcher.watch(builder.serve_connection(TokioIo::new(stream), service));
                drive_connection(conn, seen, header_read_timeout, peer).await;
            });
        }
        drop(self.listener);
        tracing::info!(listener = "public", "web listener draining connections");
        graceful.shutdown().await;
        Ok(())
    }
}

/// Drive one connection. hyper's HTTP/1 header read timeout covers every
/// request's headers, but not the protocol detection before the first
/// request (a client that sends nothing, or a partial HTTP/2 preface), so
/// the first request must also arrive within `header_read_timeout`.
async fn drive_connection<E: std::fmt::Display>(
    conn: impl Future<Output = Result<(), E>>,
    first_request: Arc<Notify>,
    header_read_timeout: Duration,
    peer: SocketAddr,
) {
    tokio::pin!(conn);
    let result = tokio::select! {
        r = &mut conn => r,
        () = first_request.notified() => conn.await,
        () = tokio::time::sleep(header_read_timeout) => {
            tracing::debug!(%peer, "connection closed: no request within the header read timeout");
            return;
        }
    };
    if let Err(e) = result {
        tracing::debug!(%peer, error = %e, "connection ended with an error");
    }
}

/// Like `axum::serve`: per-connection errors are ignored; others (e.g. too
/// many open files) are logged and accepting pauses for a second.
async fn accept_error(e: io::Error) {
    if matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(listener = "public", error = %e, "accept error");
    tokio::time::sleep(Duration::from_secs(1)).await;
}

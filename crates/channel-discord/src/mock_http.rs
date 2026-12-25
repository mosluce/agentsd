//! A local HTTP server standing in for Discord's REST API in unit tests:
//! records every request and answers `204 No Content`, or a chosen status
//! for paths that start with a failing prefix.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri};

/// One request as the server saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    /// The `Authorization` header, if any.
    pub auth: Option<String>,
    pub body: String,
}

#[derive(Default)]
struct State {
    requests: Mutex<Vec<Request>>,
    failing: Mutex<Vec<(String, u16)>>,
}

/// A running mock server.
#[derive(Clone)]
pub(crate) struct MockDiscord {
    pub base: String,
    state: Arc<State>,
}

impl MockDiscord {
    pub async fn start() -> Self {
        let state = Arc::new(State::default());
        let s = state.clone();
        let app = Router::new().fallback(
            move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
                let s = s.clone();
                async move {
                    let path = uri.path().to_owned();
                    s.requests.lock().unwrap().push(Request {
                        method: method.to_string(),
                        path: path.clone(),
                        auth: headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                        body: String::from_utf8_lossy(&body).into_owned(),
                    });
                    let failing = s.failing.lock().unwrap().clone();
                    match failing.iter().find(|(p, _)| path.starts_with(p.as_str())) {
                        Some((_, status)) => (
                            StatusCode::from_u16(*status).unwrap(),
                            r#"{"message":"fail","code":0}"#,
                        ),
                        None => (StatusCode::NO_CONTENT, ""),
                    }
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base, state }
    }

    /// Requests whose path starts with `prefix` answer `status`.
    pub fn fail(&self, prefix: &str, status: u16) {
        self.state
            .failing
            .lock()
            .unwrap()
            .push((prefix.to_owned(), status));
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.requests.lock().unwrap().clone()
    }
}

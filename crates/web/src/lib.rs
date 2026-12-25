//! agents-web: the platform's HTTP server.
//!
//! * [`console`]: the tenant self-service web console (`/console`).
//! * [`server`]: the public listener with graceful shutdown.
//! * [`edge`]: security headers, limits and client IP for every public
//!   route.
//! * [`signed_link`]: HMAC-signed, time-limited links.

pub mod console;
pub mod edge;
pub mod server;
pub mod signed_link;

pub use edge::{ClientIp, WebSettings};
pub use server::{PublicRouter, WebError, WebServer};
pub use signed_link::{LinkError, LinkPayload};

//! Small security primitives of the console: random tokens, hashing,
//! constant-time comparison and cookie handling.
//!
//! Cookies are hand-rolled: the console sets four of them and needs exact
//! control over their attributes.

use axum::http;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Session cookie. `__Host-` requires `Secure`, `Path=/` and no `Domain`.
pub const SESSION_COOKIE: &str = "__Host-agents_session";
/// Pre-session cookie: binds the OAuth `state` to this browser and backs the
/// CSRF token of forms shown before sign-in.
pub const PRE_COOKIE: &str = "__Host-agents_pre";

/// Sign-in challenge cookie (console-totp-2fa D2): a person with 2FA who
/// completed OAuth and has not entered a code yet. Never a session.
pub const MFA_COOKIE: &str = "__Host-agents_mfa";

/// Lifetime of the pre-session cookie.
pub const PRE_COOKIE_MAX_AGE_SECS: i64 = 60 * 60;
/// Lifetime of the language cookie (one year).
pub const LANG_COOKIE_MAX_AGE_SECS: i64 = 365 * 24 * 60 * 60;

/// A random 256-bit token, base64url without padding.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// Constant-time equality (length differences return false).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// The CSRF token of forms shown without a session, derived from the
/// pre-session cookie (double-submit; the cookie itself never appears in a
/// page).
pub fn pre_session_csrf(pre_cookie: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"agents-console-csrf\0");
    h.update(pre_cookie.as_bytes());
    URL_SAFE_NO_PAD.encode(h.finalize())
}

/// Hash binding an OAuth state to the pre-session cookie.
pub fn pre_session_binding(pre_cookie: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"agents-console-oauth\0");
    h.update(pre_cookie.as_bytes());
    h.finalize().to_vec()
}

/// The OpenID Connect nonce of a LINE sign-in or binding, derived from its
/// single-use OAuth `state` (console-line-login D3): the callback receives
/// the state, so it can recompute the nonce the ID token must carry, and the
/// nonce is as single-use and browser-bound as the state.
pub fn oidc_nonce(state: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"agents-console-nonce\0");
    h.update(state.as_bytes());
    URL_SAFE_NO_PAD.encode(h.finalize())
}

/// The value of cookie `name` in the request's `Cookie` headers.
pub fn cookie<'a>(headers: &'a http::HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

/// `Set-Cookie` value for a secret, script-inaccessible cookie.
pub fn secret_cookie(name: &str, value: &str, max_age_secs: i64) -> String {
    format!("{name}={value}; Path=/; Max-Age={max_age_secs}; Secure; HttpOnly; SameSite=Lax")
}

/// `Set-Cookie` value deleting a cookie set by [`secret_cookie`].
pub fn clear_cookie(name: &str) -> String {
    format!("{name}=; Path=/; Max-Age=0; Secure; HttpOnly; SameSite=Lax")
}

/// `Set-Cookie` value of the language preference (not secret).
pub fn lang_cookie(code: &str) -> String {
    format!(
        "{}={code}; Path=/; Max-Age={LANG_COOKIE_MAX_AGE_SECS}; Secure; SameSite=Lax",
        super::i18n::LANG_COOKIE
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_and_long() {
        let a = random_token();
        assert_eq!(a.len(), 43);
        assert_ne!(a, random_token());
    }

    #[test]
    fn cookie_parsing() {
        let mut h = http::HeaderMap::new();
        h.append(http::header::COOKIE, "a=1; lang=ja".parse().unwrap());
        h.append(http::header::COOKIE, "b=2; empty=".parse().unwrap());
        assert_eq!(cookie(&h, "lang"), Some("ja"));
        assert_eq!(cookie(&h, "b"), Some("2"));
        assert_eq!(cookie(&h, "empty"), None);
        assert_eq!(cookie(&h, "c"), None);
    }

    #[test]
    fn session_cookie_attributes() {
        let c = secret_cookie(SESSION_COOKIE, "v", 10);
        for attr in ["__Host-", "Path=/", "Secure", "HttpOnly", "SameSite=Lax"] {
            assert!(c.contains(attr), "{c}");
        }
        assert!(!c.contains("Domain"));
    }

    #[test]
    fn derived_values_differ() {
        assert_ne!(pre_session_csrf("x").as_bytes(), pre_session_binding("x"));
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }
}

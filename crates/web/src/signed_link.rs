//! Time-limited signed links (e.g. the Google Drive connect link sent to a
//! Discord user).
//!
//! Token format: `base64url(payload_json) "." base64url(hmac_sha256(payload_json))`,
//! both without padding, so the token is safe in a URL path or query string.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agents_core::{AgentKey, TenantId};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// What a signed link authorizes. Compact field names keep URLs short.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPayload {
    /// Tenant of the agent. Verifiers must check that the agent really
    /// belongs to this tenant before acting on the link.
    #[serde(rename = "t")]
    pub tenant_id: TenantId,
    #[serde(rename = "a")]
    pub agent_key: AgentKey,
    #[serde(rename = "u")]
    pub discord_user_id: String,
    /// Purpose of the link, e.g. `gdrive-connect`. Verifiers must check it
    /// so a link issued for one flow cannot be replayed in another.
    #[serde(rename = "p")]
    pub purpose: String,
    /// Expiry as seconds since the Unix epoch.
    #[serde(rename = "e")]
    pub expires_at: u64,
    /// Console page to return to when the flow ends (connectors-to-console
    /// D3). Only a relative `/console/...` path is accepted (see
    /// [`valid_return_path`]); [`verify`] rejects a link carrying any other.
    #[serde(rename = "r", default, skip_serializing_if = "Option::is_none")]
    pub return_to: Option<String>,
}

/// Query parameter carrying a connector flow's outcome back to the console
/// page in [`LinkPayload::return_to`]; its values are the constants in
/// [`results`]. The console only maps known values to its own messages.
pub const RESULT_PARAM: &str = "google";

/// Outcomes a connector flow reports back to the console.
pub mod results {
    pub const DRIVE_CONNECTED: &str = "drive-connected";
    pub const DRIVE_FILES_ADDED: &str = "drive-files-added";
    pub const DRIVE_CANCELLED: &str = "drive-cancelled";
    pub const DRIVE_ERROR: &str = "drive-error";
    pub const CALENDAR_CONNECTED: &str = "calendar-connected";
    pub const CALENDAR_CANCELLED: &str = "calendar-cancelled";
    pub const CALENDAR_ERROR: &str = "calendar-error";
    pub const GITHUB_CONNECTED: &str = "github-connected";
    pub const GITHUB_CANCELLED: &str = "github-cancelled";
    /// The organization must approve the App installation first.
    pub const GITHUB_PENDING_APPROVAL: &str = "github-pending-approval";
    /// The installation ownership check failed (github-connector D2).
    pub const GITHUB_REFUSED: &str = "github-refused";
    pub const GITHUB_ERROR: &str = "github-error";
}

/// `return_to` with the outcome `result` appended as [`RESULT_PARAM`].
pub fn with_result(return_to: &str, result: &str) -> String {
    let sep = if return_to.contains('?') { '&' } else { '?' };
    format!("{return_to}{sep}{RESULT_PARAM}={result}")
}

/// Whether `path` may be used as a link's return path: a relative path
/// under `/console/` with no scheme, authority, backslash, control
/// character or `..` segment, so it can never leave this origin.
pub fn valid_return_path(path: &str) -> bool {
    path.starts_with("/console/")
        && !path.starts_with("//")
        && !path.contains("//")
        && !path.contains('\\')
        && !path.contains("://")
        && !path.chars().any(|c| c.is_control() || c.is_whitespace())
        && !path
            .split(['/', '?', '#'])
            .any(|seg| seg == ".." || seg == ".")
        && path.len() <= 512
}

impl LinkPayload {
    /// The same payload returning to `path` when the flow ends.
    ///
    /// # Panics
    /// If `path` is not a [`valid_return_path`] (a programming error: only
    /// the console builds return paths).
    pub fn returning_to(mut self, path: impl Into<String>) -> Self {
        let path = path.into();
        assert!(valid_return_path(&path), "invalid return path {path:?}");
        self.return_to = Some(path);
        self
    }

    /// Payload that expires `ttl` after `now`.
    pub fn new(
        tenant_id: TenantId,
        agent_key: AgentKey,
        discord_user_id: impl Into<String>,
        purpose: impl Into<String>,
        now: SystemTime,
        ttl: Duration,
    ) -> Self {
        Self {
            tenant_id,
            agent_key,
            discord_user_id: discord_user_id.into(),
            purpose: purpose.into(),
            expires_at: unix_secs(now).saturating_add(ttl.as_secs()),
            return_to: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    #[error("malformed link")]
    Malformed,
    #[error("invalid link signature")]
    BadSignature,
    #[error("link has expired")]
    Expired,
}

/// Sign `payload` with `key`, returning a URL-safe token.
pub fn sign(payload: &LinkPayload, key: &[u8]) -> String {
    let body = serde_json::to_vec(payload).expect("LinkPayload always serializes");
    let tag = mac(key, &body).finalize().into_bytes();
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&body),
        URL_SAFE_NO_PAD.encode(tag)
    )
}

/// Verify `token` against `key` and `now`; the signature is checked (in
/// constant time) before the payload is parsed.
pub fn verify(token: &str, key: &[u8], now: SystemTime) -> Result<LinkPayload, LinkError> {
    let (body, tag) = token.split_once('.').ok_or(LinkError::Malformed)?;
    let body = URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|_| LinkError::Malformed)?;
    let tag = URL_SAFE_NO_PAD
        .decode(tag)
        .map_err(|_| LinkError::Malformed)?;
    mac(key, &body)
        .verify_slice(&tag)
        .map_err(|_| LinkError::BadSignature)?;
    let payload: LinkPayload = serde_json::from_slice(&body).map_err(|_| LinkError::Malformed)?;
    if unix_secs(now) >= payload.expires_at {
        return Err(LinkError::Expired);
    }
    // Defense in depth: even a correctly signed link never redirects off
    // the console.
    if payload
        .return_to
        .as_deref()
        .is_some_and(|r| !valid_return_path(r))
    {
        return Err(LinkError::Malformed);
    }
    Ok(payload)
}

fn mac(key: &[u8], body: &[u8]) -> HmacSha256 {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(body);
    mac
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_core::AgentId;
    use agents_core::testing::TEST_TENANT_ID;

    const KEY: &[u8] = b"test-link-signing-key";

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn key_of(slug: &str) -> AgentKey {
        AgentKey::derive(TEST_TENANT_ID, &AgentId::new(slug).unwrap())
    }

    fn payload() -> LinkPayload {
        LinkPayload::new(
            TEST_TENANT_ID,
            key_of("agent-a"),
            "123456789",
            "gdrive-connect",
            at(1_000),
            Duration::from_secs(600),
        )
    }

    #[test]
    fn valid_link_is_accepted() {
        let p = payload();
        assert_eq!(p.expires_at, 1_600);
        let token = sign(&p, KEY);
        assert_eq!(verify(&token, KEY, at(1_000)), Ok(p.clone()));
        assert_eq!(verify(&token, KEY, at(1_599)), Ok(p));
    }

    #[test]
    fn token_is_url_safe() {
        let token = sign(&payload(), KEY);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
            "{token}"
        );
    }

    #[test]
    fn expired_link_is_rejected() {
        let token = sign(&payload(), KEY);
        assert_eq!(verify(&token, KEY, at(1_600)), Err(LinkError::Expired));
        assert_eq!(verify(&token, KEY, at(99_999)), Err(LinkError::Expired));
    }

    #[test]
    fn tampered_payload_is_rejected() {
        let token = sign(&payload(), KEY);
        let (_, tag) = token.split_once('.').unwrap();
        // Same signature, payload pointing at a different agent / longer expiry.
        let mut forged = payload();
        forged.agent_key = key_of("agent-b");
        forged.expires_at = u64::MAX;
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        let forged_token = format!("{body}.{tag}");
        assert_eq!(
            verify(&forged_token, KEY, at(1_000)),
            Err(LinkError::BadSignature)
        );
    }

    #[test]
    fn tampered_signature_is_rejected() {
        let token = sign(&payload(), KEY);
        let (body, tag) = token.split_once('.').unwrap();
        let mut tag = URL_SAFE_NO_PAD.decode(tag).unwrap();
        tag[0] ^= 1;
        let token = format!("{body}.{}", URL_SAFE_NO_PAD.encode(&tag));
        assert_eq!(verify(&token, KEY, at(1_000)), Err(LinkError::BadSignature));
        // Truncated signature.
        let token = format!("{body}.{}", URL_SAFE_NO_PAD.encode(&tag[..16]));
        assert_eq!(verify(&token, KEY, at(1_000)), Err(LinkError::BadSignature));
    }

    #[test]
    fn wrong_key_is_rejected() {
        let token = sign(&payload(), KEY);
        assert_eq!(
            verify(&token, b"other-key", at(1_000)),
            Err(LinkError::BadSignature)
        );
    }

    #[test]
    fn old_tokens_without_new_fields_still_verify() {
        // A token signed before `r`/`n` existed: exactly the old fields.
        let body = br#"{"t":"00000000-0000-4000-8000-000000000001","a":"KEY","u":"123456789","p":"gdrive-connect","e":1600}"#;
        let p = payload();
        let body = String::from_utf8_lossy(body)
            .replace(
                "00000000-0000-4000-8000-000000000001",
                &p.tenant_id.to_string(),
            )
            .replace("KEY", &p.agent_key.to_string());
        let tag = mac(KEY, body.as_bytes()).finalize().into_bytes();
        let token = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(body.as_bytes()),
            URL_SAFE_NO_PAD.encode(tag)
        );
        let got = verify(&token, KEY, at(1_000)).unwrap();
        assert_eq!(got, p);
        assert_eq!(got.return_to, None);
        // And payloads without them serialize without them.
        let json = String::from_utf8(serde_json::to_vec(&p).unwrap()).unwrap();
        assert!(!json.contains("\"r\""), "{json}");
    }

    #[test]
    fn return_path_round_trips() {
        let p = payload().returning_to("/console/w/abc/agents/writer/google");
        let token = sign(&p, KEY);
        let got = verify(&token, KEY, at(1_000)).unwrap();
        assert_eq!(
            got.return_to.as_deref(),
            Some("/console/w/abc/agents/writer/google")
        );
    }

    #[test]
    fn tampered_return_path_is_rejected() {
        let p = payload().returning_to("/console/w/abc/agents/writer/google");
        let token = sign(&p, KEY);
        let (_, tag) = token.split_once('.').unwrap();
        let mut forged = p.clone();
        forged.return_to = Some("/console/w/other".into());
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap());
        assert_eq!(
            verify(&format!("{body}.{tag}"), KEY, at(1_000)),
            Err(LinkError::BadSignature)
        );
    }

    #[test]
    fn return_path_validation() {
        for ok in [
            "/console/w/abc/agents/writer/google",
            "/console/w/abc/agents/writer/google?x=1",
        ] {
            assert!(valid_return_path(ok), "{ok}");
        }
        for bad in [
            "",
            "/",
            "console/w/abc",
            "https://evil.example/console/",
            "//evil.example/console/",
            "/console//evil.example",
            "/console/../admin",
            "/console/w/./x",
            "/console/w/\\evil",
            "/console/w/a b",
            "/console/w/a\nb",
            "/consoleX/w",
            "/other/console/",
        ] {
            assert!(!valid_return_path(bad), "{bad:?}");
        }
        // A signed link carrying an invalid path (signed by a buggy issuer)
        // is still refused.
        let mut p = payload();
        p.return_to = Some("https://evil.example/".into());
        let token = sign(&p, KEY);
        assert_eq!(verify(&token, KEY, at(1_000)), Err(LinkError::Malformed));
    }

    #[test]
    #[should_panic(expected = "invalid return path")]
    fn returning_to_refuses_invalid_paths() {
        let _ = payload().returning_to("https://evil.example/");
    }

    #[test]
    fn malformed_links_are_rejected() {
        for token in ["", "abc", "a.b.c", "!!.??", "e30"] {
            assert_eq!(
                verify(token, KEY, at(1_000)),
                Err(LinkError::Malformed),
                "{token}"
            );
        }
        // Correctly signed but not a payload.
        let body = b"{}";
        let tag = mac(KEY, body).finalize().into_bytes();
        let token = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(body),
            URL_SAFE_NO_PAD.encode(tag)
        );
        assert_eq!(verify(&token, KEY, at(1_000)), Err(LinkError::Malformed));
    }
}

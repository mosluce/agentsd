//! The GitHub App's private key and the App JWT (RS256) that authenticates
//! the platform as the App (github-connector D3).
//!
//! The JWT is short-lived (GitHub accepts at most 10 minutes): `iat` is
//! backdated 60 seconds against clock drift and `exp` is 9 minutes ahead.
//! The issuer is the App's client id (confirmed by the spike).

use std::fmt;
use std::sync::Arc;

use agents_store::SecretString;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};

/// Seconds `iat` is set in the past.
pub const JWT_BACKDATE_SECS: i64 = 60;
/// Seconds until `exp`.
pub const JWT_LIFETIME_SECS: i64 = 540;

/// The App's RSA private key. `Debug` never prints key material.
#[derive(Clone)]
pub struct AppKey {
    pair: Arc<RsaKeyPair>,
}

impl fmt::Debug for AppKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppKey(<redacted>)")
    }
}

impl AppKey {
    /// Parses the PEM GitHub hands out (`BEGIN RSA PRIVATE KEY`, PKCS#1) or
    /// a PKCS#8 `BEGIN PRIVATE KEY`. Errors describe the problem only, never
    /// the key's contents.
    pub fn from_pem(pem: &str) -> Result<Self, String> {
        let (label, der) = pem_body(pem)?;
        let pair = match label.as_str() {
            "RSA PRIVATE KEY" => RsaKeyPair::from_der(&der),
            "PRIVATE KEY" => RsaKeyPair::from_pkcs8(&der),
            other => return Err(format!("unsupported PEM type \"{other}\"")),
        }
        .map_err(|e| format!("not a usable RSA private key ({e})"))?;
        Ok(Self {
            pair: Arc::new(pair),
        })
    }

    /// The App JWT for `client_id`, issued at `now` (Unix seconds).
    pub fn app_jwt(&self, client_id: &str, now: i64) -> Result<SecretString, String> {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = serde_json::json!({
            "iat": now - JWT_BACKDATE_SECS,
            "exp": now + JWT_LIFETIME_SECS,
            "iss": client_id,
        });
        let claims = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signing_input = format!("{header}.{claims}");
        let mut signature = vec![0; self.pair.public().modulus_len()];
        self.pair
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                signing_input.as_bytes(),
                &mut signature,
            )
            .map_err(|_| "cannot sign the GitHub App JWT".to_owned())?;
        Ok(SecretString::new(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        )))
    }

    /// DER of the RSA public key (`RSAPublicKey`), for verifying in tests.
    pub fn public_key_der(&self) -> Vec<u8> {
        self.pair.public().as_ref().to_vec()
    }
}

/// The label and decoded body of the first PEM block.
fn pem_body(pem: &str) -> Result<(String, Vec<u8>), String> {
    let mut lines = pem.lines().map(str::trim).skip_while(|l| l.is_empty());
    let label = lines
        .next()
        .and_then(|l| l.strip_prefix("-----BEGIN "))
        .and_then(|l| l.strip_suffix("-----"))
        .ok_or_else(|| "not a PEM private key".to_owned())?
        .to_owned();
    let end = format!("-----END {label}-----");
    let mut body = String::new();
    let mut ended = false;
    for line in lines {
        if line == end {
            ended = true;
            break;
        }
        body.push_str(line);
    }
    if !ended {
        return Err("not a PEM private key (missing END line)".to_owned());
    }
    let der = STANDARD
        .decode(body)
        .map_err(|_| "not a PEM private key (bad base64)".to_owned())?;
    Ok((label, der))
}

#[cfg(test)]
mod tests {
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    use super::*;

    const PKCS1: &str = include_str!("../tests/fixtures/test-app-key.pem");
    const PKCS8: &str = include_str!("../tests/fixtures/test-app-key-pkcs8.pem");

    fn decode(part: &str) -> serde_json::Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
    }

    #[test]
    fn jwt_has_rs256_header_and_github_claims_and_verifies() {
        let key = AppKey::from_pem(PKCS1).unwrap();
        let jwt = key.app_jwt("Iv23liCLIENT", 1_700_000_000).unwrap();
        let parts: Vec<&str> = jwt.expose().split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            decode(parts[0]),
            serde_json::json!({"alg": "RS256", "typ": "JWT"})
        );
        assert_eq!(
            decode(parts[1]),
            serde_json::json!({"iat": 1_699_999_940, "exp": 1_700_000_540, "iss": "Iv23liCLIENT"})
        );
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public_key_der())
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .expect("signature verifies with the App's public key");
    }

    #[test]
    fn pkcs8_is_the_same_key() {
        let a = AppKey::from_pem(PKCS1).unwrap();
        let b = AppKey::from_pem(PKCS8).unwrap();
        assert_eq!(a.public_key_der(), b.public_key_der());
    }

    #[test]
    fn bad_keys_are_rejected_without_echoing_them() {
        for bad in [
            "SECRET-not-a-pem",
            "-----BEGIN RSA PRIVATE KEY-----\nSECRET!!\n-----END RSA PRIVATE KEY-----\n",
            "-----BEGIN RSA PRIVATE KEY-----\nU0VDUkVU\n-----END RSA PRIVATE KEY-----\n",
            "-----BEGIN RSA PRIVATE KEY-----\nU0VDUkVU\n",
            "-----BEGIN EC PRIVATE KEY-----\nU0VDUkVU\n-----END EC PRIVATE KEY-----\n",
        ] {
            let err = AppKey::from_pem(bad).unwrap_err();
            assert!(!err.contains("SECRET") && !err.contains("U0VD"), "{err}");
        }
        assert_eq!(
            format!("{:?}", AppKey::from_pem(PKCS1).unwrap()),
            "AppKey(<redacted>)"
        );
    }
}

//! Encryption at rest for stored credentials (AES-256-GCM).
//!
//! Each encryption uses a fresh random 96-bit nonce; the stored blob is
//! `nonce || ciphertext || tag`. Callers pass associated data (e.g. the owning
//! agent id) so a ciphertext cannot be moved to another row and still decrypt.

use std::fmt;

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    #[error("master key is not valid base64: {0}")]
    KeyEncoding(String),
    #[error("master key must decode to exactly {KEY_LEN} bytes, got {0}")]
    KeyLength(usize),
    #[error("encryption failed")]
    Encrypt,
    /// Wrong key, tampered data or mismatched associated data.
    #[error("decryption failed: wrong master key or corrupted data")]
    Decrypt,
}

/// The platform master key (`AGENTS_MASTER_KEY`). `Debug` never prints it.
#[derive(Clone)]
pub struct MasterKey {
    cipher: Aes256Gcm,
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(<redacted>)")
    }
}

impl MasterKey {
    /// Parses a standard-alphabet base64 string that must decode to exactly
    /// 32 bytes. Surrounding whitespace is ignored.
    pub fn from_base64(encoded: &str) -> Result<Self, CryptoError> {
        let bytes = STANDARD
            .decode(encoded.trim())
            .map_err(|e| CryptoError::KeyEncoding(e.to_string()))?;
        Self::from_bytes(&bytes)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        if bytes.len() != KEY_LEN {
            return Err(CryptoError::KeyLength(bytes.len()));
        }
        let cipher =
            Aes256Gcm::new_from_slice(bytes).map_err(|_| CryptoError::KeyLength(bytes.len()))?;
        Ok(Self { cipher })
    }

    /// Encrypts `plaintext`, authenticating `aad` alongside it.
    pub fn encrypt(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::fill(&mut nonce_bytes);
        let nonce = Nonce::<Aes256Gcm>::from(nonce_bytes);
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::Encrypt)?;
        let mut out = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypts a blob produced by [`MasterKey::encrypt`] with the same `aad`.
    pub fn decrypt(&self, blob: &[u8], aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if blob.len() < NONCE_LEN {
            return Err(CryptoError::Decrypt);
        }
        let (nonce_bytes, ciphertext) = blob.split_at(NONCE_LEN);
        let nonce = Nonce::<Aes256Gcm>::try_from(nonce_bytes).map_err(|_| CryptoError::Decrypt)?;
        self.cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::Decrypt)
    }
}

/// A secret string whose `Debug` output is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the secret value. Keep the result out of logs.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> MasterKey {
        MasterKey::from_base64(&STANDARD.encode([byte; KEY_LEN])).unwrap()
    }

    #[test]
    fn round_trip() {
        let k = key(1);
        let blob = k.encrypt(b"refresh-token", b"agent-a").unwrap();
        assert_eq!(k.decrypt(&blob, b"agent-a").unwrap(), b"refresh-token");
    }

    #[test]
    fn nonce_is_random_per_encryption() {
        let k = key(1);
        let a = k.encrypt(b"same", b"").unwrap();
        let b = k.encrypt(b"same", b"").unwrap();
        assert_ne!(a[..NONCE_LEN], b[..NONCE_LEN]);
        assert_ne!(a, b);
    }

    #[test]
    fn wrong_key_fails() {
        let blob = key(1).encrypt(b"secret", b"").unwrap();
        assert_eq!(key(2).decrypt(&blob, b""), Err(CryptoError::Decrypt));
    }

    #[test]
    fn wrong_aad_or_tampering_fails() {
        let k = key(1);
        let mut blob = k.encrypt(b"secret", b"agent-a").unwrap();
        assert_eq!(k.decrypt(&blob, b"agent-b"), Err(CryptoError::Decrypt));
        *blob.last_mut().unwrap() ^= 1;
        assert_eq!(k.decrypt(&blob, b"agent-a"), Err(CryptoError::Decrypt));
        assert_eq!(k.decrypt(&blob[..5], b"agent-a"), Err(CryptoError::Decrypt));
    }

    #[test]
    fn key_must_be_32_bytes_of_base64() {
        assert!(matches!(
            MasterKey::from_base64(&STANDARD.encode([0u8; 16])),
            Err(CryptoError::KeyLength(16))
        ));
        assert!(matches!(
            MasterKey::from_base64(&STANDARD.encode([0u8; 33])),
            Err(CryptoError::KeyLength(33))
        ));
        assert!(matches!(
            MasterKey::from_base64("not base64!"),
            Err(CryptoError::KeyEncoding(_))
        ));
        let padded = format!(" {}\n", STANDARD.encode([7u8; 32]));
        assert!(MasterKey::from_base64(&padded).is_ok());
    }

    #[test]
    fn debug_is_redacted() {
        assert!(!format!("{:?}", SecretString::new("tok")).contains("tok"));
        assert_eq!(format!("{:?}", key(1)), "MasterKey(<redacted>)");
    }
}

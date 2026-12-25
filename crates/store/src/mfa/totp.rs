//! RFC 6238 TOTP (console-totp-2fa D3): HMAC-SHA1, 6 digits, 30-second
//! steps, one step of skew either way. The parameters most authenticator
//! apps assume, so the otpauth URI does not need to name them.
//!
//! Hand-written on the workspace's `hmac` / `sha1` (D9): `totp-rs` would add
//! a second `hmac` / `sha1` / `digest` generation to the build.

use chrono::{DateTime, Utc};
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use subtle::ConstantTimeEq;

use crate::crypto::SecretString;

/// Length of a time step in seconds.
pub const STEP_SECS: i64 = 30;
/// Digits of a code.
pub const DIGITS: u32 = 6;
/// Steps accepted before and after the current one.
pub const SKEW: i64 = 1;
/// Random bytes of a new secret (160 bits, RFC 4226's recommendation).
pub const SECRET_BYTES: usize = 20;

/// A fresh random secret, base32 without padding (32 characters), the form
/// authenticator apps take and the form it is stored in (encrypted).
pub fn generate_secret() -> SecretString {
    let mut bytes = [0u8; SECRET_BYTES];
    rand::fill(&mut bytes);
    SecretString::new(BASE32_NOPAD.encode(&bytes))
}

/// The time step containing `at`.
pub fn step_of(at: DateTime<Utc>) -> i64 {
    at.timestamp().div_euclid(STEP_SECS)
}

/// HOTP (RFC 4226) value of `key` at `counter`, `digits` long.
fn hotp(key: &[u8], counter: u64, digits: u32) -> u32 {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[hash.len() - 1] & 0x0f);
    let bin = u32::from_be_bytes([
        hash[offset] & 0x7f,
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]);
    bin % 10u32.pow(digits)
}

fn decode_secret(secret: &SecretString) -> Option<Vec<u8>> {
    BASE32_NOPAD.decode(secret.expose().as_bytes()).ok()
}

/// The code of `secret` at time step `step`, zero-padded.
pub fn code_at(secret: &SecretString, step: i64) -> Option<String> {
    let key = decode_secret(secret)?;
    let counter = u64::try_from(step).ok()?;
    Some(format!(
        "{:0width$}",
        hotp(&key, counter, DIGITS),
        width = DIGITS as usize
    ))
}

/// The step `code` was generated for, among the steps within [`SKEW`] of
/// `at` that are later than `after` (the last step accepted for this
/// secret, so a code is never accepted twice). `None` when it matches none.
/// `code` must already be normalized (see [`super::CodeInput`]).
pub fn verify(
    secret: &SecretString,
    code: &str,
    at: DateTime<Utc>,
    after: Option<i64>,
) -> Option<i64> {
    let key = decode_secret(secret)?;
    let now = step_of(at);
    let mut matched = None;
    // Every candidate is computed and compared, so the time taken does not
    // depend on which one matched.
    for step in (now - SKEW)..=(now + SKEW) {
        if after.is_some_and(|last| step <= last) {
            continue;
        }
        let Ok(counter) = u64::try_from(step) else {
            continue;
        };
        let expected = format!(
            "{:0width$}",
            hotp(&key, counter, DIGITS),
            width = DIGITS as usize
        );
        if bool::from(expected.as_bytes().ct_eq(code.as_bytes())) && matched.is_none() {
            matched = Some(step);
        }
    }
    matched
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    /// RFC 6238 appendix B, SHA-1: the ASCII secret "12345678901234567890".
    const RFC_KEY: &[u8] = b"12345678901234567890";

    #[test]
    fn rfc6238_sha1_vectors() {
        for (t, expected) in [
            (59_i64, 94_287_082_u32),
            (1_111_111_109, 7_081_804),
            (1_111_111_111, 14_050_471),
            (1_234_567_890, 89_005_924),
            (2_000_000_000, 69_279_037),
            (20_000_000_000, 65_353_130),
        ] {
            let counter = u64::try_from(t / STEP_SECS).unwrap();
            assert_eq!(hotp(RFC_KEY, counter, 8), expected, "T = {t}");
            // The 6-digit code is the last six digits of the 8-digit one.
            assert_eq!(hotp(RFC_KEY, counter, 6), expected % 1_000_000, "T = {t}");
        }
    }

    fn rfc_secret() -> SecretString {
        SecretString::new(BASE32_NOPAD.encode(RFC_KEY))
    }

    #[test]
    fn codes_are_zero_padded() {
        // T = 1111111109 → 07081804 → 081804.
        let at = Utc.timestamp_opt(1_111_111_109, 0).unwrap();
        assert_eq!(code_at(&rfc_secret(), step_of(at)).unwrap(), "081804");
    }

    #[test]
    fn accepts_one_step_of_skew_either_way() {
        let s = rfc_secret();
        let at = Utc.timestamp_opt(1_234_567_890, 0).unwrap();
        let now = step_of(at);
        for d in [-1, 0, 1] {
            let code = code_at(&s, now + d).unwrap();
            assert_eq!(verify(&s, &code, at, None), Some(now + d), "skew {d}");
        }
        for d in [-2, 2] {
            let code = code_at(&s, now + d).unwrap();
            assert_eq!(verify(&s, &code, at, None), None, "skew {d}");
        }
    }

    #[test]
    fn window_edges_follow_the_step_boundary() {
        let s = rfc_secret();
        // Last second of a step and first second of the next.
        let end = Utc.timestamp_opt(59, 0).unwrap();
        let next = Utc.timestamp_opt(60, 0).unwrap();
        assert_eq!(step_of(end) + 1, step_of(next));
        let code = code_at(&s, step_of(end) - 1).unwrap();
        assert!(verify(&s, &code, end, None).is_some());
        assert!(verify(&s, &code, next, None).is_none());
    }

    #[test]
    fn steps_at_or_before_the_last_used_one_are_refused() {
        let s = rfc_secret();
        let at = Utc.timestamp_opt(1_234_567_890, 0).unwrap();
        let now = step_of(at);
        let code = code_at(&s, now).unwrap();
        assert_eq!(verify(&s, &code, at, Some(now - 1)), Some(now));
        assert_eq!(verify(&s, &code, at, Some(now)), None);
        let later = code_at(&s, now + 1).unwrap();
        assert_eq!(verify(&s, &later, at, Some(now)), Some(now + 1));
    }

    #[test]
    fn wrong_codes_and_bad_secrets() {
        let s = rfc_secret();
        let at = Utc.timestamp_opt(1_234_567_890, 0).unwrap();
        let good = code_at(&s, step_of(at)).unwrap();
        let wrong = format!("{:06}", (good.parse::<u32>().unwrap() + 1) % 1_000_000);
        assert_eq!(verify(&s, &wrong, at, None), None);
        assert_eq!(
            verify(&SecretString::new("not base32!"), &good, at, None),
            None
        );
    }

    #[test]
    fn generated_secrets_are_160_bit_base32() {
        let a = generate_secret();
        assert_eq!(a.expose().len(), 32);
        assert_eq!(
            BASE32_NOPAD.decode(a.expose().as_bytes()).unwrap().len(),
            20
        );
        assert_ne!(a.expose(), generate_secret().expose());
    }
}

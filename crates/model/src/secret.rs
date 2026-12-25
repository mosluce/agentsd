//! Secret handling: values that must never reach logs, errors or Debug output.

use std::fmt;

/// A credential (API key, bearer token). `Debug` is redacted and there is no
/// `Display`; the value is only read when building request headers.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

pub(crate) const REDACTED: &str = "[REDACTED]";

/// Replaces every occurrence of each non-trivial secret in `text`.
/// Defense in depth for provider error bodies that might echo a credential.
pub(crate) fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        // Very short values would redact unrelated text and are not real
        // credentials anyway.
        if s.len() >= 8 {
            out = out.replace(s, REDACTED);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_is_redacted() {
        let s = Secret::new("sk-ant-very-secret".into());
        assert_eq!(format!("{s:?}"), "[REDACTED]");
        assert_eq!(s.expose(), "sk-ant-very-secret");
    }

    #[test]
    fn scrub_replaces_secrets() {
        assert_eq!(
            scrub("bad key sk-ant-very-secret here", &["sk-ant-very-secret"]),
            "bad key [REDACTED] here"
        );
        assert_eq!(scrub("abc", &["a"]), "abc");
    }
}

//! Removes GitHub credentials from text before it reaches the model, a tool
//! result or a log (github-connector spec「GitHub 憑證只在平台」, D5).
//!
//! The platform never puts tokens into URLs or argv, so this is a second
//! line of defence for messages that echo a request back (git's stderr,
//! GitHub error bodies). It replaces:
//!
//! * GitHub token formats: `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_` and
//!   `github_pat_` followed by token characters;
//! * userinfo in URLs (`https://x-access-token:...@github.com/...` becomes
//!   `https://***@github.com/...`);
//! * the value of `Authorization` headers (`AUTHORIZATION: basic ...`,
//!   `Authorization: Bearer ...`), to the end of the line;
//! * any extra exact strings the caller knows (e.g. the tokens it used).

/// What replaces a removed credential.
pub const REDACTED: &str = "***";

const TOKEN_PREFIXES: [&str; 6] = ["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"];

/// `text` with GitHub credentials (and every non-empty `known` secret)
/// replaced by [`REDACTED`].
pub fn scrub(text: &str, known: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in known {
        if !secret.is_empty() {
            out = out.replace(secret, REDACTED);
        }
    }
    let out = scrub_authorization(&out);
    let out = scrub_url_userinfo(&out);
    scrub_token_formats(&out)
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn scrub_token_formats(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        // A token starts at the beginning or after a non-token character.
        let at_boundary = out.chars().last().is_none_or(|c| !is_token_char(c));
        if at_boundary {
            for prefix in TOKEN_PREFIXES {
                if rest.starts_with(prefix) {
                    let body: usize = rest[prefix.len()..]
                        .chars()
                        .take_while(|c| is_token_char(*c))
                        .map(char::len_utf8)
                        .sum();
                    if body >= 8 {
                        out.push_str(REDACTED);
                        rest = &rest[prefix.len() + body..];
                        continue 'outer;
                    }
                }
            }
        }
        let c = rest.chars().next().expect("non-empty");
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `scheme://user[:password]@host` becomes `scheme://***@host`.
fn scrub_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // The authority ends at the first '/', whitespace or quote.
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(REDACTED);
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// The value after `authorization:` (any case) is removed up to the end
/// of the line.
fn scrub_authorization(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = "authorization:";
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut search = 0;
    while let Some(rel) = lower[search..].find(needle) {
        let start = search + rel + needle.len();
        let end = text[start..]
            .find(['\n', '\r'])
            .map_or(text.len(), |e| start + e);
        out.push_str(&text[last..start]);
        out.push(' ');
        out.push_str(REDACTED);
        last = end;
        search = end;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_formats_are_removed() {
        for t in [
            "ghs_AbCdEf0123456789xyzXYZ",
            "ghu_16C7e42F292c6912E7710c838347Ae178B4a",
            "ghr_1B4a2e77838347a7E420ce178F2E7c6912E169246c34E1ccbF66C46812d16D5B1A9Dc86A1498",
            "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "gho_16C7e42F292c6912E7710c838347Ae178B4a",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
        ] {
            let s = scrub(&format!("token {t}, done"), &[]);
            assert_eq!(s, "token ***, done");
        }
    }

    #[test]
    fn words_that_only_look_like_prefixes_stay() {
        let text = "ghost_town ghs_short xghs_AbCdEf0123456789 sighs_and";
        assert_eq!(scrub(text, &[]), text);
    }

    #[test]
    fn url_userinfo_is_removed() {
        let text = "fatal: unable to access 'https://x-access-token:abc.def-123@github.com/acme/r.git/': 403";
        assert_eq!(
            scrub(text, &[]),
            "fatal: unable to access 'https://***@github.com/acme/r.git/': 403"
        );
        let plain = "see https://github.com/acme/r and http://example.com:8080/x";
        assert_eq!(scrub(plain, &[]), plain);
    }

    #[test]
    fn authorization_headers_are_removed() {
        let text = "http.extraheader=AUTHORIZATION: basic eC1hY2Nlc3MtdG9rZW46c2VjcmV0\nnext line";
        assert_eq!(
            scrub(text, &[]),
            "http.extraheader=AUTHORIZATION: ***\nnext line"
        );
        assert_eq!(
            scrub("> Authorization: Bearer abc.def.ghi", &[]),
            "> Authorization: ***"
        );
    }

    #[test]
    fn known_secrets_are_removed_and_multibyte_text_survives() {
        let s = scrub(
            "推送失敗：opaque-secret-value 無法使用",
            &["opaque-secret-value", ""],
        );
        assert_eq!(s, "推送失敗：*** 無法使用");
        assert_eq!(
            scrub("中文 ghs_AbCdEf0123456789 結束", &[]),
            "中文 *** 結束"
        );
    }
}

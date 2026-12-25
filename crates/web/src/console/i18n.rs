//! Console localization (multi-tenancy design D12).
//!
//! The copy lives in `crates/web/locales/<lang>/console.ftl` (Fluent) and is
//! embedded into the binary at compile time. The language of a request is
//! chosen by [`Lang::negotiate`]: the `lang` cookie (set by the language
//! switcher), then `Accept-Language` by weight, then English.
//!
//! Templates translate through [`Tr`]; form errors are carried as
//! [`Message`]s (key plus arguments) and translated only at render time.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Display;
use std::sync::LazyLock;

use fluent_templates::Loader;
use fluent_templates::fluent_bundle::FluentValue;
use serde::{Deserialize, Serialize};
use unic_langid::LanguageIdentifier;

fluent_templates::static_loader! {
    static LOCALES = {
        locales: "./locales",
        fallback_language: "en",
        // Plain text output: the console renders strings into HTML itself,
        // and Unicode isolation marks would end up in attribute values.
        customise: |bundle| bundle.set_use_isolating(false),
    };
}

/// Name of the language preference cookie.
pub const LANG_COOKIE: &str = "lang";

/// A supported console language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    ZhHant,
    Ja,
}

static LANG_IDS: LazyLock<[LanguageIdentifier; 3]> = LazyLock::new(|| {
    [
        "en".parse().expect("valid language id"),
        "zh-Hant".parse().expect("valid language id"),
        "ja".parse().expect("valid language id"),
    ]
});

impl Lang {
    pub const ALL: [Lang; 3] = [Lang::En, Lang::ZhHant, Lang::Ja];

    /// The BCP 47 tag used in cookies, forms and `<html lang>`.
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhHant => "zh-Hant",
            Self::Ja => "ja",
        }
    }

    /// The language's name in itself (language switcher).
    pub fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhHant => "繁體中文",
            Self::Ja => "日本語",
        }
    }

    /// Parses one of the supported codes exactly (case-insensitive), as sent
    /// by the language switcher or stored in the cookie.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|l| l.code().eq_ignore_ascii_case(code.trim()))
    }

    fn langid(self) -> &'static LanguageIdentifier {
        let i = match self {
            Self::En => 0,
            Self::ZhHant => 1,
            Self::Ja => 2,
        };
        &LANG_IDS[i]
    }

    /// Maps one language tag to a supported language by its primary subtag;
    /// every Chinese variant maps to Traditional Chinese.
    fn from_tag(tag: &str) -> Option<Self> {
        let primary = tag.split(['-', '_']).next()?.trim().to_ascii_lowercase();
        match primary.as_str() {
            "en" => Some(Self::En),
            "zh" => Some(Self::ZhHant),
            "ja" => Some(Self::Ja),
            _ => None,
        }
    }

    /// The first supported language of an `Accept-Language` header, by
    /// descending weight (ties keep header order). Entries with `q=0` or an
    /// unparsable weight are ignored.
    pub fn from_accept_language(header: &str) -> Option<Self> {
        let mut entries: Vec<(f32, usize, &str)> = Vec::new();
        for (i, part) in header.split(',').enumerate() {
            let mut fields = part.split(';');
            let tag = fields.next().unwrap_or("").trim();
            if tag.is_empty() {
                continue;
            }
            let mut q = 1.0f32;
            let mut valid = true;
            for param in fields {
                let param = param.trim();
                if let Some(v) = param
                    .strip_prefix("q=")
                    .or_else(|| param.strip_prefix("Q="))
                {
                    match v.trim().parse::<f32>() {
                        Ok(v) if (0.0..=1.0).contains(&v) => q = v,
                        _ => valid = false,
                    }
                }
            }
            if valid && q > 0.0 {
                entries.push((q, i, tag));
            }
        }
        entries.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        entries
            .into_iter()
            .find_map(|(_, _, tag)| Self::from_tag(tag))
    }

    /// The request language: the cookie, then `Accept-Language`, then English.
    pub fn negotiate(cookie: Option<&str>, accept_language: Option<&str>) -> Self {
        cookie
            .and_then(Self::from_code)
            .or_else(|| accept_language.and_then(Self::from_accept_language))
            .unwrap_or(Self::En)
    }
}

/// An argument of a [`Message`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Arg {
    /// A number (counts; selects plural forms).
    Num(i64),
    /// Pre-formatted text (names, amounts, dates).
    Text(String),
}

/// A translatable message: a Fluent key plus arguments. Errors and flash
/// messages are kept in this form and translated at render time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub key: String,
    #[serde(default)]
    pub args: Vec<(String, Arg)>,
}

impl Message {
    pub fn new(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            args: Vec::new(),
        }
    }

    #[must_use]
    pub fn text(mut self, name: &str, value: impl Display) -> Self {
        self.args
            .push((name.to_owned(), Arg::Text(value.to_string())));
        self
    }

    #[must_use]
    pub fn num(mut self, name: &str, value: i64) -> Self {
        self.args.push((name.to_owned(), Arg::Num(value)));
        self
    }
}

/// Translator bound to the request language; templates call its methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tr {
    pub lang: Lang,
}

type Args = HashMap<Cow<'static, str>, FluentValue<'static>>;

impl Tr {
    pub fn new(lang: Lang) -> Self {
        Self { lang }
    }

    /// `<html lang>` value.
    pub fn code(&self) -> &'static str {
        self.lang.code()
    }

    fn lookup(&self, key: &str, args: Option<&Args>) -> String {
        match LOCALES.try_lookup_complete(self.lang.langid(), key, args) {
            Some(s) => s,
            None => {
                // Key completeness is enforced by tests; never show a blank.
                tracing::warn!(key, lang = self.lang.code(), "missing console translation");
                key.to_owned()
            }
        }
    }

    fn text_args<const N: usize>(pairs: [(&str, String); N]) -> Args {
        pairs
            .into_iter()
            .map(|(k, v)| (Cow::Owned(k.to_owned()), FluentValue::from(v)))
            .collect()
    }

    /// The message `key` without arguments.
    pub fn t(&self, key: &str) -> String {
        self.lookup(key, None)
    }

    /// `key` with one text argument.
    pub fn t1(&self, key: &str, k: &str, v: impl Display) -> String {
        self.lookup(key, Some(&Self::text_args([(k, v.to_string())])))
    }

    /// `key` with two text arguments.
    pub fn t2(&self, key: &str, k1: &str, v1: impl Display, k2: &str, v2: impl Display) -> String {
        self.lookup(
            key,
            Some(&Self::text_args([
                (k1, v1.to_string()),
                (k2, v2.to_string()),
            ])),
        )
    }

    /// `key` with three text arguments.
    #[allow(clippy::too_many_arguments)]
    pub fn t3(
        &self,
        key: &str,
        k1: &str,
        v1: impl Display,
        k2: &str,
        v2: impl Display,
        k3: &str,
        v3: impl Display,
    ) -> String {
        self.lookup(
            key,
            Some(&Self::text_args([
                (k1, v1.to_string()),
                (k2, v2.to_string()),
                (k3, v3.to_string()),
            ])),
        )
    }

    /// `key` with one numeric argument (plural selection).
    pub fn n(&self, key: &str, k: &str, count: impl Into<NumArg>) -> String {
        let mut args = Args::new();
        args.insert(Cow::Owned(k.to_owned()), FluentValue::from(count.into().0));
        self.lookup(key, Some(&args))
    }

    /// `key` with two numeric arguments.
    pub fn n2(
        &self,
        key: &str,
        k1: &str,
        v1: impl Into<NumArg>,
        k2: &str,
        v2: impl Into<NumArg>,
    ) -> String {
        let mut args = Args::new();
        args.insert(Cow::Owned(k1.to_owned()), FluentValue::from(v1.into().0));
        args.insert(Cow::Owned(k2.to_owned()), FluentValue::from(v2.into().0));
        self.lookup(key, Some(&args))
    }

    /// A [`Message`] (form error, flash).
    pub fn msg(&self, m: &Message) -> String {
        if m.args.is_empty() {
            return self.t(&m.key);
        }
        let args: Args = m
            .args
            .iter()
            .map(|(k, v)| {
                let value = match v {
                    Arg::Num(n) => FluentValue::from(*n),
                    Arg::Text(s) => FluentValue::from(s.clone()),
                };
                (Cow::Owned(k.clone()), value)
            })
            .collect();
        self.lookup(&m.key, Some(&args))
    }
}

/// A numeric template argument; accepts integers by value or reference
/// (askama passes fields by reference).
#[derive(Debug, Clone, Copy)]
pub struct NumArg(pub i64);

macro_rules! num_arg {
    ($($t:ty),*) => {$(
        impl From<$t> for NumArg {
            fn from(v: $t) -> Self { NumArg(i64::try_from(v).unwrap_or(i64::MAX)) }
        }
        impl From<&$t> for NumArg {
            fn from(v: &$t) -> Self { NumArg(i64::try_from(*v).unwrap_or(i64::MAX)) }
        }
    )*};
}
num_arg!(i64, u64, i32, u32, usize);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_language_by_weight() {
        assert_eq!(
            Lang::from_accept_language("ja-JP,ja;q=0.9,en;q=0.8"),
            Some(Lang::Ja)
        );
        assert_eq!(
            Lang::from_accept_language("en;q=0.5, ja;q=0.9"),
            Some(Lang::Ja)
        );
        assert_eq!(
            Lang::from_accept_language("fr-FR, de;q=0.9, zh-TW;q=0.1"),
            Some(Lang::ZhHant)
        );
        assert_eq!(Lang::from_accept_language("fr-FR,de"), None);
        assert_eq!(
            Lang::from_accept_language("ja;q=0, en;q=0.1"),
            Some(Lang::En)
        );
        assert_eq!(Lang::from_accept_language("ja;q=abc, en"), Some(Lang::En));
        assert_eq!(Lang::from_accept_language(""), None);
        assert_eq!(Lang::from_accept_language("*"), None);
    }

    #[test]
    fn chinese_variants_map_to_traditional() {
        for tag in ["zh", "zh-CN", "zh-Hans", "zh-TW", "zh-Hant-HK", "ZH_cn"] {
            assert_eq!(Lang::from_accept_language(tag), Some(Lang::ZhHant), "{tag}");
        }
    }

    #[test]
    fn negotiate_prefers_cookie() {
        assert_eq!(Lang::negotiate(Some("en"), Some("ja")), Lang::En);
        assert_eq!(Lang::negotiate(Some("bogus"), Some("ja")), Lang::Ja);
        assert_eq!(Lang::negotiate(None, Some("fr")), Lang::En);
        assert_eq!(Lang::negotiate(None, None), Lang::En);
        assert_eq!(Lang::negotiate(Some("zh-hant"), None), Lang::ZhHant);
    }

    #[test]
    fn translates_with_arguments_and_plurals() {
        let en = Tr::new(Lang::En);
        assert_eq!(en.t("nav-overview"), "Overview");
        assert_eq!(en.t("auth-title"), "Sign in to oh my agent");
        assert_eq!(
            en.t1("common-signed-in-as", "name", "Mei"),
            "Signed in as Mei"
        );
        assert_eq!(
            en.t1("common-user-id", "id", "284019573920184321"),
            "User ID 284019573920184321"
        );
        let one = en.n("common-error-summary", "count", 1i64);
        let two = en.n("common-error-summary", "count", 2i64);
        assert_ne!(one, two);
        assert!(two.contains('2'), "{two}");
        let zh = Tr::new(Lang::ZhHant);
        assert_ne!(zh.t("nav-overview"), en.t("nav-overview"));
        let ja = Tr::new(Lang::Ja);
        assert_ne!(ja.t("nav-overview"), en.t("nav-overview"));
        let m = Message::new("workspaces-error-name-length").num("max", 60);
        assert!(en.msg(&m).contains("60"));
        assert_eq!(en.t("no-such-key"), "no-such-key");
    }

    #[test]
    fn message_serde_round_trip() {
        let m = Message::new("members-flash-role-changed")
            .text("name", "Ken")
            .num("n", 3);
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), m);
    }
}

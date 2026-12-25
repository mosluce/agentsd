//! The public landing page at `/`.
//!
//! It runs behind the console's session layer, so it gets the same language
//! negotiation (cookie → `Accept-Language` → English) and security headers
//! as the console, but it never requires a session. Like the login page it
//! issues the pre-session cookie when the browser has none, so the language
//! switcher's form carries a valid CSRF token.
//!
//! Everything on the page is fixed copy: the chat demos and the feature
//! specimens never read real data (console-visual-redesign D7). Only
//! platform settings change it: the Google connectors, platform image
//! generation, the shared LINE official account and the shared Discord bot
//! decide which features, steps, guarantees and demos it shows
//! (landing-b1-positioning D1).

use askama::Template;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use super::App;
use super::auth::with_pre_session;
use super::i18n::Tr;
use super::session::{Auth, ReqCtx};
use super::view::{Shell, render};

/// The small, concrete example shown beside a feature.
pub enum Specimen {
    /// A label over a literal (cron expression); the literal is code and is
    /// not translated.
    Code {
        label: &'static str,
        code: &'static str,
    },
    /// A label over a "good" status (dot and text).
    Status {
        label: &'static str,
        value: &'static str,
    },
    /// A label over `@<product name>`: how a team calls the agent.
    Mention { label: &'static str },
}

/// A feature in the "what it does for you" list.
pub struct Feature {
    pub title: &'static str,
    pub body: &'static str,
    pub specimen: Specimen,
}

/// A point of the security band: a short title and its explanation.
pub struct Guarantee {
    pub title: &'static str,
    pub body: &'static str,
}

const CHAT_SPECIMEN: Specimen = Specimen::Mention {
    label: "landing-specimen-chat",
};
const CHAT: Feature = Feature {
    title: "landing-feature-chat-title",
    body: "landing-feature-chat-body",
    specimen: CHAT_SPECIMEN,
};
/// The chat feature on a platform that also runs the shared LINE OA.
const CHAT_LINE: Feature = Feature {
    title: "landing-feature-chat-title",
    body: "landing-feature-chat-line-body",
    specimen: CHAT_SPECIMEN,
};

const ROUTINE: Feature = Feature {
    title: "landing-feature-routine-title",
    body: "landing-feature-routine-body",
    specimen: Specimen::Code {
        label: "landing-specimen-schedule",
        code: "0 9 * * 1",
    },
};

const FILES: Feature = Feature {
    title: "landing-feature-files-title",
    body: "landing-feature-files-body",
    specimen: Specimen::Status {
        label: "landing-specimen-files",
        value: "landing-specimen-files-value",
    },
};

const DRIVE_SPECIMEN: Specimen = Specimen::Status {
    label: "landing-specimen-drive",
    value: "landing-specimen-drive-value",
};
const DRIVE: Feature = Feature {
    title: "landing-feature-drive-title",
    body: "landing-feature-drive-body",
    specimen: DRIVE_SPECIMEN,
};
/// The Drive feature on a platform that also generates images (the
/// pictures are saved to Drive, image-generation spec).
const DRIVE_IMAGES: Feature = Feature {
    title: "landing-feature-drive-title",
    body: "landing-feature-drive-image-body",
    specimen: DRIVE_SPECIMEN,
};

const CALENDAR: Feature = Feature {
    title: "landing-feature-calendar-title",
    body: "landing-feature-calendar-body",
    specimen: Specimen::Status {
        label: "landing-specimen-calendar",
        value: "landing-specimen-calendar-value",
    },
};

const SKILLS: Feature = Feature {
    title: "landing-feature-skills-title",
    body: "landing-feature-skills-body",
    specimen: Specimen::Status {
        label: "landing-specimen-skills",
        value: "landing-specimen-skills-value",
    },
};

const COST: Feature = Feature {
    title: "landing-feature-cost-title",
    body: "landing-feature-cost-body",
    specimen: Specimen::Status {
        label: "landing-specimen-cost",
        value: "landing-specimen-cost-value",
    },
};

/// The most features the landing lists (web-console「公開首頁介紹的功能」).
pub(crate) const MAX_FEATURES: usize = 7;

/// A "how to start" step: title key and body key.
pub struct Step {
    pub title: &'static str,
    pub body: &'static str,
}

const STEP_INVITE: Step = Step {
    title: "landing-step-invite-title",
    body: "landing-step-invite-body",
};
const STEP_START: Step = Step {
    title: "landing-step-start-title",
    body: "landing-step-start-body",
};

const ISOLATION: Guarantee = Guarantee {
    title: "landing-security-isolation-title",
    body: "landing-security-isolation",
};
const SANDBOX: Guarantee = Guarantee {
    title: "landing-security-sandbox-title",
    body: "landing-security-sandbox",
};
const CREDENTIALS: Guarantee = Guarantee {
    title: "landing-security-credentials-title",
    body: "landing-security-credentials",
};
const SCOPES_DRIVE: Guarantee = Guarantee {
    title: "landing-security-scopes-title",
    body: "landing-security-scopes-drive",
};
const SCOPES_CALENDAR: Guarantee = Guarantee {
    title: "landing-security-scopes-title",
    body: "landing-security-scopes-calendar",
};
const SCOPES_BOTH: Guarantee = Guarantee {
    title: "landing-security-scopes-title",
    body: "landing-security-scopes-both",
};
const SECRETS: Guarantee = Guarantee {
    title: "landing-security-secrets-title",
    body: "landing-security-secrets",
};
const SIGNIN: Guarantee = Guarantee {
    title: "landing-security-signin-title",
    body: "landing-security-signin",
};

/// What the demos show (landing-page-refresh D4): the Google story only
/// when the platform offers both Google connectors, so a demo never shows
/// something the platform cannot do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoVariant {
    /// Reads a file from Google Drive and books an event on the agent's
    /// calendar.
    Google,
    /// Mentions no Google service.
    Basic,
}

/// Which chat a demo plays in (landing-b1-positioning D3, D4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DemoChannel {
    /// A LINE group: the agent is called with @OA and answers directly
    /// (no progress, no scheduled posts to the group).
    Line,
    /// A Discord thread with a progress summary and a scheduled post.
    Discord,
}

/// The platform settings the landing depends on (landing-b1-positioning
/// D1). Never tenant data, never the shared services' guild or group
/// counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LandingFlags {
    pub gdrive: bool,
    pub gcal: bool,
    /// Image generation works out of the box: Google Drive and the
    /// platform image key are both on.
    pub image_gen: bool,
    /// The platform runs the shared LINE official account.
    pub line: bool,
    /// The platform shared Discord bot is enabled.
    pub shared_bot: bool,
    /// The console offers LINE sign-in (`[line_login]`; console-line-login).
    pub line_login: bool,
}

/// What the landing shows.
pub(crate) struct LandingContent {
    pub features: Vec<&'static Feature>,
    pub steps: Vec<Step>,
    pub security: Vec<&'static Guarantee>,
    /// The demos in tab order; one entry means no tabs.
    pub demos: Vec<DemoChannel>,
    pub demo: DemoVariant,
    /// The line under the headline (also the page description).
    pub hero_lead: &'static str,
    /// The note beside the calls to action: how to sign in.
    pub signin_note: &'static str,
}

/// Step 2: putting the agent into the team's chat, by shared bot and LINE
/// (landing-b1-positioning D5).
fn connect_step(shared_bot: bool, line: bool) -> Step {
    let (title, body) = match (shared_bot, line) {
        (true, false) => ("landing-step-connect-title", "landing-step-connect-shared"),
        (true, true) => (
            "landing-step-connect-title",
            "landing-step-connect-shared-line",
        ),
        (false, false) => ("landing-step-own-bot-title", "landing-step-connect-own"),
        (false, true) => (
            "landing-step-own-bot-title",
            "landing-step-connect-own-line",
        ),
    };
    Step { title, body }
}

pub(crate) fn content(f: LandingFlags) -> LandingContent {
    let mut features: Vec<&'static Feature> =
        vec![if f.line { &CHAT_LINE } else { &CHAT }, &ROUTINE, &FILES];
    if f.gdrive {
        features.push(if f.image_gen { &DRIVE_IMAGES } else { &DRIVE });
    }
    if f.gcal {
        features.push(&CALENDAR);
    }
    features.extend([&SKILLS, &COST]);
    debug_assert!(features.len() <= MAX_FEATURES);

    let steps = vec![STEP_INVITE, connect_step(f.shared_bot, f.line), STEP_START];

    let mut security: Vec<&'static Guarantee> = vec![&ISOLATION, &SANDBOX, &CREDENTIALS];
    match (f.gdrive, f.gcal) {
        (true, true) => security.push(&SCOPES_BOTH),
        (true, false) => security.push(&SCOPES_DRIVE),
        (false, true) => security.push(&SCOPES_CALENDAR),
        (false, false) => {}
    }
    security.extend([&SECRETS, &SIGNIN]);

    let demos = if f.line {
        vec![DemoChannel::Line, DemoChannel::Discord]
    } else {
        vec![DemoChannel::Discord]
    };
    let demo = if f.gdrive && f.gcal {
        DemoVariant::Google
    } else {
        DemoVariant::Basic
    };
    // LINE sign-in is mentioned only with the LINE official account too:
    // without it the landing never mentions LINE.
    let signin_note = if f.line && f.line_login {
        "landing-signin-note-line-login"
    } else {
        "landing-signin-note"
    };
    let hero_lead = if f.line {
        "landing-hero-lead-line"
    } else {
        "landing-hero-lead"
    };
    LandingContent {
        features,
        steps,
        security,
        demos,
        demo,
        hero_lead,
        signin_note,
    }
}

/// The Discord demo's to-do items (both variants).
const DEMO_ITEMS: &[&str] = &[
    "landing-demo-item-1",
    "landing-demo-item-2",
    "landing-demo-item-3",
];

/// The LINE demo's reply items, per variant.
const LINE_ITEMS: &[&str] = &[
    "landing-demo-line-item-1",
    "landing-demo-line-item-2",
    "landing-demo-line-item-3",
];
const LINE_GOOGLE_ITEMS: &[&str] = &[
    "landing-demo-line-google-item-1",
    "landing-demo-line-google-item-2",
    "landing-demo-line-google-item-3",
];

/// The sandbox command in the Discord demo: code, the same in every
/// language.
const DEMO_COMMAND: &str = "$ grep -h \"TODO\" notes/2026-11-0*.md | wc -l\n14";

/// One phrase of the hero headline. CJK text has no spaces to break at, so
/// the headline is set as unbreakable phrases (`.phrase`) and lines wrap
/// only between them.
pub struct Phrase {
    pub text: String,
    /// A space follows this phrase in the full headline.
    pub space: bool,
}

/// Splits `landing-hero-phrases` (phrases separated by `|`) into phrases.
/// Joined back without the separators, the phrases are exactly
/// `landing-hero-title`.
pub(crate) fn hero_phrases(tr: &Tr) -> Vec<Phrase> {
    tr.t("landing-hero-phrases")
        .split('|')
        .filter(|p| !p.trim().is_empty())
        .map(|p| Phrase {
            text: p.trim().to_owned(),
            space: p.ends_with(char::is_whitespace),
        })
        .collect()
}

#[derive(Template)]
#[template(path = "console/landing.html")]
pub struct LandingPage {
    pub shell: Shell,
    /// The browser has a console session: the calls to action say "open
    /// the console" instead of "sign in".
    pub signed_in: bool,
    pub hero_phrases: Vec<Phrase>,
    pub features: Vec<&'static Feature>,
    pub steps: Vec<Step>,
    pub security: Vec<&'static Guarantee>,
    pub demos: Vec<DemoChannel>,
    pub demo: DemoVariant,
    pub hero_lead: &'static str,
    pub signin_note: &'static str,
    pub demo_items: &'static [&'static str],
    pub line_items: &'static [&'static str],
    pub demo_command: &'static str,
}

/// `GET /` (and `HEAD /`).
pub(crate) async fn page(State(app): State<App>, ctx: ReqCtx) -> Response {
    let signed_in = matches!(ctx.auth, Auth::Active(_));
    let deps = &app.deps;
    let flags = LandingFlags {
        gdrive: deps.gdrive_enabled,
        gcal: deps.gcal_enabled,
        image_gen: deps.gdrive_enabled && deps.image_platform_key,
        line: deps.line.is_some(),
        // Only whether it is enabled: never its guilds or capacity.
        shared_bot: deps.bot_status.shared().is_some_and(|s| s.enabled()),
        line_login: deps.line_login.is_some(),
    };
    let LandingContent {
        features,
        steps,
        security,
        demos,
        demo,
        hero_lead,
        signin_note,
    } = content(flags);
    let line_items = match demo {
        DemoVariant::Google => LINE_GOOGLE_ITEMS,
        DemoVariant::Basic => LINE_ITEMS,
    };
    with_pre_session(&ctx, |ctx| {
        let mut shell = Shell::new(ctx, None);
        shell.path = "/".into();
        let hero_phrases = hero_phrases(&shell.tr);
        render(
            StatusCode::OK,
            &LandingPage {
                shell,
                signed_in,
                hero_phrases,
                features,
                steps,
                security,
                demos,
                demo,
                hero_lead,
                signin_note,
                demo_items: DEMO_ITEMS,
                line_items,
                demo_command: DEMO_COMMAND,
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::i18n::Lang;

    /// Every combination of the five platform settings.
    fn all_flags() -> Vec<LandingFlags> {
        (0u8..64)
            .map(|b| LandingFlags {
                gdrive: b & 1 != 0,
                gcal: b & 2 != 0,
                image_gen: b & 4 != 0 && b & 1 != 0,
                line: b & 8 != 0,
                shared_bot: b & 16 != 0,
                line_login: b & 32 != 0,
            })
            .collect()
    }

    fn feature_titles(c: &LandingContent) -> Vec<&'static str> {
        c.features.iter().map(|f| f.title).collect()
    }

    fn feature_bodies(c: &LandingContent) -> Vec<&'static str> {
        c.features.iter().map(|f| f.body).collect()
    }

    fn guarantee_keys(c: &LandingContent) -> Vec<&'static str> {
        c.security.iter().map(|g| g.body).collect()
    }

    /// Every key the page may show for these flags.
    fn shown_keys(c: &LandingContent) -> Vec<&'static str> {
        let mut keys = feature_titles(c);
        keys.extend(feature_bodies(c));
        keys.extend(c.steps.iter().flat_map(|s| [s.title, s.body]));
        keys.extend(c.security.iter().flat_map(|g| [g.title, g.body]));
        keys.push(c.hero_lead);
        keys.push(c.signin_note);
        keys
    }

    #[test]
    fn features_follow_the_platform_settings() {
        for f in all_flags() {
            let c = content(f);
            let titles = feature_titles(&c);
            let bodies = feature_bodies(&c);
            assert!(titles.len() <= MAX_FEATURES, "{f:?}");
            assert_eq!(titles.contains(&"landing-feature-drive-title"), f.gdrive);
            assert_eq!(
                titles.contains(&"landing-feature-calendar-title"),
                f.gcal,
                "{f:?}"
            );
            assert_eq!(
                bodies.contains(&"landing-feature-drive-image-body"),
                f.image_gen,
                "{f:?}"
            );
            assert_eq!(
                bodies.contains(&"landing-feature-chat-line-body"),
                f.line,
                "{f:?}"
            );
            for always in [
                "landing-feature-chat-title",
                "landing-feature-routine-title",
                "landing-feature-files-title",
                "landing-feature-skills-title",
                "landing-feature-cost-title",
            ] {
                assert!(titles.contains(&always), "{always} {f:?}");
            }
        }
        let all_on = LandingFlags {
            gdrive: true,
            gcal: true,
            image_gen: true,
            line: true,
            shared_bot: true,
            line_login: true,
        };
        assert_eq!(content(all_on).features.len(), MAX_FEATURES);
        assert_eq!(content(LandingFlags::default()).features.len(), 5);
    }

    #[test]
    fn security_always_explains_the_sandbox_and_names_only_enabled_connectors() {
        let scope_keys = [SCOPES_DRIVE.body, SCOPES_CALENDAR.body, SCOPES_BOTH.body];
        for f in all_flags() {
            let security = guarantee_keys(&content(f));
            for always in [
                "landing-security-isolation",
                "landing-security-sandbox",
                "landing-security-credentials",
                "landing-security-secrets",
                "landing-security-signin",
            ] {
                assert!(security.contains(&always), "{always} {f:?}");
            }
            let scopes: Vec<_> = security
                .iter()
                .filter(|k| scope_keys.contains(k))
                .copied()
                .collect();
            let expected: Vec<&str> = match (f.gdrive, f.gcal) {
                (true, true) => vec!["landing-security-scopes-both"],
                (true, false) => vec!["landing-security-scopes-drive"],
                (false, true) => vec!["landing-security-scopes-calendar"],
                (false, false) => vec![],
            };
            assert_eq!(scopes, expected, "{f:?}");
        }
    }

    #[test]
    fn steps_follow_the_shared_bot_and_line() {
        for f in all_flags() {
            let c = content(f);
            assert_eq!(c.steps.len(), 3, "{f:?}");
            let body = c.steps[1].body;
            let expected = match (f.shared_bot, f.line) {
                (true, false) => "landing-step-connect-shared",
                (true, true) => "landing-step-connect-shared-line",
                (false, false) => "landing-step-connect-own",
                (false, true) => "landing-step-connect-own-line",
            };
            assert_eq!(body, expected, "{f:?}");
        }
    }

    #[test]
    fn signin_note_mentions_line_only_with_line_login_and_the_oa() {
        for f in all_flags() {
            let expected = if f.line && f.line_login {
                "landing-signin-note-line-login"
            } else {
                "landing-signin-note"
            };
            assert_eq!(content(f).signin_note, expected, "{f:?}");
        }
    }

    #[test]
    fn demos_and_hero_lead_follow_line_and_google() {
        for f in all_flags() {
            let c = content(f);
            if f.line {
                assert_eq!(c.demos, [DemoChannel::Line, DemoChannel::Discord]);
                assert_eq!(c.hero_lead, "landing-hero-lead-line");
            } else {
                assert_eq!(c.demos, [DemoChannel::Discord]);
                assert_eq!(c.hero_lead, "landing-hero-lead");
            }
            let google = f.gdrive && f.gcal;
            assert_eq!(c.demo == DemoVariant::Google, google, "{f:?}");
        }
    }

    /// The text of every key the page shows (features, steps, security,
    /// sign-in note, hero lead), in every language, mentions LINE only when
    /// the platform runs LINE. Image generation is covered by
    /// `features_follow_the_platform_settings` (only the Drive image body
    /// mentions it).
    #[test]
    fn copy_mentions_line_only_when_enabled() {
        for lang in Lang::ALL {
            let tr = Tr::new(lang);
            for f in all_flags() {
                let c = content(f);
                let text: String = shown_keys(&c)
                    .iter()
                    .map(|k| tr.t(k))
                    .collect::<Vec<_>>()
                    .join("\n");
                if !f.line {
                    assert!(!text.contains("LINE"), "{lang:?} {f:?}: {text}");
                }
            }
        }
    }

    #[test]
    fn headline_and_title_name_no_chat_platform() {
        for lang in Lang::ALL {
            let tr = Tr::new(lang);
            for key in [
                "landing-title",
                "landing-hero-title",
                "landing-hero-phrases",
            ] {
                let text = tr.t(key);
                for platform in ["Discord", "LINE"] {
                    assert!(!text.contains(platform), "{lang:?} {key}: {text}");
                }
            }
            let joined: String = hero_phrases(&tr)
                .iter()
                .map(|p| {
                    if p.space {
                        format!("{} ", p.text)
                    } else {
                        p.text.clone()
                    }
                })
                .collect();
            assert_eq!(joined.trim_end(), tr.t("landing-hero-title"), "{lang:?}");
        }
    }
}

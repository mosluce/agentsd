//! Acceptance (landing-b1-positioning): black-box tests written from the
//! change's `specs/web-console/spec.md` scenarios.

use super::*;

async fn page(h: &Harness, lang: Lang) -> String {
    let mut b = h.browser();
    b.cookies.insert("lang".into(), lang.code().into());
    let r = b.get("/").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.body
}

async fn platform(gdrive: bool, gcal: bool, image: bool, line: bool) -> Harness {
    Harness::with_platform(gdrive, gcal, image, line).await
}

fn t(lang: Lang, key: &str) -> String {
    Tr::new(lang).t(key)
}

fn all_have(body: &str, lang: Lang, keys: &[&str]) {
    for k in keys {
        assert!(has(body, &t(lang, k)), "{lang:?}: missing copy for {k}");
    }
}

fn none_have(body: &str, lang: Lang, keys: &[&str]) {
    for k in keys {
        assert!(!has(body, &t(lang, k)), "{lang:?}: unexpected copy for {k}");
    }
}

fn same(a: &str, b: &str, lang: Lang) {
    let (a, b) = (&mask_csrf(a), &mask_csrf(b));
    if a != b {
        let i = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
        let lo = a.floor_char_boundary(i.saturating_sub(80));
        let hi_a = a.ceil_char_boundary((i + 120).min(a.len()));
        let lo_b = b.floor_char_boundary(i.saturating_sub(80));
        let hi_b = b.ceil_char_boundary((i + 120).min(b.len()));
        panic!(
            "{lang:?}: pages differ\nA: {}\nB: {}",
            &a[lo..hi_a],
            &b[lo_b..hi_b]
        );
    }
}

fn between<'a>(body: &'a str, open: &str, close: &str) -> &'a str {
    let s = body.find(open).unwrap_or_else(|| panic!("no {open}"));
    let rest = &body[s..];
    let e = rest.find(close).unwrap_or_else(|| panic!("no {close}"));
    &rest[..e]
}

fn h1(body: &str) -> &str {
    between(body, "<h1", "</h1>")
}

fn title(body: &str) -> &str {
    between(body, "<title", "</title>")
}

/// The `<input ...>` tag whose `id` is `id`.
fn radio<'a>(body: &'a str, id: &str) -> &'a str {
    let at = body
        .find(&format!("id=\"{id}\""))
        .unwrap_or_else(|| panic!("no radio {id}"));
    let start = body[..at].rfind("<input").expect("input tag");
    between(&body[start..], "<input", ">")
}

/// (LINE panel, Discord panel) slices, LINE first per the spec.
fn panels(body: &str) -> (&str, &str) {
    let l = body.find("demo--line").expect("LINE panel");
    let d = body.find("demo--discord").expect("Discord panel");
    assert!(l < d, "LINE panel must come first");
    // Each panel is the <figure> element carrying its class.
    let fig = |at: usize| {
        let start = body[..at].rfind("<figure").expect("figure start");
        let end = body[at..].find("</figure>").expect("figure end") + at;
        &body[start..end]
    };
    (fig(l), fig(d))
}

/// Mask per-request CSRF tokens so two renders can be compared.
fn mask_csrf(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    while let Some(i) = rest.find("name=\"csrf\" value=\"") {
        let j = i + "name=\"csrf\" value=\"".len();
        out.push_str(&rest[..j]);
        let k = rest[j..].find('"').unwrap();
        rest = &rest[j + k..];
    }
    out.push_str(rest);
    out
}

const FEATURE_TITLES: [&str; 7] = [
    "landing-feature-chat-title",
    "landing-feature-routine-title",
    "landing-feature-files-title",
    "landing-feature-drive-title",
    "landing-feature-calendar-title",
    "landing-feature-skills-title",
    "landing-feature-cost-title",
];

const GOOGLE_DEMO_KEYS: [&str; 6] = [
    "landing-demo-google-ask",
    "landing-demo-google-progress",
    "landing-demo-google-booked",
    "landing-demo-line-google-ask",
    "landing-demo-line-google-reply",
    "landing-demo-line-google-booked",
];

#[tokio::test]
async fn acc_models_and_cost_explained() {
    let h = platform(false, false, false, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        all_have(
            &body,
            lang,
            &["landing-feature-cost-title", "landing-feature-cost-body"],
        );
    }
    let en = t(Lang::En, "landing-feature-cost-body");
    for w in ["Claude", "OpenAI", "quota"] {
        assert!(en.contains(w));
    }
}

#[tokio::test]
async fn acc_progress_reporting_explained() {
    let h = platform(false, false, false, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        all_have(&body, lang, &["landing-feature-chat-line-body"]);
        let (_, discord) = panels(&body);
        assert!(has(discord, &t(lang, "landing-demo-progress")), "{lang:?}");
    }
    let h = platform(false, false, false, false).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        all_have(&body, lang, &["landing-feature-chat-body"]);
    }
}

#[tokio::test]
async fn acc_skills_and_direct_message_feature() {
    for line in [true, false] {
        let h = platform(false, false, false, line).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            all_have(
                &body,
                lang,
                &[
                    "landing-feature-skills-title",
                    "landing-feature-skills-body",
                ],
            );
            let chat = if line {
                "landing-feature-chat-line-body"
            } else {
                "landing-feature-chat-body"
            };
            all_have(&body, lang, &[chat]);
        }
    }
}

#[tokio::test]
async fn acc_sandbox_in_security_section_no_network_by_default() {
    for line in [true, false] {
        let h = platform(true, true, true, line).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            all_have(
                &body,
                lang,
                &["landing-security-sandbox-title", "landing-security-sandbox"],
            );
        }
    }
}

#[tokio::test]
async fn acc_feature_list_at_most_seven() {
    let h = platform(true, true, true, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        let shown = FEATURE_TITLES
            .iter()
            .filter(|k| has(&body, &t(lang, k)))
            .count();
        assert!((1..=7).contains(&shown), "{lang:?}: {shown}");
        assert!(
            !has(&body, &t(lang, "landing-feature-sandbox-title")),
            "sandbox is not a feature item"
        );
    }
}

#[tokio::test]
async fn acc_google_demo_in_every_version() {
    let h = platform(true, true, false, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        let (line, discord) = panels(&body);
        for k in [
            "landing-demo-line-google-ask",
            "landing-demo-line-google-booked",
        ] {
            assert!(has(line, &t(lang, k)), "{lang:?} LINE {k}");
        }
        for k in [
            "landing-demo-google-ask",
            "landing-demo-google-booked",
            "landing-demo-google-progress",
        ] {
            assert!(has(discord, &t(lang, k)), "{lang:?} Discord {k}");
        }
    }
}

#[tokio::test]
async fn acc_non_google_demo_never_mentions_google() {
    for (g, c) in [(false, false), (true, false), (false, true)] {
        let h = platform(g, c, false, true).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            none_have(&body, lang, &GOOGLE_DEMO_KEYS);
            let (line, discord) = panels(&body);
            assert!(has(line, &t(lang, "landing-demo-line-photos")), "{lang:?}");
            assert!(has(line, &t(lang, "landing-demo-line-ask")), "{lang:?}");
            assert!(has(discord, &t(lang, "landing-demo-ask")), "{lang:?}");
            assert!(has(discord, &t(lang, "landing-demo-progress")), "{lang:?}");
            for p in [line, discord] {
                for w in [
                    "Google",
                    "Drive",
                    "ドライブ",
                    "雲端硬碟",
                    "カレンダー",
                    "日曆",
                ] {
                    if let Some(i) = p.find(w) {
                        let lo = p.floor_char_boundary(i.saturating_sub(150));
                        let hi = p.ceil_char_boundary((i + 100).min(p.len()));
                        panic!("{lang:?} ({g},{c}) demo mentions {w}: {}", &p[lo..hi]);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn acc_line_on_shows_tabs_line_first_checked() {
    let h = platform(false, false, false, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        let l = body.find("id=\"demo-line\"").expect("line radio");
        let d = body.find("id=\"demo-discord\"").expect("discord radio");
        assert!(l < d, "{lang:?}");
        let line_tag = radio(&body, "demo-line");
        let discord_tag = radio(&body, "demo-discord");
        assert!(line_tag.contains("name=\"demo\""), "{lang:?}");
        assert!(discord_tag.contains("name=\"demo\""), "{lang:?}");
        assert!(line_tag.contains("checked"), "{lang:?}: {line_tag}");
        assert!(!discord_tag.contains("checked"), "{lang:?}: {discord_tag}");
        all_have(
            &body,
            lang,
            &["landing-demo-tab-line", "landing-demo-tab-discord"],
        );
    }
}

#[tokio::test]
async fn acc_tabs_work_without_script() {
    let h = platform(false, false, false, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        assert!(!body.contains("<script"), "{lang:?}");
        assert!(radio(&body, "demo-line").contains("radio"));
        assert!(radio(&body, "demo-discord").contains("radio"));
        let (line, discord) = panels(&body);
        assert!(has(line, &t(lang, "landing-demo-line-ask")));
        assert!(has(discord, &t(lang, "landing-demo-ask")));
        // keyboard operable: labels target the radios
        assert!(body.contains("for=\"demo-line\"") && body.contains("for=\"demo-discord\""));
    }
}

#[tokio::test]
async fn acc_line_off_discord_only_no_tabs() {
    let h = platform(true, true, true, false).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        assert!(!body.contains("name=\"demo\""), "{lang:?}");
        assert!(!body.contains("demo--line"), "{lang:?}");
        assert!(body.contains("demo--discord"), "{lang:?}");
        none_have(
            &body,
            lang,
            &["landing-demo-tab-line", "landing-demo-line-ask"],
        );
        all_have(&body, lang, &["landing-demo-google-ask"]);
    }
}

#[tokio::test]
async fn acc_line_demo_matches_group_behaviour() {
    for g in [false, true] {
        let h = platform(g, g, false, true).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            let (line, discord) = panels(&body);
            // The ask is a mention of the official account (named after the
            // product) directly followed by the request.
            let ask = format!(
                "@{}</span> {}",
                esc(PRODUCT_NAME),
                esc(&t(
                    lang,
                    if g {
                        "landing-demo-line-google-ask"
                    } else {
                        "landing-demo-line-ask"
                    }
                ))
            );
            assert!(
                line.contains(&ask),
                "{lang:?}: LINE ask must open with the OA mention"
            );
            none_have(
                line,
                lang,
                &[
                    "landing-demo-run",
                    "landing-demo-net",
                    "landing-demo-progress",
                    "landing-demo-progress-steps",
                    "landing-demo-google-progress",
                    "landing-demo-google-progress-steps",
                    "landing-demo-schedule",
                ],
            );
            assert!(has(discord, &t(lang, "landing-demo-schedule")), "{lang:?}");
        }
    }
}

#[tokio::test]
async fn acc_headline_and_title_have_no_chat_platform() {
    for line in [true, false] {
        let h = platform(true, true, true, line).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            for part in [h1(&body), title(&body)] {
                assert!(!part.contains("Discord"), "{lang:?}: {part}");
                assert!(!part.contains("LINE"), "{lang:?}: {part}");
            }
            let lead = if line {
                "landing-hero-lead-line"
            } else {
                "landing-hero-lead"
            };
            all_have(&body, lang, &[lead]);
        }
    }
}

#[tokio::test]
async fn acc_line_on_introduced_everywhere() {
    let h = platform(false, false, false, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        all_have(
            &body,
            lang,
            &[
                "landing-feature-chat-line-body",
                "landing-step-connect-own-line",
            ],
        );
        assert!(body.contains("demo--line"));
    }
    h.set_shared_bot(Some(BotConnectionState::Connected), 0, 5);
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        all_have(&body, lang, &["landing-step-connect-shared-line"]);
    }
}

#[tokio::test]
async fn acc_line_off_never_mentions_line() {
    for bot in [None, Some(BotConnectionState::Connected)] {
        let h = platform(true, true, true, false).await;
        h.set_shared_bot(bot, 0, 5);
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            assert!(!landing_main(&body).contains("LINE"), "{lang:?}");
            assert!(!title(&body).contains("LINE"), "{lang:?}");
            none_have(
                &body,
                lang,
                &[
                    "landing-feature-chat-line-body",
                    "landing-hero-lead-line",
                    "landing-step-connect-shared-line",
                    "landing-step-connect-own-line",
                ],
            );
        }
    }
}

#[tokio::test]
async fn acc_image_generation_only_with_drive_and_platform_key() {
    let h = platform(true, false, true, true).await;
    for lang in Lang::ALL {
        let body = page(&h, lang).await;
        all_have(&body, lang, &["landing-feature-drive-image-body"]);
    }
    for (g, img) in [(true, false), (false, true), (false, false)] {
        let h = platform(g, false, img, true).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            none_have(&body, lang, &["landing-feature-drive-image-body"]);
        }
        let en = page(&h, Lang::En).await;
        let main = landing_main(&en).to_lowercase();
        assert!(!main.contains("make images") && !main.contains("generate image"));
    }
}

#[tokio::test]
async fn acc_steps_follow_shared_bot() {
    for line in [true, false] {
        let shared = if line {
            "landing-step-connect-shared-line"
        } else {
            "landing-step-connect-shared"
        };
        let own = if line {
            "landing-step-connect-own-line"
        } else {
            "landing-step-connect-own"
        };
        let h = platform(false, false, false, line).await;
        h.set_shared_bot(Some(BotConnectionState::Connected), 1, 5);
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            all_have(&body, lang, &[shared]);
            none_have(&body, lang, &[own]);
            assert!(
                !landing_main(&body).contains("Developer Portal"),
                "{lang:?}"
            );
        }
        for state in [
            None,
            Some(BotConnectionState::Invalid),
            Some(BotConnectionState::IntentMissing),
        ] {
            h.set_shared_bot(state, 0, 5);
            for lang in Lang::ALL {
                let body = page(&h, lang).await;
                all_have(&body, lang, &[own]);
                none_have(&body, lang, &[shared]);
            }
        }
    }
}

#[tokio::test]
async fn acc_disconnected_shared_bot_same_as_connected() {
    for line in [true, false] {
        let h = platform(true, true, true, line).await;
        for lang in Lang::ALL {
            h.set_shared_bot(Some(BotConnectionState::Connected), 1, 5);
            let a = page(&h, lang).await;
            h.set_shared_bot(Some(BotConnectionState::Connecting), 1, 5);
            let b = page(&h, lang).await;
            same(&a, &b, lang);
        }
    }
}

#[tokio::test]
async fn acc_full_shared_bot_same_as_not_full() {
    for line in [true, false] {
        let h = platform(true, true, true, line).await;
        for lang in Lang::ALL {
            h.set_shared_bot(Some(BotConnectionState::Connected), 1, 5);
            let a = page(&h, lang).await;
            h.set_shared_bot(Some(BotConnectionState::Connected), 5, 5);
            let b = page(&h, lang).await;
            same(&a, &b, lang);
        }
    }
}

#[tokio::test]
async fn acc_signed_in_and_anonymous_content_match() {
    let h = platform(true, true, true, true).await;
    let probes: Vec<&str> = FEATURE_TITLES
        .iter()
        .copied()
        .chain([
            "landing-feature-chat-line-body",
            "landing-feature-skills-body",
            "landing-feature-drive-image-body",
            "landing-demo-line-google-ask",
            "landing-demo-google-ask",
            "landing-demo-google-progress",
            "landing-security-sandbox",
            "landing-security-scopes-both",
            "landing-step-connect-own-line",
            "landing-signin-note",
        ])
        .collect();
    for lang in Lang::ALL {
        let anon = page(&h, lang).await;
        let mut b = h.signed_in(OWNER, "Mei Chen").await;
        b.cookies.insert("lang".into(), lang.code().into());
        let member = b.get("/").await;
        assert_eq!(member.status, StatusCode::OK);
        for k in &probes {
            assert_eq!(
                has(&anon, &t(lang, k)),
                has(&member.body, &t(lang, k)),
                "{lang:?} {k}"
            );
        }
        assert!(has(&member.body, &t(lang, "landing-open-console")));
        assert!(has(&anon, &t(lang, "landing-sign-in")));
    }
}

/// The note beside both calls to action is the same with LINE on or off:
/// the console signs in with Discord and is invite-only. It never mentions
/// LINE (LINE sign-in is a later change).
#[tokio::test]
async fn acc_signin_note_same_with_or_without_line() {
    for line in [true, false] {
        let h = platform(false, false, false, line).await;
        for lang in Lang::ALL {
            let body = page(&h, lang).await;
            all_have(&body, lang, &["landing-signin-note"]);
            let note = t(lang, "landing-signin-note");
            assert!(body.matches(&esc(&note)).count() >= 2, "{lang:?}");
            assert!(note.contains("Discord"), "{lang:?}: {note}");
            assert!(!note.contains("LINE"), "{lang:?}: {note}");
        }
    }
}

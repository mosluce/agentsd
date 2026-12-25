//! Blind acceptance tests for console-search, written from the spec only.

use agents_core::TenantId;

use super::*;

fn q(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn setup() -> (Harness, Browser, TenantId) {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    for (name, slug) in [("行銷助理", "mkt"), ("客服助理", "support")] {
        let r = create_agent(&mut b, ws, name, slug).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        let loc = r.location().to_owned();
        b.get(&loc).await; // consume flash
    }
    (h, b, ws)
}

#[derive(Debug)]
struct Hit {
    label: String,
    location: String,
    href: String,
}

async fn json(b: &mut Browser, ws: TenantId, query: &str) -> (Vec<Hit>, bool) {
    let r = b
        .get(&format!("/console/w/{ws}/search.json?q={}", q(query)))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v: serde_json::Value = serde_json::from_str(&r.body).expect("json");
    let hits = v["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| Hit {
            label: h["label"].as_str().unwrap().into(),
            location: h["location"].as_str().unwrap().into(),
            href: h["href"].as_str().unwrap().into(),
        })
        .collect();
    (hits, v["truncated"].as_bool().expect("truncated bool"))
}

async fn page(b: &mut Browser, ws: TenantId, query: &str) -> Resp {
    let r = b
        .get(&format!("/console/w/{ws}/search?q={}", q(query)))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r
}

/// Hrefs of the links inside the results element of the page.
fn page_hrefs(body: &str) -> Vec<String> {
    let Some(start) = body.find("cs-results") else {
        return vec![];
    };
    let rest = &body[start..];
    let end = ["</ul>", "</ol>", "</main>", "</section>"]
        .iter()
        .filter_map(|m| rest.find(m))
        .min()
        .unwrap_or(rest.len());
    rest[..end]
        .split("<a ")
        .skip(1)
        .filter_map(|a| {
            let h = a.split("href=\"").nth(1)?;
            Some(h[..h.find('"')?].replace("&#38;", "&"))
        })
        .collect()
}

fn labels(hits: &[Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.label.as_str()).collect()
}

fn hrefs(hits: &[Hit]) -> Vec<String> {
    hits.iter().map(|h| h.href.clone()).collect()
}

#[tokio::test]
async fn agent_tab_hit_and_navigation() {
    let (_h, mut b, ws) = setup().await;
    b.accept_language = Some("zh-TW".into());
    let (hits, _) = json(&mut b, ws, "行銷助理 排程").await;
    let hit = hits
        .iter()
        .find(|h| h.label == "排程 - 行銷助理")
        .unwrap_or_else(|| panic!("labels: {:?}", labels(&hits)));
    assert!(
        hit.href
            .ends_with(&format!("/console/w/{ws}/agents/mkt/schedules")),
        "{}",
        hit.href
    );
    assert_eq!(b.get(&hit.href).await.status, StatusCode::OK);
    let p = page(&mut b, ws, "行銷助理 排程").await;
    assert!(p.body.contains("cs-results"));
    assert!(
        page_hrefs(&p.body).contains(&hit.href),
        "{:?}",
        page_hrefs(&p.body)
    );
    assert!(has(&p.body, "排程 - 行銷助理"));
}

#[tokio::test]
async fn workspace_setting_api_key() {
    let (_h, mut b, ws) = setup().await;
    let (hits, _) = json(&mut b, ws, "API Key").await;
    let hit = hits
        .iter()
        .find(|h| {
            h.href.contains(&format!("/console/w/{ws}/settings")) && h.href.contains("#model-keys")
        })
        .unwrap_or_else(|| panic!("hits: {hits:?}"));
    assert_eq!(
        b.get(hit.href.split('#').next().unwrap()).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn multiple_keywords_and() {
    let (_h, mut b, ws) = setup().await;
    b.accept_language = Some("zh-TW".into());
    let (hits, _) = json(&mut b, ws, "行銷 設定").await;
    assert!(
        labels(&hits).contains(&"設定 - 行銷助理"),
        "{:?}",
        labels(&hits)
    );
    assert!(
        !labels(&hits).iter().any(|l| l.contains("客服助理")),
        "{:?}",
        labels(&hits)
    );
    assert!(hits.iter().all(|h| !h.href.contains("/agents/support")));
}

#[tokio::test]
async fn case_insensitive_and_whitespace() {
    let (_h, mut b, ws) = setup().await;
    let (a, _) = json(&mut b, ws, "API Key").await;
    let (l, _) = json(&mut b, ws, "api key").await;
    let (u, _) = json(&mut b, ws, "  API   KEY  ").await;
    assert!(!a.is_empty());
    assert_eq!(hrefs(&a), hrefs(&l));
    assert_eq!(labels(&a), labels(&l));
    assert_eq!(hrefs(&a), hrefs(&u));
    let pa = page_hrefs(&page(&mut b, ws, "API Key").await.body);
    let pl = page_hrefs(&page(&mut b, ws, "api key").await.body);
    assert_eq!(pa, pl);
}

#[tokio::test]
async fn fullwidth_and_ascii_agent_name_case() {
    let (_h, mut b, ws) = setup().await;
    let r = create_agent(&mut b, ws, "Alpha Bot", "alpha").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let loc = r.location().to_owned();
    b.get(&loc).await;
    let (lo, _) = json(&mut b, ws, "alpha bot").await;
    let (up, _) = json(&mut b, ws, "ALPHA BOT").await;
    assert!(
        hrefs(&lo).iter().any(|h| h.contains("/agents/alpha")),
        "{lo:?}"
    );
    assert_eq!(hrefs(&lo), hrefs(&up));
    // full-width letters: not strictly required by the spec text
    let (fw, _) = json(&mut b, ws, "ＡＬＰＨＡ").await;
    assert!(
        hrefs(&fw).iter().any(|h| h.contains("/agents/alpha")),
        "full-width query found nothing: {fw:?}"
    );
}

#[tokio::test]
async fn cross_language_names_shown_in_ui_language() {
    let (_h, mut b, ws) = setup().await;
    b.accept_language = Some("en".into());
    let (hits, _) = json(&mut b, ws, "排程").await;
    let ls = labels(&hits);
    assert!(ls.contains(&"Schedules - 行銷助理"), "{ls:?}");
    assert!(ls.contains(&"Schedules - 客服助理"), "{ls:?}");
    assert!(!ls.iter().any(|l| l.contains("排程 -")), "{ls:?}");
    b.accept_language = Some("zh-TW".into());
    let (hits, _) = json(&mut b, ws, "schedules").await;
    assert!(
        labels(&hits).contains(&"排程 - 行銷助理"),
        "{:?}",
        labels(&hits)
    );
    b.accept_language = Some("en".into());
    let (hits, _) = json(&mut b, ws, "スケジュール 行銷").await;
    assert!(
        labels(&hits).contains(&"Schedules - 行銷助理"),
        "{:?}",
        labels(&hits)
    );
    let p = page(&mut b, ws, "排程").await;
    assert!(p.body.contains("Schedules - "), "page not in English");
}

#[tokio::test]
async fn alias_bot_token() {
    let (_h, mut b, ws) = setup().await;
    let (hits, _) = json(&mut b, ws, "bot token").await;
    assert!(
        hits.iter()
            .any(|h| h.href.ends_with(&format!("/console/w/{ws}/bot"))),
        "{hits:?}"
    );
}

#[tokio::test]
async fn other_workspace_isolation_and_empty_hint() {
    let (h, mut b, w1) = setup().await;
    let w2 = h.workspace("Beta", OWNER).await;
    let r = create_agent(&mut b, w2, "秘密專案", "secret").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let loc = r.location().to_owned();
    b.get(&loc).await;
    let (hits, _) = json(&mut b, w1, "秘密專案").await;
    assert!(hits.is_empty(), "{hits:?}");
    let p = page(&mut b, w1, "秘密專案").await;
    assert!(page_hrefs(&p.body).is_empty());
    assert!(p.body.contains("/console/workspaces"), "switch entry");
    assert!(
        p.body.contains(&format!("/console/w/{w2}")),
        "link to other workspace"
    );
    assert!(!p.body.contains("/agents/secret"));
    let (hits, _) = json(&mut b, w2, "秘密專案").await;
    assert!(!hits.is_empty());
}

#[tokio::test]
async fn confirmation_pages_never_listed() {
    let (_h, mut b, ws) = setup().await;
    for query in ["刪除", "delete", "remove", "移除", "削除"] {
        let (hits, _) = json(&mut b, ws, query).await;
        for h in &hits {
            assert!(
                !h.href.contains("delete")
                    && !h.href.contains("remove")
                    && !h.href.contains("confirm"),
                "{query}: {h:?}"
            );
        }
    }
    let (hits, _) = json(&mut b, ws, "刪除").await;
    assert!(
        hits.iter().any(|h| h.href.contains("/agents/mkt/advanced")),
        "{hits:?}"
    );
}

#[tokio::test]
async fn usage_link_without_js_and_bookmarkable() {
    let (_h, mut b, ws) = setup().await;
    let ov = b.get(&format!("/console/w/{ws}")).await;
    let i = ov.body.find("role=\"search\"").expect("search form");
    let form_start = ov.body[..i].rfind("<form").expect("form tag");
    let form = &ov.body[form_start..i + ov.body[i..].find("</form>").unwrap()];
    assert!(form.contains("name=\"q\""), "{form}");
    assert!(!form.to_lowercase().contains("method=\"post\""), "{form}");
    assert!(form.contains(&format!("/console/w/{ws}/search")), "{form}");
    let p = page(&mut b, ws, "用量").await;
    assert!(
        page_hrefs(&p.body).contains(&format!("/console/w/{ws}/usage")),
        "{:?}",
        page_hrefs(&p.body)
    );
    assert!(p.body.contains("用量"));
}

#[tokio::test]
async fn empty_query_lists_nothing() {
    let (_h, mut b, ws) = setup().await;
    for query in ["", "+++", "%20%09"] {
        let r = b
            .get(&format!("/console/w/{ws}/search.json?q={query}"))
            .await;
        assert_eq!(r.status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert!(v["hits"].as_array().unwrap().is_empty(), "{query:?}");
        let p = b.get(&format!("/console/w/{ws}/search?q={query}")).await;
        assert_eq!(p.status, StatusCode::OK);
        assert!(page_hrefs(&p.body).is_empty(), "{query:?}");
    }
    let p = b.get(&format!("/console/w/{ws}/search")).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(page_hrefs(&p.body).is_empty());
}

#[tokio::test]
async fn exact_name_ranks_first() {
    let (_h, mut b, ws) = setup().await;
    let (hits, _) = json(&mut b, ws, "Usage").await;
    assert!(!hits.is_empty());
    assert!(
        hits[0].href.ends_with(&format!("/console/w/{ws}/usage")),
        "{hits:?}"
    );
    b.accept_language = Some("zh-TW".into());
    let (hits, _) = json(&mut b, ws, "用量").await;
    assert!(
        hits[0].href.ends_with(&format!("/console/w/{ws}/usage")),
        "{hits:?}"
    );
}

#[tokio::test]
async fn every_nav_page_and_agent_tab_is_searchable() {
    let (_h, mut b, ws) = setup().await;
    for (query, suffix) in [
        ("Overview", ""),
        ("Setup", "/setup"),
        ("Agents", "/agents"),
        ("Discord bot", "/bot"),
        ("Servers", "/servers"),
        ("Usage", "/usage"),
        ("Members", "/members"),
        ("Settings", "/settings"),
    ] {
        let (hits, _) = json(&mut b, ws, query).await;
        let want = format!("/console/w/{ws}{suffix}");
        assert!(
            hits.iter()
                .any(|h| h.href.trim_end_matches('/') == want
                    || h.href.starts_with(&format!("{want}#"))),
            "{query}: {hits:?}"
        );
    }
    for (query, suffix) in [
        ("行銷助理 設定", "/agents/mkt"),
        ("行銷助理 工具", "/agents/mkt/tools"),
        ("行銷助理 排程", "/agents/mkt/schedules"),
        ("行銷助理 進階", "/agents/mkt/advanced"),
        ("客服助理 進階", "/agents/support/advanced"),
    ] {
        let (hits, _) = json(&mut b, ws, query).await;
        let want = format!("/console/w/{ws}{suffix}");
        assert!(hits.iter().any(|h| h.href == want), "{query}: {hits:?}");
    }
    let (hits, _) = json(&mut b, ws, "Usage").await;
    assert!(
        hits.iter()
            .all(|h| !h.location.is_empty() && !h.label.is_empty())
    );
}

#[tokio::test]
async fn json_requires_sign_in() {
    let (h, _b, ws) = setup().await;
    let r = h
        .browser()
        .get(&format!("/console/w/{ws}/search.json?q=usage"))
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let p = h
        .browser()
        .get(&format!("/console/w/{ws}/search?q=usage"))
        .await;
    assert_ne!(p.status, StatusCode::OK);
    assert!(!p.body.contains("cs-results"));
}

#[tokio::test]
async fn non_member_cannot_search_workspace() {
    let (h, _b, ws) = setup().await;
    let mut o = h.signed_in(OTHER, "Zed").await;
    let r = o
        .get(&format!("/console/w/{ws}/search.json?q=%E8%A1%8C%E9%8A%B7"))
        .await;
    assert_ne!(r.status, StatusCode::OK);
    assert!(!r.body.contains("行銷"));
    let p = o
        .get(&format!("/console/w/{ws}/search?q=%E8%A1%8C%E9%8A%B7"))
        .await;
    assert_ne!(p.status, StatusCode::OK);
    assert!(!p.body.contains("行銷助理"));
}

#[tokio::test]
async fn dialog_markup_and_json_equals_page() {
    let (_h, mut b, ws) = setup().await;
    for path in [
        format!("/console/w/{ws}"),
        format!("/console/w/{ws}/usage"),
        format!("/console/w/{ws}/settings"),
        format!("/console/w/{ws}/agents/mkt"),
        format!("/console/w/{ws}/search?q=usage"),
    ] {
        let r = b.get(&path).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
        assert!(r.body.contains("id=\"cs-dialog\""), "{path}");
        assert!(r.body.contains("role=\"search\""), "{path}");
        assert!(r.body.contains("name=\"q\""), "{path}");
        assert_only_search_script(&r.body);
    }
    let s = b.get("/console/static/search.js").await;
    assert_eq!(s.status, StatusCode::OK);
    for query in ["行銷助理 進階", "usage", "API Key", "排程", "不存在的東西"] {
        let (hits, _) = json(&mut b, ws, query).await;
        let p = page_hrefs(&page(&mut b, ws, query).await.body);
        assert_eq!(hrefs(&hits), p, "{query}");
    }
    let (hits, _) = json(&mut b, ws, "行銷助理 進階").await;
    assert_eq!(hits[0].href, format!("/console/w/{ws}/agents/mkt/advanced"));
}

#[tokio::test]
async fn csp_console_vs_landing_and_login() {
    let (h, mut b, ws) = setup().await;
    for path in [
        format!("/console/w/{ws}"),
        format!("/console/w/{ws}/search?q=usage"),
        format!("/console/w/{ws}/agents/mkt/tools"),
    ] {
        let r = b.get(&path).await;
        let csp = csp_directives(&r);
        assert_eq!(csp["script-src"], "'self'", "{path}");
        assert!(!r.body.contains("<script>"), "{path}");
        assert!(
            !r.body.contains(" onclick=") && !r.body.contains(" onsubmit="),
            "{path}"
        );
        for (d, v) in &csp {
            if d != "form-action" {
                assert!(!v.contains("http") && !v.contains('*'), "{d} {v}");
            }
        }
    }
    for path in ["/", "/console/login"] {
        let r = h.browser().get(path).await;
        let csp = csp_directives(&r);
        assert!(!csp.contains_key("script-src"), "{path}");
        assert_eq!(csp["default-src"], "'none'");
        assert!(!r.body.contains("<script"), "{path}");
    }
}

#[tokio::test]
async fn search_entry_on_all_workspace_pages() {
    let (_h, mut b, ws) = setup().await;
    for suffix in [
        "",
        "/setup",
        "/agents",
        "/bot",
        "/servers",
        "/usage",
        "/members",
        "/settings",
        "/agents/mkt/advanced",
    ] {
        let r = b.get(&format!("/console/w/{ws}{suffix}")).await;
        assert_eq!(r.status, StatusCode::OK, "{suffix}");
        assert!(r.body.contains("role=\"search\""), "{suffix}");
    }
}

#[tokio::test]
async fn html_in_agent_name_is_escaped() {
    let (_h, mut b, ws) = setup().await;
    let r = create_agent(&mut b, ws, "<b>x</b>", "xss").await;
    let loc = r.location().to_owned();
    b.get(&loc).await;
    let p = page(&mut b, ws, "<b>x</b>").await;
    assert!(!p.body.contains("<b>x</b>"));
    let (hits, _) = json(&mut b, ws, "<b>x</b>").await;
    assert!(!hits.is_empty());
}

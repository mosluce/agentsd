//! console-search tasks 1.4, 2.1–2.3: the search page, the JSON endpoint
//! used by the Cmd/Ctrl+K dialog, the sidebar search form and workspace
//! isolation.

use agents_core::TenantId;

use super::*;

/// Mei (OWNER) with workspace "Acme" (agents 行銷助理 `marketing` and
/// 客服助理 `support`) and workspace "Beta" (agent `beta-only`).
async fn setup() -> (Harness, Browser, TenantId, TenantId) {
    let h = Harness::new().await;
    let acme = h.workspace("Acme", OWNER).await;
    let beta = h.workspace("Beta", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    for (ws, name, slug) in [
        (acme, "行銷助理", "marketing"),
        (acme, "客服助理", "support"),
        (beta, "Beta Only Bot", "beta-only"),
    ] {
        let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
        let resp = b
            .post(
                &format!("/console/w/{ws}/agents"),
                &csrf,
                &agent_fields(name, slug, "claude-sonnet-5-5"),
            )
            .await;
        assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
        // Show (and drop) the "created" flash so it is not on later pages.
        b.get(resp.location()).await;
    }
    (h, b, acme, beta)
}

fn q(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// The result links of the search page.
fn result_links(body: &str) -> Vec<String> {
    let Some(start) = body.find("class=\"cs-results\"") else {
        return Vec::new();
    };
    let end = start + body[start..].find("</ul>").unwrap();
    body[start..end]
        .split("href=\"")
        .skip(1)
        .map(|s| s[..s.find('"').unwrap()].to_owned())
        .collect()
}

#[tokio::test]
async fn search_page_finds_an_agent_tab() {
    let (_h, mut b, acme, _) = setup().await;
    b.accept_language = Some("zh-TW".into());
    let page = b
        .get(&format!(
            "/console/w/{acme}/search?q={}",
            q("行銷助理 排程")
        ))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(
        result_links(&page.body),
        vec![format!("/console/w/{acme}/agents/marketing/schedules")]
    );
    assert!(has(&page.body, "排程 - 行銷助理"));
    // The query stays in the form.
    assert!(
        page.body
            .contains(&format!("value=\"{}\"", esc("行銷助理 排程")))
    );
}

#[tokio::test]
async fn search_page_finds_workspace_settings() {
    let (_h, mut b, acme, _) = setup().await;
    let page = b.get(&format!("/console/w/{acme}/search?q=API+Key")).await;
    assert!(
        result_links(&page.body).contains(&format!("/console/w/{acme}/settings#model-keys")),
        "{:?}",
        result_links(&page.body)
    );
}

#[tokio::test]
async fn blank_query_shows_the_hint() {
    let (_h, mut b, acme, _) = setup().await;
    let tr = Tr::new(Lang::En);
    for path in ["search", "search?q=", "search?q=+++"] {
        let page = b.get(&format!("/console/w/{acme}/{path}")).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        assert!(has(&page.body, &tr.t("search-hint")), "{path}");
        assert!(result_links(&page.body).is_empty(), "{path}");
    }
}

#[tokio::test]
async fn other_workspaces_stay_out_and_are_offered() {
    let (_h, mut b, acme, beta) = setup().await;
    let tr = Tr::new(Lang::En);
    let page = b
        .get(&format!("/console/w/{acme}/search?q=beta+only"))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(result_links(&page.body).is_empty());
    assert!(!page.body.contains("Beta Only Bot"));
    assert!(!page.body.contains("/agents/beta-only"));
    assert!(has(&page.body, &tr.t("search-other-workspaces")));
    assert!(
        page.body
            .contains(&format!("href=\"/console/w/{beta}/search?q=beta%20only\""))
    );
    assert!(page.body.contains("href=\"/console/workspaces\""));
    // From Beta, the agent is found.
    let page = b
        .get(&format!("/console/w/{beta}/search?q=beta+only"))
        .await;
    assert!(result_links(&page.body).contains(&format!("/console/w/{beta}/agents/beta-only")));
}

#[tokio::test]
async fn json_matches_the_page() {
    let (_h, mut b, acme, _) = setup().await;
    for query in [
        "行銷",
        "usage",
        "settings",
        "スケジュール",
        "nothing-matches-this",
    ] {
        let page = b
            .get(&format!("/console/w/{acme}/search?q={}", q(query)))
            .await;
        let json = b
            .get(&format!("/console/w/{acme}/search.json?q={}", q(query)))
            .await;
        assert_eq!(json.status, StatusCode::OK, "{query}");
        assert_eq!(json.headers[header::CACHE_CONTROL], "no-store", "{query}");
        assert!(
            json.headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("application/json")
        );
        let v: serde_json::Value = serde_json::from_str(&json.body).unwrap();
        let hrefs: Vec<String> = v["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["href"].as_str().unwrap().replace("&", "&amp;"))
            .collect();
        let page_hrefs: Vec<String> = result_links(&page.body)
            .into_iter()
            .map(|h| h.replace("&#38;", "&amp;"))
            .collect();
        assert_eq!(hrefs, page_hrefs, "{query}");
    }
}

#[tokio::test]
async fn json_requires_sign_in_without_redirect() {
    let (h, _b, acme, _) = setup().await;
    let resp = h
        .browser()
        .get(&format!("/console/w/{acme}/search.json?q=usage"))
        .await;
    assert_eq!(resp.status, StatusCode::UNAUTHORIZED);
    assert!(resp.location().is_empty());
}

#[tokio::test]
async fn json_of_a_foreign_workspace_is_not_found() {
    let (h, _b, _acme, _) = setup().await;
    let other = h.workspace("Other", "999999999999999999").await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let resp = b
        .get(&format!("/console/w/{other}/search.json?q=usage"))
        .await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    let page = b.get(&format!("/console/w/{other}/search?q=usage")).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn every_workspace_page_has_the_search_form_and_dialog() {
    let (_h, mut b, acme, _) = setup().await;
    for path in [
        "",
        "/agents",
        "/agents/marketing/tools",
        "/usage",
        "/settings",
    ] {
        let page = b.get(&format!("/console/w/{acme}{path}")).await;
        assert_eq!(page.status, StatusCode::OK, "{path}");
        let body = &page.body;
        assert!(
            body.contains(&format!(
                "<form class=\"side-search\" method=\"get\" action=\"/console/w/{acme}/search\" role=\"search\">"
            )),
            "{path}"
        );
        assert!(body.contains("name=\"q\""), "{path}");
        assert!(body.contains("<dialog id=\"cs-dialog\""), "{path}");
        assert!(
            body.contains(&format!("data-endpoint=\"/console/w/{acme}/search.json\"")),
            "{path}"
        );
    }
    // Pages outside a workspace have neither.
    let list = b.get("/console/workspaces").await;
    assert!(!list.body.contains("side-search"));
    assert!(!list.body.contains("<script"));
}

#[tokio::test]
async fn search_script_is_served_from_this_origin() {
    let h = Harness::new().await;
    let resp = h.browser().get("/console/static/search.js").await;
    assert_eq!(resp.status, StatusCode::OK);
    assert!(
        resp.headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    // Results are written as text, never as HTML.
    assert!(!resp.body.contains("innerHTML"));
    assert!(!resp.body.contains("eval("));
    assert!(resp.body.contains("textContent"));
}

#[tokio::test]
async fn search_page_csp_allows_only_same_origin_script() {
    let (_h, mut b, acme, _) = setup().await;
    let page = b.get(&format!("/console/w/{acme}/search?q=usage")).await;
    let csp = csp_directives(&page);
    assert_eq!(csp["script-src"], "'self'");
    assert_eq!(csp["connect-src"], "'self'");
    assert_only_search_script(&page.body);
}

#[tokio::test]
async fn search_page_finds_default_agent_setting() {
    let (_h, mut b, acme, _) = setup().await;
    for q in ["私訊", "DM", "direct+message"] {
        let page = b.get(&format!("/console/w/{acme}/search?q={q}")).await;
        assert!(
            result_links(&page.body).contains(&format!("/console/w/{acme}/settings#default-agent")),
            "{q}: {:?}",
            result_links(&page.body)
        );
    }
}

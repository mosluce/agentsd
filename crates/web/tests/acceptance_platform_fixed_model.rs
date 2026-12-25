//! Blind acceptance tests (platform-fixed-model) for the console: the model
//! select, the settings tab and header, the agent list and the landing page.
//!
//! Derived from the web-console delta spec (模型與 effort 依憑證來源呈現, 管理
//! Agent, 精簡的建立 Agent, Agent 列表篩選, 公開首頁介紹的功能) and model-provider
//! (Agent 指定模型與參數).
//!
//! Harness (acceptance_mt3_common): catalog `claude-opus-5-5` (MODEL_A),
//! `claude-sonnet-5-5` (MODEL_B), `gpt-6.1-sol`; platform model MODEL_B with
//! effort medium.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, TenantId};
use agents_store::{AgentDefinition, KeyProvider};
use agents_web::console::{Lang, Tr};
use axum::http::StatusCode;

const GPT: &str = "gpt-6.1-sol";
const PLATFORM: &str = MODEL_B;

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn def(slug: &str, model: &str, effort: Effort) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: model.into(),
        effort,
        network: NetworkMode::None,
        instructions: "Answer briefly.".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn stored_agent(h: &H, ws: TenantId, slug: &str, model: &str, effort: Effort) {
    h.directory
        .create(ws, def(slug, model, effort))
        .await
        .unwrap();
}

/// `(value, label, selected)` of every `<option>` of `<select name="model">`.
fn model_options(body: &str) -> Vec<(String, String, bool)> {
    let Some(start) = body.find("name=\"model\"") else {
        return vec![];
    };
    let rest = &body[start..];
    let end = rest.find("</select>").unwrap_or(rest.len());
    let select = &rest[..end];
    let mut out = vec![];
    let mut s = select;
    while let Some(i) = s.find("<option value=\"") {
        s = &s[i + "<option value=\"".len()..];
        let q = s.find('"').unwrap();
        let value = s[..q].to_owned();
        let gt = s.find('>').unwrap();
        let selected = s[q..gt].contains("selected");
        let close = s.find("</option>").unwrap();
        let label = s[gt + 1..close].to_owned();
        out.push((value, label, selected));
        s = &s[close..];
    }
    out.into_iter().filter(|(v, _, _)| !v.is_empty()).collect()
}

fn selected(body: &str) -> Option<String> {
    model_options(body)
        .into_iter()
        .find(|(_, _, s)| *s)
        .map(|(v, _, _)| v)
}

fn values(body: &str) -> Vec<String> {
    model_options(body).into_iter().map(|(v, _, _)| v).collect()
}

fn new_url(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/new")
}

fn agent_url(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}")
}

/// The `agent-meta` line of the agent page header.
fn head_meta(body: &str) -> String {
    let s = body.find("agent-meta").expect("agent header");
    let rest = &body[s..];
    rest[..rest.find("</div>").unwrap()].to_owned()
}

// ----- 精簡的建立 Agent / 管理 Agent: the model select ------------------------

/// 精簡的建立 Agent "預設模型" + 管理 Agent "沒有 Key 時只有平台模型".
#[tokio::test]
async fn create_form_without_keys_offers_and_preselects_only_the_platform_model() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;

    let page = b.get(&new_url(ws)).await;

    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(values(&page.body), vec![PLATFORM.to_owned()]);
    assert_eq!(selected(&page.body).as_deref(), Some(PLATFORM));
    let (_, label, _) = &model_options(&page.body)[0];
    assert!(
        shows(label, &en().t1("agents-model-platform", "model", PLATFORM)),
        "labelled as platform quota: {label}"
    );
}

/// 精簡的建立 Agent "預設模型" with keys registered: the platform model is
/// still preselected.
#[tokio::test]
async fn create_form_preselects_platform_model_with_keys() {
    for provider in [KeyProvider::OpenAi, KeyProvider::Anthropic] {
        let h = H::new().await;
        let ws = h.ws("Acme", ALICE).await;
        h.add_key(ws, provider, false).await;
        let mut b = h.login(ALICE, "Alice").await;

        let page = b.get(&new_url(ws)).await;

        assert_eq!(
            selected(&page.body).as_deref(),
            Some(PLATFORM),
            "{provider:?}: {:?}",
            model_options(&page.body)
        );
    }
}

/// 管理 Agent "登記 OpenAI Key 後出現 OpenAI 模型": platform model + OpenAI
/// group (workspace key), no other Claude model.
#[tokio::test]
async fn openai_key_adds_openai_group_but_no_other_claude_model() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_key(ws, KeyProvider::OpenAi, false).await;
    stored_agent(&h, ws, "writer", PLATFORM, Effort::Medium).await;
    let mut b = h.login(ALICE, "Alice").await;

    let page = b.get(&agent_url(ws, "writer")).await;

    assert_eq!(page.status, StatusCode::OK);
    let opts = model_options(&page.body);
    let vals = values(&page.body);
    assert!(vals.contains(&PLATFORM.to_owned()), "{opts:?}");
    assert!(vals.contains(&GPT.to_owned()), "{opts:?}");
    assert!(!vals.contains(&MODEL_A.to_owned()), "{opts:?}");
    let gpt_label = &opts.iter().find(|(v, _, _)| v == GPT).unwrap().1;
    assert!(
        shows(
            gpt_label,
            &en().t1("agents-model-workspace-key", "model", GPT)
        ),
        "{gpt_label}"
    );
}

/// 管理 Agent "登記 Anthropic Key 後可選所有 Claude 模型": the Claude group lists
/// every catalog Claude model on the workspace key; there is no separate
/// platform-quota option.
#[tokio::test]
async fn anthropic_key_lists_every_claude_model_without_platform_option() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_key(ws, KeyProvider::Anthropic, false).await;
    stored_agent(&h, ws, "writer", MODEL_A, Effort::High).await;
    let mut b = h.login(ALICE, "Alice").await;

    for url in [agent_url(ws, "writer"), new_url(ws)] {
        let page = b.get(&url).await;
        assert_eq!(page.status, StatusCode::OK);
        let opts = model_options(&page.body);
        let claude: Vec<&(String, String, bool)> = opts
            .iter()
            .filter(|(v, _, _)| v.starts_with("claude-"))
            .collect();
        let ids: Vec<&str> = claude.iter().map(|(v, _, _)| v.as_str()).collect();
        assert_eq!(ids, vec![MODEL_A, MODEL_B], "{url}: {opts:?}");
        for (v, label, _) in &claude {
            assert!(
                shows(label, &en().t1("agents-model-workspace-key", "model", v)),
                "{url}: {v} must be on the workspace key: {label}"
            );
            assert!(
                !shows(label, &en().t1("agents-model-platform", "model", v)),
                "{url}: no platform-quota option: {label}"
            );
        }
        assert!(!opts.iter().any(|(v, _, _)| v == GPT), "{url}: {opts:?}");
    }
    let page = b.get(&agent_url(ws, "writer")).await;
    assert_eq!(selected(&page.body).as_deref(), Some(MODEL_A));
}

// ----- 模型與 effort 依憑證來源呈現 -------------------------------------------

/// "沒有 Key 的 Agent 設定分頁": the header and the settings tab show the
/// platform model and effort, both fixed, with a pointer to registering a
/// key; no model or effort control is offered.
#[tokio::test]
async fn settings_tab_without_keys_shows_platform_model_and_effort_fixed() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    stored_agent(&h, ws, "writer", MODEL_A, Effort::Max).await;
    let mut b = h.login(ALICE, "Alice").await;

    let page = b.get(&agent_url(ws, "writer")).await;

    assert_eq!(page.status, StatusCode::OK);
    let meta = head_meta(&page.body);
    assert!(
        meta.contains(PLATFORM),
        "header shows the model used: {meta}"
    );
    assert!(!meta.contains(MODEL_A), "{meta}");
    assert!(
        shows(
            &meta,
            &en().t1(
                "agents-head-effort",
                "level",
                en().t("agents-effort-medium")
            )
        ),
        "header shows the platform effort: {meta}"
    );
    assert!(model_options(&page.body).is_empty(), "no model select");
    assert!(
        !page.body.contains("name=\"effort\""),
        "no effort control while on the platform model"
    );
    assert!(shows(&page.body, &en().t("agents-model-platform-badge")));
    assert!(shows(
        &page.body,
        &en().t1(
            "agents-effort-platform",
            "level",
            en().t("agents-effort-medium")
        )
    ));
    assert!(
        page.body.contains("/settings#model-keys"),
        "link to register a key"
    );
}

/// "直接送出平台憑證下的 effort": a crafted settings POST with effort `max`
/// does not change what runs use — the stored effort stays, so registering
/// a key later does not silently switch to `max` either.
#[tokio::test]
async fn crafted_effort_post_without_key_does_not_change_effort() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    stored_agent(&h, ws, "writer", PLATFORM, Effort::Low).await;
    let mut b = h.login(ALICE, "Alice").await;
    let url = agent_url(ws, "writer");

    let r = b
        .submit(
            &url,
            &url,
            &[
                ("section", "settings"),
                ("name", "Agent writer"),
                ("slug", "writer"),
                ("effort", "max"),
                ("instructions", "Answer briefly."),
            ],
        )
        .await;

    assert!(
        r.status == StatusCode::SEE_OTHER || r.status == StatusCode::UNPROCESSABLE_ENTITY,
        "{} {}",
        r.status,
        r.body
    );
    let a = h.agent(ws, "writer").unwrap();
    let platform = agents_core::PlatformModel {
        model: PLATFORM.into(),
        effort: Effort::Medium,
    };
    let run = agents_core::effective_model(&a.model, a.effort, false, &platform);
    assert_eq!(run.effort, Effort::Medium, "runs keep the platform effort");
    assert_eq!(a.effort, Effort::Low, "stored effort unchanged");
}

/// "有 Key 時可調 effort": with an Anthropic key the effort is editable and
/// a saved `high` is stored (runs then use it, see the loop tests).
#[tokio::test]
async fn effort_is_editable_and_saved_with_anthropic_key() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_key(ws, KeyProvider::Anthropic, false).await;
    stored_agent(&h, ws, "writer", MODEL_A, Effort::Medium).await;
    let mut b = h.login(ALICE, "Alice").await;
    let url = agent_url(ws, "writer");

    let page = b.get(&url).await;
    assert!(
        page.body.contains("name=\"effort\""),
        "effort control shown"
    );
    let meta = head_meta(&page.body);
    assert!(
        meta.contains(MODEL_A),
        "header shows the agent's model: {meta}"
    );

    let r = b
        .submit(
            &url,
            &url,
            &[
                ("section", "settings"),
                ("name", "Agent writer"),
                ("slug", "writer"),
                ("model", MODEL_A),
                ("effort", "high"),
                ("instructions", "Answer briefly."),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let a = h.agent(ws, "writer").unwrap();
    assert_eq!(a.model, MODEL_A);
    assert_eq!(a.effort, Effort::High);
}

/// "存的模型與實際使用的不同" (OpenAI): header shows the platform model, the
/// settings tab says `gpt-6.1-sol` applies once an OpenAI key is registered.
#[tokio::test]
async fn openai_agent_without_key_header_and_pending_note() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    stored_agent(&h, ws, "gpt", GPT, Effort::High).await;
    let mut b = h.login(ALICE, "Alice").await;

    let page = b.get(&agent_url(ws, "gpt")).await;

    assert_eq!(page.status, StatusCode::OK);
    let meta = head_meta(&page.body);
    assert!(meta.contains(PLATFORM), "{meta}");
    assert!(!meta.contains(GPT), "{meta}");
    assert!(shows(
        &page.body,
        &en().t2(
            "agents-model-stored-pending",
            "model",
            GPT,
            "provider",
            "OpenAI"
        )
    ));
}

/// model-provider Agent 指定模型與參數 "模型沒有價格": without an Anthropic key
/// a Claude model other than the platform one is refused with a hint about
/// the Anthropic key.
#[tokio::test]
async fn saving_non_platform_claude_model_without_anthropic_key_is_refused() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_key(ws, KeyProvider::OpenAi, false).await;
    let mut b = h.login(ALICE, "Alice").await;

    let r = b
        .submit(
            &new_url(ws),
            &format!("/console/w/{ws}/agents"),
            &agent_form("Writer", "writer", MODEL_A),
        )
        .await;

    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(r.body.contains("Anthropic"), "names the key needed");
    assert!(h.agent(ws, "writer").is_none());
}

/// tenant-model-credentials 更換與移除租戶 Key: "Agent 存的模型與 effort MUST
/// 保留，以便重新登記 Key 後恢復使用". The workspace has only an OpenAI key, so
/// the settings tab shows a model select; an agent saved with
/// `claude-opus-5-5` (its Anthropic key was removed) is renamed through the
/// form as a browser submits it. The saved model must survive.
#[tokio::test]
async fn renaming_agent_keeps_saved_model_pending_a_key() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_key(ws, KeyProvider::OpenAi, false).await;
    stored_agent(&h, ws, "writer", MODEL_A, Effort::High).await;
    let mut b = h.login(ALICE, "Alice").await;
    let url = agent_url(ws, "writer");

    let page = b.get(&url).await;
    assert!(shows(
        &page.body,
        &en().t2(
            "agents-model-stored-pending",
            "model",
            MODEL_A,
            "provider",
            "Anthropic"
        )
    ));
    // What the browser sends for the select: the selected option, or the
    // first one (the empty placeholder) when none is selected.
    let model = selected(&page.body).unwrap_or_default();

    let r = b
        .submit(
            &url,
            &url,
            &[
                ("section", "settings"),
                ("name", "Renamed writer"),
                ("slug", "writer"),
                ("model", model.as_str()),
                ("instructions", "Answer briefly."),
            ],
        )
        .await;

    assert_eq!(
        r.status,
        StatusCode::SEE_OTHER,
        "rename must succeed: {}",
        r.body
    );
    let a = h.agent(ws, "writer").unwrap();
    assert_eq!(a.name, "Renamed writer");
    assert_eq!(
        a.model, MODEL_A,
        "saved model must be kept for when the Anthropic key is registered again \
         (form sent model={model:?})"
    );
}

// ----- Agent 列表篩選 / 工作區總覽 --------------------------------------------

/// Agent 列表篩選 "沒有 Key 的 Agent 不需要處理" + 工作區總覽 "模型不可用的
/// Agent 計入摘要": an enabled agent saved with `gpt-6.1-sol` and no OpenAI
/// key is not "needs attention"; the list shows it on the platform model.
#[tokio::test]
async fn openai_agent_without_key_is_not_needing_attention() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    stored_agent(&h, ws, "gpt", GPT, Effort::High).await;
    stored_agent(&h, ws, "plain", PLATFORM, Effort::Medium).await;
    let mut b = h.login(ALICE, "Alice").await;

    let att = b
        .get(&format!("/console/w/{ws}/agents?filter=attention"))
        .await;
    assert_eq!(att.status, StatusCode::OK);
    assert!(
        !att.body.contains("/agents/gpt\""),
        "not listed under needs attention"
    );
    let all = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(all.body.contains("/agents/gpt\""), "listed under all");
    assert!(!shows(&all.body, &en().t("agents-status-key-invalid")));
    let row_start = all.body.find("/agents/gpt\"").unwrap();
    let row_end = all.body[row_start..]
        .find("</tr>")
        .map(|e| row_start + e)
        .unwrap_or(all.body.len());
    let row = &all.body[row_start..row_end];
    assert!(
        row.contains(PLATFORM),
        "row shows the platform model: {row}"
    );

    let ov = b.get(&format!("/console/w/{ws}")).await;
    assert_eq!(ov.status, StatusCode::OK);
    assert!(!shows(
        &ov.body,
        &en().n("alert-key-invalid-title", "count", 1)
    ));
}

/// Agent 列表篩選 "修正連結" (still applies): an agent on an invalid
/// workspace key is listed under needs attention with a link to the keys.
#[tokio::test]
async fn agent_on_invalid_workspace_key_needs_attention() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    h.add_key(ws, KeyProvider::OpenAi, true).await;
    stored_agent(&h, ws, "gpt", GPT, Effort::High).await;
    stored_agent(&h, ws, "plain", PLATFORM, Effort::Medium).await;
    let mut b = h.login(ALICE, "Alice").await;

    let att = b
        .get(&format!("/console/w/{ws}/agents?filter=attention"))
        .await;
    assert!(att.body.contains("/agents/gpt\""), "{}", att.body);
    assert!(!att.body.contains("/agents/plain\""));
    assert!(att.body.contains("/settings#model-keys"));
}

// ----- 公開首頁介紹的功能 ---------------------------------------------------

/// "首頁說明模型與費用": the landing page says the quota uses a model chosen by
/// the platform and that an own key lets the workspace choose Claude or
/// OpenAI models, outside the quota.
#[tokio::test]
async fn landing_page_explains_platform_model_and_own_key_choice() {
    let h = H::new().await;
    let mut b = h.browser();
    b.accept_language = Some("en".into());

    let page = b.get("/").await;

    assert_eq!(page.status, StatusCode::OK);
    let text = page.body.to_lowercase();
    assert!(text.contains("platform"), "mentions the platform's choice");
    assert!(text.contains("claude") && text.contains("openai"));
    assert!(
        shows(&page.body, &en().t("landing-feature-cost-body")),
        "model/fee copy present"
    );
    let copy = en().t("landing-feature-cost-body").to_lowercase();
    assert!(copy.contains("chosen by the platform") || copy.contains("platform"));
    assert!(copy.contains("own"), "own key: {copy}");
    assert!(copy.contains("quota"), "own key outside the quota: {copy}");
}

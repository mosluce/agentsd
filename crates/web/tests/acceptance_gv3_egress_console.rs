//! gvisor-sandbox task 4.4 / design D7 acceptance (independent tester,
//! round 1), console side: when the platform's egress probe failed, the
//! workspace overview and the agent edit page say that internet access is
//! off, in every console language; the operator's reason (addresses, probe
//! output) never reaches tenants; workspaces without an enabled internet
//! agent see no banner; the locale files keep identical key sets.

mod acceptance_mt3_common;

use std::collections::BTreeSet;
use std::path::Path;

use acceptance_mt3_common::*;
use agents_core::sandbox::{EgressStatus, NetworkMode};
use agents_core::{AgentId, TenantId};
use agents_store::AgentDefinition;
use agents_web::console::{Lang, Tr};
use axum::http::StatusCode;

const REASON: &str = "a sandbox on the egress network can reach addresses that must be \
                      blocked: 169.254.169.254:80 (cloud metadata service): connected; \
                      10.77.1.2:5432 (configured probe target): refused";

fn unavailable() -> EgressStatus {
    EgressStatus::Unavailable {
        reason: REASON.to_owned(),
    }
}

async fn add_agent(h: &H, ws: TenantId, slug: &str, network: NetworkMode, disabled: bool) {
    h.directory
        .create(
            ws,
            AgentDefinition {
                slug: AgentId::new(slug).unwrap(),
                name: slug.to_uppercase(),
                model: MODEL_B.into(),
                effort: Default::default(),
                network,
                instructions: String::new(),
                connectors: vec![],
                resources: None,
                disabled,
            },
        )
        .await
        .unwrap();
}

fn no_reason_leak(body: &str) {
    for needle in [
        "169.254.169.254",
        "10.77.1.2",
        "probe target",
        "egress network",
    ] {
        assert!(!body.contains(needle), "operator detail {needle:?} leaked");
    }
}

/// The banner is shown in each console language, with the right count.
#[tokio::test]
async fn overview_banner_in_every_language_with_count() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    add_agent(&h, ws, "web-a", NetworkMode::Egress, false).await;
    add_agent(&h, ws, "web-b", NetworkMode::Egress, false).await;
    add_agent(&h, ws, "offline", NetworkMode::None, false).await;
    add_agent(&h, ws, "paused", NetworkMode::Egress, true).await;
    h.egress.set(unavailable());
    let mut b = h.login(ALICE, "Alice").await;
    for (accept, lang) in [("en", Lang::En), ("ja", Lang::Ja), ("zh-TW", Lang::ZhHant)] {
        b.cookies.remove("lang");
        b.accept_language = Some(accept.into());
        let page = b.get(&format!("/console/w/{ws}")).await;
        assert_eq!(page.status, StatusCode::OK);
        let tr = Tr::new(lang);
        assert!(
            shows(&page.body, &tr.t("alert-egress-unavailable-title")),
            "{accept}: banner title missing"
        );
        // Two enabled internet agents; the disabled one is not counted.
        assert!(
            shows(&page.body, &tr.n("alert-egress-unavailable", "count", 2)),
            "{accept}: banner text for 2 agents missing"
        );
        no_reason_leak(&page.body);
        let edit = b.get(&format!("/console/w/{ws}/agents/web-a/tools")).await;
        assert_eq!(edit.status, StatusCode::OK);
        assert!(
            shows(&edit.body, &tr.t("agents-network-egress-unavailable")),
            "{accept}: agent edit page notice missing"
        );
        no_reason_leak(&edit.body);
    }
}

/// Only disabled or offline agents: no overview banner. Another workspace on
/// the same platform with an internet agent does see it.
#[tokio::test]
async fn banner_only_for_workspaces_with_an_enabled_internet_agent() {
    let h = H::new().await;
    let quiet = h.ws("Quiet", BOB).await;
    add_agent(&h, quiet, "offline", NetworkMode::None, false).await;
    add_agent(&h, quiet, "paused", NetworkMode::Egress, true).await;
    let busy = h.ws("Busy", CAROL).await;
    add_agent(&h, busy, "web", NetworkMode::Egress, false).await;
    h.egress.set(unavailable());
    let tr = Tr::new(Lang::En);
    let title = tr.t("alert-egress-unavailable-title");

    let mut bob = h.login(BOB, "Bob").await;
    let page = bob.get(&format!("/console/w/{quiet}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!shows(&page.body, &title), "no internet agent: no banner");

    let mut carol = h.login(CAROL, "Carol").await;
    let page = carol.get(&format!("/console/w/{busy}")).await;
    assert!(shows(&page.body, &title));
    assert!(shows(
        &page.body,
        &tr.n("alert-egress-unavailable", "count", 1)
    ));

    // The probe passes after the operator fixed the host and restarted.
    h.egress.set(EgressStatus::Available);
    let page = carol.get(&format!("/console/w/{busy}")).await;
    assert!(!shows(&page.body, &title));
    let edit = carol
        .get(&format!("/console/w/{busy}/agents/web/tools"))
        .await;
    assert!(!shows(
        &edit.body,
        &tr.t("agents-network-egress-unavailable")
    ));
    for body in bob.all_bodies().iter().chain(carol.all_bodies().iter()) {
        no_reason_leak(body);
    }
}

fn keys(path: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with([' ', '#', '\t']) && !l.is_empty())
        .filter_map(|l| l.split_once(" =").map(|(k, _)| k.trim().to_owned()))
        .collect()
}

/// The new keys exist in all three locales, in the console and in the UX
/// docs, and every locale file has the same key set.
#[test]
fn egress_keys_in_every_locale_and_identical_key_sets() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut sets = Vec::new();
    for base in ["crates/web/locales", "docs/console-ux/locales"] {
        for lang in ["en", "ja", "zh-Hant"] {
            let path = root.join(base).join(lang).join("console.ftl");
            let k = keys(&path);
            for key in [
                "alert-egress-unavailable-title",
                "alert-egress-unavailable",
                "alert-egress-unavailable-action",
                "agents-network-egress-unavailable",
            ] {
                assert!(k.contains(key), "{} lacks {key}", path.display());
            }
            sets.push((path, k));
        }
    }
    let (first_path, first) = &sets[0];
    for (path, k) in &sets[1..] {
        assert_eq!(
            k,
            first,
            "{} and {} differ",
            path.display(),
            first_path.display()
        );
    }
}

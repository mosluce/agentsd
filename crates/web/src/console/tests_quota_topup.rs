//! tenant-quota-topup 4.1: the top-up balance and quota states on the
//! overview and the usage page (web-console「查看用量」「工作區總覽」
//! 「額度狀態提醒」).

use agents_core::TenantId;

use super::*;

const USD: u64 = 1_000_000;

/// A workspace with a 20 USD monthly quota, an optional top-up and `spent`
/// micro-USD of platform usage this month.
/// When the quota of `ws`'s paying account resets (billing-accounts: its
/// current cycle's end).
async fn reset_date(h: &Harness, ws: TenantId) -> String {
    let account = h.store.operator().payer_account(ws).await.unwrap().unwrap();
    let cycle = h
        .store
        .billing()
        .current_cycle(account, h.clock.now())
        .await
        .unwrap();
    view::date(cycle.ends_at)
}

async fn setup(topup_usd: Option<i64>, spent: u64) -> (Harness, TenantId, Browser) {
    let h = Harness::new().await;
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    h.store
        .operator()
        .set_monthly_quota(ws, Some(20 * USD))
        .await
        .unwrap();
    if let Some(usd) = topup_usd {
        h.store
            .operator()
            .add_quota_entry(ws, usd * 1_000_000, "test")
            .await
            .unwrap()
            .unwrap();
    }
    if spent > 0 {
        let key = h.agent(ws, "writer").unwrap().key;
        h.store
            .tenant(ws)
            .record_usage(&usage(key, spent, 10))
            .await
            .unwrap();
    }
    (h, ws, b)
}

/// 「顯示加購餘額」+「使用加購中」: quota 20, top-up 10, spent 23.
#[tokio::test]
async fn on_topup_shows_the_remaining_topup_and_an_info_alert() {
    let (_h, ws, mut b) = setup(Some(10), 23 * USD).await;
    let tr = Tr::new(Lang::En);
    let left = tr.t1(
        "usage-quota-topup-remaining",
        "remaining",
        view::usd(7 * USD),
    );

    let usage = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(usage.status, StatusCode::OK);
    assert!(has(&usage.body, &left), "{}", usage.body);
    assert!(has(&usage.body, &tr.t("usage-quota-on-topup")));
    assert!(has(&usage.body, &tr.t("alert-quota-on-topup-title")));
    assert!(!has(&usage.body, &tr.t("alert-quota-exhausted-title")));
    assert!(usage.body.contains("meter meter--info"));

    let overview = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(&overview.body, &left));
    assert!(has(&overview.body, &tr.t("alert-quota-on-topup-title")));
    assert!(!has(&overview.body, &tr.t("alert-quota-exhausted-title")));
}

/// 「全部用盡」: quota 20, top-up 10, spent 30.
#[tokio::test]
async fn both_spent_shows_exhausted_with_the_topup_wording() {
    let (h, ws, mut b) = setup(Some(10), 30 * USD).await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(&page.body, &tr.t("alert-quota-exhausted-title")));
    let body = tr.t2(
        "alert-quota-exhausted-topup",
        "quota",
        view::usd(20 * USD),
        "resetDate",
        reset_date(&h, ws).await,
    );
    assert!(has(&page.body, &body), "{}", page.body);
    assert!(!has(&page.body, &tr.t("alert-quota-on-topup-title")));
    assert!(has(
        &page.body,
        &tr.t1("usage-quota-topup-remaining", "remaining", view::usd(0))
    ));
}

/// 「沒有加購的租戶」「沒有加購時月度額度用完」: unchanged behaviour.
#[tokio::test]
async fn without_topups_nothing_about_topups_is_shown() {
    let (h, ws, mut b) = setup(None, 21 * USD).await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(has(&page.body, &tr.t("alert-quota-exhausted-title")));
    let body = tr.t2(
        "alert-quota-exhausted",
        "quota",
        view::usd(20 * USD),
        "resetDate",
        reset_date(&h, ws).await,
    );
    assert!(has(&page.body, &body));
    let marker = tr.t1("usage-quota-topup-remaining", "remaining", "");
    assert!(!page.body.contains(marker.trim()), "{}", page.body);
    assert!(!has(&page.body, &tr.t("alert-quota-on-topup-title")));
}

/// Top-up left with the monthly quota not yet spent: only the extra line,
/// no alert; the 80 % warning still looks at the monthly quota alone.
#[tokio::test]
async fn topup_line_and_monthly_warning_before_the_quota_is_spent() {
    let (_h, ws, mut b) = setup(Some(10), 17 * USD).await;
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}")).await;
    assert!(has(
        &page.body,
        &tr.t1(
            "usage-quota-topup-remaining",
            "remaining",
            view::usd(10 * USD)
        )
    ));
    assert!(has(
        &page.body,
        &tr.n("alert-quota-warning-title", "percent", 85)
    ));
    assert!(!has(&page.body, &tr.t("alert-quota-on-topup-title")));
}

/// Pages render in every language with a top-up.
#[tokio::test]
async fn topup_pages_render_in_every_language() {
    let (h, ws, _) = setup(Some(10), 23 * USD).await;
    for (lang, code) in [
        (Lang::En, "en"),
        (Lang::ZhHant, "zh-Hant"),
        (Lang::Ja, "ja"),
    ] {
        let mut b = h.signed_in(OWNER, "Mei").await;
        b.accept_language = Some(code.into());
        let tr = Tr::new(lang);
        let page = b.get(&format!("/console/w/{ws}/usage")).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(
            has(&page.body, &tr.t("alert-quota-on-topup-title")),
            "{code}: {}",
            page.body
        );
        assert!(has(
            &page.body,
            &tr.t1(
                "usage-quota-topup-remaining",
                "remaining",
                view::usd(7 * USD)
            )
        ));
    }
}

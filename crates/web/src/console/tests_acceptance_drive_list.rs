//! console-drive-list-paging tasks 5.1 and 5.2, from the delta spec of
//! "管理可存取的檔案": the Drive allow-list on the "Google services" tab is
//! paged (25 per page), searchable by name, filterable by kind and sortable,
//! with the view in `drive_*` URL parameters and kept across a removal.

use agents_core::{AgentKey, TenantId};

use super::super::DriveFileView;
use super::google_tab::FakeGoogle;
use super::*;

const FOLDER: &str = "application/vnd.google-apps.folder";

fn en() -> Tr {
    Tr::new(Lang::En)
}

/// Mei (OWNER) with workspace "Acme" and the agent `writer`, Drive
/// connected, holding `files`.
async fn setup(files: Vec<DriveFileView>) -> (Harness, Browser, TenantId) {
    let h = Harness::with_google(true, false).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &agent_fields("Writer", "writer", "claude-sonnet-5-5"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    b.get(resp.location()).await;
    let key = key(&h, ws);
    {
        let mut s = fake(&h).state.lock().unwrap();
        s.drive_connected.insert(key, true);
        s.files.insert(key, files);
    }
    (h, b, ws)
}

fn key(h: &Harness, ws: TenantId) -> AgentKey {
    h.directory
        .by_slug(ws, &agents_core::AgentId::new("writer").unwrap())
        .unwrap()
        .key
}

fn fake(h: &Harness) -> &FakeGoogle {
    h.google.as_deref().expect("platform offers Google")
}

fn tab(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/writer/google")
}

fn file(id: &str, name: &str, mime: &str, day: u32) -> DriveFileView {
    DriveFileView {
        id: id.into(),
        name: name.into(),
        mime_type: mime.into(),
        created_by_agent: false,
        link_shared: false,
        added_at: format!("2026-11-{day:02}T00:00:00Z").parse().unwrap(),
    }
}

/// `n` text files `f00`…, one per minute so the newest is the last.
fn many(n: usize) -> Vec<DriveFileView> {
    (0..n)
        .map(|i| DriveFileView {
            added_at: chrono::DateTime::from_timestamp(1_790_000_000 + 60 * i as i64, 0).unwrap(),
            ..file(
                &format!("f{i:02}"),
                &format!("file {i:02}"),
                "text/plain",
                1,
            )
        })
        .collect()
}

/// The file ids listed on the page, in order (remove checkboxes).
fn listed(body: &str) -> Vec<String> {
    body.split("name=\"file\" value=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap().to_owned())
        .collect()
}

/// `href`s of the pager links (`rel` = `prev` or `next`), unescaped.
fn pager(body: &str, rel: &str) -> Option<String> {
    let marker = format!("rel=\"{rel}\" href=\"");
    body.split(&marker).nth(1).map(|s| {
        s.split('"')
            .next()
            .unwrap()
            .replace("&amp;", "&")
            .replace("&#38;", "&")
    })
}

fn three() -> Vec<DriveFileView> {
    vec![
        file("f1", "週報表.xlsx", "text/csv", 1),
        file("f2", "Monthly Report", "text/plain", 2),
        file("f3", "會議紀錄", "text/plain", 3),
    ]
}

#[tokio::test]
async fn the_list_shows_newest_first_with_a_count() {
    let tr = en();
    let (_h, mut b, ws) = setup(vec![
        file("f1", "Picked", "text/plain", 1),
        file("d1", "Folder", FOLDER, 2),
        file("f2", "Made", "text/plain", 3),
    ])
    .await;
    let page = b.get(&tab(ws)).await;
    assert_eq!(listed(&page.body), ["f2", "d1", "f1"]);
    assert!(has(
        &page.body,
        &tr.n("agents-google-drive-count", "total", 3)
    ));
    assert!(has(&page.body, &tr.t("agents-google-drive-folder-hint")));
    assert!(page.body.contains("id=\"drive-filter\""));
    // One page: no pager.
    assert!(!page.body.contains("id=\"drive-pages\""));
}

#[tokio::test]
async fn sixty_entries_make_three_pages() {
    let tr = en();
    let (_h, mut b, ws) = setup(many(60)).await;
    let page = b.get(&tab(ws)).await;
    let ids = listed(&page.body);
    assert_eq!(ids.len(), 25);
    assert_eq!(ids[0], "f59");
    assert!(has(
        &page.body,
        &tr.t2("agents-google-drive-page", "page", 1, "pages", 3)
    ));
    assert!(has(
        &page.body,
        &tr.n("agents-google-drive-count", "total", 60)
    ));
    assert!(pager(&page.body, "prev").is_none());
    let next = pager(&page.body, "next").unwrap();
    assert_eq!(next, format!("{}?drive_page=2#drive", tab(ws)));

    let page = b.get(&format!("{}?drive_page=3", tab(ws))).await;
    let ids = listed(&page.body);
    assert_eq!(ids.len(), 10);
    assert_eq!(ids[9], "f00");
    assert!(pager(&page.body, "next").is_none());
    assert_eq!(
        pager(&page.body, "prev").unwrap(),
        format!("{}?drive_page=2#drive", tab(ws))
    );
}

#[tokio::test]
async fn names_are_searched_case_insensitively_and_literally() {
    let tr = en();
    let mut files = three();
    files.push(file("f4", "100%_done", "text/plain", 4));
    files.push(file("f5", "100 done", "text/plain", 5));
    let (_h, mut b, ws) = setup(files).await;

    let page = b.get(&format!("{}?drive_q=report", tab(ws))).await;
    assert_eq!(listed(&page.body), ["f2"]);
    assert!(has(
        &page.body,
        &tr.n2(
            "agents-google-drive-count-matched",
            "matched",
            1,
            "total",
            5
        )
    ));
    // The form keeps the search, and offers to clear it.
    assert!(
        page.body
            .contains("name=\"drive_q\" maxlength=\"100\" value=\"report\"")
    );
    assert!(has(&page.body, &tr.t("agents-google-drive-filter-clear")));

    let page = b
        .get(&format!("{}?drive_q=%E5%A0%B1%E8%A1%A8", tab(ws)))
        .await;
    assert_eq!(listed(&page.body), ["f1"]);
    let page = b.get(&format!("{}?drive_q=%25_", tab(ws))).await;
    assert_eq!(listed(&page.body), ["f4"]);
}

#[tokio::test]
async fn kinds_filter_alone_and_with_a_search() {
    let (_h, mut b, ws) = setup(vec![
        file("f1", "報表 A", "text/plain", 1),
        file("f2", "其他", "text/plain", 2),
        file("d1", "報表資料夾", FOLDER, 3),
    ])
    .await;
    let page = b.get(&format!("{}?drive_kind=folder", tab(ws))).await;
    assert_eq!(listed(&page.body), ["d1"]);
    assert!(page.body.contains("<option value=\"folder\" selected>"));
    let page = b
        .get(&format!(
            "{}?drive_kind=file&drive_q=%E5%A0%B1%E8%A1%A8",
            tab(ws)
        ))
        .await;
    assert_eq!(listed(&page.body), ["f1"]);
}

#[tokio::test]
async fn the_four_orders() {
    let (_h, mut b, ws) = setup(vec![
        file("f1", "banana", "text/plain", 1),
        file("f2", "Cherry", "text/plain", 2),
        file("f3", "apple", "text/plain", 3),
    ])
    .await;
    for (sort, want) in [
        ("added_desc", ["f3", "f2", "f1"]),
        ("added_asc", ["f1", "f2", "f3"]),
        ("name_asc", ["f3", "f1", "f2"]),
        ("name_desc", ["f2", "f1", "f3"]),
    ] {
        let page = b.get(&format!("{}?drive_sort={sort}", tab(ws))).await;
        assert_eq!(listed(&page.body), want, "{sort}");
        assert!(
            page.body
                .contains(&format!("<option value=\"{sort}\" selected>")),
            "{sort}"
        );
    }
}

#[tokio::test]
async fn applying_conditions_starts_at_the_first_page() {
    let (_h, mut b, ws) = setup(many(60)).await;
    let page = b.get(&format!("{}?drive_page=3", tab(ws))).await;
    // The filter form is a GET without a page field.
    let form = page
        .body
        .split("id=\"drive-filter\"")
        .nth(1)
        .unwrap()
        .split("</form>")
        .next()
        .unwrap();
    assert!(page.body.contains(&format!(
        "<form method=\"get\" action=\"{}#drive\" class=\"btn-row\" id=\"drive-filter\"",
        tab(ws)
    )));
    assert!(!form.contains("drive_page"));
}

#[tokio::test]
async fn the_url_keeps_the_view() {
    let (_h, mut b, ws) = setup(
        (0..30)
            .map(|i| {
                file(
                    &format!("f{i:02}"),
                    &format!("報表 {i:02}"),
                    "text/plain",
                    1,
                )
            })
            .collect(),
    )
    .await;
    let url = format!(
        "{}?drive_q=%E5%A0%B1%E8%A1%A8&drive_kind=file&drive_sort=name_desc&drive_page=2",
        tab(ws)
    );
    let page = b.get(&url).await;
    assert_eq!(listed(&page.body).len(), 5);
    assert_eq!(listed(&page.body)[0], "f04");
    assert!(page.body.contains("value=\"報表\""));
    assert!(page.body.contains("<option value=\"file\" selected>"));
    assert!(page.body.contains("<option value=\"name_desc\" selected>"));
    // Reloading shows the same.
    assert_eq!(listed(&b.get(&url).await.body), listed(&page.body));
}

#[tokio::test]
async fn bad_parameters_show_the_default_view_without_an_error() {
    let (_h, mut b, ws) = setup(three()).await;
    let default = listed(&b.get(&tab(ws)).await.body);
    for q in [
        "drive_sort=sideways",
        "drive_kind=pictures",
        "drive_page=0",
        "drive_page=abc",
        "drive_page=-1",
    ] {
        let page = b.get(&format!("{}?{q}", tab(ws))).await;
        assert_eq!(page.status, StatusCode::OK, "{q}");
        assert_eq!(listed(&page.body), default, "{q}");
        assert!(!page.body.contains("aria-invalid"), "{q}");
    }
}

#[tokio::test]
async fn a_page_past_the_end_shows_the_last_one() {
    let tr = en();
    let (_h, mut b, ws) = setup(many(30)).await;
    let page = b.get(&format!("{}?drive_page=9", tab(ws))).await;
    assert_eq!(listed(&page.body), ["f04", "f03", "f02", "f01", "f00"]);
    assert!(has(
        &page.body,
        &tr.t2("agents-google-drive-page", "page", 2, "pages", 2)
    ));
}

#[tokio::test]
async fn no_match_is_told_apart_from_an_empty_list() {
    let tr = en();
    let (h, mut b, ws) = setup(three()).await;
    let page = b.get(&format!("{}?drive_q=zzz", tab(ws))).await;
    assert!(listed(&page.body).is_empty());
    assert!(has(&page.body, &tr.t("agents-google-drive-no-match")));
    assert!(!has(&page.body, &tr.t("agents-google-drive-files-empty")));
    assert!(page.body.contains(&format!("href=\"{}#drive\"", tab(ws))));
    // Adding files is still offered.
    assert!(
        page.body
            .contains(&format!("action=\"{}/drive/pick\"", tab(ws)))
    );

    fake(&h).state.lock().unwrap().files.clear();
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-google-drive-files-empty")));
    assert!(!has(&page.body, &tr.t("agents-google-drive-no-match")));
    assert!(!page.body.contains("id=\"drive-filter\""));
}

#[tokio::test]
async fn clearing_goes_back_to_the_default_view() {
    let (_h, mut b, ws) = setup(three()).await;
    let page = b
        .get(&format!(
            "{}?drive_q=x&drive_kind=folder&drive_sort=name_asc",
            tab(ws)
        ))
        .await;
    let clear = format!("{}#drive", tab(ws));
    assert!(page.body.contains(&format!("href=\"{clear}\"")));
    let page = b.get(&tab(ws)).await;
    assert_eq!(listed(&page.body), ["f3", "f2", "f1"]);
    // Without conditions, nothing to clear.
    assert!(!has(
        &page.body,
        &en().t("agents-google-drive-filter-clear")
    ));
}

#[tokio::test]
async fn removal_comes_back_to_the_same_view() {
    let tr = en();
    let (h, mut b, ws) = setup(
        (0..30)
            .map(|i| {
                file(
                    &format!("f{i:02}"),
                    &format!("報表 {i:02}"),
                    "text/plain",
                    1,
                )
            })
            .collect(),
    )
    .await;
    let view = format!(
        "{}?drive_q=%E5%A0%B1%E8%A1%A8&drive_sort=name_asc&drive_page=2",
        tab(ws)
    );
    let page = b.get(&view).await;
    assert_eq!(listed(&page.body), ["f25", "f26", "f27", "f28", "f29"]);
    // The remove form carries the view.
    for (k, v) in [
        ("drive_q", "報表"),
        ("drive_sort", "name_asc"),
        ("drive_page", "2"),
    ] {
        assert!(
            page.body.contains(&format!(
                "<input type=\"hidden\" name=\"{k}\" value=\"{v}\">"
            )),
            "{k}"
        );
    }
    let fields = [
        ("drive_q", "報表"),
        ("drive_sort", "name_asc"),
        ("drive_page", "2"),
    ];
    let mut with = fields.to_vec();
    with.push(("file", "f27"));
    let resp = b
        .post(&format!("{}/drive/remove", tab(ws)), &page.csrf(), &with)
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let back = resp.location().to_owned();
    assert_eq!(
        back,
        format!(
            "{}?drive_q=%E5%A0%B1%E8%A1%A8&drive_sort=name_asc&drive_page=2#drive",
            tab(ws)
        )
    );
    // The fake does not remove: drop it the way the connector would.
    fake(&h)
        .state
        .lock()
        .unwrap()
        .files
        .get_mut(&key(&h, ws))
        .unwrap()
        .retain(|f| f.id != "f27");
    let page = b.get(back.split('#').next().unwrap()).await;
    assert_eq!(listed(&page.body), ["f25", "f26", "f28", "f29"]);
    assert!(has(
        &page.body,
        &tr.msg(&Message::new("agents-google-flash-removed").num("count", 1))
    ));

    // Nothing selected keeps the view too.
    let resp = b
        .post(&format!("{}/drive/remove", tab(ws)), &page.csrf(), &fields)
        .await;
    assert_eq!(resp.location(), back);
}

#[tokio::test]
async fn a_page_emptied_by_a_removal_shows_the_last_one_left() {
    let (h, mut b, ws) = setup(many(26)).await;
    let page = b.get(&format!("{}?drive_page=2", tab(ws))).await;
    assert_eq!(listed(&page.body), ["f00"]);
    let resp = b
        .post(
            &format!("{}/drive/remove", tab(ws)),
            &page.csrf(),
            &[("drive_page", "2"), ("file", "f00")],
        )
        .await;
    let back = resp.location().to_owned();
    assert_eq!(back, format!("{}?drive_page=2#drive", tab(ws)));
    fake(&h)
        .state
        .lock()
        .unwrap()
        .files
        .get_mut(&key(&h, ws))
        .unwrap()
        .retain(|f| f.id != "f00");
    let page = b.get(back.split('#').next().unwrap()).await;
    let ids = listed(&page.body);
    assert_eq!(ids.len(), 25);
    assert_eq!(ids[0], "f25");
}

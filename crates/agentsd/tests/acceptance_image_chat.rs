//! Blind acceptance tests of agent-image-input (chat side): inbound
//! messages with attachments served by a local HTTP server go through the
//! assembled platform's chat path; image attachments reach the first model
//! request as image blocks (at most 5 per message, notes for the rest),
//! non-image attachments behave as before, and the original files stay in
//! the agent's workspace inbox.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;

use agents_agent_loop::testing::text_response;
use agents_core::channel::Attachment;
use agents_core::testing::TEST_TENANT_ID;
use agents_model::MessagesRequest;
use axum::extract::Path as AxPath;
use axum::http::StatusCode;
use common::*;
use image::{ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

// ---------------------------------------------------------------- helpers

/// A small opaque PNG with a colour derived from `seed`.
fn png_bytes(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let img = RgbImage::from_fn(w, h, |x, y| {
        Rgb([seed, (x % 251) as u8 ^ seed, (y % 241) as u8])
    });
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

fn png_with_alpha(w: u32, h: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(w, h, |x, _| Rgba([10, 20, 30, (x % 256) as u8]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        s.push(T[(n >> 18) as usize & 63] as char);
        s.push(T[(n >> 12) as usize & 63] as char);
        s.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        s.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    s
}

/// Serves `files` (name → bytes) at `/f/<name>`; returns the base URL.
async fn serve(files: Vec<(String, Vec<u8>)>) -> String {
    let files: Arc<HashMap<String, Vec<u8>>> = Arc::new(files.into_iter().collect());
    let app = axum::Router::new().route(
        "/f/{name}",
        axum::routing::get(move |AxPath(name): AxPath<String>| {
            let files = files.clone();
            async move {
                match files.get(&name) {
                    Some(b) => (StatusCode::OK, b.clone()),
                    None => (StatusCode::NOT_FOUND, Vec::new()),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/f")
}

fn attachment(base: &str, name: &str, bytes: &[u8]) -> Attachment {
    Attachment {
        filename: name.into(),
        url: format!("{base}/{name}"),
        size: bytes.len() as u64,
    }
}

/// Sends a message with `files` as attachments in `thread` and returns the
/// message id (the inbox directory name).
async fn send_with(p: &Platform, thread: &str, text: &str, files: &[(String, Vec<u8>)]) -> String {
    let base = serve(files.to_vec()).await;
    let mut msg = message("chan", thread, text);
    msg.attachments = files.iter().map(|(n, b)| attachment(&base, n, b)).collect();
    let id = msg.message_id.clone();
    let before = p.sent_texts().len();
    p.assembly.chat.handle_for(TEST_TENANT_ID, msg).await;
    assert_eq!(p.sent_texts().len(), before + 1, "one reply per message");
    id
}

fn image_blocks(req: &MessagesRequest) -> Vec<(String, String)> {
    req.messages
        .iter()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| b["type"] == "image")
        .map(|b| {
            (
                b["source"]["media_type"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                b["source"]["data"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

fn last_user_text(req: &MessagesRequest) -> String {
    let last = req.messages.last().unwrap();
    last["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "text")
        .map(|b| b["text"].as_str().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn platform() -> Platform {
    let p = Platform::new().await;
    p.bind("chan", "agent-a").await;
    p
}

// ------------------------------------------------- discord-channel 在 thread 中傳送截圖

#[tokio::test]
async fn screenshot_in_a_thread_reaches_the_first_request_and_the_workspace() {
    let p = platform().await;
    p.provider
        .push_response(text_response("It is a 404 error page."));
    let shot = png_bytes(800, 600, 7);
    let mid = send_with(
        &p,
        "thread-err",
        "這是什麼錯誤",
        &[("screenshot.png".into(), shot.clone())],
    )
    .await;
    assert_eq!(p.sent_texts().last().unwrap(), "It is a 404 error page.");

    let reqs = p.requests();
    assert_eq!(reqs.len(), 1, "answered without tools");
    let last = reqs[0].messages.last().unwrap();
    let content = last["content"].as_array().unwrap();
    let img = content
        .iter()
        .position(|b| b["type"] == "image")
        .unwrap_or_else(|| panic!("no image block: {last}"));
    let q = content
        .iter()
        .position(|b| b["type"] == "text" && b["text"].as_str().unwrap().contains("這是什麼錯誤"))
        .expect("question in request");
    assert!(img < q, "image before the question: {last}");
    // 800x600 PNG within limits: sent byte for byte.
    assert_eq!(
        image_blocks(&reqs[0]),
        vec![("image/png".to_owned(), b64(&shot))]
    );
    // The screenshot is also in the workspace and its path is named.
    let file = p
        .agent("agent-a")
        .workspace_dir
        .join("inbox")
        .join(&mid)
        .join("screenshot.png");
    assert_eq!(std::fs::read(&file).unwrap(), shot);
    let text = last_user_text(&reqs[0]);
    assert!(
        text.contains(&format!("/workspace/inbox/{mid}/screenshot.png")),
        "{text}"
    );

    // A text-only follow-up in the thread still shows the screenshot.
    p.provider.push_response(text_response("The URL is wrong."));
    let reply = p.say("chan", "thread-err", "怎麼修").await;
    assert_eq!(reply, "The URL is wrong.");
    let reqs = p.requests();
    assert_eq!(
        image_blocks(&reqs[1]),
        vec![("image/png".to_owned(), b64(&shot))]
    );
}

// ------------------------------------------------- 一次傳 7 張

#[tokio::test]
async fn seven_images_send_the_first_five_and_note_the_other_two() {
    let p = platform().await;
    p.provider.push_response(text_response("seen"));
    let files: Vec<(String, Vec<u8>)> = (1..=7u8)
        .map(|i| (format!("pic{i}.png"), png_bytes(40, 30, i * 20)))
        .collect();
    send_with(&p, "t7", "look at these", &files).await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), 1);
    let blocks = image_blocks(&reqs[0]);
    assert_eq!(blocks.len(), 5, "five images reach the model");
    let want: Vec<String> = files[..5].iter().map(|(_, b)| b64(b)).collect();
    assert_eq!(blocks.into_iter().map(|(_, d)| d).collect::<Vec<_>>(), want);

    let text = last_user_text(&reqs[0]);
    for name in ["pic6.png", "pic7.png"] {
        let line = text
            .split("\n\n")
            .find(|l| l.contains(name) && l.to_lowercase().contains("not shown"))
            .unwrap_or_else(|| panic!("no 'not shown' note for {name}: {text}"));
        let lower = line.to_lowercase();
        assert!(
            lower.contains("more than") || lower.contains("limit"),
            "the note gives the count limit as reason: {line}"
        );
    }
    for name in ["pic1.png", "pic5.png"] {
        assert!(
            !text
                .split("\n\n")
                .any(|l| l.contains(name) && l.to_lowercase().contains("not shown")),
            "{name} was shown: {text}"
        );
    }
    // All seven are still saved in the workspace.
    let ws = p.agent("agent-a").workspace_dir.join("inbox");
    let mut count = 0;
    for d in std::fs::read_dir(&ws).unwrap().flatten() {
        count += std::fs::read_dir(d.path()).unwrap().count();
    }
    assert_eq!(count, 7);
}

// ------------------------------------------------- 非圖片附件

#[tokio::test]
async fn pdf_attachment_is_not_sent_as_an_image_and_is_saved_as_before() {
    let p = platform().await;
    p.provider.push_response(text_response("a PDF"));
    let pdf = b"%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\ntrailer << >>\n%%EOF\n".to_vec();
    let mid = send_with(
        &p,
        "tpdf",
        "summarise this",
        &[("report.pdf".into(), pdf.clone())],
    )
    .await;
    let reqs = p.requests();
    assert!(image_blocks(&reqs[0]).is_empty());
    let text = last_user_text(&reqs[0]);
    assert!(
        text.contains(&format!("/workspace/inbox/{mid}/report.pdf")),
        "{text}"
    );
    assert!(
        !text.to_lowercase().contains("not shown"),
        "no image note: {text}"
    );
    let s = serde_json::to_string(&reqs[0].messages).unwrap();
    assert!(!s.contains("platform_image"), "{s}");
    let file = p
        .agent("agent-a")
        .workspace_dir
        .join("inbox")
        .join(&mid)
        .join("report.pdf");
    assert_eq!(std::fs::read(file).unwrap(), pdf);
}

// ------------------------------------------------- 圖片仍可用工具處理 / 手機高解析照片

#[tokio::test]
async fn original_image_stays_in_the_inbox_while_a_resized_copy_is_sent() {
    let p = platform().await;
    p.provider.push_response(text_response("ok"));
    let big = png_bytes(2400, 1200, 99);
    let mid = send_with(
        &p,
        "tbig",
        "make it grey and save it",
        &[("big.png".into(), big.clone())],
    )
    .await;
    let file = p
        .agent("agent-a")
        .workspace_dir
        .join("inbox")
        .join(&mid)
        .join("big.png");
    assert_eq!(
        std::fs::read(&file).unwrap(),
        big,
        "original unchanged in inbox"
    );
    let reqs = p.requests();
    let text = last_user_text(&reqs[0]);
    assert!(
        text.contains(&format!("/workspace/inbox/{mid}/big.png")),
        "{text}"
    );
    let blocks = image_blocks(&reqs[0]);
    assert_eq!(blocks.len(), 1);
    // The sent image is a downscaled copy (long edge 1568, opaque → JPEG).
    assert_ne!(blocks[0].1, b64(&big));
    assert_eq!(blocks[0].0, "image/jpeg");
}

#[tokio::test]
async fn transparent_large_image_is_resized_to_png() {
    let p = platform().await;
    p.provider.push_response(text_response("ok"));
    let big = png_with_alpha(2000, 300);
    send_with(&p, "talpha", "see", &[("alpha.png".into(), big)]).await;
    let blocks = image_blocks(&p.requests()[0]);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].0, "image/png");
}

// ------------------------------------------------- 副檔名不符 / 損毀的圖片

#[tokio::test]
async fn png_named_txt_is_sent_as_png() {
    let p = platform().await;
    p.provider.push_response(text_response("ok"));
    let png = png_bytes(64, 64, 3);
    send_with(&p, "ttxt", "what?", &[("photo.txt".into(), png.clone())]).await;
    assert_eq!(
        image_blocks(&p.requests()[0]),
        vec![("image/png".to_owned(), b64(&png))]
    );
}

#[tokio::test]
async fn corrupt_jpeg_is_noted_and_the_run_continues() {
    let p = platform().await;
    p.provider.push_response(text_response("fine"));
    let mut bad = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bad.extend(std::iter::repeat_n(0x42u8, 300));
    send_with(&p, "tbad", "and this?", &[("broken.jpg".into(), bad)]).await;
    assert_eq!(p.sent_texts().last().unwrap(), "fine");
    let reqs = p.requests();
    assert!(image_blocks(&reqs[0]).is_empty());
    let text = last_user_text(&reqs[0]);
    let note = text
        .split("\n\n")
        .find(|l| l.contains("broken.jpg") && l.to_lowercase().contains("not shown"))
        .unwrap_or_else(|| panic!("no note for the corrupt file: {text}"));
    assert!(note.to_lowercase().contains("could not be read"), "{note}");
}

#[tokio::test]
async fn image_and_pdf_together_only_the_image_is_sent() {
    let p = platform().await;
    p.provider.push_response(text_response("ok"));
    let png = png_bytes(32, 32, 1);
    let pdf = b"%PDF-1.7\n%%EOF\n".to_vec();
    let mid = send_with(
        &p,
        "tmix",
        "both",
        &[("doc.pdf".into(), pdf), ("pic.png".into(), png.clone())],
    )
    .await;
    let reqs = p.requests();
    assert_eq!(
        image_blocks(&reqs[0]),
        vec![("image/png".to_owned(), b64(&png))]
    );
    let text = last_user_text(&reqs[0]);
    assert!(
        text.contains(&format!("/workspace/inbox/{mid}/doc.pdf")),
        "{text}"
    );
    assert!(
        text.contains(&format!("/workspace/inbox/{mid}/pic.png")),
        "{text}"
    );
}

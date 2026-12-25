//! Blind acceptance tests for image validation / normalization
//! (OpenSpec change `agent-image-input`, spec `image-input`, design D2/D3).
//! Public API only: `agentsd::images::{prepare, sniff_media_type, ImageSkip, consts}`.

use std::io::Cursor;
use std::time::{Duration, Instant};

use agents_agent_loop::InputImage;
use agentsd::images::{
    ImageSkip, MAX_LONG_EDGE, MAX_PIXELS, MAX_SEND_BYTES, MAX_SIDE, MAX_SOURCE_BYTES, prepare,
    sniff_media_type,
};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use sha2::{Digest, Sha256};

const PATH: &str = "/workspace/inbox/m1/file";

// ---------- helpers ----------

/// Deterministic pseudo-random generator (xorshift) for noisy images.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u8 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 24) as u8
    }
}

/// A photo-like RGB image: smooth gradient plus some noise.
fn photo_like(w: u32, h: u32) -> RgbImage {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    RgbImage::from_fn(w, h, |x, y| {
        let n = rng.next() / 8;
        Rgb([
            ((x * 255 / w.max(1)) as u8).wrapping_add(n),
            ((y * 255 / h.max(1)) as u8).wrapping_add(n),
            (((x + y) * 127 / (w + h).max(1)) as u8).wrapping_add(n),
        ])
    })
}

fn encode(img: &DynamicImage, fmt: ImageFormat) -> Vec<u8> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, fmt).expect("encode test image");
    buf.into_inner()
}

fn jpeg(w: u32, h: u32) -> Vec<u8> {
    encode(
        &DynamicImage::ImageRgb8(photo_like(w, h)),
        ImageFormat::Jpeg,
    )
}

fn png_rgb(w: u32, h: u32) -> Vec<u8> {
    encode(&DynamicImage::ImageRgb8(photo_like(w, h)), ImageFormat::Png)
}

fn hex_sha256(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let mut c = Vec::with_capacity(4 + data.len());
    c.extend_from_slice(kind);
    c.extend_from_slice(data);
    out.extend_from_slice(&c);
    out.extend_from_slice(&crc32(&c).to_be_bytes());
}

/// A tiny PNG whose IHDR (valid CRC) declares `w`x`h` RGB 8-bit.
fn bomb_png(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    // A small zlib stream of zeros (stored/deflated, content irrelevant).
    let idat = [0x78, 0x9C, 0x63, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01];
    png_chunk(&mut out, b"IDAT", &idat);
    png_chunk(&mut out, b"IEND", &[]);
    out
}

/// Common invariants every accepted image must satisfy.
fn check_invariants(img: &InputImage) {
    assert_eq!(
        img.sha256,
        hex_sha256(&img.data),
        "sha256 must be hex SHA-256 of data"
    );
    assert_eq!(img.sha256.len(), 64);
    assert!(
        img.sha256
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "sha256 must be lowercase hex"
    );
    assert!(
        img.data.len() <= MAX_SEND_BYTES,
        "output {} > MAX_SEND_BYTES",
        img.data.len()
    );
    assert!(
        img.width.max(img.height) <= MAX_LONG_EDGE,
        "long edge over limit"
    );
    assert_eq!(
        sniff_media_type(&img.data),
        Some(img.media_type.as_str()),
        "media_type must match returned bytes"
    );
    let decoded = image::load_from_memory(&img.data).expect("returned data must decode");
    assert_eq!(
        (decoded.width(), decoded.height()),
        (img.width, img.height),
        "width/height must match returned data"
    );
}

// ---------- constants ----------

#[test]
fn constants_match_spec() {
    assert_eq!(MAX_SOURCE_BYTES, 20 * 1024 * 1024);
    assert_eq!(MAX_PIXELS, 40_000_000);
    assert_eq!(MAX_SIDE, 10_000);
    assert_eq!(MAX_LONG_EDGE, 1568);
    assert_eq!(MAX_SEND_BYTES, 3_750_000);
}

// ---------- 圖片附件作為模型輸入 ----------

#[test]
fn sniff_by_content_not_name() {
    assert_eq!(sniff_media_type(&png_rgb(4, 4)), Some("image/png"));
    assert_eq!(sniff_media_type(&jpeg(8, 8)), Some("image/jpeg"));
    assert_eq!(
        sniff_media_type(b"GIF89a\x01\x00\x01\x00"),
        Some("image/gif")
    );
    assert_eq!(
        sniff_media_type(b"GIF87a\x01\x00\x01\x00"),
        Some("image/gif")
    );
    assert_eq!(
        sniff_media_type(b"RIFF\x10\x00\x00\x00WEBPVP8L"),
        Some("image/webp")
    );
    assert_eq!(sniff_media_type(b"RIFF\x10\x00\x00\x00WAVEfmt "), None);
    assert_eq!(sniff_media_type(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n"), None);
    assert_eq!(sniff_media_type(b"hello world"), None);
    assert_eq!(sniff_media_type(b""), None);
}

#[tokio::test]
async fn png_named_txt_is_treated_as_png() {
    let bytes = png_rgb(64, 48);
    let img = prepare(bytes.clone(), "photo.txt", "/workspace/inbox/m1/photo.txt")
        .await
        .expect("PNG content named .txt must be accepted");
    assert_eq!(img.media_type, "image/png");
    assert_eq!(img.name, "photo.txt");
    assert_eq!(img.path, "/workspace/inbox/m1/photo.txt");
    check_invariants(&img);
}

#[tokio::test]
async fn jpeg_named_png_is_jpeg() {
    let img = prepare(jpeg(100, 80), "a.png", PATH).await.unwrap();
    assert_eq!(img.media_type, "image/jpeg");
    check_invariants(&img);
}

#[tokio::test]
async fn pdf_is_not_an_image() {
    let pdf = b"%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\ntrailer\n%%EOF\n".to_vec();
    assert_eq!(
        prepare(pdf, "doc.pdf", PATH).await,
        Err(ImageSkip::NotAnImage)
    );
    // Even if named like an image.
    let pdf = b"%PDF-1.4\n%%EOF\n".to_vec();
    assert_eq!(
        prepare(pdf, "doc.jpg", PATH).await,
        Err(ImageSkip::NotAnImage)
    );
    assert_eq!(
        ImageSkip::NotAnImage.reason(),
        None,
        "non-images get no note"
    );
}

#[tokio::test]
async fn gif_sends_first_frame_only() {
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame};
    let red = RgbaImage::from_pixel(40, 30, Rgba([255, 0, 0, 255]));
    let blue = RgbaImage::from_pixel(40, 30, Rgba([0, 0, 255, 255]));
    let mut buf = Vec::new();
    {
        let mut enc = GifEncoder::new(&mut buf);
        enc.encode_frames(vec![
            Frame::from_parts(red, 0, 0, Delay::from_numer_denom_ms(100, 1)),
            Frame::from_parts(blue, 0, 0, Delay::from_numer_denom_ms(100, 1)),
        ])
        .unwrap();
    }
    assert_eq!(sniff_media_type(&buf), Some("image/gif"));
    let img = prepare(buf.clone(), "anim.gif", PATH)
        .await
        .expect("GIF accepted");
    check_invariants(&img);
    assert_ne!(
        img.media_type, "image/gif",
        "GIF must be re-encoded (design D3)"
    );
    assert_ne!(img.data, buf);
    assert_eq!((img.width, img.height), (40, 30));
    let dec = image::load_from_memory(&img.data).unwrap().to_rgb8();
    for (x, y) in [(0, 0), (20, 15), (39, 29)] {
        let p = dec.get_pixel(x, y);
        assert!(
            p[0] > 200 && p[2] < 60,
            "pixel {x},{y} = {p:?}: expected first (red) frame"
        );
    }
}

// ---------- 圖片數量與大小限制 ----------

#[tokio::test]
async fn corrupt_jpg_is_unreadable() {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.extend((0..5000u32).map(|i| (i * 31 % 251) as u8));
    let r = prepare(bytes, "broken.jpg", PATH).await;
    assert_eq!(r, Err(ImageSkip::Unreadable));
    assert!(ImageSkip::Unreadable.reason().is_some());
}

#[tokio::test]
async fn corrupt_png_is_unreadable() {
    let mut bytes = png_rgb(200, 200);
    // Corrupt the IDAT payload region.
    let n = bytes.len();
    for b in &mut bytes[60..n - 20] {
        *b ^= 0x5A;
    }
    let r = prepare(bytes, "broken.png", PATH).await;
    assert_eq!(r, Err(ImageSkip::Unreadable));
}

#[tokio::test]
async fn truncated_jpeg_is_not_accepted() {
    let full = jpeg(640, 480);
    let truncated = full[..full.len() / 2].to_vec();
    let r = prepare(truncated, "half.jpg", PATH).await;
    assert!(r.is_err(), "truncated JPEG must not be accepted, got Ok");
    assert_eq!(r.unwrap_err(), ImageSkip::Unreadable);
}

#[tokio::test]
async fn decompression_bomb_rejected_quickly() {
    let bomb = bomb_png(50_000, 50_000);
    assert!(bomb.len() < 200);
    assert_eq!(sniff_media_type(&bomb), Some("image/png"));
    let start = Instant::now();
    let r = tokio::time::timeout(Duration::from_secs(5), prepare(bomb, "bomb.png", PATH))
        .await
        .expect("prepare on a decompression bomb must return quickly");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
    assert_eq!(
        r,
        Err(ImageSkip::TooManyPixels {
            width: 50_000,
            height: 50_000
        })
    );
    let reason = ImageSkip::TooManyPixels {
        width: 50_000,
        height: 50_000,
    }
    .reason()
    .unwrap();
    assert!(
        reason.contains("50000"),
        "reason should mention size: {reason}"
    );
}

#[tokio::test]
async fn one_side_over_10000_rejected() {
    // 12000 x 10 = 120k pixels: under pixel count but over the side limit.
    let r = prepare(bomb_png(12_000, 10), "wide.png", PATH).await;
    assert_eq!(
        r,
        Err(ImageSkip::TooManyPixels {
            width: 12_000,
            height: 10
        })
    );
}

#[tokio::test]
async fn pixel_count_over_40m_rejected() {
    // 8000 x 6000 = 48M pixels: each side ≤ 10000 but over 40M.
    let r = prepare(bomb_png(8_000, 6_000), "big.png", PATH).await;
    assert_eq!(
        r,
        Err(ImageSkip::TooManyPixels {
            width: 8_000,
            height: 6_000
        })
    );
}

#[tokio::test]
async fn source_over_20mb_is_too_large() {
    let mut bytes = png_rgb(16, 16);
    bytes.resize(MAX_SOURCE_BYTES + 1, 0);
    let r = prepare(bytes, "huge.png", PATH).await;
    assert_eq!(r, Err(ImageSkip::TooLarge));
    assert!(ImageSkip::TooLarge.reason().is_some());
}

// ---------- 圖片縮圖與重新編碼 ----------

#[tokio::test]
async fn phone_photo_downscaled_to_1568_jpeg() {
    let src = jpeg(4032, 3024);
    let src_copy = src.clone();
    let img = prepare(src, "IMG_0001.JPG", PATH)
        .await
        .expect("phone photo accepted");
    check_invariants(&img);
    assert_eq!(img.media_type, "image/jpeg");
    assert_eq!(img.width, 1568);
    assert!((1175..=1177).contains(&img.height), "height {}", img.height);
    assert_ne!(img.data, src_copy);
}

#[tokio::test]
async fn small_png_passes_through_byte_identical() {
    let src = png_rgb(800, 600);
    let img = prepare(src.clone(), "shot.png", PATH).await.unwrap();
    assert_eq!(img.data, src, "small PNG must be sent byte-for-byte");
    assert_eq!(img.media_type, "image/png");
    assert_eq!((img.width, img.height), (800, 600));
    check_invariants(&img);
}

#[tokio::test]
async fn small_jpeg_passes_through_byte_identical() {
    let src = jpeg(1568, 1000);
    let img = prepare(src.clone(), "a.jpg", PATH).await.unwrap();
    assert_eq!(img.data, src);
    check_invariants(&img);
}

#[tokio::test]
async fn small_webp_passes_through() {
    use image::ImageEncoder;
    use image::codecs::webp::WebPEncoder;
    let rgba = RgbaImage::from_fn(120, 90, |x, y| Rgba([x as u8, y as u8, 128, 255]));
    let mut buf = Vec::new();
    WebPEncoder::new_lossless(&mut buf)
        .write_image(rgba.as_raw(), 120, 90, image::ExtendedColorType::Rgba8)
        .unwrap();
    assert_eq!(sniff_media_type(&buf), Some("image/webp"));
    let img = prepare(buf.clone(), "pic.webp", PATH).await.unwrap();
    assert_eq!(img.media_type, "image/webp");
    assert_eq!(img.data, buf, "small WebP must pass through");
    assert_eq!((img.width, img.height), (120, 90));
    check_invariants(&img);
}

#[tokio::test]
async fn large_transparent_png_stays_png() {
    let rgba = RgbaImage::from_fn(3000, 1500, |x, y| {
        Rgba([(x % 256) as u8, (y % 256) as u8, 90, ((x + y) % 256) as u8])
    });
    let src = encode(&DynamicImage::ImageRgba8(rgba), ImageFormat::Png);
    let img = prepare(src, "logo.png", PATH)
        .await
        .expect("transparent PNG accepted");
    check_invariants(&img);
    assert_eq!(img.media_type, "image/png", "alpha → PNG");
    assert_eq!(img.width, 1568);
    assert_eq!(img.height, 784);
    let dec = image::load_from_memory(&img.data).unwrap();
    assert!(dec.color().has_alpha(), "re-encoded PNG must keep alpha");
}

#[tokio::test]
async fn large_opaque_png_becomes_jpeg() {
    let src = png_rgb(3136, 1000);
    let img = prepare(src, "big.png", PATH).await.unwrap();
    check_invariants(&img);
    assert_eq!(img.media_type, "image/jpeg", "no alpha → JPEG");
    assert_eq!(img.width, 1568);
    assert_eq!(img.height, 500);
}

#[tokio::test]
async fn small_dimensions_but_over_send_bytes_not_passed_through() {
    // 1500x1500 RGBA noise PNG: ≤ 1568 but ~9 MB encoded.
    let mut rng = Rng(42);
    let rgba = RgbaImage::from_fn(1500, 1500, |_, _| {
        Rgba([rng.next(), rng.next(), rng.next(), rng.next()])
    });
    let src = encode(&DynamicImage::ImageRgba8(rgba), ImageFormat::Png);
    assert!(src.len() > MAX_SEND_BYTES);
    match prepare(src.clone(), "noise.png", PATH).await {
        Ok(img) => {
            assert_ne!(img.data, src);
            check_invariants(&img);
        }
        Err(e) => assert_eq!(e, ImageSkip::TooLargeAfterResize),
    }
}

#[tokio::test]
async fn noisy_large_jpeg_output_within_limit() {
    let mut rng = Rng(7);
    let rgb = RgbImage::from_fn(4000, 3000, |_, _| Rgb([rng.next(), rng.next(), rng.next()]));
    let src = encode(&DynamicImage::ImageRgb8(rgb), ImageFormat::Jpeg);
    match prepare(src, "noise.jpg", PATH).await {
        Ok(img) => check_invariants(&img),
        Err(e) => assert_eq!(e, ImageSkip::TooLargeAfterResize),
    }
}

// ---------- concurrency ----------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_concurrent_prepares_complete() {
    let src = jpeg(2400, 1800);
    let small = png_rgb(200, 100);
    let mut handles = Vec::new();
    for i in 0..16 {
        let bytes = if i % 2 == 0 {
            src.clone()
        } else {
            small.clone()
        };
        handles.push(tokio::spawn(async move {
            prepare(bytes, &format!("f{i}"), PATH).await
        }));
    }
    let all = tokio::time::timeout(Duration::from_secs(120), async {
        let mut out = Vec::new();
        for h in handles {
            out.push(h.await.expect("task panicked"));
        }
        out
    })
    .await
    .expect("concurrent prepares must all complete");
    for (i, r) in all.into_iter().enumerate() {
        let img = r.unwrap_or_else(|e| panic!("prepare {i} failed: {e:?}"));
        check_invariants(&img);
        assert_eq!(img.name, format!("f{i}"));
    }
}

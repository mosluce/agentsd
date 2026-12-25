//! Validating and normalizing image attachments before they are sent to the
//! model (agent-image-input D1, D2, D3).
//!
//! Input is untrusted: the format is sniffed from the bytes (never the file
//! name), dimensions are checked from the header before decoding, decoding
//! runs under `image::Limits` on the blocking pool, and at most
//! [`MAX_CONCURRENT_DECODES`] decodes run at once across the platform.

use std::io::Cursor;

use agents_agent_loop::InputImage;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, Limits};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

/// Source files larger than this are not tried (design D2).
pub const MAX_SOURCE_BYTES: usize = 20 * 1024 * 1024;
/// Maximum decoded pixels (width × height).
pub const MAX_PIXELS: u64 = 40_000_000;
/// Maximum width or height.
pub const MAX_SIDE: u32 = 10_000;
/// Longest side of an image sent to the model (design D3).
pub const MAX_LONG_EDGE: u32 = 1568;
/// Maximum encoded size of an image sent to the model.
pub const MAX_SEND_BYTES: usize = 3_750_000;
/// Decodes running at once.
pub const MAX_CONCURRENT_DECODES: usize = 2;
/// Maximum memory the decoder may allocate (second line of defence after
/// the header checks).
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;
/// JPEG quality of a re-encoded image, and of the one retry when that is
/// still too large.
const JPEG_QUALITY: u8 = 85;
const JPEG_RETRY_QUALITY: u8 = 70;

/// Platform-wide limit on decodes running at once.
static DECODES: Semaphore = Semaphore::const_new(MAX_CONCURRENT_DECODES);

/// Image formats accepted (sniffed from magic bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
    Gif,
    WebP,
}

impl ImageFormat {
    /// The format of `bytes` by magic number; `None` for anything else.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            Some(Self::Png)
        } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
            Some(Self::WebP)
        } else {
            None
        }
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
            Self::Gif => "image/gif",
            Self::WebP => "image/webp",
        }
    }

    fn codec(self) -> image::ImageFormat {
        match self {
            Self::Jpeg => image::ImageFormat::Jpeg,
            Self::Png => image::ImageFormat::Png,
            Self::Gif => image::ImageFormat::Gif,
            Self::WebP => image::ImageFormat::WebP,
        }
    }
}

/// The media type of `bytes` by magic number (`image/jpeg`, `image/png`,
/// `image/gif` or `image/webp`); `None` for anything else. Never looks at a
/// file name.
pub fn sniff_media_type(bytes: &[u8]) -> Option<&'static str> {
    ImageFormat::sniff(bytes).map(ImageFormat::media_type)
}

/// Why an attachment is not sent to the model as an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSkip {
    /// Not a JPEG/PNG/GIF/WebP file: handled like any other attachment, no
    /// note.
    NotAnImage,
    /// Source file larger than [`MAX_SOURCE_BYTES`].
    TooLarge,
    /// Width/height or pixel count over the limits.
    TooManyPixels { width: u32, height: u32 },
    /// Could not be decoded (corrupt or unsupported variant).
    Unreadable,
    /// Still over [`MAX_SEND_BYTES`] after re-encoding.
    TooLargeAfterResize,
}

impl ImageSkip {
    /// Short English reason for the prompt note (design D7); `None` for
    /// [`ImageSkip::NotAnImage`], which gets no note.
    pub fn reason(&self) -> Option<String> {
        match self {
            Self::NotAnImage => None,
            Self::TooLarge => Some("larger than 20 MB".to_owned()),
            Self::TooManyPixels { width, height } => {
                Some(format!("image too large ({width}x{height} pixels)"))
            }
            Self::Unreadable => Some("could not be read as an image".to_owned()),
            Self::TooLargeAfterResize => {
                Some("still larger than 3.75 MB after resizing".to_owned())
            }
        }
    }
}

/// Validates and normalizes one attachment (design D2, D3). `name` is the
/// original file name and `path` the container path of the saved file;
/// both are only copied into the result.
///
/// - Format by magic bytes; not an image → [`ImageSkip::NotAnImage`].
/// - Header dimensions checked before decoding; decode under
///   `image::Limits` in `spawn_blocking`, holding a permit of a global
///   semaphore of [`MAX_CONCURRENT_DECODES`].
/// - JPEG/PNG/WebP within [`MAX_LONG_EDGE`] and [`MAX_SEND_BYTES`] are
///   returned byte-for-byte (after a full decode, so a corrupt file is still
///   rejected); otherwise resized (Lanczos3) to the long edge and
///   re-encoded: PNG when there is an alpha channel, else JPEG q85 (retry
///   q70); GIF always re-encoded from its first frame (PNG only when it
///   really has transparent pixels).
pub async fn prepare(bytes: Vec<u8>, name: &str, path: &str) -> Result<InputImage, ImageSkip> {
    let format = ImageFormat::sniff(&bytes).ok_or(ImageSkip::NotAnImage)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(ImageSkip::TooLarge);
    }
    // Header only: cheap, so it runs before waiting for a decode permit, and
    // a decompression bomb is turned away without allocating pixels.
    let (width, height) = header_dimensions(&bytes, format)?;
    check_dimensions(width, height)?;

    let _permit = DECODES.acquire().await.map_err(|_| ImageSkip::Unreadable)?;
    let (data, media_type, width, height) =
        tokio::task::spawn_blocking(move || normalize(bytes, format))
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, "image decode task failed");
                ImageSkip::Unreadable
            })??;
    let sha256 = hex(&Sha256::digest(&data));
    Ok(InputImage {
        media_type: media_type.to_owned(),
        data,
        sha256,
        width,
        height,
        name: name.to_owned(),
        path: path.to_owned(),
    })
}

/// Dimensions as declared by the header, without decoding pixels.
fn header_dimensions(bytes: &[u8], format: ImageFormat) -> Result<(u32, u32), ImageSkip> {
    // A PNG must start with its IHDR chunk; read it directly so a file that
    // stops right after the header is still judged by what it declares.
    if format == ImageFormat::Png && bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        check_dimensions(w, h)?;
    }
    ImageReader::with_format(Cursor::new(bytes), format.codec())
        .into_dimensions()
        .map_err(|e| {
            tracing::debug!(error = %e, "image header could not be read");
            ImageSkip::Unreadable
        })
}

fn check_dimensions(width: u32, height: u32) -> Result<(), ImageSkip> {
    if width > MAX_SIDE || height > MAX_SIDE || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ImageSkip::TooManyPixels { width, height });
    }
    Ok(())
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// Full decode (first frame for GIF), then pass-through or re-encode.
/// Returns the bytes to send, their media type and dimensions. Blocking.
fn normalize(
    bytes: Vec<u8>,
    format: ImageFormat,
) -> Result<(Vec<u8>, &'static str, u32, u32), ImageSkip> {
    // The JPEG decoder fills in missing data instead of failing, so a
    // truncated file would otherwise pass (and be sent as is).
    if format == ImageFormat::Jpeg && !jpeg_complete(&bytes) {
        return Err(ImageSkip::Unreadable);
    }
    let (img, orientation) = decode(&bytes, format).map_err(|e| {
        tracing::debug!(error = %e, "image could not be decoded");
        ImageSkip::Unreadable
    })?;
    // The decoded image must also be within the limits (not only the
    // header's promise).
    check_dimensions(img.width(), img.height())?;

    let long_edge = img.width().max(img.height());
    let pass_through = matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) && long_edge <= MAX_LONG_EDGE
        && bytes.len() <= MAX_SEND_BYTES;
    if pass_through {
        // The provider applies the EXIF orientation of the original bytes,
        // so report the size as displayed.
        let (w, h) = displayed_size(img.width(), img.height(), orientation);
        return Ok((bytes, format.media_type(), w, h));
    }
    drop(bytes);

    let mut img = img;
    // Re-encoding drops the EXIF data: bake the orientation in.
    img.apply_orientation(orientation);
    if img.width().max(img.height()) > MAX_LONG_EDGE {
        img = img.resize(MAX_LONG_EDGE, MAX_LONG_EDGE, FilterType::Lanczos3);
    }
    let alpha = if format == ImageFormat::Gif {
        // The GIF decoder always yields RGBA; only real transparency counts.
        img.to_rgba8().pixels().any(|p| p[3] != u8::MAX)
    } else {
        img.color().has_alpha()
    };
    let (w, h) = (img.width(), img.height());
    if alpha {
        let data = encode_png(&img).ok_or(ImageSkip::Unreadable)?;
        if data.len() > MAX_SEND_BYTES {
            return Err(ImageSkip::TooLargeAfterResize);
        }
        return Ok((data, "image/png", w, h));
    }
    for quality in [JPEG_QUALITY, JPEG_RETRY_QUALITY] {
        let data = encode_jpeg(&img, quality).ok_or(ImageSkip::Unreadable)?;
        if data.len() <= MAX_SEND_BYTES {
            return Ok((data, "image/jpeg", w, h));
        }
    }
    Err(ImageSkip::TooLargeAfterResize)
}

fn decode(bytes: &[u8], format: ImageFormat) -> image::ImageResult<(DynamicImage, Orientation)> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format.codec());
    let mut limits = decode_limits();
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    // Refuse before allocating the pixel buffer (what `ImageReader::decode`
    // does too).
    limits.reserve(decoder.total_bytes())?;
    let img = DynamicImage::from_decoder(decoder)?;
    Ok((img, orientation))
}

/// Whether `bytes` is a structurally complete JPEG: the marker segments
/// from SOI, every scan's entropy-coded data, up to an EOI marker are all
/// present. Data after the EOI (camera trailers) is ignored.
fn jpeg_complete(bytes: &[u8]) -> bool {
    const SOS: u8 = 0xDA;
    const EOI: u8 = 0xD9;
    let is_rst = |m: u8| (0xD0..=0xD7).contains(&m);
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let mut i = 2;
    loop {
        if bytes.get(i) != Some(&0xFF) {
            return false;
        }
        // Fill bytes before a marker.
        while bytes.get(i) == Some(&0xFF) {
            i += 1;
        }
        let Some(&marker) = bytes.get(i) else {
            return false;
        };
        i += 1;
        match marker {
            EOI => return true,
            0x00 => return false,
            m if is_rst(m) || m == 0x01 => continue,
            _ => {}
        }
        let Some(len) = bytes
            .get(i..i + 2)
            .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
        else {
            return false;
        };
        if len < 2 || i + len > bytes.len() {
            return false;
        }
        i += len;
        if marker == SOS {
            // Entropy-coded data runs to the next marker other than a
            // stuffed 0xFF00 or a restart marker.
            loop {
                match bytes.get(i..i + 2) {
                    None => return false,
                    Some([0xFF, n]) if *n == 0x00 || is_rst(*n) => i += 2,
                    Some([0xFF, 0xFF]) => i += 1,
                    Some([0xFF, _]) => break,
                    Some(_) => i += 1,
                }
            }
        }
    }
}

fn displayed_size(width: u32, height: u32, orientation: Orientation) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    }
}

fn encode_png(img: &DynamicImage) -> Option<Vec<u8>> {
    let rgba = img.to_rgba8();
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(&rgba, rgba.width(), rgba.height(), ExtendedColorType::Rgba8)
        .ok()?;
    Some(out)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(&rgb)
        .ok()?;
    Some(out)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use image::codecs::gif::GifEncoder;
    use image::{Frame, Rgb, RgbImage, Rgba, RgbaImage};

    use super::*;

    fn rgb(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        })
    }

    fn encode(img: &DynamicImage, format: image::ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        encode_jpeg(&DynamicImage::ImageRgb8(rgb(w, h)), 90).unwrap()
    }

    fn png(img: DynamicImage) -> Vec<u8> {
        encode(&img, image::ImageFormat::Png)
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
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

    /// PNG signature plus a valid IHDR declaring `w`×`h` RGBA, then nothing.
    fn png_header_only(w: u32, h: u32) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = b"IHDR".to_vec();
        chunk.extend_from_slice(&w.to_be_bytes());
        chunk.extend_from_slice(&h.to_be_bytes());
        chunk.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&crc32(&chunk).to_be_bytes());
        out
    }

    #[test]
    fn sniffs_by_magic_bytes() {
        assert_eq!(
            sniff_media_type(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_media_type(&png_header_only(1, 1)), Some("image/png"));
        assert_eq!(sniff_media_type(b"GIF87a...."), Some("image/gif"));
        assert_eq!(sniff_media_type(b"GIF89a...."), Some("image/gif"));
        assert_eq!(
            sniff_media_type(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_media_type(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(sniff_media_type(b"RIFF\0\0\0\0WEB"), None);
        assert_eq!(sniff_media_type(b"%PDF-1.7\n"), None);
        assert_eq!(sniff_media_type(b"GIF88a"), None);
        assert_eq!(sniff_media_type(&[0xFF, 0xD8]), None);
        assert_eq!(sniff_media_type(&[]), None);
    }

    #[test]
    fn reasons() {
        assert_eq!(ImageSkip::NotAnImage.reason(), None);
        assert_eq!(
            ImageSkip::TooLarge.reason().as_deref(),
            Some("larger than 20 MB")
        );
        assert_eq!(
            ImageSkip::TooManyPixels {
                width: 50000,
                height: 50000
            }
            .reason()
            .as_deref(),
            Some("image too large (50000x50000 pixels)")
        );
        assert_eq!(
            ImageSkip::Unreadable.reason().as_deref(),
            Some("could not be read as an image")
        );
        assert_eq!(
            ImageSkip::TooLargeAfterResize.reason().as_deref(),
            Some("still larger than 3.75 MB after resizing")
        );
    }

    #[tokio::test]
    async fn non_image_is_not_an_image() {
        let pdf = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        assert_eq!(
            prepare(pdf, "photo.jpg", "/workspace/inbox/1/photo.jpg").await,
            Err(ImageSkip::NotAnImage)
        );
    }

    #[tokio::test]
    async fn detected_by_content_not_name() {
        let bytes = png(DynamicImage::ImageRgb8(rgb(40, 30)));
        let img = prepare(bytes.clone(), "notes.txt", "/workspace/inbox/1/notes.txt")
            .await
            .unwrap();
        assert_eq!(img.media_type, "image/png");
        assert_eq!(img.name, "notes.txt");
        assert_eq!(img.path, "/workspace/inbox/1/notes.txt");
    }

    #[tokio::test]
    async fn small_png_is_passed_through_unchanged() {
        let bytes = png(DynamicImage::ImageRgb8(rgb(800, 600)));
        let img = prepare(bytes.clone(), "a.png", "/workspace/inbox/1/a.png")
            .await
            .unwrap();
        assert_eq!(img.data, bytes);
        assert_eq!(img.media_type, "image/png");
        assert_eq!((img.width, img.height), (800, 600));
        assert_eq!(img.sha256, hex(&Sha256::digest(&bytes)));
        assert_eq!(img.sha256.len(), 64);
        assert!(
            img.sha256
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        );
    }

    #[tokio::test]
    async fn large_photo_is_resized_to_the_long_edge() {
        let bytes = jpeg(4032, 3024);
        let img = prepare(bytes, "photo.jpg", "/p").await.unwrap();
        assert_eq!(img.media_type, "image/jpeg");
        assert_eq!((img.width, img.height), (1568, 1176));
        assert!(img.data.len() <= MAX_SEND_BYTES);
        // What is reported is what is sent.
        let (w, h) = ImageReader::with_format(Cursor::new(&img.data), image::ImageFormat::Jpeg)
            .into_dimensions()
            .unwrap();
        assert_eq!((w, h), (1568, 1176));
        assert_eq!(img.sha256, hex(&Sha256::digest(&img.data)));
    }

    #[tokio::test]
    async fn transparent_png_stays_png_after_resize() {
        let rgba = RgbaImage::from_fn(2000, 1000, |x, _| Rgba([200, 10, 10, (x % 256) as u8]));
        let bytes = png(DynamicImage::ImageRgba8(rgba));
        let img = prepare(bytes, "logo.png", "/p").await.unwrap();
        assert_eq!(img.media_type, "image/png");
        assert_eq!((img.width, img.height), (1568, 784));
        assert_eq!(sniff_media_type(&img.data), Some("image/png"));
    }

    #[tokio::test]
    async fn gif_is_reencoded_from_the_first_frame() {
        let mut bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut bytes);
            let red = RgbaImage::from_pixel(64, 48, Rgba([255, 0, 0, 255]));
            let blue = RgbaImage::from_pixel(64, 48, Rgba([0, 0, 255, 255]));
            enc.encode_frames([Frame::new(red), Frame::new(blue)])
                .unwrap();
        }
        assert_eq!(sniff_media_type(&bytes), Some("image/gif"));
        let img = prepare(bytes, "anim.gif", "/p").await.unwrap();
        assert_ne!(img.media_type, "image/gif");
        assert_eq!(img.media_type, "image/jpeg");
        assert_eq!((img.width, img.height), (64, 48));
        let first = image::load_from_memory(&img.data).unwrap().to_rgb8();
        let p = first.get_pixel(32, 24);
        assert!(p[0] > 200 && p[2] < 60, "first frame is red: {p:?}");
    }

    #[tokio::test]
    async fn transparent_gif_becomes_png() {
        let mut bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut bytes);
            let frame = RgbaImage::from_fn(20, 20, |x, _| {
                if x < 10 {
                    Rgba([0, 0, 0, 0])
                } else {
                    Rgba([0, 255, 0, 255])
                }
            });
            enc.encode_frame(Frame::new(frame)).unwrap();
        }
        let img = prepare(bytes, "t.gif", "/p").await.unwrap();
        assert_eq!(img.media_type, "image/png");
    }

    #[tokio::test]
    async fn truncated_jpeg_is_unreadable() {
        let bytes = jpeg(800, 600);
        let truncated = bytes[..bytes.len() / 2].to_vec();
        assert_eq!(
            prepare(truncated, "t.jpg", "/p").await,
            Err(ImageSkip::Unreadable)
        );
    }

    #[test]
    fn jpeg_completeness() {
        let bytes = jpeg(64, 48);
        assert!(jpeg_complete(&bytes));
        // A camera trailer after EOI is fine.
        let mut trailer = bytes.clone();
        trailer.extend_from_slice(b"SEFT trailer data");
        assert!(jpeg_complete(&trailer));
        // Cut anywhere before the EOI.
        for cut in [3, 4, 20, bytes.len() / 3, bytes.len() - 2, bytes.len() - 1] {
            assert!(!jpeg_complete(&bytes[..cut]), "cut at {cut}");
        }
        assert!(!jpeg_complete(b"\xFF\xD8\xFF\xE0\x00\x01"));
    }

    #[tokio::test]
    async fn truncated_gif_is_unreadable() {
        let mut bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut bytes);
            let frame = RgbaImage::from_fn(200, 200, |x, y| {
                Rgba([(x % 256) as u8, (y % 256) as u8, 0, 255])
            });
            enc.encode_frame(Frame::new(frame)).unwrap();
        }
        let truncated = bytes[..bytes.len() / 2].to_vec();
        assert_eq!(
            prepare(truncated, "t.gif", "/p").await,
            Err(ImageSkip::Unreadable)
        );
    }

    #[tokio::test]
    async fn corrupt_jpeg_is_unreadable() {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
        bytes.extend(std::iter::repeat_n(0x5A, 4096));
        assert_eq!(
            prepare(bytes, "c.jpg", "/p").await,
            Err(ImageSkip::Unreadable)
        );
    }

    #[tokio::test]
    async fn truncated_png_is_unreadable() {
        let bytes = png(DynamicImage::ImageRgb8(rgb(300, 200)));
        let truncated = bytes[..bytes.len() * 2 / 3].to_vec();
        assert_eq!(
            prepare(truncated, "t.png", "/p").await,
            Err(ImageSkip::Unreadable)
        );
    }

    #[tokio::test]
    async fn decompression_bomb_is_rejected_from_the_header() {
        let started = Instant::now();
        let res = prepare(png_header_only(50_000, 50_000), "bomb.png", "/p").await;
        assert_eq!(
            res,
            Err(ImageSkip::TooManyPixels {
                width: 50_000,
                height: 50_000
            })
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        // Pixel count alone (each side within MAX_SIDE).
        assert_eq!(
            prepare(png_header_only(9_000, 9_000), "b.png", "/p").await,
            Err(ImageSkip::TooManyPixels {
                width: 9_000,
                height: 9_000
            })
        );
        // One side alone.
        assert_eq!(
            prepare(png_header_only(10_001, 10), "b.png", "/p").await,
            Err(ImageSkip::TooManyPixels {
                width: 10_001,
                height: 10
            })
        );
    }

    #[tokio::test]
    async fn oversized_source_is_too_large() {
        let mut bytes = jpeg(16, 16);
        bytes.resize(MAX_SOURCE_BYTES + 1, 0);
        assert_eq!(
            prepare(bytes, "big.jpg", "/p").await,
            Err(ImageSkip::TooLarge)
        );
    }

    #[tokio::test]
    async fn many_decodes_at_once_all_finish() {
        let tasks: Vec<_> = (0..6)
            .map(|_| tokio::spawn(prepare(jpeg(2000, 1500), "a.jpg", "/p")))
            .collect();
        for t in tasks {
            let img = t.await.unwrap().unwrap();
            assert_eq!((img.width, img.height), (1568, 1176));
        }
        // DECODES is process-wide: other tests in this binary may hold a
        // permit right now, so wait for every permit to come back rather
        // than expect them all free at this instant. A leaked permit never
        // returns and still fails.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while DECODES.available_permits() != MAX_CONCURRENT_DECODES {
            assert!(
                std::time::Instant::now() < deadline,
                "decode permits not returned: {} of {MAX_CONCURRENT_DECODES} free",
                DECODES.available_permits()
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
}

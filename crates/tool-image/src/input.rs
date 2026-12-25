//! Arguments of `generate_image` and the checks that need no I/O
//! (design D2, D3 steps 1–2, spec "輸入圖片限於 workspace").

use agents_core::workspace_file;
use serde::Deserialize;

/// Common sizes, listed to the model as examples. Any size satisfying
/// [`is_supported_size`] is accepted (task 1 spike, spike-notes.md).
pub const SUPPORTED_SIZES: &[&str] = &[
    "auto",
    "1024x1024",
    "1536x1024",
    "1024x1536",
    "2048x2048",
    "3840x2160",
];

/// The size rule of GPT-Image 2.6, as told to the model.
pub const SIZE_RULE: &str = "\"auto\" or WIDTHxHEIGHT where both are multiples of 16, \
the longest edge is at most 3840, the aspect ratio is at most 3:1 and the image has at least \
655360 pixels";

const SIZE_STEP: u32 = 16;
const MAX_EDGE: u32 = 3840;
const MAX_ASPECT: u32 = 3;
const MIN_PIXELS: u64 = 655_360;

/// Whether the image model accepts `size` (measured in the task 1 spike:
/// multiples of 16, longest edge <= 3840, aspect ratio <= 3:1, at least
/// 655 360 pixels; `auto`).
pub fn is_supported_size(size: &str) -> bool {
    if size == "auto" {
        return true;
    }
    let Some((w, h)) = size.split_once('x') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(w) || !digits(h) {
        return false;
    }
    let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) else {
        return false;
    };
    let (long, short) = (w.max(h), w.min(h));
    w % SIZE_STEP == 0
        && h % SIZE_STEP == 0
        && short > 0
        && long <= MAX_EDGE
        && long <= short * MAX_ASPECT
        && u64::from(w) * u64::from(h) >= MIN_PIXELS
}

/// Qualities the image model accepts (task 1 spike).
pub const SUPPORTED_QUALITIES: &[&str] = &["auto", "low", "medium", "high"];

/// Input image formats, as named in messages.
pub const SUPPORTED_INPUT_FORMATS: &str = "PNG, JPEG or WebP";

/// Upper bound of the prompt, in characters (the Images API limit).
pub(crate) const MAX_PROMPT_CHARS: usize = 32_000;

/// Upper bound of a Drive file name given by the agent, in characters
/// (before `.png` is added; Drive checks the byte length itself).
pub(crate) const MAX_NAME_CHARS: usize = 200;

/// Longest slug used in workspace / default Drive file names.
const MAX_SLUG_CHARS: usize = 40;

/// The tool input, as sent by the model.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Args {
    pub prompt: String,
    #[serde(default)]
    pub input_images: Vec<String>,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub name: Option<String>,
    pub folder_id: Option<String>,
    pub folder_path: Option<String>,
}

/// Parses the input and checks everything that needs no I/O: prompt,
/// size, quality, name, the number of input images and each input path
/// (lexically). Errors are messages for the model.
pub(crate) fn parse(input: serde_json::Value, max_input_images: usize) -> Result<Args, String> {
    let mut args: Args =
        serde_json::from_value(input).map_err(|e| format!("invalid arguments: {e}"))?;
    if args.prompt.trim().is_empty() {
        return Err("invalid arguments: `prompt` must describe the image".to_owned());
    }
    if args.prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(format!(
            "invalid arguments: `prompt` is longer than {MAX_PROMPT_CHARS} characters"
        ));
    }
    if let Some(size) = args.size.as_deref()
        && !is_supported_size(size)
    {
        return Err(format!(
            "invalid arguments: unsupported size {size:?}; supported sizes: {SIZE_RULE} \
             (for example {})",
            SUPPORTED_SIZES.join(", ")
        ));
    }
    if let Some(quality) = args.quality.as_deref()
        && !SUPPORTED_QUALITIES.contains(&quality)
    {
        return Err(format!(
            "invalid arguments: unsupported quality {quality:?}; supported qualities: {}",
            SUPPORTED_QUALITIES.join(", ")
        ));
    }
    if let Some(name) = args.name.take() {
        let name = name.trim();
        let name = strip_png(name).trim();
        if name.is_empty() {
            return Err("invalid arguments: `name` must not be empty".to_owned());
        }
        if name.chars().count() > MAX_NAME_CHARS {
            return Err(format!(
                "invalid arguments: `name` is longer than {MAX_NAME_CHARS} characters"
            ));
        }
        if name.chars().any(char::is_control) {
            return Err("invalid arguments: `name` contains control characters".to_owned());
        }
        args.name = Some(name.to_owned());
    }
    if args.input_images.len() > max_input_images {
        return Err(format!(
            "invalid arguments: at most {max_input_images} input images can be given, got {}",
            args.input_images.len()
        ));
    }
    for (i, path) in args.input_images.iter().enumerate() {
        workspace_file::check_path(path, &format!("input_images[{i}]"))?;
    }
    Ok(args)
}

fn strip_png(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") && name.is_char_boundary(name.len() - 4) {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// A supported input image format detected from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageFormat {
    Png,
    Jpeg,
    WebP,
}

impl ImageFormat {
    /// Detects the format from the file's magic bytes (never from its
    /// name).
    pub(crate) fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            Some(Self::WebP)
        } else {
            None
        }
    }

    pub(crate) fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::WebP => "image/webp",
        }
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::WebP => "webp",
        }
    }
}

/// A file-name-safe slug of `text`: lowercase ASCII letters and digits,
/// other runs of characters become one `-`; at most 40 characters; `None`
/// when nothing is left (e.g. a prompt without ASCII letters).
pub(crate) fn slug(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut dash = false;
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c.to_ascii_lowercase());
            if out.len() >= MAX_SLUG_CHARS {
                break;
            }
        } else {
            dash = true;
        }
    }
    out.truncate(MAX_SLUG_CHARS);
    let out = out.trim_end_matches('-').to_owned();
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod size_rule_tests {
    use super::*;

    /// Sizes measured against the real API in the task 1 spike.
    #[test]
    fn size_rule_matches_the_spike() {
        for ok in [
            "auto",
            "1024x1024",
            "1536x1024",
            "1024x1536",
            "2048x2048",
            "3840x2160",
            "1024x768",
            "896x896",
            "1024x912",
            "1024x640",
            "832x832",
        ] {
            assert!(is_supported_size(ok), "{ok}");
        }
        for bad in [
            "999x999",
            "8192x8192",
            "4096x256",
            "16x16",
            "256x256",
            "512x512",
            "768x768",
            "3840x400",
            "4096x4096",
            "1024",
            "x1024",
            "1024x",
            "+1024x1024",
            "1024X1024",
            "0x1024",
            "1024x0",
            "",
            "AUTO",
        ] {
            assert!(!is_supported_size(bad), "{bad}");
        }
        for s in SUPPORTED_SIZES {
            assert!(is_supported_size(s), "{s}");
        }
    }
}

//! Mapping of Images API usage to usage rows, and its cost (design D7).

use agents_core::config::ImagePrices;
use agents_core::{AgentKey, RunId};
use agents_model::ImageUsage;
use agents_store::{ConversationId, ImageTokens, UsageRecord};

/// Provider name recorded with image calls.
pub(crate) const PROVIDER: &str = "openai";

/// Cost of one image request in micro-USD, with the platform's image
/// prices (micro-USD per million tokens).
///
/// Each token kind (uncached text input, cached text input, uncached image
/// input, cached image input, image output) is multiplied by its price
/// exactly in `u128`; the total is divided by one million and **rounded
/// half up once** (as `agents_store::usage::cost_micros`). Saturates at
/// `u64::MAX`.
///
/// ```
/// use agents_core::config::ImagePrices;
/// use agents_model::ImageUsage;
/// let prices = ImagePrices {
///     text_input_per_mtok_micros: 5_000_000,
///     text_cached_input_per_mtok_micros: 0,
///     image_input_per_mtok_micros: 8_000_000,
///     image_cached_input_per_mtok_micros: 0,
///     image_output_per_mtok_micros: 30_000_000,
/// };
/// let usage = ImageUsage {
///     text_input_tokens: 100,
///     image_input_tokens: 1000,
///     output_tokens: 4000,
///     ..Default::default()
/// };
/// assert_eq!(agents_tool_image::image_cost_micros(&usage, &prices), 128_500); // 0.1285 USD
/// ```
pub fn image_cost_micros(usage: &ImageUsage, prices: &ImagePrices) -> u64 {
    const PER: u128 = 1_000_000;
    let term = |n: u64, p: u64| u128::from(n) * u128::from(p);
    let (text, cached_text, image, cached_image) = split(usage);
    let total = term(text, prices.text_input_per_mtok_micros)
        .saturating_add(term(cached_text, prices.text_cached_input_per_mtok_micros))
        .saturating_add(term(image, prices.image_input_per_mtok_micros))
        .saturating_add(term(
            cached_image,
            prices.image_cached_input_per_mtok_micros,
        ))
        .saturating_add(term(
            usage.output_tokens,
            prices.image_output_per_mtok_micros,
        ));
    let rounded = total.saturating_add(PER / 2) / PER;
    u64::try_from(rounded).unwrap_or(u64::MAX)
}

/// `(uncached text, cached text, uncached image, cached image)` input
/// tokens. The reported text/image counts include their cached part.
fn split(usage: &ImageUsage) -> (u64, u64, u64, u64) {
    let cached_text = usage.cached_text_input_tokens.min(usage.text_input_tokens);
    let cached_image = usage
        .cached_image_input_tokens
        .min(usage.image_input_tokens);
    (
        usage.text_input_tokens - cached_text,
        cached_text,
        usage.image_input_tokens - cached_image,
        cached_image,
    )
}

/// The usage row and image token breakdown of one image request attempt
/// (D7): `input_tokens` = uncached text input, `cache_read_tokens` = cached
/// text + cached image input, `output_tokens` = image output,
/// `cache_creation_tokens` = 0; `image_input_tokens` = uncached image
/// input, `image_output_tokens` = image output. `cost_micros` is 0 without
/// `prices` (tenant key).
pub fn image_usage_record(
    usage: &ImageUsage,
    agent_key: AgentKey,
    conversation_id: Option<ConversationId>,
    run_id: RunId,
    model: &str,
    prices: Option<&ImagePrices>,
) -> (UsageRecord, ImageTokens) {
    let (text, cached_text, image, cached_image) = split(usage);
    let record = UsageRecord {
        agent_key,
        conversation_id,
        run_id,
        provider: PROVIDER.to_owned(),
        model: model.to_owned(),
        input_tokens: text,
        output_tokens: usage.output_tokens,
        cache_creation_tokens: 0,
        cache_read_tokens: cached_text.saturating_add(cached_image),
        cost_micros: prices.map_or(0, |p| image_cost_micros(usage, p)),
    };
    let tokens = ImageTokens {
        image_input_tokens: image,
        image_output_tokens: usage.output_tokens,
    };
    (record, tokens)
}

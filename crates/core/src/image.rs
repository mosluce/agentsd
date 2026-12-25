//! Shared definitions of image generation (image-generation design D1, D6,
//! D9): the tool name, defaults and the availability rule used by both the
//! runner (whether to offer the tool) and the console (whether the toggle
//! can be turned on).

/// Name of the image generation tool, as sent to the model.
pub const IMAGE_TOOL_NAME: &str = "generate_image";

/// Image model used when `[image_generation]` does not name one. The task 1
/// spike found no plain `gpt-image-2.6`, only the `-flare` and `-sunburst`
/// variants (same prices); `-flare` was about twice as fast. Operators can
/// override it in the config.
pub const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2.6-flare";

/// Environment variable holding the platform's image key
/// (`[image_generation] platform = true`). Never `OPENAI_API_KEY`.
pub const PLATFORM_IMAGE_KEY_ENV: &str = "OPENAI_IMAGE_API_KEY";

/// Drive folder path images are saved under when the agent names none.
pub const DEFAULT_IMAGE_FOLDER_PATH: &str = "images";

/// Why image generation cannot be used by an agent right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageUnavailable {
    /// The platform has no Google Drive connector configured.
    NoPlatformDrive,
    /// Neither a tenant OpenAI key nor the platform image key.
    NoCredential,
}

/// Whether image generation can be offered (independent of the agent's
/// toggle and of whether the agent has authorized Drive):
/// the platform has Drive, and the tenant has an OpenAI key (any status) or
/// the platform image key is enabled.
pub fn image_generation_availability(
    platform_drive: bool,
    platform_image_key: bool,
    tenant_has_openai_key: bool,
) -> Result<(), ImageUnavailable> {
    if !platform_drive {
        return Err(ImageUnavailable::NoPlatformDrive);
    }
    if !platform_image_key && !tenant_has_openai_key {
        return Err(ImageUnavailable::NoCredential);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_rules() {
        assert_eq!(
            image_generation_availability(false, true, true),
            Err(ImageUnavailable::NoPlatformDrive)
        );
        assert_eq!(
            image_generation_availability(true, false, false),
            Err(ImageUnavailable::NoCredential)
        );
        assert_eq!(image_generation_availability(true, true, false), Ok(()));
        assert_eq!(image_generation_availability(true, false, true), Ok(()));
    }
}

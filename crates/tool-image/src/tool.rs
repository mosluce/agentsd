//! The `generate_image` tool instance of one run (design D2, D3, D6, D7).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use agents_connector_gdrive::{GdriveConnector, PreparedUpload, UploadTarget, UploadedFile};
use agents_core::connector::ToolError;
use agents_core::image::{DEFAULT_IMAGE_FOLDER_PATH, IMAGE_TOOL_NAME};
use agents_core::sandbox::WORKSPACE_MOUNT;
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_core::{AgentSpec, workspace_file};
use agents_model::{
    GeneratedImage, ImageError, ImageOutcome, ImageRequest, InputImageBytes, OpenAiImages,
    ProviderError,
};
use agents_store::{
    ConversationId, CredentialSource, KeyCallOutcome, KeyProvider, Store, UsageMeta,
    key_status_after,
};
use agents_tenancy::quota::QuotaTracker;
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::ImageSettings;
use crate::input::{self, ImageFormat, SUPPORTED_INPUT_FORMATS, SUPPORTED_QUALITIES};
use crate::usage::image_usage_record;

/// Error text when the platform quota is used up (spec usage-metering
/// "生圖前檢查額度").
pub(crate) const QUOTA_USED_UP: &str = "this workspace's monthly quota is used up, so no image \
     can be generated now; the quota resets at the start of next month (UTC). No image was \
     created.";
/// Tenant key rejected (spec tenant-model-credentials "租戶 Key 失效").
pub(crate) const TENANT_KEY_INVALID: &str = "the workspace's OpenAI API key is invalid; a \
     workspace admin needs to update it in the console. No image was created.";
/// Tenant key's provider account out of quota.
pub(crate) const TENANT_KEY_OUT_OF_QUOTA: &str = "the workspace's OpenAI API key is out of \
     quota; a workspace admin needs to check the OpenAI account of the key. No image was \
     created.";
/// Content-policy refusal (spec "內容政策拒絕").
pub(crate) const REFUSED: &str = "the image request was refused by the provider's content \
     policy. No image was created. Tell the user, or rephrase the description and try again.";
/// Transient failures after the retries, or a platform-side provider
/// problem (spec "服務過載").
pub(crate) const UNAVAILABLE: &str = "image service temporarily unavailable; no image was \
     created. Try again later.";

/// The provider calls of the tool (a seam so tests can count them without
/// a server).
#[async_trait]
pub(crate) trait ImagesApi: Send + Sync {
    async fn generate(&self, req: &ImageRequest) -> ImageOutcome;
    async fn edit(&self, req: &ImageRequest, images: &[InputImageBytes]) -> ImageOutcome;
}

#[async_trait]
impl ImagesApi for OpenAiImages {
    async fn generate(&self, req: &ImageRequest) -> ImageOutcome {
        OpenAiImages::generate(self, req).await
    }

    async fn edit(&self, req: &ImageRequest, images: &[InputImageBytes]) -> ImageOutcome {
        OpenAiImages::edit(self, req, images).await
    }
}

/// The Drive side of the tool (a seam so tests need no Google).
#[async_trait]
pub(crate) trait DriveUploader: Send + Sync {
    type Prepared: Send;

    async fn ensure_upload_ready(
        &self,
        spec: &AgentSpec,
        target: UploadTarget,
    ) -> Result<Self::Prepared, ToolError>;

    async fn upload_prepared(
        &self,
        prepared: Self::Prepared,
        bytes: Vec<u8>,
    ) -> Result<UploadedFile, ToolError>;
}

#[async_trait]
impl DriveUploader for GdriveConnector {
    type Prepared = PreparedUpload;

    async fn ensure_upload_ready(
        &self,
        spec: &AgentSpec,
        target: UploadTarget,
    ) -> Result<PreparedUpload, ToolError> {
        GdriveConnector::ensure_upload_ready(self, spec, target).await
    }

    async fn upload_prepared(
        &self,
        prepared: PreparedUpload,
        bytes: Vec<u8>,
    ) -> Result<UploadedFile, ToolError> {
        GdriveConnector::upload_prepared(self, prepared, bytes).await
    }
}

/// Where the run's image key comes from (design D6). The key itself lives
/// only in the images client.
#[derive(Debug)]
pub(crate) enum Credential {
    /// The tenant's OpenAI key at `version`; `marked_invalid` follows the
    /// status this run last saw or set.
    Tenant {
        version: i64,
        marked_invalid: AtomicBool,
    },
    /// The platform image key: priced, quota-checked.
    Platform,
}

impl Credential {
    pub(crate) fn tenant(version: i64, marked_invalid: bool) -> Self {
        Self::Tenant {
            version,
            marked_invalid: AtomicBool::new(marked_invalid),
        }
    }

    fn source(&self) -> CredentialSource {
        match self {
            Self::Tenant { .. } => CredentialSource::Tenant,
            Self::Platform => CredentialSource::Platform,
        }
    }
}

/// `generate_image` for one run.
pub(crate) struct GenerateImageTool<D: DriveUploader> {
    settings: Arc<ImageSettings>,
    images: Box<dyn ImagesApi>,
    drive: Arc<D>,
    credential: Credential,
    store: Store,
    quota: Arc<QuotaTracker>,
    /// Number of the next image of this run (file names).
    next: AtomicU32,
}

/// One input image read from the workspace.
struct InputImage {
    bytes: Vec<u8>,
    format: ImageFormat,
}

impl<D: DriveUploader> GenerateImageTool<D> {
    pub(crate) fn new(
        settings: Arc<ImageSettings>,
        images: Box<dyn ImagesApi>,
        drive: Arc<D>,
        credential: Credential,
        store: Store,
        quota: Arc<QuotaTracker>,
    ) -> Self {
        Self {
            settings,
            images,
            drive,
            credential,
            store,
            quota,
            next: AtomicU32::new(1),
        }
    }

    /// The whole call (D3). `Err` is the error text for the model.
    async fn run(
        &self,
        ctx: &ToolContext<'_>,
        input: Value,
    ) -> Result<Result<String, String>, ToolFatal> {
        // 1–2. Arguments and input paths (no I/O).
        let args = match input::parse(input, self.settings.max_input_images) {
            Ok(a) => a,
            Err(msg) => return Ok(Err(msg)),
        };
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let slug = args
            .name
            .as_deref()
            .and_then(input::slug)
            .or_else(|| input::slug(&args.prompt))
            .unwrap_or_else(|| "image".to_owned());
        let run_short: String = ctx.run_id.to_string().chars().take(8).collect();
        let drive_name = match &args.name {
            Some(name) => format!("{name}.png"),
            None => format!("{slug}-{run_short}-{n}.png"),
        };
        let workspace_path = format!("{WORKSPACE_MOUNT}/images/{}/{n}-{slug}.png", ctx.run_id);

        // 3. Drive: connected, folder in the allow-list (local checks only).
        let folder_path = match (&args.folder_id, &args.folder_path) {
            (None, None) => Some(DEFAULT_IMAGE_FOLDER_PATH.to_owned()),
            (_, path) => path.clone(),
        };
        let target = UploadTarget {
            name: drive_name,
            mime_type: ImageFormat::Png.mime_type().to_owned(),
            folder_id: args.folder_id.clone(),
            folder_path,
        };
        let prepared = match self.drive.ensure_upload_ready(ctx.agent, target).await {
            Ok(p) => p,
            Err(e) => return Ok(Err(drive_error(&e, false))),
        };

        // 4. Input images, read in the sandbox (symlinks resolved there).
        let mut inputs = Vec::with_capacity(args.input_images.len());
        for path in &args.input_images {
            let bytes =
                match workspace_file::read_bytes(ctx, path, self.settings.max_input_image_bytes)
                    .await?
                {
                    Ok(b) => b,
                    Err(out) => {
                        return Ok(Err(format!(
                            "cannot use the input image {path}: {}",
                            out.content
                        )));
                    }
                };
            let Some(format) = ImageFormat::sniff(&bytes) else {
                return Ok(Err(format!(
                    "the input image {path} is not in a supported format; supported formats: \
                     {SUPPORTED_INPUT_FORMATS}"
                )));
            };
            inputs.push(InputImage { bytes, format });
        }

        // 5. Platform quota, before every platform-key request.
        if matches!(self.credential, Credential::Platform)
            && self.quota.exhausted(ctx.agent.tenant_id).await
        {
            return Ok(Err(QUOTA_USED_UP.to_owned()));
        }

        // 6. The provider.
        let req = ImageRequest {
            model: self.settings.model.clone(),
            prompt: args.prompt.clone(),
            size: args.size.clone(),
            quality: args.quality.clone(),
        };
        let outcome = if inputs.is_empty() {
            self.images.generate(&req).await
        } else {
            let images: Vec<InputImageBytes> = inputs
                .into_iter()
                .enumerate()
                .map(|(i, img)| InputImageBytes {
                    file_name: format!("input-{}.{}", i + 1, img.format.extension()),
                    mime_type: img.format.mime_type().to_owned(),
                    bytes: img.bytes,
                })
                .collect();
            self.images.edit(&req, &images).await
        };

        // 7. Usage of every attempt, whatever happens next.
        self.record_usage(ctx, &outcome).await;
        self.track_key_status(ctx, &outcome.result).await;
        let image = match outcome.result {
            Ok(img) => img,
            Err(e) => return Ok(Err(self.provider_error(ctx, &e))),
        };
        let GeneratedImage {
            png,
            revised_prompt,
        } = image;

        // 8. Workspace copy first, so a failed upload can be retried with
        // the Drive upload tool without paying again.
        let saved = match workspace_file::check_path(&workspace_path, "path") {
            Ok(()) => match workspace_file::write_bytes(ctx, &workspace_path, png.clone()).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(out)) => Err(out.content),
                Err(fatal) => Err(fatal.to_string()),
            },
            Err(msg) => Err(msg),
        };
        if let Err(msg) = &saved {
            tracing::warn!(
                agent = %ctx.agent.id,
                run_id = %ctx.run_id,
                error = %msg,
                "cannot save the generated image to the workspace"
            );
        }

        // 9. Drive.
        let uploaded = match self.drive.upload_prepared(prepared, png).await {
            Ok(f) => f,
            Err(e) => {
                let detail = drive_error(&e, true);
                return Ok(Err(match saved {
                    Ok(()) => format!(
                        "the image was generated and saved to {workspace_path}, but uploading \
                         it to Google Drive failed: {detail}. Do not generate it again: retry \
                         the upload with the Google Drive upload tool using that path."
                    ),
                    Err(msg) => format!(
                        "the image was generated, but it could not be saved to the workspace \
                         ({msg}) and uploading it to Google Drive failed: {detail}"
                    ),
                }));
            }
        };

        // 10. Result (never the key).
        let mut result = json!({
            "file_id": uploaded.id,
            "name": uploaded.name,
            "drive_link": uploaded.web_view_link,
            "folder": uploaded.folder.as_ref().map_or(
                json!({"name": "My Drive"}),
                |(id, name)| json!({"id": id, "name": name}),
            ),
        });
        match saved {
            Ok(()) => result["workspace_path"] = json!(workspace_path),
            Err(msg) => {
                result["workspace_path"] = Value::Null;
                result["workspace_note"] = json!(format!(
                    "the image could not be saved to the workspace: {msg}"
                ));
            }
        }
        if let Some(p) = revised_prompt {
            result["revised_prompt"] = json!(p);
        }
        // The hint depends on the image's link sharing (gdrive-share-link D3).
        uploaded.sharing.add_to(&mut result);
        result["note"] = json!(if uploaded.sharing.is_shared() {
            "Share the drive_link with the user: anyone with the link can view the image. You \
             cannot see the generated image."
        } else {
            "Share the drive_link with the user, and tell them that the image is not shared \
             by link: only the Google account that authorized Google Drive for this agent and \
             people the file is shared with can open it (see sharing_note). You cannot see the \
             generated image."
        });
        Ok(Ok(
            serde_json::to_string_pretty(&result).expect("JSON values serialize")
        ))
    }

    /// One `image_generation` usage row per attempt that reported usage;
    /// platform costs go to the tenant's monthly spend right away.
    async fn record_usage(&self, ctx: &ToolContext<'_>, outcome: &ImageOutcome) {
        let source = self.credential.source();
        let prices = match source {
            CredentialSource::Platform => self.settings.platform_prices.as_ref(),
            CredentialSource::Tenant => None,
        };
        let meta = UsageMeta {
            source,
            priced: prices.is_some(),
        };
        let tenant = self.store.tenant(ctx.agent.tenant_id);
        for usage in &outcome.usage {
            let (record, tokens) = image_usage_record(
                usage,
                ctx.agent.key,
                ctx.conversation_id.map(ConversationId),
                ctx.run_id,
                &self.settings.model,
                prices,
            );
            if let Err(e) = tenant.record_image_usage(&record, meta, tokens).await {
                tracing::error!(
                    agent = %ctx.agent.id,
                    run_id = %ctx.run_id,
                    error = %e,
                    "cannot record image generation usage"
                );
            }
            if source == CredentialSource::Platform {
                // Incurred whether or not the row was stored.
                self.quota
                    .record(ctx.agent.tenant_id, record.cost_micros)
                    .await;
            }
        }
    }

    /// Keeps the tenant key's status in step with the provider (shared rule
    /// `agents_store::key_status_after`). Platform keys are left alone.
    async fn track_key_status(
        &self,
        ctx: &ToolContext<'_>,
        result: &Result<GeneratedImage, ImageError>,
    ) {
        let Credential::Tenant {
            version,
            marked_invalid,
        } = &self.credential
        else {
            return;
        };
        let call = match result {
            Ok(_) => KeyCallOutcome::Succeeded,
            Err(ImageError::Provider(ProviderError::Auth(_))) => KeyCallOutcome::AuthFailed,
            Err(ImageError::Provider(ProviderError::QuotaExhausted(_))) => {
                KeyCallOutcome::QuotaExhausted
            }
            Err(_) => KeyCallOutcome::OtherFailure,
        };
        let Some((status, reason)) = key_status_after(marked_invalid.load(Ordering::Relaxed), call)
        else {
            return;
        };
        marked_invalid.store(
            status == agents_store::KeyStatus::Invalid,
            Ordering::Relaxed,
        );
        match self
            .store
            .tenant(ctx.agent.tenant_id)
            .set_model_key_status(KeyProvider::OpenAi, *version, status, reason)
            .await
        {
            Ok(_) => tracing::info!(
                agent = %ctx.agent.id,
                run_id = %ctx.run_id,
                key_provider = KeyProvider::OpenAi.as_str(),
                key_version = *version,
                status = status.as_str(),
                "tenant model key status updated by image generation"
            ),
            Err(e) => tracing::warn!(
                agent = %ctx.agent.id,
                run_id = %ctx.run_id,
                error = %e,
                "cannot update the tenant model key status"
            ),
        }
    }

    /// The model-facing text of a failed provider call (never the key: the
    /// client scrubs it from every error).
    fn provider_error(&self, ctx: &ToolContext<'_>, err: &ImageError) -> String {
        let tenant = matches!(self.credential, Credential::Tenant { .. });
        match err {
            ImageError::Refused(_) => REFUSED.to_owned(),
            ImageError::Timeout(d) => format!(
                "the image request timed out after {}s; no image was created",
                d.as_secs()
            ),
            ImageError::Provider(ProviderError::Auth(_)) if tenant => TENANT_KEY_INVALID.to_owned(),
            ImageError::Provider(ProviderError::QuotaExhausted(_)) if tenant => {
                TENANT_KEY_OUT_OF_QUOTA.to_owned()
            }
            ImageError::Provider(ProviderError::InvalidRequest(m)) => {
                format!("the image request was rejected by the provider: {m}")
            }
            ImageError::Provider(e) => {
                if !e.is_transient() {
                    tracing::error!(
                        agent = %ctx.agent.id,
                        run_id = %ctx.run_id,
                        error = %e,
                        "image request failed"
                    );
                }
                UNAVAILABLE.to_owned()
            }
        }
    }
}

/// Model-facing text of a Drive error. Before the provider call the
/// connect / reconnect hint is kept verbatim (it names the console page).
fn drive_error(e: &ToolError, after_generation: bool) -> String {
    match e {
        ToolError::NotAuthorized(m) if !after_generation => format!(
            "no image was generated: generated images are saved to Google Drive, and Google \
             Drive is not available: {m}"
        ),
        ToolError::NotAuthorized(m) => format!("Google Drive is not available: {m}"),
        ToolError::ResourceNotAuthorized(m) if !after_generation => {
            format!("no image was generated: the Google Drive folder is not accessible: {m}")
        }
        ToolError::ResourceNotAuthorized(m) => format!("folder not authorized: {m}"),
        ToolError::InvalidArguments(m) if !after_generation => {
            format!("invalid arguments: {m}")
        }
        ToolError::UnknownTool(m) | ToolError::InvalidArguments(m) | ToolError::Other(m) => {
            if after_generation {
                m.clone()
            } else {
                format!("no image was generated: {m}")
            }
        }
    }
}

/// Byte-stable tool definition (D2).
pub(crate) fn definition() -> Value {
    json!({
        "name": IMAGE_TOOL_NAME,
        "description": "Generate one PNG image from a text description, or edit / combine \
            images when `input_images` is given (e.g. a photo the user sent in the chat, saved \
            under /workspace/inbox/...; download a Google Drive image with the Drive download \
            tool first). Each call creates exactly one image and costs money; call again only \
            when more images are really needed. The image is saved under /workspace/images/ \
            and uploaded to the agent's Google Drive (by default into the `images` folder); \
            the result has the Drive link, which you must include in your reply. You cannot \
            see the generated image.",
        "input_schema": {
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "What the image should show (or how to change the input \
                        images)."
                },
                "input_images": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Absolute workspace paths of PNG, JPEG or WebP images to \
                        edit or combine. Omit to create a new image."
                },
                "size": {
                    "type": "string",
                    "description": "Image size in pixels as WIDTHxHEIGHT, or auto (default). \
                        Both sides multiples of 16, longest edge at most 3840, aspect ratio at \
                        most 3:1, at least 655360 pixels; e.g. 1024x1024, 1536x1024, \
                        1024x1536, 2048x2048, 3840x2160."
                },
                "quality": {
                    "type": "string",
                    "enum": SUPPORTED_QUALITIES,
                    "description": "Rendering quality; default auto."
                },
                "name": {
                    "type": "string",
                    "description": "Google Drive file name without extension (optional)."
                },
                "folder_id": {
                    "type": "string",
                    "description": "Id of a Google Drive folder the agent can access \
                        (optional; default: My Drive root)."
                },
                "folder_path": {
                    "type": "string",
                    "description": "Relative sub-folder path under the folder, created if \
                        missing (optional; default `images` when no folder is given)."
                }
            },
            "required": ["prompt"],
            "additionalProperties": false
        }
    })
}

#[async_trait]
impl<D: DriveUploader + 'static> Tool for GenerateImageTool<D> {
    fn name(&self) -> &str {
        IMAGE_TOOL_NAME
    }

    fn definition(&self) -> Value {
        definition()
    }

    /// Platform tool: the sandbox is only used briefly to read inputs and
    /// write the result, so slow generations do not hold it.
    fn uses_sandbox(&self) -> bool {
        false
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Images
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        Ok(match self.run(ctx, input).await? {
            Ok(text) => ToolOutput::ok(truncate(text, ctx.max_result_bytes)),
            Err(msg) => ToolOutput::error(truncate(msg, ctx.max_result_bytes)),
        })
    }
}

/// Cut `text` to at most `max` bytes on a char boundary and say so.
fn truncate(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let note = format!("\n[truncated: output exceeded {max} bytes]");
    let keep = max.saturating_sub(note.len());
    let mut end = keep.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{note}", &text[..end])
}

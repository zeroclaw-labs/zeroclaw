//! Automatic media understanding pipeline for inbound channel messages.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::borrow::Cow;
use zeroclaw_config::schema::MediaPipelineConfig;

use zeroclaw_providers::transcription::TranscriptionManager;

// Re-export media types from zeroclaw-types for backwards compatibility.
pub use zeroclaw_api::media::{AttachmentKind, AttachmentReference, MediaAttachment, MediaKind};

/// The media understanding pipeline.
/// Consumes a message's text and attachments, returning enriched text with
/// media annotations prepended.
pub struct MediaPipeline<'a> {
    config: &'a MediaPipelineConfig,
    transcription_manager: Option<&'a TranscriptionManager>,
    vision_available: bool,
}

impl<'a> MediaPipeline<'a> {
    /// Create a new pipeline. `vision_available` indicates whether the current
    /// model provider supports vision (image description). `transcription_manager`
    /// is `None` when transcription is disabled at the channel level — audio
    /// attachments fall back to `[Audio: attached]` annotations.
    pub fn new(
        config: &'a MediaPipelineConfig,
        transcription_manager: Option<&'a TranscriptionManager>,
        vision_available: bool,
    ) -> Self {
        Self {
            config,
            transcription_manager,
            vision_available,
        }
    }

    /// Process a message's attachments and return enriched text.
    /// If the pipeline is disabled via config, returns `original_text` unchanged.
    pub async fn process(&self, original_text: &str, attachments: &[MediaAttachment]) -> String {
        if !self.config.enabled || attachments.is_empty() {
            return original_text.to_string();
        }

        let mut text = original_text.to_string();
        let mut annotations = Vec::new();

        for attachment in attachments {
            // Discord can render an image URL when saving the downloaded
            // bytes fails. The typed envelope still owns those bytes, so
            // replace exactly one channel-rendered URL marker with the inline
            // representation this pipeline is about to add. Removing from
            // the end preserves a sender-authored marker with the same URL in
            // the message caption.
            if self.vision_available
                && self.config.describe_images
                && let Some(target) = attachment.channel_rendered_remote_image_target()
            {
                text = remove_last_channel_image_marker(&text, target);
            }

            // A channel that saved these bytes and rendered a marker for them
            // has already classified this attachment, with more to go on than
            // the pipeline has: the payload, the sender's declared type, and
            // the transport's own notion of what was sent. When it committed to
            // an image or a document disposition, that verdict wins outright.
            //
            // Skipping the whole attachment — not just its image branch — is
            // what keeps the two classifiers from contradicting each other.
            // `kind()` resolves a single kind with the declared MIME first, so
            // a `photo.jpg` sent as `video/mp4` routes to video here while the
            // channel marked it an image; annotating it would put an image
            // marker and a `[Video: ...]` note on one attachment. It also stops
            // a channel-rendered `[Document: ...]` for a non-loadable image
            // (HEIC, TIFF, SVG, BMP) from being re-decided as an image by
            // `kind()` and gaining an `[IMAGE:data:...]` copy the provider
            // rejects. Deferring likewise avoids a second, base64-inlined copy
            // of an image the marker already carries, which would send it to
            // the provider twice and persist megabytes of base64 into session
            // history (the current turn is stored verbatim; only older turns
            // get inline payloads collapsed).
            //
            // The verdict is read from the typed envelope, not by scanning the
            // rendered text: the text also carries sender-authored content, so
            // a caption that types `[IMAGE:/other.jpg]` has no channel
            // provenance and cannot suppress a real attachment.
            if attachment.channel_rendered_owned_disposition() {
                continue;
            }

            match attachment.kind() {
                MediaKind::Audio if self.config.transcribe_audio => {
                    let annotation = self.process_audio(attachment).await;
                    annotations.push(annotation);
                }
                MediaKind::Image if self.config.describe_images => {
                    let annotation = self.process_image(attachment);
                    annotations.push(annotation);
                }
                MediaKind::Video if self.config.summarize_video => {
                    let annotation = self.process_video(attachment);
                    annotations.push(annotation);
                }
                _ => {}
            }
        }

        if annotations.is_empty() {
            return original_text.to_string();
        }

        let mut enriched = String::with_capacity(
            annotations.iter().map(|a| a.len() + 1).sum::<usize>() + original_text.len() + 2,
        );

        for annotation in &annotations {
            enriched.push_str(annotation);
            enriched.push('\n');
        }

        if !text.is_empty() {
            enriched.push('\n');
            enriched.push_str(&text);
        }

        enriched.trim().to_string()
    }

    /// Transcribe an audio attachment using the existing transcription infra.
    async fn process_audio(&self, attachment: &MediaAttachment) -> String {
        let Some(manager) = self.transcription_manager else {
            return "[Audio: attached]".to_string();
        };

        match manager
            .transcribe(&attachment.data, &attachment.file_name)
            .await
        {
            Ok(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    "[Audio transcription: (empty)]".to_string()
                } else {
                    format!("[Audio transcription: {trimmed}]")
                }
            }
            Err(err) => {
                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"file": attachment.file_name, "error": format!("{}", err)})), "Media pipeline: audio transcription failed");
                "[Audio: transcription failed]".to_string()
            }
        }
    }

    fn process_image(&self, attachment: &MediaAttachment) -> String {
        if self.vision_available {
            let Some((mime, data)) = image_payload_for_vision(attachment) else {
                return format!(
                    "[Image: {} attached, could not be read]",
                    attachment.file_name
                );
            };
            let b64 = STANDARD.encode(data.as_ref());
            format!(
                "[Image: {} attached, will be processed by vision model]\n[IMAGE:data:{};base64,{}]",
                attachment.file_name, mime, b64
            )
        } else {
            format!("[Image: {} attached]", attachment.file_name)
        }
    }

    /// Summarize a video attachment.
    /// Video analysis requires external APIs not currently integrated.
    /// For now we add a placeholder annotation.
    fn process_video(&self, attachment: &MediaAttachment) -> String {
        format!("[Video: {} attached]", attachment.file_name)
    }
}

fn remove_last_channel_image_marker(text: &str, target: &str) -> String {
    let marker = format!("[IMAGE:{target}]");
    let Some((before, after)) = text.rsplit_once(marker.as_str()) else {
        return text.to_string();
    };
    let mut cleaned = String::with_capacity(text.len() - marker.len());
    cleaned.push_str(before);
    cleaned.push_str(after);
    cleaned
}

/// Resolve the bytes to inline for the vision model. Returns `None` when the
/// attachment is known-bad, so the caller degrades to a text annotation instead
/// of inlining bytes the decoder already rejected.
fn image_payload_for_vision(attachment: &MediaAttachment) -> Option<(String, Cow<'_, [u8]>)> {
    let mime = attachment.mime_type.as_deref().unwrap_or("image/jpeg");

    #[cfg(feature = "image-normalization")]
    if is_webp_attachment(attachment, mime) {
        match webp_to_png(&attachment.data) {
            Ok(png) => return Some(("image/png".to_string(), Cow::Owned(png))),
            Err(err) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({
                            "file": attachment.file_name,
                            "error": format!("{}", err),
                            "error_key": "media_pipeline_webp_to_png_failed",
                        })),
                    "Media pipeline: dropping WebP image that failed to decode or exceeds the decode cap"
                );
                // Either the decoder has proven these bytes are not a usable
                // image, or the per-image cap refused them before decoding.
                // Forwarding them anyway earns a provider-side 400 that fails
                // the entire turn, including the accompanying text.
                return None;
            }
        }
    }

    Some((mime.to_string(), Cow::Borrowed(&attachment.data)))
}

#[cfg(feature = "image-normalization")]
fn is_webp_attachment(attachment: &MediaAttachment, mime: &str) -> bool {
    mime.eq_ignore_ascii_case("image/webp")
        || attachment
            .file_name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("webp"))
}

#[cfg(feature = "image-normalization")]
fn webp_to_png(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    // Refuse from the header before `image` reserves the canvas: this runs at
    // ingestion, ahead of the bounds `prepare_messages_for_provider` applies.
    zeroclaw_providers::multimodal::ensure_decode_within_per_image_cap(
        "inbound WebP attachment",
        "image/webp",
        data,
    )?;
    let image = image::load_from_memory_with_format(data, image::ImageFormat::WebP)?;
    let mut cursor = std::io::Cursor::new(Vec::new());
    image.write_to(&mut cursor, image::ImageFormat::Png)?;
    Ok(cursor.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_pipeline_config(enabled: bool) -> MediaPipelineConfig {
        MediaPipelineConfig {
            enabled,
            transcribe_audio: true,
            describe_images: true,
            summarize_video: true,
        }
    }

    fn sample_audio() -> MediaAttachment {
        MediaAttachment {
            file_name: "voice.ogg".to_string(),
            data: vec![0u8; 100],
            mime_type: Some("audio/ogg".to_string()),
            marker: None,
        }
    }

    fn sample_image() -> MediaAttachment {
        MediaAttachment {
            file_name: "photo.jpg".to_string(),
            data: vec![0u8; 50],
            mime_type: Some("image/jpeg".to_string()),
            marker: None,
        }
    }

    fn sample_video() -> MediaAttachment {
        MediaAttachment {
            file_name: "clip.mp4".to_string(),
            data: vec![0u8; 200],
            mime_type: Some("video/mp4".to_string()),
            marker: None,
        }
    }

    #[test]
    fn media_kind_from_mime() {
        let audio = MediaAttachment {
            file_name: "file".to_string(),
            data: vec![],
            mime_type: Some("audio/ogg".to_string()),
            marker: None,
        };
        assert_eq!(audio.kind(), MediaKind::Audio);

        let image = MediaAttachment {
            file_name: "file".to_string(),
            data: vec![],
            mime_type: Some("image/png".to_string()),
            marker: None,
        };
        assert_eq!(image.kind(), MediaKind::Image);

        let video = MediaAttachment {
            file_name: "file".to_string(),
            data: vec![],
            mime_type: Some("video/mp4".to_string()),
            marker: None,
        };
        assert_eq!(video.kind(), MediaKind::Video);
    }

    #[test]
    fn media_kind_from_extension() {
        let audio = MediaAttachment {
            file_name: "voice.ogg".to_string(),
            data: vec![],
            mime_type: None,
            marker: None,
        };
        assert_eq!(audio.kind(), MediaKind::Audio);

        let image = MediaAttachment {
            file_name: "photo.png".to_string(),
            data: vec![],
            mime_type: None,
            marker: None,
        };
        assert_eq!(image.kind(), MediaKind::Image);

        let video = MediaAttachment {
            file_name: "clip.mp4".to_string(),
            data: vec![],
            mime_type: None,
            marker: None,
        };
        assert_eq!(video.kind(), MediaKind::Video);

        let unknown = MediaAttachment {
            file_name: "data.bin".to_string(),
            data: vec![],
            mime_type: None,
            marker: None,
        };
        assert_eq!(unknown.kind(), MediaKind::Unknown);
    }

    #[tokio::test]
    async fn disabled_pipeline_returns_original_text() {
        let config = default_pipeline_config(false);
        let pipeline = MediaPipeline::new(&config, None, false);

        let result = pipeline.process("hello", &[sample_audio()]).await;
        assert_eq!(result, "hello");
    }

    #[tokio::test]
    async fn empty_attachments_returns_original_text() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, false);

        let result = pipeline.process("hello", &[]).await;
        assert_eq!(result, "hello");
    }

    #[tokio::test]
    async fn image_annotation_with_vision() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        let result = pipeline.process("check this", &[sample_image()]).await;
        assert!(
            result.contains("[Image: photo.jpg attached, will be processed by vision model]"),
            "expected vision annotation, got: {result}"
        );
        assert!(
            result.contains("[IMAGE:data:image/jpeg;base64,"),
            "expected image data marker, got: {result}"
        );
        assert!(result.contains("check this"));
    }

    #[tokio::test]
    async fn image_already_marked_by_channel_is_not_double_described() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // A channel (Telegram, Discord) that saved the file to disk emits a
        // re-loadable path marker itself; the pipeline must not add a second,
        // base64-inlined copy of the same image.
        let original = "[IMAGE:/workspace/telegram_files/photo.jpg]\n\nlog this automatically";
        let attachment = marked(
            "photo.jpg",
            "image/jpeg",
            "/workspace/telegram_files/photo.jpg",
        );
        let result = pipeline.process(original, &[attachment]).await;
        assert_eq!(
            result, original,
            "pre-marked image must pass through unchanged"
        );
        assert!(
            !result.contains("base64"),
            "no inline base64 may be added for a pre-marked image: {result}"
        );
    }

    #[tokio::test]
    async fn unrelated_image_marker_does_not_suppress_new_attachment() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // A quoted older image marker for a DIFFERENT file must not swallow
        // the annotation for the newly attached one.
        let original = "[IMAGE:/workspace/telegram_files/old_photo.png] earlier pic";
        let result = pipeline.process(original, &[sample_image()]).await;
        assert!(
            result.contains("[IMAGE:data:image/jpeg;base64,"),
            "new attachment must still be annotated: {result}"
        );
    }

    /// An attachment as a channel hands it over when it rendered an image
    /// marker: bytes plus the target and the `Image` disposition it committed
    /// to.
    fn marked(file_name: &str, mime: &str, marker_target: &str) -> MediaAttachment {
        MediaAttachment {
            file_name: file_name.to_string(),
            data: vec![0xFF, 0xD8, 0xFF, 0xE0],
            mime_type: Some(mime.to_string()),
            marker: Some(AttachmentReference {
                target: marker_target.to_string(),
                kind: AttachmentKind::Image,
            }),
        }
    }

    /// An attachment a channel rendered as a `[Document: ...]` even though its
    /// payload looks like an image: the non-loadable image-document case
    /// (HEIC, TIFF, SVG, BMP). `kind()` still reports `Image`, so only the
    /// recorded `Document` disposition can stop a second image annotation.
    fn marked_document(file_name: &str, mime: &str, marker_target: &str) -> MediaAttachment {
        MediaAttachment {
            file_name: file_name.to_string(),
            data: vec![0xFF, 0xD8, 0xFF, 0xE0],
            mime_type: Some(mime.to_string()),
            marker: Some(AttachmentReference {
                target: marker_target.to_string(),
                kind: AttachmentKind::Document,
            }),
        }
    }

    #[tokio::test]
    async fn image_document_marked_by_channel_is_not_inlined() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // An image sent "as file" (extensionless, image MIME): the channel
        // emits the same [IMAGE:<path>] marker as for photos, so the pipeline
        // must not add a second, base64-inlined copy.
        let attachment = marked("upload", "image/jpeg", "/workspace/telegram_files/upload");
        let original = "[IMAGE:/workspace/telegram_files/upload]\n\nplease describe";
        let result = pipeline.process(original, &[attachment]).await;
        assert_eq!(
            result, original,
            "channel-marked image document must pass through unchanged"
        );
        assert!(
            !result.contains("IMAGE:data:"),
            "no inline base64 may be added for a channel-marked image document: {result}"
        );
    }

    #[tokio::test]
    async fn discord_uuid_prefixed_marker_is_recognized_as_its_own_attachment() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // Discord saves under a uniqueness-prefixed name while the envelope
        // keeps the sender's name, so the two never share a basename. Deferring
        // on the recorded disposition, not on any name comparison, is what
        // keeps this single-copy.
        let saved = "/ws/discord_files/6f1e4a4c-2b77-4a2f-9d0e-5c1f0b3a7e11_photo.jpg";
        let attachment = marked("photo.jpg", "image/jpeg", saved);
        let original = format!("[IMAGE:{saved}]\n\nwhat is this?");

        let result = pipeline.process(&original, &[attachment]).await;

        assert_eq!(
            result, original,
            "a Discord-saved image must not be inlined a second time"
        );
        assert!(
            !result.contains("IMAGE:data:"),
            "uuid-prefixed save names must still join to their marker: {result}"
        );
    }

    #[tokio::test]
    async fn discord_remote_image_fallback_replaces_its_channel_marker() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);
        let url = "https://cdn.discordapp.com/attachments/1/photo.jpg";
        let attachment = MediaAttachment {
            file_name: "photo.jpg".to_string(),
            data: vec![0xFF, 0xD8, 0xFF, 0xE0],
            mime_type: Some("image/jpeg".to_string()),
            marker: Some(AttachmentReference {
                target: url.to_string(),
                kind: AttachmentKind::Image,
            }),
        };
        let original = format!("caption\n\n[IMAGE:{url}]");

        let result = pipeline.process(&original, &[attachment]).await;

        assert!(
            !result.contains(url),
            "the fallback URL must be replaced: {result}"
        );
        assert_eq!(
            result.matches("[IMAGE:data:").count(),
            1,
            "the typed bytes must produce one inline image marker: {result}"
        );
        assert!(result.contains("caption"));
    }

    #[test]
    fn discord_remote_image_fallback_removes_only_the_last_matching_marker() {
        let url = "https://cdn.discordapp.com/attachments/1/photo.jpg";
        let original = format!("[IMAGE:{url}] is part of the caption\n\n[IMAGE:{url}]");

        let result = remove_last_channel_image_marker(&original, url);

        assert_eq!(result, format!("[IMAGE:{url}] is part of the caption\n\n"));
    }

    #[test]
    fn remove_last_channel_image_marker_keeps_multibyte_text_around_it() {
        assert_eq!(
            remove_last_channel_image_marker("写真[IMAGE:/a.png]と[IMAGE:/a.png]終", "/a.png"),
            "写真[IMAGE:/a.png]と終"
        );
        assert_eq!(
            remove_last_channel_image_marker("写真[IMAGE:/写.png]", "/写.png"),
            "写真"
        );
        assert_eq!(
            remove_last_channel_image_marker("写真だけ", "/a.png"),
            "写真だけ"
        );
    }

    #[tokio::test]
    async fn sender_authored_marker_cannot_suppress_a_real_attachment() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // The sender typed a marker in the caption, but the real attachment
        // carries no channel-rendered disposition. Deference reads the typed
        // envelope, not the text, so the sender's marker cannot impersonate a
        // channel verdict and drop the only copy of the bytes.
        let mut attachment = sample_image();
        attachment.marker = None;
        let original = "[IMAGE:/ws/telegram_files/photo.jpg] describe the attached one";

        let result = pipeline.process(original, &[attachment]).await;

        assert!(
            result.contains("[IMAGE:data:image/jpeg;base64,"),
            "a sender-authored marker must not drop the only copy of the bytes: {result}"
        );
    }

    #[tokio::test]
    async fn contradictory_signals_cannot_produce_contradictory_annotations() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // `kind()` reads the declared MIME and says video; the channel read
        // the name and the payload and marked it an image. One attachment
        // must not end up with both an image marker and a video note.
        let attachment = MediaAttachment {
            file_name: "photo.jpg".to_string(),
            data: vec![0xFF, 0xD8, 0xFF, 0xE0],
            mime_type: Some("video/mp4".to_string()),
            marker: Some(AttachmentReference {
                target: "/ws/telegram_files/photo.jpg".to_string(),
                kind: AttachmentKind::Image,
            }),
        };
        assert_eq!(
            attachment.kind(),
            MediaKind::Video,
            "this test is only meaningful while the declared MIME wins routing"
        );

        let original = "[IMAGE:/ws/telegram_files/photo.jpg]\n\nwhat is this?";
        let result = pipeline.process(original, &[attachment]).await;

        assert_eq!(
            result, original,
            "the channel's rendered verdict must stand alone"
        );
        assert!(
            !result.contains("[Video:"),
            "an image-marked attachment must not also be annotated as video: {result}"
        );
    }

    #[tokio::test]
    async fn unmarked_attachment_is_always_annotated() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // A channel that supplies bytes without rendering a marker gets the
        // pipeline's annotation even when the text mentions a same-named file.
        let original = "[IMAGE:/ws/telegram_files/photo.jpg] and also photo.jpg";
        let result = pipeline.process(original, &[sample_image()]).await;

        assert!(
            result.contains("[IMAGE:data:image/jpeg;base64,"),
            "an attachment with no channel marker must be annotated: {result}"
        );
    }

    #[tokio::test]
    async fn channel_rendered_document_is_not_reclassified_as_image() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        // The reviewer's boundary: a non-loadable image document (HEIC) the
        // channel deliberately rendered as `[Document: ...]`. `kind()` still
        // reports Image from the MIME, so without the recorded Document
        // disposition the pipeline would add an `[IMAGE:data:...]` copy the
        // provider then rejects.
        let attachment =
            marked_document("photo.heic", "image/heic", "/ws/telegram_files/photo.heic");
        assert_eq!(
            attachment.kind(),
            MediaKind::Image,
            "this test is only meaningful while the declared image MIME wins routing"
        );

        let original = "[Document: photo.heic] /ws/telegram_files/photo.heic\n\nwhat is this?";
        let result = pipeline.process(original, &[attachment]).await;

        assert_eq!(
            result, original,
            "the channel's document verdict must stand alone"
        );
        assert!(
            !result.contains("IMAGE:data:"),
            "a channel-rendered document must not gain an inline image copy: {result}"
        );
        assert!(
            !result.contains("[Image:"),
            "a channel-rendered document must not gain an image annotation: {result}"
        );
    }

    #[cfg(feature = "image-normalization")]
    #[tokio::test]
    async fn webp_image_is_normalized_to_png_for_vision() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);
        let mut cursor = std::io::Cursor::new(Vec::new());
        let webp = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([255, 0, 0, 255]),
        ));
        webp.write_to(&mut cursor, image::ImageFormat::WebP)
            .expect("test WebP should encode");

        let sticker = MediaAttachment {
            file_name: "sticker.webp".to_string(),
            data: cursor.into_inner(),
            mime_type: Some("image/webp".to_string()),
            marker: None,
        };

        let result = pipeline.process("what is this?", &[sticker]).await;

        assert!(result.contains("[IMAGE:data:image/png;base64,"));
        assert!(!result.contains("[IMAGE:data:image/webp;base64,"));
        assert!(result.contains("what is this?"));
    }

    #[cfg(feature = "image-normalization")]
    fn solid_webp_attachment(side: u32) -> MediaAttachment {
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            side,
            side,
            image::Rgba([255, 0, 0, 255]),
        ))
        .write_to(&mut cursor, image::ImageFormat::WebP)
        .expect("test WebP should encode");
        MediaAttachment {
            file_name: "sticker.webp".to_string(),
            data: cursor.into_inner(),
            mime_type: Some("image/webp".to_string()),
            marker: None,
        }
    }

    #[cfg(feature = "image-normalization")]
    #[test]
    fn webp_canvas_over_the_per_image_cap_is_refused_before_decode() {
        // A solid 3000x3000 RGBA WebP is a few KB, but the validator's model
        // projects 3000*3000*(4 output + 5 scratch) = 81_000_000 bytes for it,
        // above the 64 MiB per-image cap. Before the header gate this decoded
        // and re-encoded to PNG; the refusal must come from the cap, not from
        // a decoder error.
        let sticker = solid_webp_attachment(3000);
        assert!(
            sticker.data.len() < 1024 * 1024,
            "fixture must stay small so the declared canvas is what is refused"
        );

        let error = webp_to_png(&sticker.data).expect_err("an over-cap canvas must be refused");

        assert!(
            error.to_string().contains("per-image limit"),
            "refusal must name the per-image cap: {error}"
        );
    }

    #[cfg(feature = "image-normalization")]
    #[tokio::test]
    async fn oversized_webp_is_dropped_rather_than_inlined() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        let result = pipeline
            .process("what is this?", &[solid_webp_attachment(3000)])
            .await;

        assert!(
            !result.contains("[IMAGE:data:"),
            "an over-cap WebP must not be inlined: {result}"
        );
        assert!(
            result.contains("could not be read"),
            "annotation must state the image was dropped: {result}"
        );
        assert!(
            result.contains("what is this?"),
            "user text must survive: {result}"
        );
    }

    #[cfg(feature = "image-normalization")]
    #[test]
    fn webp_canvas_under_the_per_image_cap_still_converts() {
        // 2000x2000 RGBA projects to 2000*2000*9 = 36_000_000 bytes, under the cap.
        let sticker = solid_webp_attachment(2000);

        let png = webp_to_png(&sticker.data).expect("an in-cap WebP must still convert");

        assert!(png.starts_with(b"\x89PNG"), "output must be a PNG");
    }

    /// A lossy WebP with a 16x16 `VP8X` canvas around a `VP8` chunk whose own
    /// header declares 16383x16383 (the layout `image-webp` reads in
    /// `decoder.rs` `read_data` and `vp8.rs` `read_frame_header`: 3-byte tag,
    /// start code `9d 01 2a`, 14-bit width and height).
    #[cfg(feature = "image-normalization")]
    fn lossy_webp_declaring_a_far_larger_bitstream() -> MediaAttachment {
        let chunk = |name: &[u8; 4], payload: &[u8]| {
            let mut out = name.to_vec();
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
            out
        };
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &[0, 0, 0, 0, 15, 0, 0, 15, 0, 0]));
        let mut vp8 = vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a];
        vp8.extend_from_slice(&16383u16.to_le_bytes());
        vp8.extend_from_slice(&16383u16.to_le_bytes());
        body.extend(chunk(b"VP8 ", &vp8));
        let mut data = b"RIFF".to_vec();
        data.extend_from_slice(&(body.len() as u32).to_le_bytes());
        data.extend(body);
        MediaAttachment {
            file_name: "sticker.webp".to_string(),
            data,
            mime_type: Some("image/webp".to_string()),
            marker: None,
        }
    }

    /// A real lossy WebP with an alpha plane, 2x2, encoded by libwebp through
    /// Pillow 10.4.0 (`quality=50, method=6`). The other WebP fixtures here are
    /// written by `image`, which only encodes lossless.
    #[cfg(feature = "image-normalization")]
    const LOSSY_ALPHA_WEBP: &[u8] = include_bytes!("../testdata/lossy_alpha_2x2.webp");

    #[cfg(feature = "image-normalization")]
    #[tokio::test]
    async fn real_lossy_webp_still_converts_to_png() {
        let png = webp_to_png(LOSSY_ALPHA_WEBP).expect("a well-formed lossy WebP converts");
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .expect("the output is a PNG");
        assert_eq!((decoded.width(), decoded.height()), (2, 2));

        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);
        let sticker = MediaAttachment {
            file_name: "sticker.webp".to_string(),
            data: LOSSY_ALPHA_WEBP.to_vec(),
            mime_type: Some("image/webp".to_string()),
            marker: None,
        };
        let result = pipeline.process("what is this?", &[sticker]).await;
        assert!(result.contains("[IMAGE:data:image/png;base64,"), "{result}");
    }

    #[cfg(feature = "image-normalization")]
    #[tokio::test]
    async fn webp_whose_bitstream_outgrows_its_canvas_is_dropped_before_decode() {
        let sticker = lossy_webp_declaring_a_far_larger_bitstream();
        assert!(
            sticker.data.len() < 100,
            "the file is tiny; only its header claims a large frame"
        );

        // The refusal must come from the dimension check, not from the decoder
        // failing after it has already allocated the frame planes.
        let error = webp_to_png(&sticker.data).expect_err("a mismatched bitstream is refused");
        assert!(
            error.to_string().contains("VP8 bitstream declares"),
            "refusal must name the dimension mismatch: {error}"
        );

        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);
        let result = pipeline.process("what is this?", &[sticker]).await;
        assert!(
            !result.contains("[IMAGE:data:"),
            "a mismatched WebP must not be inlined: {result}"
        );
        assert!(
            result.contains("could not be read") && result.contains("what is this?"),
            "the image is dropped and the user's text survives: {result}"
        );
    }

    #[cfg(feature = "image-normalization")]
    #[tokio::test]
    async fn corrupt_webp_is_dropped_rather_than_inlined() {
        // The decoder has already proven these bytes are unusable. Inlining
        // them anyway earns a provider-side 400 that fails the whole turn,
        // taking the user's text down with it.
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, true);

        let sticker = MediaAttachment {
            file_name: "sticker.webp".to_string(),
            data: b"RIFF\x00\x00\x00\x00WEBPnot-a-real-webp".to_vec(),
            mime_type: Some("image/webp".to_string()),
            marker: None,
        };

        let result = pipeline.process("what is this?", &[sticker]).await;

        assert!(
            !result.contains("[IMAGE:data:"),
            "corrupt WebP must not be inlined: {result}"
        );
        assert!(
            result.contains("could not be read"),
            "annotation must state the image was dropped: {result}"
        );
        assert!(
            result.contains("what is this?"),
            "user text must survive: {result}"
        );
    }

    #[tokio::test]
    async fn image_annotation_without_vision() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, false);

        let result = pipeline.process("check this", &[sample_image()]).await;
        assert!(
            result.contains("[Image: photo.jpg attached]"),
            "expected basic image annotation, got: {result}"
        );
        assert!(
            !result.contains("[IMAGE:data:"),
            "non-vision path must not inline image data, got: {result}"
        );
    }

    #[tokio::test]
    async fn video_annotation() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, false);

        let result = pipeline.process("watch", &[sample_video()]).await;
        assert!(
            result.contains("[Video: clip.mp4 attached]"),
            "expected video annotation, got: {result}"
        );
    }

    #[tokio::test]
    async fn audio_without_transcription_enabled() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, false);

        let result = pipeline.process("", &[sample_audio()]).await;
        assert_eq!(result, "[Audio: attached]");
    }

    #[tokio::test]
    async fn multiple_attachments_produce_multiple_annotations() {
        let config = default_pipeline_config(true);
        let pipeline = MediaPipeline::new(&config, None, false);

        let attachments = vec![sample_audio(), sample_image(), sample_video()];
        let result = pipeline.process("context", &attachments).await;

        assert!(
            result.contains("[Audio: attached]"),
            "missing audio annotation"
        );
        assert!(
            result.contains("[Image: photo.jpg attached]"),
            "missing image annotation"
        );
        assert!(
            result.contains("[Video: clip.mp4 attached]"),
            "missing video annotation"
        );
        assert!(result.contains("context"), "missing original text");
    }

    #[tokio::test]
    async fn disabled_sub_features_skip_processing() {
        let config = MediaPipelineConfig {
            enabled: true,
            transcribe_audio: false,
            describe_images: false,
            summarize_video: false,
        };
        let pipeline = MediaPipeline::new(&config, None, false);

        let attachments = vec![sample_audio(), sample_image(), sample_video()];
        let result = pipeline.process("hello", &attachments).await;
        assert_eq!(result, "hello");
    }
}

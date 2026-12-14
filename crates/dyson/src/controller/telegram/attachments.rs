//! Translate downloadable Telegram media to agent attachments.
use super::{api::BotApi, types};
use crate::media;
use dyson_telegram::media::{DocumentKind, DownloadLimits, classify_document, effective_mime};

// ---------------------------------------------------------------------------
// Media extraction helpers
// ---------------------------------------------------------------------------

/// Download media attachments from a Telegram message.
///
/// Only handles Telegram-specific concerns: detecting media types from
/// message fields and downloading via the Bot API.  Media resolution
/// (resizing, transcription, PDF extraction) is handled by the agent
/// via `run_with_attachments()`.
pub(super) async fn extract_attachments(
    bot: &BotApi,
    msg: &types::Message,
    limits: &DownloadLimits,
) -> (Vec<media::Attachment>, Vec<String>) {
    let mut attachments = Vec::new();
    let mut skip_reasons: Vec<String> = Vec::new();

    if let Some(photos) = &msg.photo
        && let Some(attachment) = extract_photo_attachment(bot, photos, limits).await
    {
        attachments.push(attachment);
    }

    if let Some(voice) = &msg.voice
        && let Some(attachment) = extract_voice_attachment(bot, voice, limits).await
    {
        attachments.push(attachment);
    }

    if let Some(doc) = &msg.document {
        match extract_document_attachment(bot, doc, limits).await {
            Ok(attachment) => attachments.push(attachment),
            Err(reason) => skip_reasons.push(reason),
        }
    }

    (attachments, skip_reasons)
}

/// Photos: pick the largest resolution (last in the array).
async fn extract_photo_attachment(
    bot: &BotApi,
    photos: &[types::PhotoSize],
    limits: &DownloadLimits,
) -> Option<media::Attachment> {
    let photo = photos.last()?;
    tracing::info!(
        file_id = photo.file_id.as_str(),
        width = photo.width,
        height = photo.height,
        "downloading photo from Telegram"
    );
    match bot
        .download_file(&photo.file_id, limits.image_max_bytes)
        .await
    {
        Ok(data) => Some(media::Attachment {
            data,
            mime_type: "image/jpeg".into(),
            file_name: None,
        }),
        Err(e) => {
            tracing::warn!(error = %e, "failed to download photo");
            None
        }
    }
}

async fn extract_voice_attachment(
    bot: &BotApi,
    voice: &types::Voice,
    limits: &DownloadLimits,
) -> Option<media::Attachment> {
    tracing::info!(
        file_id = voice.file_id.as_str(),
        "downloading voice note from Telegram"
    );
    let mime = voice
        .mime_type
        .as_deref()
        .unwrap_or("audio/ogg")
        .to_string();
    match bot
        .download_file(&voice.file_id, limits.audio_max_bytes)
        .await
    {
        Ok(data) => Some(media::Attachment {
            data,
            mime_type: mime,
            file_name: None,
        }),
        Err(e) => {
            tracing::warn!(error = %e, "failed to download voice note");
            None
        }
    }
}

/// Documents: images, PDFs, Office, and text-like files.  Binaries are
/// rejected here without being downloaded at all.
async fn extract_document_attachment(
    bot: &BotApi,
    doc: &types::Document,
    limits: &DownloadLimits,
) -> Result<media::Attachment, String> {
    let mime = doc.mime_type.as_deref().unwrap_or("").to_string();
    let file_name = doc.file_name.clone();
    let display_name = file_name.as_deref().unwrap_or("file").to_string();

    let kind = classify_document(&mime, file_name.as_deref());
    if matches!(kind, DocumentKind::Binary) {
        tracing::info!(
            file_name = display_name.as_str(),
            mime_type = mime.as_str(),
            "skipping binary document (not downloaded)"
        );
        return Err(format!(
            "Skipped `{display_name}` — I can only read text files, Office docs, PDFs, and images."
        ));
    }

    let limit = limits.for_document(kind);
    let data =
        download_document_bytes(bot, &doc.file_id, &display_name, &mime, kind, limit).await?;
    build_document_attachment(data, kind, &mime, &display_name, file_name)
}

async fn download_document_bytes(
    bot: &BotApi,
    file_id: &str,
    display_name: &str,
    mime: &str,
    kind: DocumentKind,
    limit: u64,
) -> Result<Vec<u8>, String> {
    tracing::info!(
        file_id,
        file_name = display_name,
        mime_type = mime,
        kind = ?kind,
        "downloading document from Telegram"
    );
    bot.download_file(file_id, limit).await.map_err(|e| {
        tracing::warn!(error = %e, "failed to download document");
        format!("Couldn't download `{display_name}`: {e}")
    })
}

fn build_document_attachment(
    data: Vec<u8>,
    kind: DocumentKind,
    mime: &str,
    display_name: &str,
    file_name: Option<String>,
) -> Result<media::Attachment, String> {
    // Text documents need UTF-8 validation; reject if invalid.
    if matches!(kind, DocumentKind::Text) && std::str::from_utf8(&data).is_err() {
        tracing::warn!(file_name = display_name, "not valid UTF-8 — dropping");
        return Err(format!(
            "Skipped `{display_name}` — looked like text but isn't valid UTF-8."
        ));
    }
    let effective_mime = effective_mime(mime, kind, file_name.as_deref());
    Ok(media::Attachment {
        data,
        mime_type: effective_mime,
        file_name,
    })
}

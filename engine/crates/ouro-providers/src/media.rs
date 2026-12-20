//! Media handles are resolved by the caller into `data:` URLs or `https://` URLs before a
//! request reaches a provider; `ModelRequest::sendable()` sends anything else as a short note.

use ouro_core::exec::ModelError;
use ouro_core::message::{ContentBlock, Message};
pub use ouro_core::message::{MediaSource as MediaRef, media_source};

/// `handle` as a provider can be sent it. `ModelRequest::sendable()` has already turned any
/// other handle into a note, so the error is only for a request built around it.
pub fn resolve<'a>(handle: &'a str, mime_type: &'a str) -> Result<MediaRef<'a>, ModelError> {
    media_source(handle, mime_type).ok_or_else(|| {
        ModelError::Invalid(
            "media handle is not a base64 data: URL or http(s) URL; resolve it before sending"
                .into(),
        )
    })
}

fn block_has_media(block: &ContentBlock) -> bool {
    match block {
        ContentBlock::Media { .. } => true,
        ContentBlock::ToolResult { media, .. } => media.iter().any(block_has_media),
        _ => false,
    }
}

pub fn has_media(messages: &[Message]) -> bool {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .any(block_has_media)
}

pub fn data_url(mime: &str, data: &str) -> String {
    format!("data:{mime};base64,{data}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_data_and_urls_rejects_others() {
        assert!(matches!(
            resolve("data:image/png;base64,AAAA", "image/png"),
            Ok(MediaRef::Base64 {
                mime: "image/png",
                data: "AAAA"
            })
        ));
        assert!(matches!(
            resolve("https://x.test/a.png", "image/png"),
            Ok(MediaRef::Url(_))
        ));
        assert!(resolve("media-123", "image/png").is_err());
        assert!(resolve("data:image/png,raw", "image/png").is_err());
    }
}

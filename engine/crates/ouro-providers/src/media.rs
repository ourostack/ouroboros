//! Media handles are resolved by the caller into `data:` URLs or `https://` URLs before a
//! request reaches a provider; anything else is an explicit error, never silently dropped.

use ouro_core::exec::ModelError;
use ouro_core::message::{ContentBlock, Message};

pub enum MediaRef<'a> {
    Base64 { mime: &'a str, data: &'a str },
    Url(&'a str),
}

pub fn resolve<'a>(handle: &'a str, mime_type: &'a str) -> Result<MediaRef<'a>, ModelError> {
    if let Some(rest) = handle.strip_prefix("data:") {
        if let Some((mime, data)) = rest
            .split_once(',')
            .and_then(|(meta, data)| meta.strip_suffix(";base64").map(|m| (m, data)))
            && !data.is_empty()
        {
            let mime = if mime.is_empty() { mime_type } else { mime };
            return Ok(MediaRef::Base64 { mime, data });
        }
    } else if handle.starts_with("https://") || handle.starts_with("http://") {
        return Ok(MediaRef::Url(handle));
    }
    Err(ModelError::Invalid(
        "media handle is not a base64 data: URL or http(s) URL; resolve it before sending".into(),
    ))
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

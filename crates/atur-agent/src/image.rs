//! Images inside agent JSON: base64 data with a MIME type.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::json::str_at;
use crate::{Image, ThreadEvent};

/// The largest image an adapter decodes; bigger ones become a warning.
pub(crate) const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// An `Image` event for base64 `data` of type `mime`, or a warning when the
/// data is not an image Atur can keep.
pub(crate) fn event(item: &str, mime: Option<&str>, data: Option<&str>) -> ThreadEvent {
    let mime = mime.unwrap_or_default();
    let Some(data) = data.filter(|_| mime.starts_with("image/")) else {
        return ThreadEvent::Warning(format!(
            "The agent showed an image Atur can't read ({mime})."
        ));
    };
    // base64 is 4/3 of the bytes; checked before decoding anything.
    if data.len() / 4 * 3 > MAX_IMAGE_BYTES {
        return ThreadEvent::Warning("The agent showed an image too large to keep.".to_owned());
    }
    match STANDARD.decode(data.trim()) {
        Ok(data) => ThreadEvent::Image {
            item: item.to_owned(),
            image: Image::Bytes {
                mime: mime.to_owned(),
                data,
            },
        },
        Err(_) => {
            ThreadEvent::Warning("The agent showed an image that isn't valid base64.".to_owned())
        }
    }
}

/// An MCP or ACP image content block: `{type: "image", data, mimeType}`.
pub(crate) fn mcp_block(item: &str, block: &Value) -> Option<ThreadEvent> {
    (str_at(block, &["type"]) == Some("image"))
        .then(|| event(item, str_at(block, &["mimeType"]), str_at(block, &["data"])))
}

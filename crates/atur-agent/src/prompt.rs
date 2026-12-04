//! What the user sends an agent: text, and images such as a pasted
//! screenshot.

use base64::Engine;

/// One prompt.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UserPrompt {
    pub text: String,
    /// Shown to the agent before the text.
    pub images: Vec<PromptImage>,
}

impl UserPrompt {
    /// A prompt of text only.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// An image of a prompt, as the user gave it.
#[derive(Clone, Eq, PartialEq)]
pub struct PromptImage {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for PromptImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptImage")
            .field("media_type", &self.media_type)
            .field("bytes", &self.data.len())
            .finish()
    }
}

impl PromptImage {
    pub fn base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.data)
    }

    /// A `data:` URL of the image.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type, self.base64())
    }
}

//! Images sent with a prompt: pasted, dropped on the pane or picked with
//! the attach button, shown above the message box until sent.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, div, px,
};
use muxy_protocol::{MAX_PROMPT_IMAGE_BYTES, MAX_PROMPT_IMAGES, PromptImage};
use muxy_ui::components::IconGlyph;
use muxy_ui::icon::Icon;
use muxy_ui::tr;

use super::ThreadView;

/// The most bytes one image is sent with; larger ones are made smaller.
/// Claude takes images of up to 5 MB, which base64 makes 4/3 as large.
const MAX_IMAGE_BYTES: usize = 3_750_000;
/// The longest side an image is sent with; larger ones are scaled down.
const MAX_SIDE: u32 = 2048;
/// The longest side agents take at all.
const AGENT_MAX_SIDE: u32 = 8000;
/// The largest image the app decodes to make it smaller.
const MAX_DECODED_SIDE: u32 = 16_384;
const MAX_DECODED_BYTES: u64 = 512 * 1024 * 1024;
/// The largest image file or pasted image read at all.
const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
/// The side of a thumbnail above the message box.
const THUMBNAIL: f32 = 56.0;

/// An image waiting to be sent.
pub(crate) struct Attachment {
    /// Tells it apart while others come and go.
    pub(super) id: u64,
    pub(super) image: PromptImage,
    picture: Arc<gpui::Image>,
}

/// An image as agents take it: PNG, JPEG, GIF or WebP of at most
/// [`MAX_IMAGE_BYTES`] and [`AGENT_MAX_SIDE`]; any other image the app reads
/// is scaled to [`MAX_SIDE`] and sent as a PNG, or a JPEG when that is
/// smaller than the PNG would be over the limit.
pub(crate) fn prepare(data: Vec<u8>) -> Result<PromptImage, String> {
    let unreadable = || tr!("Atur can't read this image: use PNG, JPEG, GIF or WebP.").to_string();
    if let Some(media_type) = muxy_protocol::sniff_image_type(&data)
        && data.len() <= MAX_IMAGE_BYTES
    {
        let fits = image::ImageReader::new(std::io::Cursor::new(&data))
            .with_guessed_format()
            .ok()
            .and_then(|reader| reader.into_dimensions().ok())
            .is_some_and(|(width, height)| width.max(height) <= AGENT_MAX_SIDE);
        if fits {
            return Ok(PromptImage {
                media_type: media_type.to_owned(),
                data,
            });
        }
    }
    // A small file can declare a huge image: the app refuses to decode one.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODED_SIDE);
    limits.max_image_height = Some(MAX_DECODED_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&data))
        .with_guessed_format()
        .map_err(|_| unreadable())?;
    reader.limits(limits);
    let decoded = reader.decode().map_err(|_| unreadable())?;
    let decoded = if decoded.width().max(decoded.height()) > MAX_SIDE {
        decoded.resize(MAX_SIDE, MAX_SIDE, image::imageops::FilterType::Lanczos3)
    } else {
        decoded
    };
    let mut png = Vec::new();
    decoded
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|_| unreadable())?;
    if png.len() <= MAX_IMAGE_BYTES {
        return Ok(PromptImage {
            media_type: "image/png".to_owned(),
            data: png,
        });
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&decoded.to_rgb8())
        .map_err(|_| unreadable())?;
    if jpeg.len() > MAX_IMAGE_BYTES {
        return Err(tr!("This image is too large to send.").to_string());
    }
    Ok(PromptImage {
        media_type: "image/jpeg".to_owned(),
        data: jpeg,
    })
}

/// A tooltip saying `text`.
pub(super) fn tooltip(
    theme: &muxy_ui::theme::Theme,
    text: SharedString,
) -> impl Fn(&mut gpui::Window, &mut gpui::App) -> gpui::AnyView + 'static {
    let theme = theme.clone();
    move |_, cx| {
        let text = text.clone();
        let theme = theme.clone();
        cx.new(|_| {
            muxy_ui::components::Tooltip::new(
                text,
                theme.raised(),
                theme.fg,
                theme.border,
                theme.bg,
            )
        })
        .into()
    }
}

pub(super) fn picture(image: &PromptImage) -> Arc<gpui::Image> {
    let format = match image.media_type.as_str() {
        "image/jpeg" => gpui::ImageFormat::Jpeg,
        "image/gif" => gpui::ImageFormat::Gif,
        "image/webp" => gpui::ImageFormat::Webp,
        _ => gpui::ImageFormat::Png,
    };
    Arc::new(gpui::Image::from_bytes(format, image.data.clone()))
}

/// Whether a dropped or pasted file looks like an image, by its name.
fn image_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
            )
        })
}

impl ThreadView {
    /// The images ready to send, in order.
    pub(super) fn prompt_images(&self) -> Vec<PromptImage> {
        self.attachments
            .iter()
            .map(|attachment| attachment.image.clone())
            .collect()
    }

    /// Adds images from bytes, such as a pasted screenshot; made ready to
    /// send in the background.
    pub(super) fn attach_images(&mut self, images: Vec<Vec<u8>>, cx: &mut Context<Self>) {
        let (images, too_large): (Vec<_>, Vec<_>) = images
            .into_iter()
            .partition(|data| data.len() <= MAX_SOURCE_BYTES);
        if !too_large.is_empty() {
            self.error = Some(tr!("This image is too large to send.").to_string());
            cx.notify();
        }
        if images.is_empty() {
            return;
        }
        self.preparing += images.len();
        let task = cx.background_spawn(async move {
            images
                .into_iter()
                .map(|data| prepare(data).map(|image| (picture(&image), image)))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |view, cx| {
            let prepared = task.await;
            let _ = view.update(cx, |view, cx| {
                view.preparing = view.preparing.saturating_sub(prepared.len());
                for result in prepared {
                    match result {
                        Ok((picture, image)) => view.keep_attachment(image, picture),
                        Err(error) => view.error = Some(error),
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn keep_attachment(&mut self, image: PromptImage, picture: Arc<gpui::Image>) {
        let total: usize = self
            .attachments
            .iter()
            .map(|attachment| attachment.image.data.len())
            .sum();
        if self.attachments.len() >= MAX_PROMPT_IMAGES {
            self.error = Some(
                tr!(
                    "A message takes up to %@ images.",
                    &MAX_PROMPT_IMAGES.to_string()
                )
                .to_string(),
            );
        } else if total + image.data.len() > MAX_PROMPT_IMAGE_BYTES {
            self.error = Some(tr!("These images are too large to send together.").to_string());
        } else {
            self.error = None;
            let id = self.next_attachment;
            self.next_attachment += 1;
            self.attachments.push(Attachment { id, image, picture });
        }
    }

    /// Adds the image files among `paths`. Returns whether any was one.
    pub(super) fn attach_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) -> bool {
        let paths: Vec<PathBuf> = paths.into_iter().filter(|path| image_path(path)).collect();
        if paths.is_empty() {
            return false;
        }
        // Shown as loading while read.
        self.preparing += paths.len();
        let task = cx.background_spawn(async move {
            paths
                .into_iter()
                .map(|path| {
                    let size = std::fs::metadata(&path).map(|meta| meta.len()).ok();
                    // Larger files are not read into memory at all.
                    if size.is_some_and(|size| size > MAX_SOURCE_BYTES as u64) {
                        return Err(tr!("This image is too large to send.").to_string());
                    }
                    std::fs::read(&path).map_err(|error| error.to_string())
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |view, cx| {
            let read = task.await;
            let _ = view.update(cx, |view, cx| {
                view.preparing = view.preparing.saturating_sub(read.len());
                let mut images = Vec::new();
                for result in read {
                    match result {
                        Ok(data) => images.push(data),
                        Err(error) => view.error = Some(error),
                    }
                }
                view.attach_images(images, cx);
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// Asks for image files to attach.
    pub(super) fn pick_images(cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(tr!("Attach")),
        });
        cx.spawn(async move |view, cx| {
            let chosen = chosen.await;
            let _ = view.update(cx, |view, cx| match chosen {
                Ok(Ok(Some(paths))) => {
                    if !view.attach_files(paths, cx) {
                        view.error =
                            Some(tr!("Only images can be attached to a message.").to_string());
                        cx.notify();
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    view.error = Some(error.to_string());
                    cx.notify();
                }
                Err(error) => {
                    view.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn remove_attachment(&mut self, id: u64, cx: &mut Context<Self>) {
        self.attachments.retain(|attachment| attachment.id != id);
        cx.notify();
    }

    /// The images of a send, to take away once it was sent.
    pub(super) fn sent_attachments(&self) -> Vec<u64> {
        self.attachments
            .iter()
            .map(|attachment| attachment.id)
            .collect()
    }

    /// Takes away the images a send carried; ones added since stay.
    pub(super) fn clear_sent_attachments(&mut self, sent: &[u64]) {
        self.attachments
            .retain(|attachment| !sent.contains(&attachment.id));
    }

    /// The button that picks images to attach.
    pub(super) fn attach_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let (theme, metrics) = (&self.theme, &self.metrics);
        div()
            .id("thread-attach")
            .debug_selector(|| "thread-attach".into())
            .flex()
            .items_center()
            .justify_center()
            .size(metrics.icon_lg())
            .rounded(metrics.radius_md())
            .cursor_pointer()
            .hover(|button| button.bg(theme.hover))
            .tooltip(tooltip(&self.theme, tr!("Attach images")))
            .on_click(cx.listener(|_, _, _, cx| Self::pick_images(cx)))
            .child(IconGlyph::new(
                Icon::Plus,
                metrics.icon_sm(),
                theme.fg_muted,
            ))
            .into_any_element()
    }

    /// The images waiting to be sent, each with a button that removes it.
    pub(super) fn attachments_row(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() && self.preparing == 0 {
            return None;
        }
        let (theme, metrics) = (&self.theme, &self.metrics);
        let mut row = div().flex().flex_wrap().gap(metrics.spacing3());
        for (index, attachment) in self.attachments.iter().enumerate() {
            let id = attachment.id;
            row = row.child(
                div()
                    .id(SharedString::from(format!("thread-attachment-{index}")))
                    .debug_selector(move || format!("thread-attachment-{index}"))
                    .relative()
                    .size(px(THUMBNAIL))
                    .rounded(metrics.radius_md())
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.bg)
                    .child(
                        gpui::img(Arc::clone(&attachment.picture))
                            .size_full()
                            .object_fit(gpui::ObjectFit::Cover),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "thread-attachment-remove-{index}"
                            )))
                            .debug_selector(move || format!("thread-attachment-remove-{index}"))
                            .absolute()
                            .top(px(2.0))
                            .right(px(2.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(18.0))
                            .rounded_full()
                            .bg(theme.surface)
                            .cursor_pointer()
                            .tooltip(tooltip(theme, tr!("Remove")))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.remove_attachment(id, cx);
                            }))
                            .child(IconGlyph::new(Icon::X, px(10.0), theme.fg)),
                    ),
            );
        }
        Some(
            row.when(self.preparing > 0, |row| {
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(THUMBNAIL))
                        .rounded(metrics.radius_md())
                        .border_1()
                        .border_color(theme.border)
                        .text_size(metrics.font_caption())
                        .text_color(theme.fg_dim)
                        .child(tr!("Loading…")),
                )
            })
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30]));
        let mut data = Vec::new();
        image::DynamicImage::ImageRgb8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut data),
                image::ImageFormat::Png,
            )
            .unwrap();
        data
    }

    #[test]
    fn small_images_are_sent_as_they_are() {
        let data = png(4, 3);
        let image = prepare(data.clone()).unwrap();
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.data, data);
    }

    #[test]
    fn huge_images_are_scaled_down() {
        let image = prepare(png(9000, 10)).unwrap();
        let (width, height) = image::load_from_memory(&image.data)
            .map(|decoded| (decoded.width(), decoded.height()))
            .unwrap();
        assert_eq!(width, MAX_SIDE);
        assert!((1..=10).contains(&height));
    }

    #[test]
    fn other_files_are_refused() {
        assert!(prepare(b"not an image".to_vec()).is_err());
        assert!(image_path(std::path::Path::new("/a/Shot.PNG")));
        assert!(!image_path(std::path::Path::new("/a/notes.txt")));
    }
}

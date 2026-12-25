//! Pictures kept as BGRA bytes in an `image::RgbaImage`, as GPUI 0.2 took them.

/// A still GPUI image from BGRA pixels. An empty picture becomes one transparent
/// pixel, as GPUI 0.3 rejects empty frames.
pub fn render_image(pixels: image::RgbaImage) -> gpui::RenderImage {
    let (width, height) = pixels.dimensions();
    let frame =
        gpui::ImageFrame::from_bgra(width, height, pixels.into_raw(), std::time::Duration::ZERO)
            .or_else(|_| gpui::ImageFrame::from_bgra(1, 1, vec![0; 4], std::time::Duration::ZERO));
    gpui::RenderImage::from_frames(frame.ok())
}

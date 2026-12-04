//! Another app's project icon as a project logo: a square PNG of at most
//! 256 pixels ([`muxy_protocol::MAX_PROJECT_LOGO_BYTES`]), the image
//! centered on a transparent square.

use std::io::{Cursor, Read};
use std::path::Path;
use std::sync::Arc;

use image::{DynamicImage, RgbaImage, imageops};

const SIDE: u32 = 256;
/// Icons are small; a larger file isn't one.
const MAX_FILE: u64 = 4 * 1024 * 1024;

/// The logo for the image at `path` (PNG, JPEG, GIF, WebP, BMP, ICO or
/// SVG), or `None` when it can't be read.
pub(crate) fn from_file(path: &Path) -> Option<Arc<[u8]>> {
    // Not a FIFO or device, whose opening could wait forever.
    if !path.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_FILE {
        return None;
    }
    let svg = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"));
    let image = if svg {
        render_svg(&bytes)?
    } else {
        decode(&bytes)?
    };
    encode(&square(&image))
}

fn decode(bytes: &[u8]) -> Option<RgbaImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    (image.width() > 0 && image.height() > 0).then(|| fit(&image))
}

/// The image shrunk to fit the square, or as it is when it already does.
fn fit(image: &DynamicImage) -> RgbaImage {
    if image.width() <= SIDE && image.height() <= SIDE {
        image.to_rgba8()
    } else {
        image
            .resize(SIDE, SIDE, imageops::FilterType::Lanczos3)
            .to_rgba8()
    }
}

/// Draws the SVG to fill the square's longer side.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "sizes are bounded to SIDE pixels"
)]
fn render_svg(bytes: &[u8]) -> Option<RgbaImage> {
    // Wordmarks draw their text in this computer's fonts.
    static FONTS: std::sync::LazyLock<Arc<resvg::usvg::fontdb::Database>> =
        std::sync::LazyLock::new(|| {
            let mut fonts = resvg::usvg::fontdb::Database::new();
            fonts.load_system_fonts();
            Arc::new(fonts)
        });
    let options = resvg::usvg::Options {
        fontdb: Arc::clone(&FONTS),
        ..resvg::usvg::Options::default()
    };
    let tree = resvg::usvg::Tree::from_data(bytes, &options).ok()?;
    let size = tree.size();
    let scale = SIDE as f32 / size.width().max(size.height());
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let width = ((size.width() * scale).round() as u32).clamp(1, SIDE);
    let height = ((size.height() * scale).round() as u32).clamp(1, SIDE);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut image = RgbaImage::new(width, height);
    for (pixel, drawn) in image.pixels_mut().zip(pixmap.pixels()) {
        let color = drawn.demultiply();
        pixel.0 = [color.red(), color.green(), color.blue(), color.alpha()];
    }
    Some(image)
}

/// The image centered on a transparent square as wide as its longer side.
fn square(image: &RgbaImage) -> RgbaImage {
    let side = image.width().max(image.height());
    let mut square = RgbaImage::new(side, side);
    imageops::overlay(
        &mut square,
        image,
        i64::from((side - image.width()) / 2),
        i64::from((side - image.height()) / 2),
    );
    square
}

fn encode(image: &RgbaImage) -> Option<Arc<[u8]>> {
    let mut bytes = Cursor::new(Vec::new());
    image.write_to(&mut bytes, image::ImageFormat::Png).ok()?;
    let bytes = bytes.into_inner();
    (bytes.len() <= muxy_protocol::MAX_PROJECT_LOGO_BYTES).then(|| bytes.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(logo: &[u8]) -> (u32, u32) {
        let image = image::load_from_memory(logo).unwrap();
        (image.width(), image.height())
    }

    #[test]
    fn icons_become_square_logos() {
        let folder = std::env::temp_dir().join(format!("atur-logo-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();

        let svg = folder.join("icon.svg");
        std::fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 16"><rect width="32" height="16" fill="#ff0000"/></svg>"##,
        )
        .unwrap();
        let logo = from_file(&svg).unwrap();
        assert_eq!(size(&logo), (256, 256));
        let image = image::load_from_memory(&logo).unwrap().to_rgba8();
        assert_eq!(image.get_pixel(128, 128).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(128, 10).0[3], 0, "padding is transparent");

        let png = folder.join("icon.png");
        RgbaImage::from_pixel(1024, 512, image::Rgba([0, 0, 255, 255]))
            .save(&png)
            .unwrap();
        assert_eq!(size(&from_file(&png).unwrap()), (256, 256));

        let small = folder.join("small.png");
        RgbaImage::from_pixel(32, 32, image::Rgba([0, 0, 255, 255]))
            .save(&small)
            .unwrap();
        assert_eq!(size(&from_file(&small).unwrap()), (32, 32));

        let broken = folder.join("broken.svg");
        std::fs::write(&broken, "not an image").unwrap();
        assert_eq!(from_file(&broken), None);
        assert_eq!(from_file(&folder.join("missing.png")), None);
        let _ = std::fs::remove_dir_all(&folder);
    }
}

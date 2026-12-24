//! Draw SVG pictures, such as station logos. A drawing comes from a foreign
//! server, so it can read no file and no address, and its size is limited.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use image::{DynamicImage, RgbaImage};
use resvg::{
    tiny_skia::{Pixmap, Transform},
    usvg::{ImageHrefResolver, ImageKind, Options, Resolvers, Tree},
};

const MAX_BYTES: usize = 2 * 1024 * 1024;
/// Pixels of all pictures that one drawing carries inside itself.
const MAX_EMBEDDED_PIXELS: usize = 16_000_000;
const MAX_HEIGHT: u32 = 4096;

/// Whether the body is an SVG document and not a web page that holds one.
pub(super) fn is_svg(data: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&data[..data.len().min(4096)]).to_lowercase();
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with('<') && head.contains("<svg") && !head.contains("<html")
}

/// Only pictures that are written into the drawing, and only raster ones: a
/// drawing inside a drawing could multiply without end.
fn resolvers() -> Resolvers<'static> {
    let used = AtomicUsize::new(0);
    Resolvers {
        image_href: ImageHrefResolver {
            resolve_data: Box::new(move |_, data: Arc<Vec<u8>>, _, _| {
                let size = imagesize::blob_size(&data).ok()?;
                let pixels = size.width.checked_mul(size.height)?;
                if used.fetch_add(pixels.min(MAX_EMBEDDED_PIXELS + 1), Ordering::Relaxed) + pixels
                    > MAX_EMBEDDED_PIXELS
                {
                    return None;
                }
                match imagesize::image_type(&data).ok()? {
                    imagesize::ImageType::Jpeg => Some(ImageKind::JPEG(data)),
                    imagesize::ImageType::Png => Some(ImageKind::PNG(data)),
                    imagesize::ImageType::Gif => Some(ImageKind::GIF(data)),
                    imagesize::ImageType::Webp => Some(ImageKind::WEBP(data)),
                    _ => None,
                }
            }),
            resolve_string: Box::new(|_, _, _| None),
        },
    }
}

/// The drawing at `width` pixels.
pub(super) fn draw(data: &[u8], width: u32) -> Option<DynamicImage> {
    // A compressed drawing could grow past the limit, so only text is read.
    if data.len() > MAX_BYTES || data.starts_with(&[0x1f, 0x8b]) {
        return None;
    }
    let tree = Tree::from_data(data, &Options::default(), &resolvers()).ok()?;
    let size = tree.size();
    let scale = width as f32 / size.width();
    let height = (size.height() * scale).round().max(1.0);
    if !height.is_finite() || height > MAX_HEIGHT as f32 {
        return None;
    }
    let mut pixmap = Pixmap::new(width, height as u32)?;
    resvg::render(
        &tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut pixels = Vec::with_capacity(pixmap.data().len());
    for pixel in pixmap.pixels() {
        let pixel = pixel.demultiply();
        pixels.extend([pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]);
    }
    RgbaImage::from_raw(width, height as u32, pixels).map(DynamicImage::ImageRgba8)
}

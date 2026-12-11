use std::{path::Path, sync::Arc};

use deltaflens_core::{DecodedImage, Rect};
use eyre::{Result, eyre};
use gpui::{App, Bounds, Pixels, RenderImage, Window, point, px, size};
use image::{Frame, RgbaImage};

/// Wraps the pixels without copying them. Both use BGRA, despite the name
/// `RgbaImage`.
pub fn to_render_image(image: DecodedImage) -> Result<Arc<RenderImage>> {
    let (width, height) = (image.width(), image.height());
    let buffer = RgbaImage::from_raw(width, height, image.into_pixels())
        .ok_or_else(|| eyre!("pixel buffer does not match {width}x{height}"))?;
    Ok(Arc::new(RenderImage::new(vec![Frame::new(buffer)])))
}

/// Draws `image` over `rect`, clipped to `bounds`, logging any error for `path`.
pub fn paint_image(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    rect: Rect,
    image: &Arc<RenderImage>,
    path: &Path,
) {
    let image_bounds = Bounds::new(
        bounds.origin + point(px(rect.origin.x), px(rect.origin.y)),
        size(px(rect.size.width), px(rect.size.height)),
    );
    if let Err(error) = window.paint_image(
        bounds,
        image_bounds,
        gpui::Corners::default(),
        image.clone(),
        0,
        false,
    ) {
        tracing::error!("failed to paint {}: {error:#}", path.display());
    }
}

/// Frees the textures of `images`, if they have any.
pub fn release_textures(images: Vec<Arc<RenderImage>>, cx: &mut App) {
    if images.is_empty() {
        return;
    }
    // Wait until no window is being updated or drawn, as `drop_image` would
    // miss it.
    cx.defer(move |cx| {
        for image in images {
            cx.drop_image(image, None);
        }
    });
}

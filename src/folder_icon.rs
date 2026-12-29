//! Loads and caches the folder icon of the system icon theme.

use std::{collections::HashMap, ffi::OsStr, fs, path::Path, sync::Arc};

use deltaflens_core::{FolderIcon, platform};
use eyre::{Result, eyre};
use gpui::{App, BorrowAppContext, DevicePixels, Global, RenderImage, Rgba, Size, SvgSize};

use crate::{render_image, theme::theme};

/// At most this many rasterized sizes are kept in memory.
const MAX_CACHED: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    logical_size: u32,
    scale: u32,
    device_size: u32,
}

/// The resolved system icon theme and its rasterized folder icons.
pub struct FolderIcons {
    theme: platform::IconTheme,
    last_text_color: Option<u32>,
    cache: HashMap<CacheKey, Option<Arc<RenderImage>>>,
}

impl Global for FolderIcons {}

impl FolderIcons {
    pub fn new() -> Self {
        Self {
            theme: platform::IconTheme::from_env(),
            last_text_color: None,
            cache: HashMap::new(),
        }
    }

    fn drain_images(&mut self) -> Vec<Arc<RenderImage>> {
        self.cache.drain().filter_map(|(_, image)| image).collect()
    }
}

/// Returns the rasterized system folder icon for `logical_size` at
/// `scale_factor`, or `None` when the built-in icon is selected or the system
/// icon cannot be found or loaded.
pub fn folder_icon_image(
    choice: FolderIcon,
    logical_size: f32,
    scale_factor: f32,
    cx: &mut App,
) -> Option<Arc<RenderImage>> {
    if choice == FolderIcon::Builtin {
        return None;
    }
    if !cx.has_global::<FolderIcons>() {
        cx.set_global(FolderIcons::new());
    }
    let text_color = pack_rgb(theme(cx).text);
    // Truncation is intended; sizes are positive pixel counts.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let key = CacheKey {
        logical_size: logical_size.round().max(1.0) as u32,
        scale: scale_factor.ceil().max(1.0) as u32,
        device_size: (logical_size * scale_factor).round().max(1.0) as u32,
    };

    let (result, dropped) = cx.update_global::<FolderIcons, _>(|icons, cx| {
        let mut dropped = Vec::new();
        if icons.last_text_color != Some(text_color) {
            dropped.extend(icons.drain_images());
            icons.last_text_color = Some(text_color);
        }
        if let Some(cached) = icons.cache.get(&key) {
            return (cached.clone(), dropped);
        }
        if icons.cache.len() >= MAX_CACHED {
            dropped.extend(icons.drain_images());
        }
        let image = icons
            .theme
            .folder_icon(key.logical_size, key.scale)
            .and_then(|path| {
                let color_hex = format!("#{text_color:06x}");
                match load_icon_image(&path, key.device_size, &color_hex, cx) {
                    Ok(image) => Some(image),
                    Err(error) => {
                        tracing::warn!("failed to load folder icon {}: {error:#}", path.display());
                        None
                    }
                }
            });
        icons.cache.insert(key, image.clone());
        (image, dropped)
    });
    render_image::release_textures(dropped, cx);
    result
}

fn load_icon_image(
    path: &Path,
    device_size: u32,
    color_hex: &str,
    cx: &App,
) -> Result<Arc<RenderImage>> {
    let is_svg = path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    if is_svg {
        let bytes = fs::read(path)?;
        let recolored = platform::recolor_svg_text(&bytes, color_hex);
        let renderer = cx.svg_renderer();
        let parsed = renderer
            .parse_svg(&recolored)
            .map_err(|error| eyre!("SVG parse failed: {error}"))?;
        let side = DevicePixels(i32::try_from(device_size.max(1))?);
        renderer
            .render_parsed(&parsed, SvgSize::Size(Size::new(side, side)))
            .map_err(|error| eyre!("SVG render failed: {error}"))
    } else {
        let decoded = deltaflens_core::decode(path)?;
        render_image::to_render_image(decoded)
    }
}

fn pack_rgb(color: Rgba) -> u32 {
    let byte = |channel: f32| {
        // Truncation is intended; channels are clamped to 0..=255.
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let value = (channel.clamp(0.0, 1.0) * 255.0).round() as u32;
        value
    };
    (byte(color.r) << 16) | (byte(color.g) << 8) | byte(color.b)
}

//! Isolates how a decoded [`VideoFrame`] is turned into a GPU texture and
//! drawn by gpui, so that the `RenderImage` fallback can be swapped at the UI
//! boundary when a future zero-copy surface path is added.

use std::{path::Path, sync::Arc};

use deltaflens_core::{Rect, VideoFrame};
use eyre::Result;
use gpui::{App, Bounds, Pixels, RenderImage, Window};

use crate::render_image::{paint_image, release_textures, to_render_image};

/// A video frame ready to paint in a viewer.
pub struct VideoSurface {
    image: Arc<RenderImage>,
}

impl VideoSurface {
    /// Uploads `frame` into a gpui texture.
    ///
    /// # Errors
    ///
    /// Returns an error if the frame pixels do not match its dimensions.
    pub fn from_frame(frame: VideoFrame) -> Result<Self> {
        Ok(Self {
            image: to_render_image(frame.into_image())?,
        })
    }

    /// Draws the frame over `rect`, clipped to `bounds`.
    pub fn paint(&self, window: &mut Window, bounds: Bounds<Pixels>, rect: Rect, path: &Path) {
        paint_image(window, bounds, rect, &self.image, path);
    }

    /// Frees the GPU texture held by this frame.
    pub fn release(self, cx: &mut App) {
        release_textures(vec![self.image], cx);
    }
}

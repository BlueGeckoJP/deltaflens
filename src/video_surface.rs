//! Isolates how a decoded [`VideoFrame`] is turned into a GPU texture or
//! zero-copy Linux DMA-BUF surface and drawn by gpui.

use std::{path::Path, sync::Arc};

#[cfg(target_os = "linux")]
use deltaflens_core::{DmaBufFormat, DmaBufPixelFormat};
use deltaflens_core::{DmaBufTarget, Rect, VideoFrame, VideoFrameData};
use eyre::Result;
use gpui::{App, Bounds, Pixels, RenderImage, Window};
#[cfg(target_os = "linux")]
use gpui::{
    ContentMask, DmaBufPixelFormat as GpuiDmaBufPixelFormat, DmaBufPlane as GpuiDmaBufPlane,
    DmaBufSurface, point, px, size,
};

use crate::render_image::{paint_image, release_textures, to_render_image};

/// Queries `window` for zero-copy DMA-BUF import capabilities on Linux.
#[cfg(target_os = "linux")]
pub(crate) fn dmabuf_target(window: &Window) -> Option<DmaBufTarget> {
    let caps = window.dmabuf_capabilities()?;
    Some(DmaBufTarget {
        render_node: caps.render_node,
        formats: caps
            .formats
            .into_iter()
            .map(|format| DmaBufFormat {
                fourcc: format.fourcc,
                modifier: format.modifier,
            })
            .collect(),
    })
}

/// Returns `None` outside Linux where zero-copy DMA-BUF playback is unavailable.
#[cfg(not(target_os = "linux"))]
pub(crate) fn dmabuf_target(_window: &Window) -> Option<DmaBufTarget> {
    None
}

/// A video frame ready to paint in a viewer.
pub enum VideoSurface {
    Cpu(Arc<RenderImage>),
    #[cfg(target_os = "linux")]
    DmaBuf(DmaBufSurface),
}

impl VideoSurface {
    /// Wraps or uploads `frame` into a gpui surface or texture.
    ///
    /// # Errors
    ///
    /// Returns an error if CPU frame pixels do not match their dimensions.
    pub fn from_frame(frame: VideoFrame) -> Result<Self> {
        match frame.into_data() {
            VideoFrameData::Cpu(image) => Ok(Self::Cpu(to_render_image(image)?)),
            #[cfg(target_os = "linux")]
            VideoFrameData::DmaBuf(frame) => {
                let (fd, plane, owner) = frame.into_parts();
                let format = match plane.format {
                    DmaBufPixelFormat::Bgra8Unorm => GpuiDmaBufPixelFormat::Bgra8Unorm,
                    DmaBufPixelFormat::Bgrx8Unorm => GpuiDmaBufPixelFormat::Bgrx8Unorm,
                    DmaBufPixelFormat::Rgba8Unorm => GpuiDmaBufPixelFormat::Rgba8Unorm,
                    DmaBufPixelFormat::Rgbx8Unorm => GpuiDmaBufPixelFormat::Rgbx8Unorm,
                };
                Ok(Self::DmaBuf(DmaBufSurface::new(
                    fd,
                    GpuiDmaBufPlane {
                        width: plane.width,
                        height: plane.height,
                        format,
                        drm_modifier: plane.drm_modifier,
                        stride: plane.stride,
                        offset: plane.offset,
                    },
                    Some(owner),
                )))
            }
            #[cfg(not(target_os = "linux"))]
            VideoFrameData::DmaBuf(_) => unreachable!("DMA-BUF frames are only produced on Linux"),
        }
    }

    /// Returns whether this frame uses a zero-copy DMA-BUF surface.
    #[must_use]
    pub fn is_dmabuf(&self) -> bool {
        match self {
            Self::Cpu(_) => false,
            #[cfg(target_os = "linux")]
            Self::DmaBuf(_) => true,
        }
    }

    /// Returns `true` if the GPU renderer failed to import this DMA-BUF surface.
    #[must_use]
    pub fn dmabuf_import_failed(&self) -> bool {
        match self {
            Self::Cpu(_) => false,
            #[cfg(target_os = "linux")]
            Self::DmaBuf(surface) => surface.import_failed(),
        }
    }

    /// Draws the frame over `rect`, clipped to `bounds`.
    pub fn paint(&self, window: &mut Window, bounds: Bounds<Pixels>, rect: Rect, path: &Path) {
        match self {
            Self::Cpu(image) => paint_image(window, bounds, rect, image, path),
            #[cfg(target_os = "linux")]
            Self::DmaBuf(surface) => {
                let image_bounds = Bounds::new(
                    bounds.origin + point(px(rect.origin.x), px(rect.origin.y)),
                    size(px(rect.size.width), px(rect.size.height)),
                );
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    window.paint_surface(image_bounds, surface.clone());
                });
            }
        }
    }

    /// Frees the GPU texture held by this frame, if any.
    pub fn release(self, cx: &mut App) {
        match self {
            Self::Cpu(image) => release_textures(vec![image], cx),
            #[cfg(target_os = "linux")]
            Self::DmaBuf(surface) => drop(surface),
        }
    }
}

//! Linux DMA-BUF video frame wrapper, synchronization, and `GStreamer` integration.

use std::{
    any::Any,
    os::fd::{AsFd as _, BorrowedFd, OwnedFd},
    sync::Arc,
};

use crate::video::{DmaBufPixelFormat, DmaBufPlane};

#[cfg(feature = "video")]
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

#[cfg(feature = "video")]
use eyre::{OptionExt as _, Result, WrapErr as _, bail, eyre};
#[cfg(feature = "video")]
use gstreamer::{self as gst, prelude::*};
#[cfg(feature = "video")]
use gstreamer_allocators::DmaBufMemory;
#[cfg(feature = "video")]
use gstreamer_app::AppSink;
#[cfg(feature = "video")]
use gstreamer_video::{
    VideoCropMeta, VideoInfoDmaDrm, VideoMeta, dma_drm_fourcc_to_string, is_dma_drm_caps,
};

#[cfg(feature = "video")]
use crate::video::{DmaBufFormat, DmaBufTarget};

/// A single-plane Linux DMA-BUF video frame backed directly by GPU memory.
#[derive(Debug)]
pub struct DmaBufFrame {
    fd: OwnedFd,
    plane: DmaBufPlane,
    /// Keeps the upstream `GStreamer` sample alive while the FD is in flight.
    owner: Arc<dyn Any + Send + Sync>,
}

impl DmaBufFrame {
    #[cfg(feature = "video")]
    pub(crate) fn new(fd: OwnedFd, plane: DmaBufPlane, owner: Arc<dyn Any + Send + Sync>) -> Self {
        Self { fd, plane, owner }
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.plane.width
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.plane.height
    }

    #[must_use]
    pub fn format(&self) -> DmaBufPixelFormat {
        self.plane.format
    }

    #[must_use]
    pub fn drm_modifier(&self) -> u64 {
        self.plane.drm_modifier
    }

    #[must_use]
    pub fn stride(&self) -> u64 {
        self.plane.stride
    }

    #[must_use]
    pub fn offset(&self) -> u64 {
        self.plane.offset
    }

    #[must_use]
    pub fn plane(&self) -> DmaBufPlane {
        self.plane
    }

    #[must_use]
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Consumes this frame and returns `(fd, plane, owner)`.
    #[must_use]
    pub fn into_parts(self) -> (OwnedFd, DmaBufPlane, Arc<dyn Any + Send + Sync>) {
        (self.fd, self.plane, self.owner)
    }
}

/// Invalid DRM modifier sentinel rejected by `gst_video_dma_drm_fourcc_to_string`.
#[cfg(feature = "video")]
pub(crate) const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Maximum time to wait for VA-API's GPU write fence on a DMA-BUF before delivering it.
#[cfg(feature = "video")]
const DMABUF_FENCE_TIMEOUT_MS: i32 = 500;

/// Built DMA-BUF video sink elements and its baseline `video/x-raw(memory:DMABuf)` caps.
#[cfg(feature = "video")]
pub(crate) struct DmaBufSink {
    pub(crate) bin: gst::Bin,
    pub(crate) sink: AppSink,
    pub(crate) output_caps: gst::Element,
    pub(crate) base_caps: gst::Caps,
}

/// Waits until any pending write fence on `fd` completes (`POLLIN` on Linux DMA-BUF),
/// returning an error on timeout or poll failure.
#[cfg(any(feature = "video", test))]
pub(crate) fn wait_dmabuf_ready(fd: BorrowedFd<'_>, timeout_ms: i32) -> eyre::Result<()> {
    use std::os::fd::AsRawFd as _;
    use std::time::{Duration, Instant};

    let deadline = (timeout_ms >= 0)
        .then(|| Instant::now() + Duration::from_millis(u64::try_from(timeout_ms).unwrap_or(0)));
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    loop {
        let remaining_ms = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(eyre::eyre!("timed out waiting for DMA-BUF write fence"));
                }
                i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX)
            }
            None => -1,
        };
        // SAFETY: `pfd` points to a valid stack `pollfd` for 1 descriptor (`nfds = 1`).
        let ret = unsafe { libc::poll(&raw mut pfd, 1, remaining_ms) };
        if ret < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(eyre::eyre!("failed to poll DMA-BUF fence: {error}"));
        }
        if ret == 0 {
            return Err(eyre::eyre!("timed out waiting for DMA-BUF write fence"));
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return Err(eyre::eyre!(
                "DMA-BUF poll reported invalid descriptor or error ({:#x})",
                pfd.revents
            ));
        }
        return Ok(());
    }
}

/// Scans `/dev/dri` and returns the sole `renderD*` node path, or `None` on zero or multi-GPU hosts.
#[cfg(feature = "video")]
fn single_dri_render_node() -> Option<PathBuf> {
    let entries = std::fs::read_dir("/dev/dri").ok()?;
    let mut nodes = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("renderD"))
        });
    let first = nodes.next()?;
    nodes.next().is_none().then_some(first)
}

/// Returns whether `GStreamer` VA element `element_name` exists and matches `render_node`.
#[cfg(feature = "video")]
fn va_element_matches_render_node(element_name: &str, render_node: &Path) -> bool {
    let Ok(element) = gst::ElementFactory::make(element_name).build() else {
        return false;
    };
    if element
        .find_property("device-path")
        .is_none_or(|pspec| pspec.value_type() != String::static_type())
    {
        return false;
    }
    let Some(device_path) = element
        .property::<Option<String>>("device-path")
        .filter(|path| !path.is_empty())
    else {
        return false;
    };
    Path::new(&device_path) == render_node
}

/// Finds a `GStreamer` VA-API postprocessor matching `render_node`, if any.
///
/// When `render_node` is `None`, probes only if the host has a single `/dev/dri/renderD*`
/// device to avoid cross-GPU DMA-BUF import on multi-GPU systems. Results are cached per node.
#[cfg(feature = "video")]
pub(crate) fn va_postproc_for_render_node(render_node: Option<&Path>) -> Option<String> {
    static VA_POSTPROCS: OnceLock<Mutex<HashMap<PathBuf, Option<String>>>> = OnceLock::new();

    let owned_node;
    let render_node = if let Some(path) = render_node {
        path
    } else {
        owned_node = single_dri_render_node()?;
        &owned_node
    };
    if !render_node.exists() {
        return None;
    }

    let cache = VA_POSTPROCS.get_or_init(Mutex::default);
    if let Some(cached) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(render_node)
    {
        return cached.clone();
    }

    let discovered = if va_element_matches_render_node("vapostproc", render_node) {
        Some("vapostproc".to_owned())
    } else {
        render_node
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| format!("va{name}postproc"))
            .filter(|candidate| va_element_matches_render_node(candidate, render_node))
    };

    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(render_node.to_path_buf(), discovered.clone());
    discovered
}

/// Computes `video/x-raw(memory:DMABuf)` caps supported by both `element_name`
/// and the renderer's `formats`, ordered by format preference.
#[cfg(feature = "video")]
pub(crate) fn dmabuf_caps_for_element(
    element_name: &str,
    formats: &[DmaBufFormat],
) -> Option<gst::Caps> {
    let factory = gst::ElementFactory::find(element_name)?;
    let template_caps = factory
        .static_pad_templates()
        .into_iter()
        .find(|template| template.name_template() == "src")?
        .caps();

    let mut ordered: Vec<DmaBufFormat> = formats
        .iter()
        .copied()
        .filter(|fmt| {
            fmt.fourcc != 0
                && fmt.modifier != DRM_FORMAT_MOD_INVALID
                && DmaBufPixelFormat::from_drm_fourcc(fmt.fourcc).is_some()
        })
        .collect();
    ordered.sort_by_key(|fmt| DmaBufPixelFormat::preference_rank(fmt.fourcc));

    let mut drm_formats = Vec::new();
    for fmt in ordered {
        let s = dma_drm_fourcc_to_string(fmt.fourcc, fmt.modifier).to_string();
        if !drm_formats.contains(&s) {
            drm_formats.push(s);
        }
    }
    if drm_formats.is_empty() {
        return None;
    }

    let drm_format_list: gst::List = drm_formats
        .iter()
        .map(String::as_str)
        .map(gst::glib::SendValue::from)
        .collect();
    let requested = gst::Caps::builder("video/x-raw")
        .features(["memory:DMABuf"])
        .field("format", "DMA_DRM")
        .field("drm-format", drm_format_list)
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build();
    let intersected = requested.intersect_with_mode(&template_caps, gst::CapsIntersectMode::First);
    (!intersected.is_empty()).then_some(intersected)
}

/// Constrains `base_caps` to `size` (`Some((width, height))`), or restores unconstrained size (`None`).
#[cfg(feature = "video")]
pub(crate) fn dmabuf_caps_for_size(
    base_caps: &gst::Caps,
    size: Option<(u32, u32)>,
) -> Result<gst::Caps> {
    let Some((width, height)) = size else {
        return Ok(base_caps.clone());
    };
    let width = i32::try_from(width).map_err(|_| eyre!("video width {width} is too large"))?;
    let height = i32::try_from(height).map_err(|_| eyre!("video height {height} is too large"))?;
    if width <= 0 || height <= 0 {
        bail!("invalid DMA-BUF output size {width} x {height}");
    }
    let mut caps = base_caps.clone();
    {
        let caps_ref = caps.make_mut();
        for idx in 0..caps_ref.size() {
            if let Some(structure) = caps_ref.structure_mut(idx) {
                structure.set("width", width);
                structure.set("height", height);
            }
        }
    }
    Ok(caps)
}

/// Builds a VA-API DMA-BUF sink when the host has a matching VA postprocessor
/// and shared DRM formats, or `None` to fall back to the CPU pipeline.
#[cfg(feature = "video")]
pub(crate) fn dmabuf_video_sink(
    properties: &str,
    dmabuf: &DmaBufTarget,
) -> Result<Option<DmaBufSink>> {
    let Some(postproc) = va_postproc_for_render_node(dmabuf.render_node.as_deref()) else {
        return Ok(None);
    };
    let Some(base_caps) = dmabuf_caps_for_element(&postproc, &dmabuf.formats) else {
        return Ok(None);
    };
    let description = format!(
        "{postproc} video-direction=auto ! capsfilter name=output_caps ! appsink name=sink {properties}"
    );
    let bin = gst::parse::bin_from_description(&description, true)?;
    let sink = bin
        .by_name("sink")
        .and_then(|sink| sink.downcast::<AppSink>().ok())
        .ok_or_eyre("the DMA-BUF video sink has no appsink")?;
    let output_caps = bin
        .by_name("output_caps")
        .ok_or_eyre("the DMA-BUF video sink has no output_caps")?;
    output_caps.set_property("caps", &base_caps);
    Ok(Some(DmaBufSink {
        bin,
        sink,
        output_caps,
        base_caps,
    }))
}

/// Returns whether `sample` carries DMA-DRM caps.
#[cfg(feature = "video")]
pub(crate) fn is_dmabuf_sample(sample: &gst::Sample) -> bool {
    sample.caps().is_some_and(is_dma_drm_caps)
}

#[cfg(feature = "video")]
fn sample_position(sample: &gst::Sample, buffer: &gst::BufferRef) -> Option<Duration> {
    buffer
        .pts()
        .and_then(|pts| {
            sample
                .segment()?
                .downcast_ref::<gst::ClockTime>()?
                .to_stream_time(pts)
        })
        .map(Duration::from)
}

/// Validates a single-plane `GStreamer` DMA-BUF sample, waits for its GPU write fence,
/// and wraps a duplicated file descriptor alongside its layout metadata.
#[cfg(feature = "video")]
pub(crate) fn extract_dmabuf_frame(
    sample: gst::Sample,
    max_size: u32,
) -> Result<(DmaBufFrame, Option<Duration>)> {
    let caps = sample.caps().ok_or_eyre("the frame has no format")?;
    let info = VideoInfoDmaDrm::from_caps(caps)?;
    let (width, height) = (info.width(), info.height());
    if width == 0 || height == 0 {
        bail!("invalid DMA-BUF frame size {width} x {height}");
    }
    if width > max_size || height > max_size {
        bail!(
            "the video is {width} x {height} pixels, larger than the {max_size} x {max_size} \
             that can be shown"
        );
    }
    let fourcc = info.fourcc();
    let format = DmaBufPixelFormat::from_drm_fourcc(fourcc)
        .ok_or_else(|| eyre!("unsupported DMA-BUF fourcc {fourcc:#010x}"))?;
    let drm_modifier = info.modifier();

    let (fd, stride, offset, position) = {
        let buffer = sample.buffer().ok_or_eyre("the frame has no pixels")?;
        if buffer.meta::<VideoCropMeta>().is_some() {
            bail!("cropped DMA-BUF frames are not supported");
        }
        let meta = buffer
            .meta::<VideoMeta>()
            .ok_or_eyre("the DMA-BUF frame has no VideoMeta")?;
        if meta.n_planes() != 1 {
            bail!("DMA-BUF frame has {} planes, expected 1", meta.n_planes());
        }
        if buffer.n_memory() != 1 {
            bail!(
                "DMA-BUF frame has {} memory blocks, expected 1",
                buffer.n_memory()
            );
        }
        if meta.width() != width || meta.height() != height {
            bail!(
                "DMA-BUF VideoMeta dimensions {}x{} do not match caps {}x{}",
                meta.width(),
                meta.height(),
                width,
                height
            );
        }
        let stride = meta
            .stride()
            .first()
            .copied()
            .and_then(|stride| u64::try_from(stride).ok())
            .ok_or_eyre("the DMA-BUF frame has an invalid stride")?;
        let min_stride = u64::from(width) * 4;
        if stride < min_stride {
            bail!("DMA-BUF stride {stride} is smaller than row byte width {min_stride}");
        }
        let meta_offset = meta
            .offset()
            .first()
            .copied()
            .and_then(|offset| u64::try_from(offset).ok())
            .ok_or_eyre("the DMA-BUF frame has no offset")?;
        let memory = buffer.peek_memory(0);
        let memory_offset =
            u64::try_from(memory.offset()).wrap_err("DMA-BUF memory offset overflow")?;
        let offset = memory_offset
            .checked_add(meta_offset)
            .ok_or_eyre("DMA-BUF plane offset overflow")?;
        let dmabuf_memory = memory
            .downcast_memory_ref::<DmaBufMemory>()
            .ok_or_eyre("the frame memory is not a DMA-BUF")?;
        let raw_fd = dmabuf_memory.fd();
        if raw_fd < 0 {
            bail!("invalid DMA-BUF file descriptor {raw_fd}");
        }
        // SAFETY: `raw_fd` is a valid non-negative FD owned by `dmabuf_memory` for this scope.
        let fd = unsafe { BorrowedFd::borrow_raw(raw_fd) }
            .try_clone_to_owned()
            .wrap_err("failed to duplicate DMA-BUF file descriptor")?;
        wait_dmabuf_ready(fd.as_fd(), DMABUF_FENCE_TIMEOUT_MS)?;
        let position = sample_position(&sample, buffer);
        (fd, stride, offset, position)
    };

    let owner = Arc::new(sample);
    let plane = DmaBufPlane {
        width,
        height,
        format,
        drm_modifier,
        stride,
        offset,
    };
    Ok((DmaBufFrame::new(fd, plane, owner), position))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;

    #[test]
    fn wait_dmabuf_ready_handles_timeout_and_readiness() {
        let (rx, mut tx) = UnixStream::pair().unwrap();
        assert!(wait_dmabuf_ready(rx.as_fd(), 10).is_err());

        tx.write_all(&[1]).unwrap();
        wait_dmabuf_ready(rx.as_fd(), 100).unwrap();
    }

    #[cfg(feature = "video")]
    mod video_tests {
        use super::*;
        use std::os::fd::{AsRawFd as _, FromRawFd as _};

        use gstreamer_allocators::{DmaBufAllocator, prelude::DmaBufAllocatorExtManual as _};
        use gstreamer_video::{VideoFormat, VideoFrameFlags};

        fn dmabuf_sample(
            (width, height): (u32, u32),
            (meta_width, meta_height): (u32, u32),
            stride: i32,
            (mem_offset, meta_offset): (usize, usize),
            cropped: bool,
        ) -> gst::Sample {
            gst::init().unwrap();
            // SAFETY: constant NUL-terminated name and valid flags.
            let raw_fd =
                unsafe { libc::memfd_create(c"dmabuf-unit-test".as_ptr(), libc::MFD_CLOEXEC) };
            assert!(raw_fd >= 0);
            // SAFETY: `raw_fd` was just returned by `memfd_create`.
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            // SAFETY: `fd` is a valid memfd descriptor.
            assert_eq!(unsafe { libc::ftruncate(fd.as_raw_fd(), 8192) }, 0);

            let allocator = DmaBufAllocator::new();
            // SAFETY: `allocator` takes ownership of `fd`.
            let mut memory = unsafe { allocator.alloc_dmabuf(fd, 8192) }.unwrap();
            if mem_offset > 0 {
                memory.make_mut().resize(mem_offset..8192);
            }

            let mut buffer = gst::Buffer::new();
            {
                let buf_ref = buffer.get_mut().unwrap();
                buf_ref.append_memory(memory);
                VideoMeta::add_full(
                    buf_ref,
                    VideoFrameFlags::empty(),
                    VideoFormat::Bgrx,
                    meta_width,
                    meta_height,
                    &[meta_offset],
                    &[stride],
                )
                .unwrap();
                if cropped {
                    VideoCropMeta::add(buf_ref, (0, 0, meta_width / 2, meta_height / 2));
                }
            }

            let drm_format = dma_drm_fourcc_to_string(DmaBufPixelFormat::FOURCC_XR24, 0);
            let caps = gst::Caps::builder("video/x-raw")
                .features(["memory:DMABuf"])
                .field("format", "DMA_DRM")
                .field("drm-format", drm_format.as_str())
                .field("width", i32::try_from(width).unwrap())
                .field("height", i32::try_from(height).unwrap())
                .build();
            gst::Sample::builder().buffer(&buffer).caps(&caps).build()
        }

        #[test]
        fn extract_dmabuf_frame_combines_memory_and_meta_offsets() {
            let sample = dmabuf_sample((16, 8), (16, 8), 128, (256, 64), false);
            let (frame, _) = extract_dmabuf_frame(sample, 4096).unwrap();
            assert_eq!((frame.width(), frame.height()), (16, 8));
            assert_eq!(frame.format(), DmaBufPixelFormat::Bgrx8Unorm);
            assert_eq!(frame.stride(), 128);
            assert_eq!(frame.offset(), 320);
        }

        #[test]
        fn extract_dmabuf_frame_rejects_mismatched_meta_crop_and_small_stride() {
            assert!(
                extract_dmabuf_frame(dmabuf_sample((16, 8), (16, 8), 128, (0, 0), true), 4096)
                    .is_err()
            );
            assert!(
                extract_dmabuf_frame(dmabuf_sample((16, 8), (8, 8), 128, (0, 0), false), 4096)
                    .is_err()
            );
            assert!(
                extract_dmabuf_frame(dmabuf_sample((16, 8), (16, 8), 32, (0, 0), false), 4096)
                    .is_err()
            );
        }
    }
}

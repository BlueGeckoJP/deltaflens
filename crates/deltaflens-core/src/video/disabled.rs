//! The player and the frames of thumbnails without the `video` feature, which
//! open nothing. It has the items of `player` and `thumbnail`, so that the UI
//! is the same either way.

use std::{convert::Infallible, path::Path, time::Duration};

use eyre::{Result, bail};

use super::{DmaBufTarget, VideoEvent, VideoStart};
use crate::DecodedImage;

/// Fails, as deltaflens is built without the `video` feature.
///
/// # Errors
///
/// Always.
pub(crate) fn thumbnail_frame(path: &Path) -> Result<DecodedImage> {
    bail!(
        "failed to make a thumbnail of {}: deltaflens is built without videos",
        path.display()
    )
}

/// Never made, as [`open`](Self::open) always fails.
pub struct VideoPlayer {
    never: Infallible,
}

impl VideoPlayer {
    /// Fails, as deltaflens is built without the `video` feature.
    ///
    /// # Errors
    ///
    /// Always.
    pub fn open(
        path: &Path,
        start: &VideoStart,
        max_size: u32,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_with_dmabuf(path, start, max_size, None, wake)
    }

    /// Fails, as deltaflens is built without the `video` feature.
    ///
    /// # Errors
    ///
    /// Always.
    pub fn open_with_dmabuf(
        path: &Path,
        _start: &VideoStart,
        _max_size: u32,
        _dmabuf: Option<&DmaBufTarget>,
        _wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        bail!(
            "failed to play {}: deltaflens is built without videos",
            path.display()
        )
    }

    #[must_use]
    pub fn take_events(&self) -> Vec<VideoEvent> {
        match self.never {}
    }

    pub fn play(&self) {
        match self.never {}
    }

    pub fn pause(&self) {
        match self.never {}
    }

    pub fn seek(&self, _position: Duration, _accurate: bool) {
        match self.never {}
    }

    pub fn set_speed(&self, _speed: f32) {
        match self.never {}
    }

    pub fn set_volume(&self, _volume: f64) {
        match self.never {}
    }

    pub fn set_muted(&self, _muted: bool) {
        match self.never {}
    }

    pub fn step_frame(&self) {
        match self.never {}
    }

    pub fn set_output_size(&self, _size: Option<(u32, u32)>) {
        match self.never {}
    }

    #[must_use]
    pub fn is_dmabuf(&self) -> bool {
        match self.never {}
    }

    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        match self.never {}
    }
}

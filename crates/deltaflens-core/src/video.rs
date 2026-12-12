//! Videos: which files are videos, the state of playing one, and how its time
//! is shown and sought in. The player and the frames of thumbnails need the
//! `video` feature; without it, `disabled` stands in with the same items, no
//! file is a video, and [`VideoPlayer::open`] and `thumbnail_frame` fail.

#[cfg(not(feature = "video"))]
mod disabled;
#[cfg(feature = "video")]
mod player;
// Pure, so tested without the feature too.
#[cfg(any(feature = "video", test))]
mod sequencer;
#[cfg(feature = "video")]
mod thumbnail;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(not(feature = "video"))]
pub use self::disabled::VideoPlayer;
#[cfg(not(feature = "video"))]
pub(crate) use self::disabled::thumbnail_frame;
#[cfg(feature = "video")]
pub use self::player::VideoPlayer;
#[cfg(feature = "video")]
pub(crate) use self::thumbnail::thumbnail_frame;
use crate::{
    DEFAULT_PLAYBACK_SPEED, DecodedImage, PlaybackStatus, is_supported_image,
    platform::DmaBufFrame,
    playback::{PLAYBACK_SPEED_RANGE, faster_preset, slower_preset},
};

/// The extensions of the videos that can be opened, in lowercase.
const VIDEO_EXTENSIONS: [&str; 7] = ["mp4", "m4v", "webm", "mkv", "mov", "avi", "ogv"];

/// How far [`relative_seek`] moves.
pub const SEEK_STEP: Duration = Duration::from_secs(5);

/// The volume a video starts at: as loud as the file is.
pub const DEFAULT_VOLUME: f64 = 1.0;

/// How much a key or a wheel notch turns the volume up or down.
pub const VOLUME_STEP: f64 = 0.05;

const HOUR: Duration = Duration::from_hours(1);

/// Returns whether the extension of `path` (case-insensitive) belongs to a
/// video that [`VideoPlayer`] can play. None is one without the `video`
/// feature.
#[must_use]
pub fn is_supported_video(path: &Path) -> bool {
    cfg!(feature = "video")
        && path.extension().is_some_and(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|video| extension.eq_ignore_ascii_case(video))
        })
}

/// Returns whether `path` is an image or a video that can be opened.
#[must_use]
pub fn is_supported_media(path: &Path) -> bool {
    is_supported_image(path) || is_supported_video(path)
}

/// Shows `time` as `MM:SS`, or as `H:MM:SS` if `long`.
fn format_time(time: Duration, long: bool) -> String {
    let seconds = time.as_secs();
    if long {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

/// Shows where a video is and how long it is, such as `00:12 / 01:34`, or
/// `0:04:12 / 1:20:05` for a video of an hour or more. Only the position is
/// shown while the duration is unknown.
#[must_use]
pub fn format_position(position: Duration, duration: Option<Duration>) -> String {
    match duration {
        Some(duration) => {
            let long = duration >= HOUR;
            format!(
                "{} / {}",
                format_time(position, long),
                format_time(duration, long)
            )
        }
        None => format_time(position, position >= HOUR),
    }
}

/// Where the thumb of a seek bar is for `position`, from 0 at the start of
/// the bar to 1 at the end. It stays at the start while the duration is
/// unknown or 0.
#[must_use]
#[expect(clippy::cast_possible_truncation)]
pub fn position_fraction(position: Duration, duration: Option<Duration>) -> f32 {
    match duration {
        Some(duration) if !duration.is_zero() => {
            (position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0) as f32
        }
        _ => 0.0,
    }
}

/// The position under `x` on a seek bar that starts at `start` and is
/// `length` long, as [`position_fraction`] places them, in a video of
/// `duration`. Before and after the bar are the start and the end.
#[must_use]
pub fn position_at(x: f32, start: f32, length: f32, duration: Duration) -> Duration {
    let fraction = (x - start) / length;
    if length.is_nan() || length <= 0.0 || fraction.is_nan() {
        return Duration::ZERO;
    }
    duration.mul_f64(f64::from(fraction.clamp(0.0, 1.0)))
}

/// The volume under `x` on a volume slider that starts at `start` and is
/// `length` long, from 0 at the start to 1 at the end. Before and after the
/// slider are 0 and 1.
#[must_use]
pub fn volume_at(x: f32, start: f32, length: f32) -> f64 {
    let fraction = (x - start) / length;
    if length.is_nan() || length <= 0.0 || fraction.is_nan() {
        return 0.0;
    }
    f64::from(fraction.clamp(0.0, 1.0))
}

/// `volume` rounded to a millionth, so that steps of [`VOLUME_STEP`] add up
/// to the volume they make, such as 0.95 rather than `0.9500000000000001`.
fn round_volume(volume: f64) -> f64 {
    (volume * 1e6).round() / 1e6
}

/// Which way [`relative_seek`] moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekDirection {
    Backward,
    Forward,
}

/// The position [`SEEK_STEP`] before or after `position`, within the video
/// of `duration` if it is known.
#[must_use]
pub fn relative_seek(
    position: Duration,
    duration: Option<Duration>,
    direction: SeekDirection,
) -> Duration {
    let target = match direction {
        SeekDirection::Backward => position.saturating_sub(SEEK_STEP),
        SeekDirection::Forward => position.saturating_add(SEEK_STEP),
    };
    duration.map_or(target, |duration| target.min(duration))
}

/// Where and how a [`VideoPlayer`] starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoStart {
    pub position: Duration,
    /// Within the speeds [`VideoState::set_speed`] takes.
    pub speed: f32,
    /// Whether it plays once the first frame is shown, or stays paused.
    pub playing: bool,
    /// From 0 to 1, as [`VideoState::volume`].
    pub volume: f64,
    pub muted: bool,
}

impl Default for VideoStart {
    /// Plays from the start at the speed the file records, as loud as the
    /// file is.
    fn default() -> Self {
        Self {
            position: Duration::ZERO,
            speed: DEFAULT_PLAYBACK_SPEED,
            playing: true,
            volume: DEFAULT_VOLUME,
            muted: false,
        }
    }
}

/// A DRM fourcc and modifier pair accepted for zero-copy DMA-BUF output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DmaBufFormat {
    pub fourcc: u32,
    pub modifier: u64,
}

/// Capabilities of the active GPU renderer for zero-copy DMA-BUF video playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmaBufTarget {
    pub render_node: Option<PathBuf>,
    pub formats: Vec<DmaBufFormat>,
}

/// Layout metadata for a single-plane DMA-BUF frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DmaBufPlane {
    pub width: u32,
    pub height: u32,
    pub format: DmaBufPixelFormat,
    pub drm_modifier: u64,
    pub stride: u64,
    pub offset: u64,
}

/// Pixel layout of a single-plane DMA-BUF frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmaBufPixelFormat {
    Bgra8Unorm,
    Bgrx8Unorm,
    Rgba8Unorm,
    Rgbx8Unorm,
}

impl DmaBufPixelFormat {
    pub(crate) const FOURCC_AR24: u32 = u32::from_le_bytes(*b"AR24");
    pub(crate) const FOURCC_XR24: u32 = u32::from_le_bytes(*b"XR24");
    pub(crate) const FOURCC_AB24: u32 = u32::from_le_bytes(*b"AB24");
    pub(crate) const FOURCC_XB24: u32 = u32::from_le_bytes(*b"XB24");

    /// Converts a DRM fourcc code into the matching pixel format, if supported.
    #[must_use]
    pub const fn from_drm_fourcc(fourcc: u32) -> Option<Self> {
        match fourcc {
            Self::FOURCC_AR24 => Some(Self::Bgra8Unorm),
            Self::FOURCC_XR24 => Some(Self::Bgrx8Unorm),
            Self::FOURCC_AB24 => Some(Self::Rgba8Unorm),
            Self::FOURCC_XB24 => Some(Self::Rgbx8Unorm),
            _ => None,
        }
    }

    /// Priority rank when choosing among formats offered by the renderer,
    /// preferring opaque BGRX/RGBX (`XR24`/`XB24`) before alpha-bearing variants.
    #[cfg(feature = "video")]
    pub(crate) const fn preference_rank(fourcc: u32) -> u8 {
        match fourcc {
            Self::FOURCC_XR24 => 0,
            Self::FOURCC_XB24 => 1,
            Self::FOURCC_AR24 => 2,
            Self::FOURCC_AB24 => 3,
            _ => u8::MAX,
        }
    }
}

/// The backing storage of a [`VideoFrame`].
#[derive(Debug)]
pub enum VideoFrameData {
    /// Upright BGRA pixels in CPU memory.
    Cpu(DecodedImage),
    /// Zero-copy single-plane DMA-BUF handle.
    DmaBuf(DmaBufFrame),
}

/// A decoded frame of a video.
#[derive(Debug)]
pub struct VideoFrame {
    /// Upright, with square pixels, possibly scaled down for display when CPU-backed.
    data: VideoFrameData,
    /// The upright, square-pixel size of the video before output scaling.
    natural_size: (u32, u32),
    /// Where it is in the video, if the stream tells.
    position: Option<Duration>,
}

impl VideoFrame {
    #[cfg(feature = "video")]
    pub(crate) fn new(
        image: DecodedImage,
        natural_size: (u32, u32),
        position: Option<Duration>,
    ) -> Self {
        Self {
            data: VideoFrameData::Cpu(image),
            natural_size,
            position,
        }
    }

    #[cfg(feature = "video")]
    pub(crate) fn from_dmabuf(
        frame: DmaBufFrame,
        natural_size: (u32, u32),
        position: Option<Duration>,
    ) -> Self {
        Self {
            data: VideoFrameData::DmaBuf(frame),
            natural_size,
            position,
        }
    }

    /// The width of this frame's pixel buffer or DMA-BUF surface.
    #[must_use]
    pub fn width(&self) -> u32 {
        match &self.data {
            VideoFrameData::Cpu(image) => image.width(),
            VideoFrameData::DmaBuf(frame) => frame.width(),
        }
    }

    /// The height of this frame's pixel buffer or DMA-BUF surface.
    #[must_use]
    pub fn height(&self) -> u32 {
        match &self.data {
            VideoFrameData::Cpu(image) => image.height(),
            VideoFrameData::DmaBuf(frame) => frame.height(),
        }
    }

    /// The upright, square-pixel size of the video before output scaling.
    #[must_use]
    pub fn natural_size(&self) -> (u32, u32) {
        self.natural_size
    }

    /// Where this frame is in the video, if the stream tells.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        self.position
    }

    /// Whether this frame is backed by a zero-copy DMA-BUF surface.
    #[must_use]
    pub fn is_dmabuf(&self) -> bool {
        match &self.data {
            VideoFrameData::Cpu(_) => false,
            VideoFrameData::DmaBuf(_) => true,
        }
    }

    /// The decoded BGRA pixels of a CPU-backed frame in tests.
    #[cfg(all(test, feature = "video"))]
    #[must_use]
    pub(crate) fn image(&self) -> &DecodedImage {
        match &self.data {
            VideoFrameData::Cpu(image) => image,
            VideoFrameData::DmaBuf(_) => panic!("expected CPU frame, got DMA-BUF frame"),
        }
    }

    /// Takes the frame's backing data.
    #[must_use]
    pub fn into_data(self) -> VideoFrameData {
        self.data
    }
}

/// What a [`VideoPlayer`] tells.
#[derive(Debug)]
pub enum VideoEvent {
    /// The frame to show now: while playing, or after a seek or a step. Only
    /// the latest frame is kept until it is taken.
    Frame(VideoFrame),
    /// How long the video is, once it is known or when it changes.
    Duration(Duration),
    /// Whether its audio is played, once the streams to play are chosen or
    /// when they change. A video without audio, or whose audio cannot be
    /// decoded, has none.
    HasAudio(bool),
    /// It played to the end, and stays on the last frame.
    EndOfStream,
    /// It cannot be played on, for the reason given.
    Error(String),
}

/// Whether a video plays, how fast and how loud, and whether it starts again
/// at the end. It knows nothing of the position, which the pipeline keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoState {
    status: PlaybackStatus,
    /// While the seek bar is dragged, whether to play when it is let go.
    resume_after_scrub: Option<bool>,
    looping: bool,
    /// Within [`PLAYBACK_SPEED_RANGE`].
    speed: f32,
    /// From 0 to 1, kept while muted.
    volume: f64,
    muted: bool,
}

impl Default for VideoState {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoState {
    /// Plays at the speed the file records, once, as loud as the file is.
    #[must_use]
    pub fn new() -> Self {
        Self {
            status: PlaybackStatus::Playing,
            resume_after_scrub: None,
            looping: false,
            speed: DEFAULT_PLAYBACK_SPEED,
            volume: DEFAULT_VOLUME,
            muted: false,
        }
    }

    #[must_use]
    pub fn status(&self) -> PlaybackStatus {
        self.status
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.status == PlaybackStatus::Finished
    }

    /// Whether the seek bar is being dragged.
    #[must_use]
    pub fn is_scrubbing(&self) -> bool {
        self.resume_after_scrub.is_some()
    }

    /// Whether the video starts again when it ends.
    #[must_use]
    pub fn is_looping(&self) -> bool {
        self.looping
    }

    pub fn toggle_looping(&mut self) {
        self.looping = !self.looping;
    }

    /// Plays if paused and pauses if playing. A finished video plays again
    /// from the start; then this returns `true`, as it must be sought there.
    ///
    /// While scrubbing, this only changes whether it plays when the seek bar
    /// is let go.
    pub fn toggle_play_pause(&mut self) -> bool {
        if let Some(resume) = &mut self.resume_after_scrub {
            *resume = !*resume;
            return false;
        }
        match self.status {
            PlaybackStatus::Playing => self.status = PlaybackStatus::Paused,
            PlaybackStatus::Paused => self.status = PlaybackStatus::Playing,
            PlaybackStatus::Finished => {
                self.status = PlaybackStatus::Playing;
                return true;
            }
        }
        false
    }

    /// Notes a seek. A finished video becomes paused there.
    pub fn seek(&mut self) {
        if self.status == PlaybackStatus::Finished {
            self.status = PlaybackStatus::Paused;
        }
    }

    /// Notes that the video played to the end. Returns `true` if it loops,
    /// as it must then be sought to the start, where it plays on; otherwise
    /// it finishes on the last frame. Paused, as after a step onto the last
    /// frame, it finishes even if it loops. While the seek bar is dragged,
    /// nothing changes, as letting go seeks again.
    pub fn reach_end(&mut self) -> bool {
        if self.is_scrubbing() {
            return false;
        }
        match self.status {
            PlaybackStatus::Playing if self.looping => true,
            PlaybackStatus::Playing | PlaybackStatus::Paused => {
                self.status = PlaybackStatus::Finished;
                false
            }
            PlaybackStatus::Finished => false,
        }
    }

    /// Whether a step to the next frame can be taken: while paused, and not
    /// while the seek bar is dragged.
    #[must_use]
    pub fn can_step(&self) -> bool {
        self.status == PlaybackStatus::Paused && !self.is_scrubbing()
    }

    /// Starts dragging the seek bar, which pauses until
    /// [`end_scrub`](Self::end_scrub).
    pub fn begin_scrub(&mut self) {
        if self.resume_after_scrub.is_none() {
            self.resume_after_scrub = Some(self.is_playing());
            self.status = PlaybackStatus::Paused;
        }
    }

    /// Lets go of the seek bar, playing again if it played before. A finished
    /// video stays paused.
    pub fn end_scrub(&mut self) {
        if let Some(resume) = self.resume_after_scrub.take() {
            self.status = if resume {
                PlaybackStatus::Playing
            } else {
                PlaybackStatus::Paused
            };
        }
    }

    /// How fast the video plays, as a multiple of the speed the file records.
    #[must_use]
    pub fn speed(&self) -> f32 {
        self.speed
    }

    /// Plays at `speed` if it is from 0.05 to 16. Returns whether it is, as
    /// otherwise the speed stays.
    pub fn set_speed(&mut self, speed: f32) -> bool {
        let valid = PLAYBACK_SPEED_RANGE.contains(&speed);
        if valid {
            self.speed = speed;
        }
        valid
    }

    /// Plays at the speed the file records.
    pub fn reset_speed(&mut self) {
        self.speed = DEFAULT_PLAYBACK_SPEED;
    }

    /// Plays at the fastest preset slower than the current speed, the same
    /// as of animations. Returns whether there is one.
    pub fn decrease_speed(&mut self) -> bool {
        let Some(speed) = slower_preset(self.speed) else {
            return false;
        };
        self.speed = speed;
        true
    }

    /// Plays at the slowest preset faster than the current speed. Returns
    /// whether there is one.
    pub fn increase_speed(&mut self) -> bool {
        let Some(speed) = faster_preset(self.speed) else {
            return false;
        };
        self.speed = speed;
        true
    }

    /// Whether [`decrease_speed`](Self::decrease_speed) changes the speed.
    #[must_use]
    pub fn can_decrease_speed(&self) -> bool {
        slower_preset(self.speed).is_some()
    }

    /// Whether [`increase_speed`](Self::increase_speed) changes the speed.
    #[must_use]
    pub fn can_increase_speed(&self) -> bool {
        faster_preset(self.speed).is_some()
    }

    /// How loud the video plays, from 0 for silent to 1 for as loud as the
    /// file is, on the scale of the volume slider. It is kept while muted.
    #[must_use]
    pub fn volume(&self) -> f64 {
        self.volume
    }

    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// How loud the video sounds: its volume, or 0 while muted.
    #[must_use]
    pub fn effective_volume(&self) -> f64 {
        if self.muted { 0.0 } else { self.volume }
    }

    /// Plays at `volume`, within 0 to 1. A volume above 0 unmutes, and one
    /// that is not a number is ignored.
    pub fn set_volume(&mut self, volume: f64) {
        if volume.is_nan() {
            return;
        }
        self.volume = volume.clamp(0.0, 1.0);
        if self.volume > 0.0 {
            self.muted = false;
        }
    }

    /// Turns the volume up or down by `delta`, within 0 to 1. Turning it up
    /// unmutes; turning it down while muted only changes the volume that
    /// unmuting goes back to.
    pub fn adjust_volume(&mut self, delta: f64) {
        if delta.is_nan() {
            return;
        }
        self.volume = round_volume((self.volume + delta).clamp(0.0, 1.0));
        if delta > 0.0 {
            self.muted = false;
        }
    }

    /// Mutes, or unmutes back to the volume before.
    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn video_extensions_are_supported_only_with_the_feature() {
        for name in [
            "a.mp4", "a.MP4", "a.m4v", "a.webm", "a.WebM", "a.mkv", "a.mov", "a.MOV", "a.avi",
            "a.ogv",
        ] {
            assert_eq!(
                is_supported_video(Path::new(name)),
                cfg!(feature = "video"),
                "{name}"
            );
            assert_eq!(
                is_supported_media(Path::new(name)),
                cfg!(feature = "video"),
                "{name}"
            );
        }
    }

    #[test]
    fn other_files_are_not_videos() {
        for name in ["a.png", "a.jxl", "a.gif", "a.txt", "mp4", "a", "a.mp4.txt"] {
            assert!(!is_supported_video(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn images_are_media() {
        for name in ["a.png", "a.JXL", "a.gif"] {
            assert!(is_supported_media(Path::new(name)), "{name}");
        }
        assert!(!is_supported_media(Path::new("a.txt")));
    }

    #[test]
    fn short_videos_show_minutes_and_seconds() {
        assert_eq!(format_position(secs(12), Some(secs(94))), "00:12 / 01:34");
        assert_eq!(
            format_position(Duration::ZERO, Some(ms(500))),
            "00:00 / 00:00"
        );
        // Parts of a second are dropped.
        assert_eq!(
            format_position(ms(59_999), Some(secs(3599))),
            "00:59 / 59:59"
        );
    }

    #[test]
    fn videos_of_an_hour_or_more_show_hours() {
        assert_eq!(
            format_position(secs(4 * 60 + 12), Some(secs(3600 + 20 * 60 + 5))),
            "0:04:12 / 1:20:05"
        );
        assert_eq!(
            format_position(Duration::ZERO, Some(HOUR)),
            "0:00:00 / 1:00:00"
        );
        assert_eq!(
            format_position(secs(11 * 3600), Some(secs(12 * 3600))),
            "11:00:00 / 12:00:00"
        );
    }

    #[test]
    fn unknown_duration_shows_only_the_position() {
        assert_eq!(format_position(secs(75), None), "01:15");
        assert_eq!(format_position(secs(3600 + 2), None), "1:00:02");
    }

    #[track_caller]
    fn assert_fraction(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-6,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn fraction_goes_from_the_start_to_the_end() {
        assert_fraction(position_fraction(Duration::ZERO, Some(secs(10))), 0.0);
        assert_fraction(position_fraction(secs(5), Some(secs(10))), 0.5);
        assert_fraction(position_fraction(secs(10), Some(secs(10))), 1.0);
        // Past the end, as the duration may be known late.
        assert_fraction(position_fraction(secs(20), Some(secs(10))), 1.0);
    }

    #[test]
    fn fraction_stays_at_the_start_without_a_duration() {
        assert_fraction(position_fraction(secs(5), None), 0.0);
        assert_fraction(position_fraction(secs(5), Some(Duration::ZERO)), 0.0);
    }

    #[test]
    fn position_at_maps_the_bar_to_the_video() {
        assert_eq!(position_at(10.0, 10.0, 100.0, secs(60)), Duration::ZERO);
        assert_eq!(position_at(60.0, 10.0, 100.0, secs(60)), secs(30));
        assert_eq!(position_at(110.0, 10.0, 100.0, secs(60)), secs(60));
    }

    #[test]
    fn position_at_is_the_inverse_of_the_fraction() {
        let duration = secs(200);
        for seconds in (0..=200).step_by(25) {
            let x = 5.0 + position_fraction(secs(seconds), Some(duration)) * 400.0;
            let position = position_at(x, 5.0, 400.0, duration);
            assert!(
                position.abs_diff(secs(seconds)) < ms(1),
                "{position:?} is not {seconds} s"
            );
        }
    }

    #[test]
    fn position_at_clamps_outside_the_bar() {
        assert_eq!(position_at(-50.0, 0.0, 100.0, secs(60)), Duration::ZERO);
        assert_eq!(position_at(500.0, 0.0, 100.0, secs(60)), secs(60));
        assert_eq!(position_at(f32::NAN, 0.0, 100.0, secs(60)), Duration::ZERO);
    }

    #[test]
    fn position_at_without_room_is_the_start() {
        assert_eq!(position_at(50.0, 0.0, 0.0, secs(60)), Duration::ZERO);
        assert_eq!(position_at(50.0, 0.0, -10.0, secs(60)), Duration::ZERO);
        assert_eq!(position_at(50.0, 0.0, f32::NAN, secs(60)), Duration::ZERO);
        assert_eq!(
            position_at(50.0, 0.0, 100.0, Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn relative_seek_moves_five_seconds() {
        let duration = Some(secs(60));
        assert_eq!(
            relative_seek(secs(20), duration, SeekDirection::Forward),
            secs(25)
        );
        assert_eq!(
            relative_seek(secs(20), duration, SeekDirection::Backward),
            secs(15)
        );
    }

    #[test]
    fn relative_seek_stays_within_the_video() {
        let duration = Some(secs(60));
        assert_eq!(
            relative_seek(secs(3), duration, SeekDirection::Backward),
            Duration::ZERO
        );
        assert_eq!(
            relative_seek(secs(58), duration, SeekDirection::Forward),
            secs(60)
        );
        // Past the end, as the duration may be known late.
        assert_eq!(
            relative_seek(secs(90), duration, SeekDirection::Backward),
            secs(60)
        );
    }

    #[test]
    fn relative_seek_forward_is_unbounded_without_a_duration() {
        assert_eq!(
            relative_seek(secs(58), None, SeekDirection::Forward),
            secs(63)
        );
    }

    #[test]
    fn starts_playing_once_at_the_recorded_speed() {
        let state = VideoState::new();
        assert_eq!(state.status(), PlaybackStatus::Playing);
        assert!(state.is_playing());
        assert!(!state.is_finished());
        assert!(!state.is_scrubbing());
        assert!(!state.is_looping());
        assert!((state.speed() - 1.0).abs() < f32::EPSILON);
        assert_eq!(state, VideoState::default());
    }

    #[test]
    fn toggle_pauses_and_plays() {
        let mut state = VideoState::new();
        assert!(!state.toggle_play_pause());
        assert_eq!(state.status(), PlaybackStatus::Paused);
        assert!(!state.toggle_play_pause());
        assert_eq!(state.status(), PlaybackStatus::Playing);
    }

    #[test]
    fn end_finishes_unless_looping() {
        let mut state = VideoState::new();
        assert!(!state.reach_end());
        assert_eq!(state.status(), PlaybackStatus::Finished);
        assert!(state.is_finished());
        // Another end changes nothing.
        assert!(!state.reach_end());
        assert!(state.is_finished());
    }

    #[test]
    fn end_plays_again_while_looping() {
        let mut state = VideoState::new();
        state.toggle_looping();
        assert!(state.is_looping());
        for _ in 0..3 {
            assert!(state.reach_end());
            assert!(state.is_playing());
        }
        state.toggle_looping();
        assert!(!state.is_looping());
        assert!(!state.reach_end());
        assert!(state.is_finished());
    }

    #[test]
    fn end_while_paused_finishes_even_if_looping() {
        let mut state = VideoState::new();
        state.toggle_looping();
        state.toggle_play_pause();
        assert!(!state.reach_end());
        assert!(state.is_finished());
    }

    #[test]
    fn end_while_scrubbing_changes_nothing() {
        let mut state = VideoState::new();
        state.begin_scrub();
        assert!(!state.reach_end());
        assert_eq!(state.status(), PlaybackStatus::Paused);
        state.end_scrub();
        assert!(state.is_playing());
    }

    #[test]
    fn toggle_plays_a_finished_video_from_the_start() {
        let mut state = VideoState::new();
        state.reach_end();
        assert!(state.toggle_play_pause());
        assert!(state.is_playing());
        // Only once.
        assert!(!state.toggle_play_pause());
        assert_eq!(state.status(), PlaybackStatus::Paused);
    }

    #[test]
    fn seek_from_finished_pauses() {
        let mut state = VideoState::new();
        state.reach_end();
        state.seek();
        assert_eq!(state.status(), PlaybackStatus::Paused);
        // Playing then goes on from there.
        assert!(!state.toggle_play_pause());
        assert!(state.is_playing());
    }

    #[test]
    fn seek_keeps_playing_or_paused() {
        let mut state = VideoState::new();
        state.seek();
        assert!(state.is_playing());
        state.toggle_play_pause();
        state.seek();
        assert_eq!(state.status(), PlaybackStatus::Paused);
    }

    #[test]
    fn scrub_pauses_and_resumes_playing() {
        let mut state = VideoState::new();
        state.begin_scrub();
        assert!(state.is_scrubbing());
        assert_eq!(state.status(), PlaybackStatus::Paused);
        // Begun twice, the first status is remembered.
        state.begin_scrub();
        state.end_scrub();
        assert!(!state.is_scrubbing());
        assert!(state.is_playing());
    }

    #[test]
    fn scrub_stays_paused_if_paused_or_finished() {
        let mut state = VideoState::new();
        state.toggle_play_pause();
        state.begin_scrub();
        state.end_scrub();
        assert_eq!(state.status(), PlaybackStatus::Paused);

        let mut state = VideoState::new();
        state.reach_end();
        state.begin_scrub();
        state.end_scrub();
        assert_eq!(state.status(), PlaybackStatus::Paused);
    }

    #[test]
    fn toggle_while_scrubbing_changes_what_follows() {
        let mut state = VideoState::new();
        state.begin_scrub();
        assert!(!state.toggle_play_pause());
        assert_eq!(state.status(), PlaybackStatus::Paused);
        state.end_scrub();
        assert_eq!(state.status(), PlaybackStatus::Paused);
    }

    #[test]
    fn end_scrub_without_begin_does_nothing() {
        let mut state = VideoState::new();
        state.toggle_play_pause();
        state.end_scrub();
        assert_eq!(state.status(), PlaybackStatus::Paused);
    }

    #[test]
    fn steps_only_while_paused() {
        let mut state = VideoState::new();
        assert!(!state.can_step());
        state.toggle_play_pause();
        assert!(state.can_step());
        state.begin_scrub();
        assert!(!state.can_step());
        state.end_scrub();
        state.reach_end();
        assert!(!state.can_step());
    }

    #[track_caller]
    fn assert_speed(state: &VideoState, expected: f32) {
        let speed = state.speed();
        assert!(
            (speed - expected).abs() < f32::EPSILON,
            "{speed} is not {expected}"
        );
    }

    #[test]
    fn speeds_are_those_of_animations() {
        let mut state = VideoState::new();
        for speed in [0.05, 1.2, 16.0] {
            assert!(state.set_speed(speed), "{speed}");
            assert_speed(&state, speed);
        }
        for speed in [0.0, 0.049, 16.01, f32::NAN, f32::INFINITY] {
            assert!(!state.set_speed(speed), "{speed}");
            assert_speed(&state, 16.0);
        }
        state.reset_speed();
        assert_speed(&state, 1.0);
    }

    #[test]
    fn speed_steps_through_the_presets() {
        let mut state = VideoState::new();
        assert!(state.set_speed(3.0));
        for expected in [2.0, 1.5, 1.0, 0.5, 0.25] {
            assert!(state.can_decrease_speed());
            assert!(state.decrease_speed());
            assert_speed(&state, expected);
        }
        assert!(!state.can_decrease_speed());
        assert!(!state.decrease_speed());
        for expected in [0.5, 1.0, 1.5, 2.0, 3.0] {
            assert!(state.can_increase_speed());
            assert!(state.increase_speed());
            assert_speed(&state, expected);
        }
        assert!(!state.can_increase_speed());
        assert!(!state.increase_speed());
        assert_speed(&state, 3.0);
    }

    #[test]
    fn speed_and_loop_stay_through_plays_seeks_and_scrubs() {
        let mut state = VideoState::new();
        assert!(state.set_speed(2.0));
        state.toggle_looping();
        state.reach_end();
        state.toggle_play_pause();
        state.seek();
        state.begin_scrub();
        state.end_scrub();
        state.toggle_looping();
        state.reach_end();
        assert!(state.toggle_play_pause());
        assert_speed(&state, 2.0);
        assert!(!state.is_looping());
    }

    #[test]
    fn starts_from_the_start_by_default() {
        let start = VideoStart::default();
        assert_eq!(start.position, Duration::ZERO);
        assert!(start.playing);
        assert!((start.speed - 1.0).abs() < f32::EPSILON);
        assert!((start.volume - 1.0).abs() < f64::EPSILON);
        assert!(!start.muted);
    }

    #[track_caller]
    fn assert_volume(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn starts_as_loud_as_the_file_and_unmuted() {
        let state = VideoState::new();
        assert_volume(state.volume(), 1.0);
        assert_volume(state.effective_volume(), 1.0);
        assert!(!state.is_muted());
    }

    #[test]
    fn volume_is_set_within_the_range() {
        let mut state = VideoState::new();
        state.set_volume(0.3);
        assert_volume(state.volume(), 0.3);
        state.set_volume(1.5);
        assert_volume(state.volume(), 1.0);
        state.set_volume(-0.5);
        assert_volume(state.volume(), 0.0);
        state.set_volume(f64::INFINITY);
        assert_volume(state.volume(), 1.0);
        state.set_volume(f64::NAN);
        assert_volume(state.volume(), 1.0);
    }

    #[test]
    fn setting_a_volume_above_zero_unmutes() {
        let mut state = VideoState::new();
        state.toggle_mute();
        state.set_volume(0.0);
        assert!(state.is_muted());
        assert_volume(state.effective_volume(), 0.0);
        state.set_volume(f64::NAN);
        assert!(state.is_muted());
        state.set_volume(0.4);
        assert!(!state.is_muted());
        assert_volume(state.effective_volume(), 0.4);
    }

    #[test]
    fn volume_steps_add_up_exactly() {
        let mut state = VideoState::new();
        state.set_volume(0.0);
        for step in 1..=20 {
            state.adjust_volume(VOLUME_STEP);
            assert_eq!(state.volume(), f64::from(step) / 20.0);
        }
        assert_eq!(state.volume(), 1.0);
        state.adjust_volume(-VOLUME_STEP);
        assert_eq!(state.volume(), 0.95);
        for step in (0..19).rev() {
            state.adjust_volume(-VOLUME_STEP);
            assert_eq!(state.volume(), f64::from(step) / 20.0);
        }
        assert_eq!(state.volume(), 0.0);
    }

    #[test]
    fn volume_steps_stop_at_the_ends() {
        let mut state = VideoState::new();
        state.adjust_volume(VOLUME_STEP);
        assert_volume(state.volume(), 1.0);
        state.set_volume(0.03);
        state.adjust_volume(-VOLUME_STEP);
        assert_volume(state.volume(), 0.0);
        state.adjust_volume(-VOLUME_STEP);
        assert_volume(state.volume(), 0.0);
        state.adjust_volume(f64::NAN);
        assert_volume(state.volume(), 0.0);
    }

    #[test]
    fn steps_go_on_from_a_volume_set_by_the_slider() {
        let mut state = VideoState::new();
        state.set_volume(0.42);
        state.adjust_volume(VOLUME_STEP);
        assert_volume(state.volume(), 0.47);
        state.adjust_volume(-2.0 * VOLUME_STEP);
        assert_volume(state.volume(), 0.37);
    }

    #[test]
    fn turning_up_unmutes_and_turning_down_stays_muted() {
        let mut state = VideoState::new();
        state.set_volume(0.5);
        state.toggle_mute();
        state.adjust_volume(-VOLUME_STEP);
        assert!(state.is_muted());
        assert_volume(state.volume(), 0.45);
        assert_volume(state.effective_volume(), 0.0);
        state.adjust_volume(VOLUME_STEP);
        assert!(!state.is_muted());
        assert_volume(state.volume(), 0.5);

        // Even at full volume.
        state.set_volume(1.0);
        state.toggle_mute();
        state.adjust_volume(VOLUME_STEP);
        assert!(!state.is_muted());
        assert_volume(state.effective_volume(), 1.0);
    }

    #[test]
    fn unmuting_goes_back_to_the_volume_before() {
        let mut state = VideoState::new();
        state.set_volume(0.6);
        state.toggle_mute();
        assert!(state.is_muted());
        assert_volume(state.volume(), 0.6);
        assert_volume(state.effective_volume(), 0.0);
        state.toggle_mute();
        assert!(!state.is_muted());
        assert_volume(state.effective_volume(), 0.6);
    }

    #[test]
    fn unmuting_at_zero_stays_silent() {
        let mut state = VideoState::new();
        state.set_volume(0.0);
        state.toggle_mute();
        state.toggle_mute();
        assert!(!state.is_muted());
        assert_volume(state.effective_volume(), 0.0);
    }

    #[test]
    fn volume_stays_through_plays_seeks_scrubs_and_speeds() {
        let mut state = VideoState::new();
        state.set_volume(0.25);
        state.toggle_mute();
        state.toggle_play_pause();
        state.seek();
        state.begin_scrub();
        state.end_scrub();
        assert!(state.set_speed(2.0));
        state.toggle_looping();
        state.reach_end();
        assert_volume(state.volume(), 0.25);
        assert!(state.is_muted());
    }

    #[test]
    fn volume_at_maps_the_slider_to_the_volume() {
        assert_volume(volume_at(10.0, 10.0, 64.0), 0.0);
        assert_volume(volume_at(42.0, 10.0, 64.0), 0.5);
        assert_volume(volume_at(74.0, 10.0, 64.0), 1.0);
    }

    #[test]
    fn volume_at_clamps_outside_the_slider() {
        assert_volume(volume_at(-50.0, 0.0, 64.0), 0.0);
        assert_volume(volume_at(500.0, 0.0, 64.0), 1.0);
        assert_volume(volume_at(f32::NAN, 0.0, 64.0), 0.0);
        assert_volume(volume_at(f32::INFINITY, 0.0, 64.0), 1.0);
    }

    #[test]
    fn volume_at_without_room_is_silent() {
        assert_volume(volume_at(50.0, 0.0, 0.0), 0.0);
        assert_volume(volume_at(50.0, 0.0, -10.0), 0.0);
        assert_volume(volume_at(50.0, 0.0, f32::NAN), 0.0);
    }

    #[cfg(not(feature = "video"))]
    #[test]
    fn player_fails_to_open_without_the_feature() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rgb-16x8.webm");
        assert!(VideoPlayer::open(&path, &VideoStart::default(), 8192, || {}).is_err());
    }
}

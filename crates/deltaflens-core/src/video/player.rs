//! Plays a video with `GStreamer`: `playbin3` decodes it, and the frames come
//! out of an `appsink` at the end of its video sink as BGRA, turned upright
//! and with square pixels. The audio, if any, plays on the sound server of the
//! system, whose clock the frames then follow, and `scaletempo` keeps its
//! pitch at other speeds. Subtitles are not shown.
//!
//! The frames are copied in the streaming threads of `GStreamer`, which only
//! keep the latest for the UI and wake it, taking only the `scaling` lock
//! briefly to record the natural size and last delivered position. A thread of
//! its own watches the bus, as gpui runs no `GLib` main loop; it, and the
//! callers of the player, ask the pipeline for what [`Sequencer`] decides,
//! under its lock so that the order holds. No streaming thread takes that lock
//! or changes the state of the pipeline.

use std::{
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use eyre::{OptionExt as _, Result, WrapErr as _, bail, eyre};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSinkCallbacks};
use gstreamer_audio::{StreamVolume, StreamVolumeFormat, prelude::StreamVolumeExt as _};
use gstreamer_video::{VideoFormat, VideoFrameExt as _, VideoFrameRef, VideoInfo, VideoMeta};

use super::{
    DmaBufTarget, VideoEvent, VideoFrame, VideoStart,
    sequencer::{Command, Seek, Sequencer},
};
use crate::{DecodedImage, platform};

/// What the video sinks do to the frames before their `appsink`.
/// `videoconvertscale` converts and scales to BGRA with square pixels in a
/// single pass using `threads` threads (`0` for automatic; `add-borders=false`
/// so sizes rounded to the nearest pixel stretch rather than pad with black
/// borders) before `videoflip` turns it upright, since `videoflip` does not
/// take some 10-bit hardware decoder formats such as `P010_10LE`.
fn convert_pipeline(threads: u32) -> String {
    format!(
        "videoconvertscale n-threads={threads} add-borders=false \
         ! capsfilter name=output_caps caps=\"video/x-raw,format=BGRA,pixel-aspect-ratio=1/1\" \
         ! videoflip video-direction=auto"
    )
}

/// The properties of the `appsink` of the player. It shows each frame when it
/// is due, sends `QoS` events upstream so high-speed playback drops late frames
/// instead of falling behind, and drops frames rather than keep the pipeline
/// waiting while the UI is busy.
const APPSINK: &str = "sync=true qos=true max-buffers=2 drop=true";

/// Video and audio, without subtitles or deinterlacing. The volume is changed
/// by an element of `playbin3` rather than by the audio sink, which may have
/// no volume of its own, as the `fakesink` of the tests has not.
const PLAYBIN_FLAGS: &str = "video+audio+soft-volume";

/// How long the bus is waited on before checking whether the player is gone,
/// in case the message that tells it is lost.
const BUS_TIMEOUT: gst::ClockTime = gst::ClockTime::from_mseconds(100);

/// The name of the message that wakes the thread of the bus to end it.
const STOP_MESSAGE: &str = "deltaflens-stop";

/// Initializes `GStreamer`, once.
pub(super) fn init() -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    match INIT.get_or_init(|| gst::init().map_err(|error| error.to_string())) {
        Ok(()) => Ok(()),
        Err(error) => Err(eyre!("failed to initialize GStreamer: {error}")),
    }
}

/// The elements of a video sink built by [`video_sink`].
pub(super) struct VideoSink {
    pub(super) bin: gst::Bin,
    pub(super) sink: AppSink,
    pub(super) output_caps: gst::Element,
    dmabuf_base_caps: Option<gst::Caps>,
}

/// A video sink for `playbin3` that gives the frames to its `appsink`, which
/// has `properties`, upright and in BGRA with square pixels, using `threads`
/// threads in `videoconvertscale` (`0` for automatic).
pub(super) fn video_sink(properties: &str, threads: u32) -> Result<VideoSink> {
    let convert = convert_pipeline(threads);
    let description = format!("{convert} ! appsink name=sink {properties}");
    let bin = gst::parse::bin_from_description(&description, true)?;
    let sink = bin
        .by_name("sink")
        .and_then(|sink| sink.downcast::<AppSink>().ok())
        .ok_or_eyre("the video sink has no appsink")?;
    let output_caps = bin
        .by_name("output_caps")
        .ok_or_eyre("the video sink has no output_caps")?;
    Ok(VideoSink {
        bin,
        sink,
        output_caps,
        dmabuf_base_caps: None,
    })
}

fn dmabuf_video_sink(properties: &str, dmabuf: &DmaBufTarget) -> Result<Option<VideoSink>> {
    let Some(sink) = platform::dmabuf_video_sink(properties, dmabuf)? else {
        return Ok(None);
    };
    Ok(Some(VideoSink {
        bin: sink.bin,
        sink: sink.sink,
        output_caps: sink.output_caps,
        dmabuf_base_caps: Some(sink.base_caps),
    }))
}

/// `scaletempo`, which keeps the pitch of the audio at other speeds. Without
/// it, the audio plays higher when faster and lower when slower.
fn scaletempo() -> Option<gst::Element> {
    match gst::ElementFactory::make("scaletempo").build() {
        Ok(scaletempo) => Some(scaletempo),
        Err(error) => {
            tracing::warn!("the pitch changes with the speed: {error}");
            None
        }
    }
}

/// The audio sink of the tests: a `fakesink` that keeps time as a sound card
/// would, so that the audio plays as in the app, without a sound device and
/// without being heard. The app leaves the audio sink to `playbin3`, which
/// plays on the sound server of the system, or on none, with a warning, if
/// there is none.
#[cfg(test)]
fn silent_audio_sink() -> Result<gst::Element> {
    Ok(gst::ElementFactory::make("fakesink")
        .property("sync", true)
        .build()?)
}

/// Plays a video, telling what happens as [`VideoEvent`]s. Dropping it stops
/// the pipeline.
pub struct VideoPlayer {
    pipeline: Pipeline,
    output_caps: gst::Element,
    dmabuf_base_caps: Option<gst::Caps>,
    scaling: Arc<Mutex<Scaling>>,
    /// The volume of `playbin3`.
    volume: StreamVolume,
    sequencer: Arc<Mutex<Sequencer>>,
    mailbox: Arc<Mailbox>,
    stopped: Arc<AtomicBool>,
    bus: gst::Bus,
    watcher: Option<thread::JoinHandle<()>>,
}

/// The upright, square-pixel size of the first frame, and whether `videoflip`
/// swaps axes relative to `output_caps`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NaturalSize {
    width: u32,
    height: u32,
    /// Whether `videoflip` swaps width and height relative to `output_caps`.
    swaps_axes: bool,
}

/// Output scaling state shared between the UI caller and the streaming thread.
#[derive(Debug, Default)]
struct Scaling {
    natural: Option<NaturalSize>,
    requested: Option<(u32, u32)>,
    ever_scaled: bool,
    last_position: Option<Duration>,
}

impl VideoPlayer {
    /// Opens the video at `path` and plays it from `start`. Frames larger
    /// than `max_size` on either side are not shown; the video then fails.
    /// `wake` is called from other threads when there are events to take
    /// with [`take_events`](Self::take_events), and must not block.
    ///
    /// # Errors
    ///
    /// Returns an error if `GStreamer` or one of the elements it needs is
    /// missing. Errors in the file are told later as [`VideoEvent::Error`].
    pub fn open(
        path: &Path,
        start: &VideoStart,
        max_size: u32,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_with_dmabuf(path, start, max_size, None, wake)
    }

    /// Opens the video at `path` and plays it from `start`, attempting zero-copy
    /// DMA-BUF output when `dmabuf` is provided and supported, or falling back to
    /// CPU BGRA frames otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if `GStreamer` or one of the elements it needs is
    /// missing. Errors in the file are told later as [`VideoEvent::Error`].
    pub fn open_with_dmabuf(
        path: &Path,
        start: &VideoStart,
        max_size: u32,
        dmabuf: Option<&DmaBufTarget>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_inner(path, start, max_size, dmabuf, Box::new(wake))
            .wrap_err_with(|| format!("failed to play {}", path.display()))
    }

    fn open_inner(
        path: &Path,
        start: &VideoStart,
        max_size: u32,
        dmabuf_target: Option<&DmaBufTarget>,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        init()?;
        // A URI of a relative path is not a file.
        let uri = gst::glib::filename_to_uri(std::path::absolute(path)?, None)?;
        let dmabuf_sink =
            dmabuf_target.and_then(|target| match dmabuf_video_sink(APPSINK, target) {
                Ok(sink) => sink,
                Err(error) => {
                    tracing::warn!("falling back to CPU video sink: {error:#}");
                    None
                }
            });
        let VideoSink {
            bin: video_sink,
            sink,
            output_caps,
            dmabuf_base_caps,
        } = match dmabuf_sink {
            Some(sink) => sink,
            None => video_sink(APPSINK, 0)?,
        };
        let is_dmabuf = dmabuf_base_caps.is_some();
        let builder = gst::ElementFactory::make("playbin3")
            .property("uri", uri.as_str())
            .property("video-sink", &video_sink)
            .property_from_str("flags", PLAYBIN_FLAGS)
            .property_if_some("audio-filter", scaletempo());
        #[cfg(test)]
        let builder = builder.property("audio-sink", silent_audio_sink()?);
        let playbin = builder.build()?;
        let bus = playbin.bus().ok_or_eyre("the pipeline has no bus")?;
        // Before it starts, so that it is never heard louder.
        let volume = playbin
            .clone()
            .dynamic_cast::<StreamVolume>()
            .map_err(|_| eyre!("the pipeline has no volume"))?;
        volume.set_volume(StreamVolumeFormat::Cubic, start.volume);
        volume.set_mute(start.muted);

        let mailbox = Arc::new(Mailbox {
            inbox: Mutex::default(),
            wake,
        });
        let scaling = Arc::new(Mutex::new(Scaling::default()));
        install_callbacks(&sink, max_size, is_dmabuf, &output_caps, &scaling, &mailbox);

        let pipeline = Pipeline { playbin, sink };
        let sequencer = Arc::new(Mutex::new(Sequencer::new(start)));
        let stopped = Arc::new(AtomicBool::new(false));
        // Made before the pipeline starts, so that dropping it stops the
        // pipeline if starting fails.
        let mut player = Self {
            pipeline,
            output_caps,
            dmabuf_base_caps,
            scaling,
            volume,
            sequencer,
            mailbox,
            stopped,
            bus,
            watcher: None,
        };
        // Paused until it prerolls, when the sequencer seeks and plays. The
        // thread of the bus starts after, so that what failed, such as a
        // missing file, is told here.
        if player
            .pipeline
            .playbin
            .set_state(gst::State::Paused)
            .is_err()
        {
            let error = player
                .bus
                .pop_filtered(&[gst::MessageType::Error])
                .and_then(|message| match message.view() {
                    gst::MessageView::Error(error) => Some(error.error().message().to_owned()),
                    _ => None,
                });
            bail!(error.unwrap_or_else(|| "failed to start the pipeline".into()));
        }
        let watch = Watch {
            bus: player.bus.clone(),
            pipeline: player.pipeline.clone(),
            sequencer: player.sequencer.clone(),
            mailbox: player.mailbox.clone(),
            stopped: player.stopped.clone(),
            duration: None,
            has_audio: None,
            missing: Vec::new(),
        };
        player.watcher = Some(
            thread::Builder::new()
                .name("video bus".into())
                .spawn(move || watch.run())?,
        );
        Ok(player)
    }

    /// Takes what happened since it was last called, with at most one frame,
    /// the latest.
    #[must_use]
    pub fn take_events(&self) -> Vec<VideoEvent> {
        std::mem::take(&mut *self.mailbox.lock())
    }

    pub fn play(&self) {
        self.run(|sequencer| sequencer.set_playing(true));
    }

    pub fn pause(&self) {
        self.run(|sequencer| sequencer.set_playing(false));
    }

    /// Seeks to `position`: to the exact frame if `accurate`, or else to the
    /// keyframe before, which is faster, once the seek under way is done.
    pub fn seek(&self, position: Duration, accurate: bool) {
        self.run(|sequencer| sequencer.seek(position, accurate));
    }

    /// Plays at `speed` times the speed the file records, from where it is.
    pub fn set_speed(&self, speed: f32) {
        self.run(|sequencer| sequencer.set_rate(f64::from(speed)));
    }

    /// Plays at `volume`, from 0 for silent to 1 for as loud as the file is,
    /// on a scale that sounds even.
    pub fn set_volume(&self, volume: f64) {
        self.volume.set_volume(StreamVolumeFormat::Cubic, volume);
    }

    pub fn set_muted(&self, muted: bool) {
        self.volume.set_mute(muted);
    }

    /// Shows the next frame, while paused.
    pub fn step_frame(&self) {
        // Under the lock, so that it does not go between a seek and its
        // preroll.
        let sequencer = lock(&self.sequencer);
        if !sequencer.can_step() {
            return;
        }
        let step = gst::event::Step::new(gst::format::Buffers::ONE, 1.0, true, false);
        if !self.pipeline.sink.send_event(step) {
            tracing::warn!("failed to step to the next frame");
        }
    }

    /// Scales frames down to `size` (in upright, square-pixel dimensions),
    /// or restores the full size when `size` is `None` or at least as large as
    /// the video. Does nothing before the first frame arrives. While paused
    /// (including when paused at the end), refreshes the current frame at the
    /// new size.
    pub fn set_output_size(&self, size: Option<(u32, u32)>) {
        let (caps, last_position) = {
            let mut scaling = self.scaling.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(natural) = scaling.natural else {
                return;
            };
            let target = normalize_output_size(size, natural);
            if target == scaling.requested {
                return;
            }
            let caps_result = match &self.dmabuf_base_caps {
                Some(base_caps) => platform::dmabuf_caps_for_size(base_caps, target),
                None => output_caps_for(target, natural.swaps_axes),
            };
            let caps = match caps_result {
                Ok(caps) => caps,
                Err(error) => {
                    tracing::warn!("invalid video output size {target:?}: {error:#}");
                    return;
                }
            };
            scaling.requested = target;
            if target.is_some() {
                scaling.ever_scaled = true;
            }
            (caps, scaling.last_position)
        };
        self.output_caps.set_property("caps", &caps);
        if let Some(position) = last_position.or_else(|| self.position()) {
            self.run(|sequencer| sequencer.refresh_at(position));
        }
    }

    /// Whether this player is delivering zero-copy DMA-BUF frames.
    #[must_use]
    pub fn is_dmabuf(&self) -> bool {
        self.dmabuf_base_caps.is_some()
    }

    /// Where the video is, if the pipeline knows.
    #[must_use]
    pub fn position(&self) -> Option<Duration> {
        self.pipeline
            .playbin
            .query_position::<gst::ClockTime>()
            .map(Duration::from)
    }

    /// Asks the pipeline for what `decide` gives.
    fn run(&self, decide: impl FnOnce(&mut Sequencer) -> Option<Command>) {
        let mut sequencer = lock(&self.sequencer);
        let command = decide(&mut sequencer);
        self.pipeline.run(&mut sequencer, command);
    }
}

impl Drop for VideoPlayer {
    /// Ends the thread of the bus, then stops the pipeline from this thread,
    /// which is no streaming thread.
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let stop = gst::message::Application::new(gst::Structure::new_empty(STOP_MESSAGE));
        if self.bus.post(stop).is_err() {
            tracing::debug!("failed to wake the thread of the bus");
        }
        if let Some(watcher) = self.watcher.take()
            && watcher.join().is_err()
        {
            tracing::error!("the thread of the bus panicked");
        }
        if let Err(error) = self.pipeline.playbin.set_state(gst::State::Null) {
            tracing::warn!("failed to stop the pipeline: {error}");
        }
    }
}

/// The elements that are asked for things.
#[derive(Clone)]
struct Pipeline {
    playbin: gst::Element,
    sink: AppSink,
}

impl Pipeline {
    /// Asks for `command`, and for the next seek of a drag if a seek fails.
    fn run(&self, sequencer: &mut Sequencer, command: Option<Command>) {
        let mut next = command;
        while let Some(command) = next.take() {
            match command {
                Command::Seek(seek) => {
                    if let Err(error) = self.seek(seek) {
                        tracing::warn!("{error:#}");
                        next = sequencer.settled();
                    }
                }
                Command::Play => self.set_state(gst::State::Playing),
                Command::Pause => self.set_state(gst::State::Paused),
            }
        }
    }

    fn seek(&self, seek: Seek) -> Result<()> {
        let position = match seek.position {
            Some(position) => gst::ClockTime::try_from(position).unwrap_or(gst::ClockTime::MAX),
            None => self
                .playbin
                .query_position::<gst::ClockTime>()
                .ok_or_eyre("failed to change the speed: the position is unknown")?,
        };
        let flags = gst::SeekFlags::FLUSH
            | if seek.accurate {
                gst::SeekFlags::ACCURATE
            } else {
                gst::SeekFlags::KEY_UNIT
            };
        self.playbin
            .seek(
                seek.rate,
                flags,
                gst::SeekType::Set,
                position,
                gst::SeekType::None,
                gst::ClockTime::NONE,
            )
            .wrap_err_with(|| format!("failed to seek to {position}"))
    }

    fn set_state(&self, state: gst::State) {
        // A failure is also told on the bus, as an error.
        if let Err(error) = self.playbin.set_state(state) {
            tracing::warn!("failed to set the pipeline to {state:?}: {error}");
        }
    }
}

/// What the streaming threads and the thread of the bus leave for the UI.
struct Mailbox {
    /// Holds at most one frame.
    inbox: Mutex<Vec<VideoEvent>>,
    /// Tells the UI that the inbox is no longer empty.
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Mailbox {
    fn lock(&self) -> MutexGuard<'_, Vec<VideoEvent>> {
        // Nothing is left half changed under the lock.
        self.inbox.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Leaves `event` for the UI, in place of the frame left before if it is
    /// a frame, and wakes the UI unless it has been woken for events it has
    /// not taken yet.
    fn post(&self, event: VideoEvent) {
        let was_empty = {
            let mut inbox = self.lock();
            let was_empty = inbox.is_empty();
            if matches!(event, VideoEvent::Frame(_)) {
                inbox.retain(|event| !matches!(event, VideoEvent::Frame(_)));
            }
            inbox.push(event);
            was_empty
        };
        if was_empty {
            (self.wake)();
        }
    }
}

fn lock(sequencer: &Mutex<Sequencer>) -> MutexGuard<'_, Sequencer> {
    // Nothing is left half changed under the lock.
    sequencer.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Clamps `size` to `natural` so neither axis is enlarged, and drops it when
/// zero or already at least as large as `natural`.
fn normalize_output_size(size: Option<(u32, u32)>, natural: NaturalSize) -> Option<(u32, u32)> {
    let (width, height) = size?;
    if width == 0 || height == 0 {
        return None;
    }
    let width = width.min(natural.width);
    let height = height.min(natural.height);
    (width < natural.width || height < natural.height).then_some((width, height))
}

/// Builds `output_caps` for BGRA square-pixel output, optionally constrained to
/// `size` (swapped when `videoflip` rotates by 90° or 270°).
fn output_caps_for(size: Option<(u32, u32)>, swaps_axes: bool) -> Result<gst::Caps> {
    let mut builder = gst::Caps::builder("video/x-raw")
        .field("format", "BGRA")
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1));
    if let Some((width, height)) = size {
        let (cap_width, cap_height) = if swaps_axes {
            (height, width)
        } else {
            (width, height)
        };
        builder = builder
            .field("width", i32::try_from(cap_width)?)
            .field("height", i32::try_from(cap_height)?);
    }
    Ok(builder.build())
}

/// Returns whether `videoflip` swapped width and height relative to
/// `output_caps`.
fn detect_swaps_axes(output_caps: &gst::Element, width: u32, height: u32) -> bool {
    let Some(pad) = output_caps.static_pad("src") else {
        return false;
    };
    let Some(caps) = pad.current_caps() else {
        return false;
    };
    let Ok(info) = VideoInfo::from_caps(&caps) else {
        return false;
    };
    info.width() == height && info.height() == width && width != height
}

/// Wires `appsink` callbacks to deliver decoded frames to `mailbox`.
fn install_callbacks(
    sink: &AppSink,
    max_size: u32,
    dmabuf: bool,
    output_caps: &gst::Element,
    scaling: &Arc<Mutex<Scaling>>,
    mailbox: &Arc<Mailbox>,
) {
    let make_callback = |pull: fn(&AppSink) -> Result<gst::Sample, gst::glib::BoolError>| {
        let mailbox = mailbox.clone();
        let output_caps = output_caps.clone();
        let scaling = scaling.clone();
        move |sink: &AppSink| deliver(sink, pull(sink), max_size, &output_caps, &scaling, &mailbox)
    };
    let mut builder = AppSinkCallbacks::builder()
        .new_sample(make_callback(AppSink::pull_sample))
        .new_preroll(make_callback(AppSink::pull_preroll));
    if dmabuf {
        builder = builder.propose_allocation(|_sink, query| {
            query.add_allocation_meta::<VideoMeta>(None);
            true
        });
    }
    sink.set_callbacks(builder.build());
}

/// Copies the frame of `sample` for the UI (or wraps its DMA-BUF handle without
/// copying). A frame that cannot be shown stops the pipeline with an error,
/// which the bus tells.
fn deliver(
    sink: &AppSink,
    sample: Result<gst::Sample, gst::glib::BoolError>,
    max_size: u32,
    output_caps: &gst::Element,
    scaling: &Mutex<Scaling>,
    mailbox: &Mailbox,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    // Fails only while flushing or at the end.
    let sample = sample.map_err(|_| gst::FlowError::Eos)?;
    if platform::is_dmabuf_sample(&sample) {
        return match platform::extract_dmabuf_frame(sample, max_size) {
            Ok((dmabuf_frame, position)) => {
                let natural = {
                    let mut scaling = scaling.lock().unwrap_or_else(PoisonError::into_inner);
                    if position.is_some() {
                        scaling.last_position = position;
                    }
                    if scaling.ever_scaled
                        && let Some(natural) = scaling.natural
                    {
                        natural
                    } else {
                        let measured = NaturalSize {
                            width: dmabuf_frame.width(),
                            height: dmabuf_frame.height(),
                            swaps_axes: false,
                        };
                        scaling.natural = Some(measured);
                        measured
                    }
                };
                mailbox.post(VideoEvent::Frame(VideoFrame::from_dmabuf(
                    dmabuf_frame,
                    (natural.width, natural.height),
                    position,
                )));
                Ok(gst::FlowSuccess::Ok)
            }
            Err(error) => {
                gst::element_error!(sink, gst::StreamError::Format, ("{error:#}"));
                Err(gst::FlowError::Error)
            }
        };
    }
    match copy_frame(&sample, max_size) {
        Ok(CopiedFrame { image, position }) => {
            let natural = {
                let mut scaling = scaling.lock().unwrap_or_else(PoisonError::into_inner);
                if position.is_some() {
                    scaling.last_position = position;
                }
                if scaling.ever_scaled
                    && let Some(natural) = scaling.natural
                {
                    natural
                } else {
                    let measured = NaturalSize {
                        width: image.width(),
                        height: image.height(),
                        swaps_axes: detect_swaps_axes(output_caps, image.width(), image.height()),
                    };
                    scaling.natural = Some(measured);
                    measured
                }
            };
            let frame = VideoFrame::new(image, (natural.width, natural.height), position);
            mailbox.post(VideoEvent::Frame(frame));
            Ok(gst::FlowSuccess::Ok)
        }
        Err(error) => {
            gst::element_error!(sink, gst::StreamError::Format, ("{error:#}"));
            Err(gst::FlowError::Error)
        }
    }
}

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

/// Pixels and stream timestamp extracted from a `GStreamer` sample.
pub(super) struct CopiedFrame {
    pub(super) image: DecodedImage,
    pub(super) position: Option<Duration>,
}

/// Copies the BGRA pixels of `sample` without the padding at the ends of its
/// rows. Fails if the frame is larger than `max_size` on either side.
pub(super) fn copy_frame(sample: &gst::Sample, max_size: u32) -> Result<CopiedFrame> {
    let caps = sample.caps().ok_or_eyre("the frame has no format")?;
    let info = VideoInfo::from_caps(caps)?;
    if info.format() != VideoFormat::Bgra {
        bail!("the frame is in {:?}, not BGRA", info.format());
    }
    let (width, height) = (info.width(), info.height());
    if width > max_size || height > max_size {
        bail!(
            "the video is {width} x {height} pixels, larger than the {max_size} x {max_size} \
             that can be shown"
        );
    }
    let buffer = sample.buffer().ok_or_eyre("the frame has no pixels")?;
    let frame = VideoFrameRef::from_buffer_ref_readable(buffer, &info)?;
    let stride = frame
        .plane_stride()
        .first()
        .and_then(|&stride| usize::try_from(stride).ok())
        .ok_or_eyre("the frame has no rows")?;
    let data = frame.plane_data(0)?;
    let pixels = copy_bgra_rows(data, width, height, stride)?;
    let position = sample_position(sample, buffer);
    Ok(CopiedFrame {
        image: DecodedImage::new(width, height, pixels),
        position,
    })
}

/// Copies `height` rows of `width` BGRA pixels from `data` with row byte stride
/// `stride`, taking a single slice copy when rows have no padding.
fn copy_bgra_rows(data: &[u8], width: u32, height: u32, stride: usize) -> Result<Vec<u8>> {
    let row = (width as usize)
        .checked_mul(4)
        .ok_or_eyre("the frame row size overflows")?;
    let height = height as usize;
    if stride < row {
        bail!("the frame stride {stride} is smaller than a row of {row} bytes");
    }
    if stride == row {
        let total = row
            .checked_mul(height)
            .ok_or_eyre("the frame pixel count overflows")?;
        return data
            .get(..total)
            .map(<[u8]>::to_vec)
            .ok_or_eyre("the frame has fewer pixels than its size");
    }
    let mut pixels = Vec::with_capacity(
        row.checked_mul(height)
            .ok_or_eyre("the frame pixel count overflows")?,
    );
    for y in 0..height {
        let start = y * stride;
        let pixels_of_row = data
            .get(start..start + row)
            .ok_or_eyre("the frame has fewer pixels than its size")?;
        pixels.extend_from_slice(pixels_of_row);
    }
    Ok(pixels)
}

/// Watches the bus in a thread of its own.
struct Watch {
    bus: gst::Bus,
    pipeline: Pipeline,
    sequencer: Arc<Mutex<Sequencer>>,
    mailbox: Arc<Mailbox>,
    stopped: Arc<AtomicBool>,
    /// The duration told last.
    duration: Option<Duration>,
    /// Whether audio is played, as told last.
    has_audio: Option<bool>,
    /// What the plugins found missing said they are, to tell with an error.
    missing: Vec<String>,
}

impl Watch {
    fn run(mut self) {
        while !self.stopped.load(Ordering::Acquire) {
            if let Some(message) = self.bus.timed_pop(BUS_TIMEOUT) {
                self.handle(&message);
            }
        }
    }

    fn handle(&mut self, message: &gst::Message) {
        use gst::MessageView;
        match message.view() {
            MessageView::AsyncDone(_) => {
                // Once video has prerolled, any earlier missing-plugin notices
                // were for unused tracks and should not taint later errors.
                self.missing.clear();
                let mut sequencer = lock(&self.sequencer);
                for command in sequencer.prerolled() {
                    self.pipeline.run(&mut sequencer, Some(command));
                }
                drop(sequencer);
                self.update_duration();
            }
            MessageView::DurationChanged(_) => self.update_duration(),
            MessageView::StreamCollection(collection) => {
                self.check_video(&collection.stream_collection());
            }
            // Rather than the collection, which also has the streams that
            // cannot be decoded.
            MessageView::StreamsSelected(selected) => {
                let has_audio = selected
                    .streams()
                    .any(|stream| stream.stream_type().contains(gst::StreamType::AUDIO));
                if self.has_audio != Some(has_audio) {
                    self.has_audio = Some(has_audio);
                    self.mailbox.post(VideoEvent::HasAudio(has_audio));
                }
            }
            MessageView::Eos(_) => {
                self.mailbox.post(VideoEvent::EndOfStream);
                let mut sequencer = lock(&self.sequencer);
                let command = sequencer.settled();
                self.pipeline.run(&mut sequencer, command);
            }
            MessageView::Error(error) => {
                tracing::warn!(
                    "{}: {} ({})",
                    error
                        .src()
                        .map_or_else(|| "video".into(), GstObjectExt::path_string),
                    error.error(),
                    error.debug().unwrap_or_default()
                );
                let mut text = error.error().message().to_owned();
                if !self.missing.is_empty() {
                    text = format!("{text}: {}", self.missing.join(", "));
                }
                self.mailbox.post(VideoEvent::Error(text));
            }
            MessageView::Warning(warning) => {
                tracing::warn!(
                    "{} ({})",
                    warning.error(),
                    warning.debug().unwrap_or_default()
                );
            }
            MessageView::Element(element) => {
                if let Some(structure) = element.structure()
                    && structure.name() == "missing-plugin"
                {
                    let is_meta = structure
                        .get::<gst::Caps>("detail")
                        .ok()
                        .and_then(|caps| {
                            caps.structure(0)
                                .map(|caps_struct| caps_struct.name().starts_with("meta/"))
                        })
                        .unwrap_or(false);
                    let description = structure
                        .get::<String>("name")
                        .or_else(|_| structure.get::<String>("detail"))
                        .unwrap_or_else(|_| "unknown".into());
                    if !is_meta
                        && !description.starts_with("meta/")
                        && !self.missing.contains(&description)
                    {
                        self.missing.push(description);
                    }
                }
            }
            _ => {}
        }
    }

    /// Fails if the file has no video stream, as no frame would ever be
    /// shown, and keeps it paused so that its audio is not heard meanwhile.
    /// The streams are left for `playbin3` to select, which leaves out those
    /// without their flags or a decoder; selecting them with an event instead
    /// races with its start and can keep it from prerolling.
    fn check_video(&self, collection: &gst::StreamCollection) {
        let has_video = collection
            .iter()
            .any(|stream| stream.stream_type().contains(gst::StreamType::VIDEO));
        if !has_video {
            let mut sequencer = lock(&self.sequencer);
            let command = sequencer.set_playing(false);
            self.pipeline.run(&mut sequencer, command);
            drop(sequencer);
            self.mailbox
                .post(VideoEvent::Error("the file has no video".into()));
        }
    }

    fn update_duration(&mut self) {
        let duration = self
            .pipeline
            .playbin
            .query_duration::<gst::ClockTime>()
            .map(Duration::from);
        if duration.is_some() && duration != self.duration {
            self.duration = duration;
            if let Some(duration) = duration {
                self.mailbox.post(VideoEvent::Duration(duration));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::VecDeque,
        path::PathBuf,
        sync::mpsc::{self, Receiver},
        time::Instant,
    };

    use gstreamer_audio::{AudioFormat, AudioInfo};

    use super::super::DmaBufPixelFormat;
    use super::*;

    const RED: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];
    const MAX_SIZE: u32 = 8192;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    /// For lossy formats.
    #[track_caller]
    fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
        let close = actual
            .iter()
            .zip(expected)
            .all(|(&a, e)| a.abs_diff(e) <= 24);
        assert!(close, "{actual:?} is not close to {expected:?}");
    }

    fn pixel(image: &DecodedImage, x: u32, y: u32) -> [u8; 4] {
        image.pixels().as_chunks::<4>().0[(y * image.width() + x) as usize]
    }

    /// A player of the fixture `name`, with what it tells.
    struct Session {
        player: VideoPlayer,
        woken: Receiver<()>,
        /// Taken from the player and not looked at yet.
        taken: RefCell<VecDeque<VideoEvent>>,
    }

    impl Session {
        fn open(name: &str, start: VideoStart) -> Self {
            Self::try_open(name, start, MAX_SIZE).unwrap()
        }

        fn open_with_dmabuf(name: &str, start: VideoStart, dmabuf: Option<&DmaBufTarget>) -> Self {
            let (sender, woken) = mpsc::channel();
            let player = VideoPlayer::open_with_dmabuf(
                &fixture(name),
                &start,
                MAX_SIZE,
                dmabuf,
                move || {
                    let _ = sender.send(());
                },
            )
            .unwrap();
            Self {
                player,
                woken,
                taken: RefCell::default(),
            }
        }

        fn try_open(name: &str, start: VideoStart, max_size: u32) -> Result<Self> {
            let (sender, woken) = mpsc::channel();
            let player = VideoPlayer::open(&fixture(name), &start, max_size, move || {
                let _ = sender.send(());
            })?;
            Ok(Self {
                player,
                woken,
                taken: RefCell::default(),
            })
        }

        /// The next event, within a few seconds.
        fn next(&self) -> VideoEvent {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(event) = self.taken.borrow_mut().pop_front() {
                    return event;
                }
                self.taken.borrow_mut().extend(self.player.take_events());
                let left = deadline
                    .checked_duration_since(Instant::now())
                    .expect("no event came");
                let _ = self.woken.recv_timeout(left.min(Duration::from_millis(50)));
            }
        }

        /// The next event for which `pick` gives something, skipping the
        /// others.
        fn wait_for<T>(&self, mut pick: impl FnMut(VideoEvent) -> Option<T>) -> T {
            loop {
                let event = self.next();
                if let VideoEvent::Error(error) = &event {
                    panic!("the video failed: {error}");
                }
                if let Some(picked) = pick(event) {
                    return picked;
                }
            }
        }

        fn frame(&self) -> VideoFrame {
            self.wait_for(|event| match event {
                VideoEvent::Frame(frame) => Some(frame),
                _ => None,
            })
        }

        /// The first frame at or after `position`.
        fn frame_from(&self, position: Duration) -> VideoFrame {
            self.wait_for(|event| match event {
                VideoEvent::Frame(frame) if frame.position().is_some_and(|at| at >= position) => {
                    Some(frame)
                }
                _ => None,
            })
        }

        fn error(&self) -> String {
            loop {
                if let VideoEvent::Error(error) = self.next() {
                    return error;
                }
            }
        }
    }

    fn paused() -> VideoStart {
        VideoStart {
            playing: false,
            ..VideoStart::default()
        }
    }

    fn secs(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    #[test]
    fn first_frame_is_bgra_of_the_video_size() {
        let session = Session::open("rgb-16x8.webm", paused());
        let frame = session.frame();
        assert_eq!((frame.width(), frame.height()), (16, 8));
        assert_eq!(frame.natural_size(), (16, 8));
        assert_eq!(frame.image().pixels().len(), 16 * 8 * 4);
        assert_eq!(frame.position(), Some(Duration::ZERO));
        assert_close(pixel(frame.image(), 8, 4), RED);
    }

    #[test]
    fn duration_is_told() {
        let session = Session::open("rgb-16x8.webm", paused());
        let duration = session.wait_for(|event| match event {
            VideoEvent::Duration(duration) => Some(duration),
            _ => None,
        });
        assert!(duration.abs_diff(secs(3.0)) < secs(0.1), "{duration:?}");
    }

    #[test]
    fn plays_to_the_end() {
        // Played fast, so that the test does not take three seconds.
        let session = Session::open(
            "rgb-16x8.webm",
            VideoStart {
                speed: 8.0,
                ..VideoStart::default()
            },
        );
        let last = session.frame_from(secs(2.5));
        assert_close(pixel(last.image(), 8, 4), BLUE);
        session.wait_for(|event| matches!(event, VideoEvent::EndOfStream).then_some(()));
    }

    #[test]
    fn accurate_seek_shows_the_frame_sought() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.frame();
        // The only keyframe is the first, so only an accurate seek gets here.
        session.player.seek(secs(1.5), true);
        let frame = session.frame_from(secs(1.0));
        assert!(
            frame.position().unwrap().abs_diff(secs(1.5)) < secs(0.15),
            "{:?}",
            frame.position()
        );
        assert_close(pixel(frame.image(), 8, 4), GREEN);
    }

    #[test]
    fn starts_where_it_was_left() {
        let session = Session::open(
            "rgb-16x8.webm",
            VideoStart {
                position: secs(2.5),
                playing: false,
                ..VideoStart::default()
            },
        );
        let frame = session.frame_from(secs(2.0));
        assert_close(pixel(frame.image(), 8, 4), BLUE);
    }

    #[test]
    fn step_shows_the_next_frame() {
        let session = Session::open("rgb-16x8.webm", paused());
        let first = session.frame();
        assert_eq!(first.position(), Some(Duration::ZERO));
        // Once prerolled.
        session.wait_for(|event| matches!(event, VideoEvent::Duration(_)).then_some(()));
        session.player.step_frame();
        let next = session.frame_from(secs(0.05));
        assert!(
            next.position().unwrap().abs_diff(secs(0.1)) < secs(0.02),
            "{:?}",
            next.position()
        );
    }

    #[test]
    fn speed_set_before_prerolling_is_kept() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.player.set_speed(16.0);
        session.player.play();
        let started = Instant::now();
        session.wait_for(|event| matches!(event, VideoEvent::EndOfStream).then_some(()));
        // Three seconds at 16 times the speed.
        assert!(started.elapsed() < secs(2.0), "{:?}", started.elapsed());
    }

    fn fast() -> VideoStart {
        VideoStart {
            speed: 16.0,
            ..VideoStart::default()
        }
    }

    impl Session {
        fn end(&self) {
            self.wait_for(|event| matches!(event, VideoEvent::EndOfStream).then_some(()));
        }

        /// Waits until it has prerolled, after which the duration is told.
        fn prerolled(&self) {
            self.wait_for(|event| matches!(event, VideoEvent::Duration(_)).then_some(()));
        }

        /// The next frame, which must be near the start.
        fn frame_at_the_start(&self) {
            let frame = self.frame();
            assert!(
                frame.position().unwrap() < secs(0.5),
                "{:?}",
                frame.position()
            );
        }
    }

    #[test]
    fn seeking_to_the_start_at_the_end_plays_again() {
        // As a looping video does.
        let session = Session::open("rgb-16x8.webm", fast());
        session.end();
        session.player.seek(Duration::ZERO, true);
        session.frame_at_the_start();
        session.end();
    }

    #[test]
    fn finished_video_plays_again_from_the_start() {
        let session = Session::open("rgb-16x8.webm", fast());
        session.end();
        // Finished, as the UI leaves it.
        session.player.pause();
        session.player.seek(Duration::ZERO, true);
        session.player.play();
        session.frame_at_the_start();
        session.end();
    }

    #[test]
    fn speed_set_while_paused_is_kept() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.prerolled();
        session.player.set_speed(16.0);
        session.player.play();
        let started = Instant::now();
        session.end();
        assert!(started.elapsed() < secs(2.0), "{:?}", started.elapsed());
    }

    #[test]
    fn speed_set_while_playing_plays_on_faster() {
        let session = Session::open("rgb-16x8.webm", VideoStart::default());
        let started = Instant::now();
        session.frame();
        session.player.set_speed(16.0);
        session.end();
        assert!(started.elapsed() < secs(2.0), "{:?}", started.elapsed());
    }

    #[test]
    fn letting_go_of_a_drag_shows_the_frame_let_go_at() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.prerolled();
        for position in [0.5, 1.0, 1.5, 2.0] {
            session.player.seek(secs(position), false);
        }
        session.player.seek(secs(2.5), true);
        let frame = session.frame_from(secs(2.0));
        assert!(
            frame.position().unwrap().abs_diff(secs(2.5)) < secs(0.15),
            "{:?}",
            frame.position()
        );
        assert_close(pixel(frame.image(), 8, 4), BLUE);
    }

    #[test]
    fn finished_video_starts_on_its_last_frame() {
        // Where a finished video is left: its last frame, at 2.9 s.
        let session = Session::open(
            "rgb-16x8.webm",
            VideoStart {
                position: secs(2.9),
                playing: false,
                ..VideoStart::default()
            },
        );
        let frame = session.frame_from(secs(2.5));
        assert_close(pixel(frame.image(), 8, 4), BLUE);
    }

    #[test]
    fn rotation_is_applied() {
        // Stored as 16 x 8 with red on the left and blue on the right, to be
        // shown turned 90° clockwise, with red on top.
        let session = Session::open("rotate-90-16x8.mp4", paused());
        let frame = session.frame();
        assert_eq!((frame.width(), frame.height()), (8, 16));
        assert_close(pixel(frame.image(), 4, 3), RED);
        assert_close(pixel(frame.image(), 4, 12), BLUE);
    }

    #[test]
    fn frames_larger_than_a_texture_fail() {
        let session = Session::open("wide-8200x8.webm", paused());
        let error = session.error();
        assert!(error.contains("8200 x 8"), "{error}");
    }

    #[test]
    fn frames_up_to_the_limit_are_shown() {
        let session = Session::try_open("rgb-16x8.webm", paused(), 16).unwrap();
        assert_eq!(session.frame().width(), 16);
        let session = Session::try_open("rgb-16x8.webm", paused(), 15).unwrap();
        session.error();
    }

    #[test]
    fn corrupt_files_fail() {
        for name in ["truncated.webm", "README.md"] {
            let session = Session::open(name, paused());
            session.error();
        }
    }

    #[test]
    fn files_without_video_fail() {
        let session = Session::open("audio-only.webm", paused());
        assert_eq!(session.error(), "the file has no video");
    }

    #[test]
    fn files_without_video_are_not_played() {
        let session = Session::open("audio-only.webm", VideoStart::default());
        session.error();
        // Long enough for its half a second to play, had it been.
        thread::sleep(Duration::from_millis(700));
        let mut events: Vec<_> = session.taken.borrow_mut().drain(..).collect();
        events.extend(session.player.take_events());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, VideoEvent::EndOfStream)),
            "{events:?}"
        );
    }

    impl Session {
        fn has_audio(&self) -> bool {
            self.wait_for(|event| match event {
                VideoEvent::HasAudio(has_audio) => Some(has_audio),
                _ => None,
            })
        }

        /// The audio last played at or after `position`, within a few
        /// seconds.
        fn audio_from(&self, position: Duration) -> gst::Sample {
            self.audio_where(|pts| pts >= position)
        }

        /// The audio last played, once `pick` takes where it is, within a
        /// few seconds.
        fn audio_where(&self, pick: impl Fn(Duration) -> bool) -> gst::Sample {
            let sink = self
                .player
                .pipeline
                .playbin
                .property::<gst::Element>("audio-sink");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let sample = sink.property::<Option<gst::Sample>>("last-sample");
                if let Some(sample) = sample
                    && sample
                        .buffer()
                        .and_then(gst::BufferRef::pts)
                        .is_some_and(|pts| pick(pts.into()))
                {
                    return sample;
                }
                assert!(Instant::now() < deadline, "no audio came");
                thread::sleep(Duration::from_millis(10));
            }
        }

        /// The loudest of the audio last played at or after `position`, from
        /// 0 to 1.
        fn peak_from(&self, position: Duration) -> f64 {
            let sample = self.audio_from(position);
            let info = AudioInfo::from_caps(sample.caps().unwrap()).unwrap();
            assert_eq!(info.format(), AudioFormat::S16le);
            let buffer = sample.buffer().unwrap().map_readable().unwrap();
            buffer
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&bytes| f64::from(i16::from_le_bytes(bytes).unsigned_abs()) / 32768.0)
                .fold(0.0, f64::max)
        }

        /// Where the audio is now.
        fn audio_position(&self) -> Duration {
            position_of(&self.audio_from(Duration::ZERO))
        }
    }

    fn position_of(sample: &gst::Sample) -> Duration {
        sample
            .buffer()
            .and_then(gst::BufferRef::pts)
            .map(Duration::from)
            .unwrap()
    }

    #[test]
    fn audio_is_told() {
        assert!(Session::open("av-16x8.webm", paused()).has_audio());
        // Silent, yet a track.
        assert!(Session::open("rgb-16x8.webm", paused()).has_audio());
    }

    #[test]
    fn videos_without_audio_play() {
        let session = Session::open("rotate-90-16x8.mp4", fast());
        assert!(!session.has_audio());
        session.end();
    }

    #[test]
    fn pitch_is_kept_with_scaletempo() {
        let session = Session::open("av-16x8.webm", paused());
        let filter = session
            .player
            .pipeline
            .playbin
            .property::<Option<gst::Element>>("audio-filter")
            .unwrap();
        let factory = filter.factory().unwrap();
        assert_eq!(factory.name(), "scaletempo");
    }

    #[test]
    fn audio_and_video_play_to_the_end_fast() {
        for speed in [8.0, 16.0] {
            let session = Session::open(
                "av-16x8.webm",
                VideoStart {
                    speed,
                    ..VideoStart::default()
                },
            );
            let started = Instant::now();
            session.end();
            // Two seconds at 8 or 16 times the speed.
            assert!(started.elapsed() < secs(1.5), "{:?}", started.elapsed());
        }
    }

    #[test]
    fn audio_and_video_play_again_after_seeks() {
        let session = Session::open("av-16x8.webm", fast());
        session.frame();
        session.player.seek(secs(1.0), true);
        session.frame_from(secs(1.0));
        session.end();
        session.player.seek(Duration::ZERO, true);
        session.frame_at_the_start();
        session.end();
    }

    #[test]
    fn audio_goes_on_from_the_frame_stepped_to() {
        let session = Session::open("av-16x8.webm", paused());
        session.prerolled();
        for step in 1..=5 {
            session.player.step_frame();
            session.frame_from(secs(f64::from(step) * 0.1 - 0.05));
        }
        // Only the video is stepped, so the audio is still at the start.
        let left = position_of(&session.audio_from(Duration::ZERO));
        session.player.play();
        let first = position_of(&session.audio_where(|position| position != left));
        assert!(first >= secs(0.45), "{first:?}");
        session.end();
    }

    /// The peaks of the lossy tone differ by up to a fifth from part to part,
    /// while a volume of a half on the linear scale would be four times the
    /// eighth expected.
    #[track_caller]
    fn assert_ratio(actual: f64, full: f64, expected: f64) {
        let ratio = actual / full;
        assert!(
            (ratio / expected - 1.0).abs() < 0.3,
            "{actual} is {ratio} of {full}, not {expected}"
        );
    }

    #[test]
    fn volume_and_mute_apply_from_the_start() {
        let full = Session::open("av-16x8.webm", VideoStart::default()).peak_from(secs(0.3));
        assert!(full > 0.3, "{full}");
        let half = Session::open(
            "av-16x8.webm",
            VideoStart {
                volume: 0.5,
                ..VideoStart::default()
            },
        );
        // Half on the scale that sounds even, an eighth of the amplitude.
        assert_ratio(half.peak_from(secs(0.3)), full, 0.125);
        let muted = Session::open(
            "av-16x8.webm",
            VideoStart {
                muted: true,
                ..VideoStart::default()
            },
        );
        assert!(muted.peak_from(secs(0.3)).abs() < f64::EPSILON);
    }

    #[test]
    fn volume_and_mute_apply_while_playing() {
        let session = Session::open("av-16x8.webm", VideoStart::default());
        let full = session.peak_from(secs(0.2));
        // Once what was turned before has played.
        let later = || session.audio_position() + secs(0.2);
        session.player.set_volume(0.5);
        assert_ratio(session.peak_from(later()), full, 0.125);
        session.player.set_muted(true);
        assert!(session.peak_from(later()).abs() < f64::EPSILON);
        session.player.set_muted(false);
        assert_ratio(session.peak_from(later()), full, 0.125);
        session.player.set_volume(1.0);
        assert_ratio(session.peak_from(later()), full, 1.0);
    }

    #[test]
    fn missing_files_fail_to_open() {
        let Err(error) = Session::try_open("missing.webm", paused(), MAX_SIZE) else {
            panic!("a missing file opened");
        };
        let error = format!("{error:#}");
        assert!(error.contains("missing.webm"), "{error}");
        assert!(error.contains("not found"), "{error}");
    }

    #[test]
    fn paths_that_need_escaping_play() {
        let dir = crate::test_util::TempDir::with_files("video-escaping", &[]);
        let path = dir.path().join("a #1 ?%20 ü.webm");
        std::fs::copy(fixture("rgb-16x8.webm"), &path).unwrap();
        let (sender, woken) = mpsc::channel();
        let player = VideoPlayer::open(&path, &paused(), MAX_SIZE, move || {
            let _ = sender.send(());
        })
        .unwrap();
        let session = Session {
            player,
            woken,
            taken: RefCell::default(),
        };
        assert_eq!(session.frame().width(), 16);
    }

    #[test]
    fn dropping_a_playing_player_stops_it() {
        for _ in 0..3 {
            let session = Session::open("rgb-16x8.webm", VideoStart::default());
            session.frame();
            drop(session);
        }
    }

    #[test]
    fn paused_size_change_delivers_a_frame_without_seeking() {
        let session = Session::open("rgb-16x8.webm", paused());
        let first = session.frame();
        assert_eq!((first.width(), first.height()), (16, 8));

        session.player.set_output_size(Some((8, 4)));
        let scaled = session.frame();
        assert_eq!((scaled.width(), scaled.height()), (8, 4));
        assert_eq!(scaled.natural_size(), (16, 8));
        assert_close(pixel(scaled.image(), 4, 2), RED);

        session.player.set_output_size(None);
        let restored = session.frame();
        assert_eq!((restored.width(), restored.height()), (16, 8));
        assert_eq!(restored.natural_size(), (16, 8));
        assert_close(pixel(restored.image(), 8, 4), RED);
    }

    #[test]
    fn finished_size_change_delivers_a_frame_after_pause() {
        let session = Session::open("rgb-16x8.webm", fast());
        session.end();
        // Matches VideoPlayback::reach_end, which pauses the player at EOS.
        session.player.pause();
        session.player.set_output_size(Some((8, 4)));
        let scaled = session.frame();
        assert_eq!((scaled.width(), scaled.height()), (8, 4));
        assert_eq!(scaled.natural_size(), (16, 8));
        assert_close(pixel(scaled.image(), 4, 2), BLUE);
    }

    #[test]
    fn rotated_sink_scales_with_swapped_axes() {
        init().unwrap();
        let raw_caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("width", 16i32)
            .field("height", 8i32)
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .field("framerate", gst::Fraction::new(10, 1))
            .build();
        let appsrc = gstreamer_app::AppSrc::builder()
            .caps(&raw_caps)
            .format(gst::Format::Time)
            .build();
        let taginject = gst::ElementFactory::make("taginject")
            .property("tags", "image-orientation=\"rotate-90\"")
            .build()
            .unwrap();
        let VideoSink {
            bin: video_sink,
            sink,
            output_caps,
            ..
        } = video_sink("sync=false max-buffers=2 drop=false", 1).unwrap();

        let (sender, woken) = mpsc::channel();
        let mailbox = Arc::new(Mailbox {
            inbox: Mutex::default(),
            wake: Box::new(move || {
                let _ = sender.send(());
            }),
        });
        let scaling = Arc::new(Mutex::new(Scaling::default()));
        install_callbacks(&sink, MAX_SIZE, false, &output_caps, &scaling, &mailbox);

        let pipeline = gst::Pipeline::new();
        pipeline
            .add_many([appsrc.upcast_ref(), &taginject, video_sink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([appsrc.upcast_ref(), &taginject, video_sink.upcast_ref()])
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        let push_bgra_frame = |pts_ms: u64| {
            // 16x8 BGRA: left half RED, right half BLUE.
            let mut pixels = Vec::with_capacity(16 * 8 * 4);
            for _ in 0..8 {
                for x in 0..16 {
                    pixels.extend_from_slice(if x < 8 { &RED } else { &BLUE });
                }
            }
            let mut buffer = gst::Buffer::from_slice(pixels);
            {
                let buf = buffer.get_mut().unwrap();
                buf.set_pts(gst::ClockTime::from_mseconds(pts_ms));
                buf.set_duration(gst::ClockTime::from_mseconds(100));
            }
            appsrc.push_buffer(buffer).unwrap();
        };

        let next_frame_from = |min_pos: Duration| {
            let deadline = Instant::now() + secs(5.0);
            loop {
                for event in std::mem::take(&mut *mailbox.lock()) {
                    if let VideoEvent::Frame(frame) = event
                        && frame.position().is_some_and(|pos| pos >= min_pos)
                    {
                        return frame;
                    }
                }
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "no frame came from rotated sink");
                let _ = woken.recv_timeout(left.min(Duration::from_millis(50)));
            }
        };

        push_bgra_frame(0);
        let first = next_frame_from(Duration::ZERO);
        assert_eq!((first.width(), first.height()), (8, 16));
        assert_eq!(first.natural_size(), (8, 16));
        assert_close(pixel(first.image(), 4, 3), RED);
        assert_close(pixel(first.image(), 4, 12), BLUE);
        let natural = scaling.lock().unwrap().natural.unwrap();
        assert!(natural.swaps_axes);

        let caps = output_caps_for(Some((4, 8)), natural.swaps_axes).unwrap();
        scaling.lock().unwrap().ever_scaled = true;
        output_caps.set_property("caps", &caps);
        push_bgra_frame(100);
        let scaled = next_frame_from(Duration::from_millis(100));
        assert_eq!((scaled.width(), scaled.height()), (4, 8));
        assert_eq!(scaled.natural_size(), (8, 16));
        assert_close(pixel(scaled.image(), 2, 1), RED);
        assert_close(pixel(scaled.image(), 2, 6), BLUE);

        let _ = appsrc.end_of_stream();
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn non_proportional_output_size_has_no_black_borders() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.frame();

        session.player.set_output_size(Some((7, 4)));
        let scaled = session.frame();
        assert_eq!((scaled.width(), scaled.height()), (7, 4));
        for (x, y) in [(0, 0), (6, 0), (0, 3), (6, 3)] {
            assert_close(pixel(scaled.image(), x, y), RED);
        }
    }

    #[test]
    fn rotated_video_scales_preserving_orientation_and_colors() {
        let session = Session::open("rotate-90-16x8.mp4", paused());
        let first = session.frame();
        assert_eq!((first.width(), first.height()), (8, 16));

        session.player.set_output_size(Some((4, 8)));
        let scaled = session.frame();
        assert_eq!((scaled.width(), scaled.height()), (4, 8));
        assert_eq!(scaled.natural_size(), (8, 16));
        assert_close(pixel(scaled.image(), 2, 1), RED);
        assert_close(pixel(scaled.image(), 2, 6), BLUE);
    }

    #[test]
    fn copy_bgra_rows_handles_packed_and_padded_strides() {
        let row0 = [1, 2, 3, 4, 5, 6, 7, 8];
        let row1 = [9, 10, 11, 12, 13, 14, 15, 16];
        let mut packed = Vec::new();
        packed.extend_from_slice(&row0);
        packed.extend_from_slice(&row1);
        assert_eq!(copy_bgra_rows(&packed, 2, 2, 8).unwrap(), packed);

        let mut padded = Vec::new();
        padded.extend_from_slice(&row0);
        padded.extend_from_slice(&[99, 99, 99, 99]);
        padded.extend_from_slice(&row1);
        padded.extend_from_slice(&[88, 88, 88, 88]);
        assert_eq!(copy_bgra_rows(&padded, 2, 2, 12).unwrap(), packed);

        assert!(copy_bgra_rows(&packed[..12], 2, 2, 8).is_err());
        assert!(copy_bgra_rows(&packed, 2, 2, 4).is_err());
    }

    #[test]
    fn normalize_output_size_clamps_to_natural_and_drops_upscales() {
        let natural = NaturalSize {
            width: 1920,
            height: 1080,
            swaps_axes: false,
        };
        assert_eq!(normalize_output_size(None, natural), None);
        assert_eq!(normalize_output_size(Some((0, 540)), natural), None);
        assert_eq!(normalize_output_size(Some((960, 0)), natural), None);
        assert_eq!(normalize_output_size(Some((1920, 1080)), natural), None);
        assert_eq!(normalize_output_size(Some((3840, 2160)), natural), None);
        assert_eq!(
            normalize_output_size(Some((960, 540)), natural),
            Some((960, 540))
        );
        assert_eq!(
            normalize_output_size(Some((960, 1400)), natural),
            Some((960, 1080))
        );
    }

    #[test]
    fn output_caps_swaps_axes_when_rotated() {
        init().unwrap();
        let caps = output_caps_for(Some((720, 1280)), true).unwrap();
        let info = VideoInfo::from_caps(&caps).unwrap();
        assert_eq!((info.width(), info.height()), (1280, 720));

        let unrotated = output_caps_for(Some((720, 1280)), false).unwrap();
        let unrotated_info = VideoInfo::from_caps(&unrotated).unwrap();
        assert_eq!(
            (unrotated_info.width(), unrotated_info.height()),
            (720, 1280)
        );
    }

    #[test]
    fn dmabuf_caps_negotiation_and_invalid_modifier_filtering() {
        use super::super::DmaBufFormat;
        use std::path::PathBuf;

        init().unwrap();
        assert_eq!(
            DmaBufPixelFormat::from_drm_fourcc(DmaBufPixelFormat::FOURCC_AR24),
            Some(DmaBufPixelFormat::Bgra8Unorm)
        );
        assert_eq!(
            DmaBufPixelFormat::from_drm_fourcc(DmaBufPixelFormat::FOURCC_XR24),
            Some(DmaBufPixelFormat::Bgrx8Unorm)
        );
        assert_eq!(
            DmaBufPixelFormat::from_drm_fourcc(DmaBufPixelFormat::FOURCC_AB24),
            Some(DmaBufPixelFormat::Rgba8Unorm)
        );
        assert_eq!(
            DmaBufPixelFormat::from_drm_fourcc(DmaBufPixelFormat::FOURCC_XB24),
            Some(DmaBufPixelFormat::Rgbx8Unorm)
        );
        assert_eq!(DmaBufPixelFormat::from_drm_fourcc(0), None);

        assert!(
            platform::dmabuf_caps_for_element(
                "nonexistent-va-element",
                &[DmaBufFormat {
                    fourcc: DmaBufPixelFormat::FOURCC_AR24,
                    modifier: 0,
                }]
            )
            .is_none()
        );
        assert_eq!(
            platform::va_postproc_for_render_node(Some(Path::new(
                "/dev/dri/nonexistentRenderNode"
            ))),
            None
        );

        let mut render_nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("renderD"))
            })
            .collect();
        render_nodes.sort();
        let Some((_render_node, postproc)) = platform::va_postproc_for_render_node(None)
            .map(|elem| (None, elem))
            .or_else(|| {
                render_nodes.into_iter().find_map(|node| {
                    let elem = platform::va_postproc_for_render_node(Some(&node))?;
                    Some((Some(node), elem))
                })
            })
        else {
            return;
        };
        assert!(
            platform::dmabuf_caps_for_element(
                &postproc,
                &[
                    DmaBufFormat {
                        fourcc: 0,
                        modifier: 0,
                    },
                    DmaBufFormat {
                        fourcc: DmaBufPixelFormat::FOURCC_AR24,
                        modifier: platform::DRM_FORMAT_MOD_INVALID,
                    },
                ],
            )
            .is_none()
        );
    }

    #[test]
    fn dmabuf_playback_delivers_zero_copy_frames_and_falls_back_when_unsupported() {
        use super::super::{DmaBufFormat, VideoFrameData};
        use std::path::PathBuf;

        init().unwrap();
        // Unsupported modifier forces CPU fallback cleanly.
        let unsupported = DmaBufTarget {
            render_node: None,
            formats: vec![DmaBufFormat {
                fourcc: DmaBufPixelFormat::FOURCC_AR24,
                modifier: platform::DRM_FORMAT_MOD_INVALID,
            }],
        };
        let cpu_session = Session::open_with_dmabuf("rgb-16x8.webm", paused(), Some(&unsupported));
        assert!(!cpu_session.player.is_dmabuf());
        let cpu_frame = cpu_session.frame();
        assert!(!cpu_frame.is_dmabuf());
        assert_eq!((cpu_frame.width(), cpu_frame.height()), (16, 8));

        let mut render_nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("renderD"))
            })
            .collect();
        render_nodes.sort();
        let Some((render_node, postproc)) = platform::va_postproc_for_render_node(None)
            .map(|elem| (None, elem))
            .or_else(|| {
                render_nodes.into_iter().find_map(|node| {
                    let elem = platform::va_postproc_for_render_node(Some(&node))?;
                    Some((Some(node), elem))
                })
            })
        else {
            return;
        };
        let Some(factory) = gst::ElementFactory::find(&postproc) else {
            return;
        };
        let Some(src_template) = factory
            .static_pad_templates()
            .into_iter()
            .find(|template| template.name_template() == "src")
        else {
            return;
        };
        let template_caps = src_template.caps();
        let mut formats = Vec::new();
        for structure in template_caps.iter() {
            if let Ok(list) = structure.get::<gst::List>("drm-format") {
                for value in list.iter() {
                    if let Ok(spec) = value.get::<&str>()
                        && let Ok((fourcc, modifier)) =
                            gstreamer_video::dma_drm_fourcc_from_str(spec)
                        && DmaBufPixelFormat::from_drm_fourcc(fourcc).is_some()
                    {
                        formats.push(DmaBufFormat { fourcc, modifier });
                    }
                }
            } else if let Ok(spec) = structure.get::<&str>("drm-format")
                && let Ok((fourcc, modifier)) = gstreamer_video::dma_drm_fourcc_from_str(spec)
                && DmaBufPixelFormat::from_drm_fourcc(fourcc).is_some()
            {
                formats.push(DmaBufFormat { fourcc, modifier });
            }
        }
        if formats.is_empty() {
            return;
        }
        let target = DmaBufTarget {
            render_node,
            formats,
        };
        let dmabuf_session =
            Session::open_with_dmabuf("rotate-90-16x8.mp4", paused(), Some(&target));
        assert!(dmabuf_session.player.is_dmabuf());
        let frame = dmabuf_session.frame();
        assert!(frame.is_dmabuf());
        assert_eq!((frame.width(), frame.height()), (8, 16));
        assert_eq!(frame.natural_size(), (8, 16));
        let VideoFrameData::DmaBuf(dmabuf_frame) = frame.into_data() else {
            panic!("expected DMA-BUF frame");
        };
        assert!(dmabuf_frame.stride() >= 8 * 4);

        dmabuf_session.player.set_output_size(Some((4, 8)));
        let scaled = dmabuf_session.frame();
        assert!(scaled.is_dmabuf());
        assert_eq!((scaled.width(), scaled.height()), (4, 8));
        assert_eq!(scaled.natural_size(), (8, 16));

        dmabuf_session.player.set_output_size(None);
        let restored = dmabuf_session.frame();
        assert!(restored.is_dmabuf());
        assert_eq!((restored.width(), restored.height()), (8, 16));
        assert_eq!(restored.natural_size(), (8, 16));
    }
}

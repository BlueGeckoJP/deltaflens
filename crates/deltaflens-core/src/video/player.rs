//! Plays a video with `GStreamer`: `playbin3` decodes it, and the frames come
//! out of an `appsink` at the end of its video sink as BGRA, turned upright
//! and with square pixels. Audio and subtitles are not played, so no audio
//! device is opened and the frames follow the clock of the system.
//!
//! The frames are copied in the streaming threads of `GStreamer`, which only
//! keep the latest for the UI and wake it. A thread of its own watches the
//! bus, as gpui runs no `GLib` main loop; it, and the callers of the player,
//! ask the pipeline for what [`Sequencer`] decides, under its lock so that
//! the order holds. No streaming thread takes that lock or changes the state
//! of the pipeline.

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
use gstreamer_video::{VideoFormat, VideoFrameExt as _, VideoFrameRef, VideoInfo};

use super::{
    VideoEvent, VideoFrame, VideoStart,
    sequencer::{Command, Seek, Sequencer},
};
use crate::DecodedImage;

/// The video sink of `playbin3`. `videoconvert` and `videoscale` convert the
/// frame to BGRA with square pixels before `videoflip` turns it upright, since
/// `videoflip` does not take some 10-bit hardware decoder formats such as
/// `P010_10LE`. `appsink` shows each frame when it is due, sends `QoS` events
/// upstream so high-speed playback drops late frames instead of falling behind,
/// and drops frames rather than keep the pipeline waiting while the UI is busy.
const VIDEO_SINK: &str = "videoconvert ! videoscale \
    ! capsfilter caps=\"video/x-raw,format=BGRA,pixel-aspect-ratio=1/1\" \
    ! videoflip video-direction=auto \
    ! appsink name=sink sync=true qos=true max-buffers=2 drop=true";

/// Video only, without audio, subtitles, or deinterlacing.
const PLAYBIN_FLAGS: &str = "video";

/// How long the bus is waited on before checking whether the player is gone,
/// in case the message that tells it is lost.
const BUS_TIMEOUT: gst::ClockTime = gst::ClockTime::from_mseconds(100);

/// The name of the message that wakes the thread of the bus to end it.
const STOP_MESSAGE: &str = "deltaflens-stop";

/// Initializes `GStreamer`, once.
fn init() -> Result<()> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    match INIT.get_or_init(|| gst::init().map_err(|error| error.to_string())) {
        Ok(()) => Ok(()),
        Err(error) => Err(eyre!("failed to initialize GStreamer: {error}")),
    }
}

/// Plays a video, telling what happens as [`VideoEvent`]s. Dropping it stops
/// the pipeline.
pub struct VideoPlayer {
    pipeline: Pipeline,
    sequencer: Arc<Mutex<Sequencer>>,
    mailbox: Arc<Mailbox>,
    stopped: Arc<AtomicBool>,
    bus: gst::Bus,
    watcher: Option<thread::JoinHandle<()>>,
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
        Self::open_inner(path, start, max_size, Box::new(wake))
            .wrap_err_with(|| format!("failed to play {}", path.display()))
    }

    fn open_inner(
        path: &Path,
        start: &VideoStart,
        max_size: u32,
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        init()?;
        // A URI of a relative path is not a file.
        let uri = gst::glib::filename_to_uri(std::path::absolute(path)?, None)?;
        let video_sink = gst::parse::bin_from_description(VIDEO_SINK, true)?;
        let sink = video_sink
            .by_name("sink")
            .and_then(|sink| sink.downcast::<AppSink>().ok())
            .ok_or_eyre("the video sink has no appsink")?;
        let playbin = gst::ElementFactory::make("playbin3")
            .property("uri", uri.as_str())
            .property("video-sink", &video_sink)
            .property_from_str("flags", PLAYBIN_FLAGS)
            .build()?;
        let bus = playbin.bus().ok_or_eyre("the pipeline has no bus")?;

        let mailbox = Arc::new(Mailbox {
            inbox: Mutex::default(),
            wake,
        });
        sink.set_callbacks(
            AppSinkCallbacks::builder()
                .new_sample({
                    let mailbox = mailbox.clone();
                    move |sink| deliver(sink, sink.pull_sample(), max_size, &mailbox)
                })
                .new_preroll({
                    let mailbox = mailbox.clone();
                    move |sink| deliver(sink, sink.pull_preroll(), max_size, &mailbox)
                })
                .build(),
        );

        let pipeline = Pipeline { playbin, sink };
        let sequencer = Arc::new(Mutex::new(Sequencer::new(start)));
        let stopped = Arc::new(AtomicBool::new(false));
        // Made before the pipeline starts, so that dropping it stops the
        // pipeline if starting fails.
        let mut player = Self {
            pipeline,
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

/// Copies the frame of `sample` for the UI. A frame that cannot be shown
/// stops the pipeline with an error, which the bus tells.
fn deliver(
    sink: &AppSink,
    sample: Result<gst::Sample, gst::glib::BoolError>,
    max_size: u32,
    mailbox: &Mailbox,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    // Fails only while flushing or at the end.
    let sample = sample.map_err(|_| gst::FlowError::Eos)?;
    match copy_frame(&sample, max_size) {
        Ok(frame) => {
            mailbox.post(VideoEvent::Frame(frame));
            Ok(gst::FlowSuccess::Ok)
        }
        Err(error) => {
            gst::element_error!(sink, gst::StreamError::Format, ("{error:#}"));
            Err(gst::FlowError::Error)
        }
    }
}

/// Copies the BGRA pixels of `sample` without the padding at the ends of its
/// rows.
fn copy_frame(sample: &gst::Sample, max_size: u32) -> Result<VideoFrame> {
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
    let row = width as usize * 4;
    let mut pixels = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * stride;
        let pixels_of_row = data
            .get(start..start + row)
            .ok_or_eyre("the frame has fewer pixels than its size")?;
        pixels.extend_from_slice(pixels_of_row);
    }
    let position = buffer.pts().and_then(|pts| {
        sample
            .segment()?
            .downcast_ref::<gst::ClockTime>()?
            .to_stream_time(pts)
    });
    Ok(VideoFrame {
        image: DecodedImage::new(width, height, pixels),
        position: position.map(Duration::from),
    })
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

    /// Fails if the file has no video stream, as it would then wait for a
    /// frame for ever. The other streams are left to `playbin3`, which plays
    /// none of them without their flags; selecting the video stream with an
    /// event instead races with its start and can keep it from prerolling.
    fn check_video(&self, collection: &gst::StreamCollection) {
        let has_video = collection
            .iter()
            .any(|stream| stream.stream_type().contains(gst::StreamType::VIDEO));
        if !has_video {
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
                VideoEvent::Frame(frame) if frame.position.is_some_and(|at| at >= position) => {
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
        assert_eq!((frame.image.width(), frame.image.height()), (16, 8));
        assert_eq!(frame.image.pixels().len(), 16 * 8 * 4);
        assert_eq!(frame.position, Some(Duration::ZERO));
        assert_close(pixel(&frame.image, 8, 4), RED);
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
        assert_close(pixel(&last.image, 8, 4), BLUE);
        session.wait_for(|event| (event == VideoEvent::EndOfStream).then_some(()));
    }

    #[test]
    fn accurate_seek_shows_the_frame_sought() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.frame();
        // The only keyframe is the first, so only an accurate seek gets here.
        session.player.seek(secs(1.5), true);
        let frame = session.frame_from(secs(1.0));
        assert!(
            frame.position.unwrap().abs_diff(secs(1.5)) < secs(0.15),
            "{:?}",
            frame.position
        );
        assert_close(pixel(&frame.image, 8, 4), GREEN);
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
        assert_close(pixel(&frame.image, 8, 4), BLUE);
    }

    #[test]
    fn step_shows_the_next_frame() {
        let session = Session::open("rgb-16x8.webm", paused());
        let first = session.frame();
        assert_eq!(first.position, Some(Duration::ZERO));
        // Once prerolled.
        session.wait_for(|event| matches!(event, VideoEvent::Duration(_)).then_some(()));
        session.player.step_frame();
        let next = session.frame_from(secs(0.05));
        assert!(
            next.position.unwrap().abs_diff(secs(0.1)) < secs(0.02),
            "{:?}",
            next.position
        );
    }

    #[test]
    fn speed_set_before_prerolling_is_kept() {
        let session = Session::open("rgb-16x8.webm", paused());
        session.player.set_speed(16.0);
        session.player.play();
        let started = Instant::now();
        session.wait_for(|event| (event == VideoEvent::EndOfStream).then_some(()));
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
            self.wait_for(|event| (event == VideoEvent::EndOfStream).then_some(()));
        }

        /// Waits until it has prerolled, after which the duration is told.
        fn prerolled(&self) {
            self.wait_for(|event| matches!(event, VideoEvent::Duration(_)).then_some(()));
        }

        /// The next frame, which must be near the start.
        fn frame_at_the_start(&self) {
            let frame = self.frame();
            assert!(frame.position.unwrap() < secs(0.5), "{:?}", frame.position);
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
            frame.position.unwrap().abs_diff(secs(2.5)) < secs(0.15),
            "{:?}",
            frame.position
        );
        assert_close(pixel(&frame.image, 8, 4), BLUE);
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
        assert_close(pixel(&frame.image, 8, 4), BLUE);
    }

    #[test]
    fn rotation_is_applied() {
        // Stored as 16 x 8 with red on the left and blue on the right, to be
        // shown turned 90° clockwise, with red on top.
        let session = Session::open("rotate-90-16x8.mp4", paused());
        let frame = session.frame();
        assert_eq!((frame.image.width(), frame.image.height()), (8, 16));
        assert_close(pixel(&frame.image, 4, 3), RED);
        assert_close(pixel(&frame.image, 4, 12), BLUE);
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
        assert_eq!(session.frame().image.width(), 16);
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
        assert_eq!(session.frame().image.width(), 16);
    }

    #[test]
    fn dropping_a_playing_player_stops_it() {
        for _ in 0..3 {
            let session = Session::open("rgb-16x8.webm", VideoStart::default());
            session.frame();
            drop(session);
        }
    }
}

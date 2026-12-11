//! Takes the frame of a video that stands for it in a thumbnail, with
//! `GStreamer`: `playbin3` decodes only the video, prerolls on the first
//! frame, then seeks to a keyframe a little way in, whose frame is taken
//! instead if it comes in time. The frames come out of an `appsink`, upright
//! and in BGRA with square pixels, as those of [`VideoPlayer`] do.
//!
//! [`VideoPlayer`]: super::VideoPlayer

use std::{
    path::Path,
    time::{Duration, Instant},
};

use eyre::{OptionExt as _, Result, WrapErr as _, bail, ensure, eyre};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;

use super::player::{VideoSink, copy_frame, init, video_sink};
use crate::DecodedImage;

/// The properties of the `appsink`. Nothing is played, so frames need not wait
/// until they are due; the frame it prerolls on is kept until taken.
const APPSINK: &str = "sync=false max-buffers=1 drop=false";

/// Only the video: no audio, subtitles or deinterlacing.
const PLAYBIN_FLAGS: &str = "video";

/// How long the video may take to show its first frame, so that a file that
/// stalls the pipeline does not keep a thread making thumbnails forever.
const PREROLL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the frame sought may take to come, after which the first frame is
/// taken instead.
const SEEK_TIMEOUT: Duration = Duration::from_secs(5);

/// How far into a video the frame of its thumbnail is: a tenth of the way,
/// which skips a black or a title at the start, but at most this far, so that
/// a long video is not read far into.
const MAX_POSITION: Duration = Duration::from_secs(5);

/// Videos whose tenth is shorter than this keep their first frame, which is
/// as good and needs no seek.
const MIN_POSITION: Duration = Duration::from_millis(100);

/// The largest frame taken, on either side: as large as the largest image
/// that `decode` takes, a square of 4 GiB in BGRA.
const MAX_FRAME_SIZE: u32 = 32_768;

/// Takes the frame of the video at `path` that stands for it in a thumbnail,
/// upright and with square pixels: the keyframe at or before a tenth of the
/// way in, at most five seconds in, or the first frame if the duration is
/// unknown or the video is too short or cannot be sought in.
///
/// # Errors
///
/// Returns an error if `GStreamer` or one of the elements it needs is
/// missing, or if the file has no video, cannot be decoded, or shows no frame
/// in time.
pub(crate) fn thumbnail_frame(path: &Path) -> Result<DecodedImage> {
    thumbnail_frame_inner(path)
        .wrap_err_with(|| format!("failed to make a thumbnail of {}", path.display()))
}

fn thumbnail_frame_inner(path: &Path) -> Result<DecodedImage> {
    init()?;
    // A URI of a relative path is not a file.
    let uri = gst::glib::filename_to_uri(std::path::absolute(path)?, None)?;
    let VideoSink {
        bin: video_sink,
        sink,
        ..
    } = video_sink(APPSINK, 1)?;
    let playbin = gst::ElementFactory::make("playbin3")
        .property("uri", uri.as_str())
        .property("video-sink", &video_sink)
        .property_from_str("flags", PLAYBIN_FLAGS)
        .build()?;
    let bus = playbin.bus().ok_or_eyre("the pipeline has no bus")?;
    // Made before the pipeline starts, so that it stops on every way out.
    let pipeline = Stopping(playbin);

    match pipeline.0.set_state(gst::State::Paused) {
        Ok(gst::StateChangeSuccess::Async) => wait_for_preroll(&bus, PREROLL_TIMEOUT)?,
        Ok(_) => {}
        Err(_) => {
            let error = bus
                .pop_filtered(&[gst::MessageType::Error])
                .and_then(|message| match message.view() {
                    gst::MessageView::Error(error) => Some(error.error().message().to_owned()),
                    _ => None,
                });
            bail!(error.unwrap_or_else(|| "failed to start the pipeline".into()));
        }
    }
    let first = take_frame(&sink)?;

    let duration = pipeline
        .0
        .query_duration::<gst::ClockTime>()
        .map(Duration::from);
    let Some(position) = thumbnail_position(duration) else {
        return Ok(first);
    };
    match seek_frame(&pipeline.0, &bus, &sink, position) {
        Ok(frame) => Ok(frame),
        Err(error) => {
            tracing::debug!(
                "{}: taking the first frame for the thumbnail: {error:#}",
                path.display()
            );
            Ok(first)
        }
    }
}

/// Stops the pipeline when dropped, from the thread that made it, which is no
/// streaming thread.
struct Stopping(gst::Element);

impl Drop for Stopping {
    fn drop(&mut self) {
        if let Err(error) = self.0.set_state(gst::State::Null) {
            tracing::warn!("failed to stop the pipeline: {error}");
        }
    }
}

/// Where the frame of the thumbnail of a video of `duration` is, or `None`
/// for the first frame.
fn thumbnail_position(duration: Option<Duration>) -> Option<Duration> {
    let position = (duration? / 10).min(MAX_POSITION);
    (position >= MIN_POSITION).then_some(position)
}

/// Waits for the pipeline to preroll, for at most `timeout`. Fails at once if
/// it fails, and once it has prerolled if it has no video to take a frame of.
fn wait_for_preroll(bus: &gst::Bus, timeout: Duration) -> Result<()> {
    use gst::{MessageType, MessageView};
    let deadline = Instant::now() + timeout;
    // Whether the streams of the file, as last told, have a video. Without
    // one, it prerolls at once, on nothing; stopping it before then, while
    // `decodebin3` is still being set up, makes `GStreamer` warn.
    let mut has_video = true;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let message = bus
            .timed_pop_filtered(
                gst::ClockTime::try_from(left)?,
                &[
                    MessageType::AsyncDone,
                    MessageType::Error,
                    MessageType::Eos,
                    MessageType::StreamCollection,
                ],
            )
            .ok_or_else(|| eyre!("no frame came within {} seconds", timeout.as_secs()))?;
        match message.view() {
            MessageView::AsyncDone(_) => {
                ensure!(has_video, "the file has no video");
                return Ok(());
            }
            MessageView::Error(error) => {
                tracing::debug!("{} ({})", error.error(), error.debug().unwrap_or_default());
                bail!(error.error().message().to_owned());
            }
            MessageView::Eos(_) => bail!("the video has no frames"),
            MessageView::StreamCollection(collection) => {
                has_video = collection
                    .stream_collection()
                    .iter()
                    .any(|stream| stream.stream_type().contains(gst::StreamType::VIDEO));
            }
            _ => {}
        }
    }
}

/// Seeks to the keyframe at or before `position` and takes its frame.
fn seek_frame(
    playbin: &gst::Element,
    bus: &gst::Bus,
    sink: &AppSink,
    position: Duration,
) -> Result<DecodedImage> {
    let position = gst::ClockTime::try_from(position)?;
    playbin
        .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, position)
        .wrap_err_with(|| format!("failed to seek to {position}"))?;
    wait_for_preroll(bus, SEEK_TIMEOUT)?;
    take_frame(sink)
}

/// Takes the frame the pipeline prerolled on, which it has once it tells so.
fn take_frame(sink: &AppSink) -> Result<DecodedImage> {
    let sample = sink
        .try_pull_preroll(gst::ClockTime::from_seconds(1))
        .ok_or_eyre("the video has no frames")?;
    Ok(copy_frame(&sample, MAX_FRAME_SIZE)?.image)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    #[test]
    fn position_is_a_tenth_of_the_way_in() {
        assert_eq!(thumbnail_position(Some(secs(3.0))), Some(secs(0.3)));
        assert_eq!(thumbnail_position(Some(secs(40.0))), Some(secs(4.0)));
    }

    #[test]
    fn position_is_at_most_five_seconds_in() {
        assert_eq!(thumbnail_position(Some(secs(50.0))), Some(secs(5.0)));
        assert_eq!(thumbnail_position(Some(secs(7200.0))), Some(secs(5.0)));
    }

    #[test]
    fn short_or_unknown_videos_keep_their_first_frame() {
        assert_eq!(thumbnail_position(None), None);
        assert_eq!(thumbnail_position(Some(Duration::ZERO)), None);
        assert_eq!(thumbnail_position(Some(secs(0.9))), None);
        assert_eq!(thumbnail_position(Some(secs(1.0))), Some(secs(0.1)));
    }
}

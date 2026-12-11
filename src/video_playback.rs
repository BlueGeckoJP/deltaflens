//! Plays a video in a viewer. The player of `deltaflens-core` decodes it in
//! threads of its own and wakes the session when a frame or an event comes;
//! the frame is shown at once, and the texture of the one before is freed.
//! Without the `video` feature, the player opens nothing, and no file is a
//! video to play.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use deltaflens_core::{
    SeekDirection, VideoEvent, VideoFrame, VideoPlayer, VideoStart, VideoState, relative_seek,
};
use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, Context, SharedString, Task};

use crate::{images::MAX_TEXTURE_SIZE, video_surface::VideoSurface};

/// How often the position is read while playing, so that the seek bar and
/// the time move on between the frames of a video that has few.
const REFRESH_INTERVAL: Duration = Duration::from_millis(150);

/// Where a video was left, to play it on from there.
#[derive(Debug, Clone)]
pub struct Resume {
    position: Duration,
    state: VideoState,
}

impl Resume {
    /// The speed it played at.
    pub fn speed(&self) -> f32 {
        self.state.speed()
    }
}

/// The frame drawn.
struct Shown {
    surface: VideoSurface,
    /// Where it is in the video, if the stream tells.
    position: Option<Duration>,
}

/// Plays a video: shows its frames as they come, plays, pauses, seeks and
/// changes its speed and volume. Dropping the session stops the pipeline,
/// which silences it, and frees the texture of the frame.
pub struct VideoPlayback {
    path: PathBuf,
    /// `None` once it has failed.
    player: Option<VideoPlayer>,
    state: VideoState,
    /// Where the video is: of the frame shown while it plays, or where it was
    /// sought or dragged to.
    position: Duration,
    duration: Option<Duration>,
    shown: Option<Shown>,
    /// The size of the frames, known once the first comes.
    size: Option<(u32, u32)>,
    /// Whether it has audio to play, as the player tells. Until it does, the
    /// volume cannot be changed.
    has_audio: bool,
    error: Option<SharedString>,
    /// Reads the position while it plays. Dropping it stops that.
    refresh: Option<Task<()>>,
    /// Takes what the player tells when it wakes the session.
    _messages: Task<()>,
}

impl VideoPlayback {
    /// Starts playing the video at `path`, from where it was left if
    /// `resume` tells.
    pub fn new(path: &Path, resume: Option<Resume>, cx: &mut Context<Self>) -> Self {
        let (position, state) = resume.map_or_else(
            || (Duration::ZERO, VideoState::new()),
            |resume| (resume.position, resume.state),
        );
        let start = VideoStart {
            position,
            speed: state.speed(),
            playing: state.is_playing(),
            volume: state.volume(),
            muted: state.is_muted(),
        };
        let (sender, mut receiver) = mpsc::unbounded();
        let opened = VideoPlayer::open(path, &start, MAX_TEXTURE_SIZE, move || {
            // Fails only once the session is gone.
            let _ = sender.unbounded_send(());
        });
        let (player, error) = match opened {
            Ok(player) => (Some(player), None),
            Err(error) => {
                tracing::warn!("{error:#}");
                (None, Some(format!("{error:#}").into()))
            }
        };
        let messages = cx.spawn(async move |this, cx| {
            while receiver.next().await.is_some() {
                if this.update(cx, Self::receive).is_err() {
                    break;
                }
            }
        });
        cx.on_release(Self::stop).detach();
        let mut this = Self {
            path: path.to_path_buf(),
            player,
            state,
            position,
            duration: None,
            shown: None,
            size: None,
            has_audio: false,
            error,
            refresh: None,
            _messages: messages,
        };
        this.update_refresh(cx);
        this
    }

    pub fn state(&self) -> &VideoState {
        &self.state
    }

    /// The frame to draw, once one is decoded.
    pub fn surface(&self) -> Option<&VideoSurface> {
        self.shown.as_ref().map(|shown| &shown.surface)
    }

    /// The natural size of the frames in pixels, once the first is decoded.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.size
    }

    /// Asks the player to scale frames down to `size`, or back to the natural
    /// size when `None`.
    pub fn set_output_size(&mut self, size: Option<(u32, u32)>) {
        if let Some(player) = &self.player {
            player.set_output_size(size);
        }
    }

    pub fn position(&self) -> Duration {
        self.position
    }

    /// How long the video is, once it is known.
    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    /// Whether the video has audio to play, once the player tells.
    pub fn has_audio(&self) -> bool {
        self.has_audio
    }

    /// Why the video cannot be played, if it cannot.
    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// Where the video is, to play it on from there in another session. A
    /// drag of the seek bar ends there, as its release will not come. A
    /// finished video is left on its last frame rather than at its end, where
    /// no frame is shown.
    pub fn resume_point(&self) -> Option<Resume> {
        if self.error.is_some() {
            return None;
        }
        let mut state = self.state.clone();
        state.end_scrub();
        let position = if state.is_finished() {
            self.shown
                .as_ref()
                .and_then(|shown| shown.position)
                .unwrap_or(self.position)
        } else {
            self.position
        };
        Some(Resume { position, state })
    }

    /// Plays or pauses. A finished video plays again from the start.
    pub fn toggle_play_pause(&mut self, cx: &mut Context<Self>) {
        if self.state.toggle_play_pause() {
            self.seek_to(Duration::ZERO, true);
        }
        self.on_play_changed(cx);
    }

    /// Starts dragging the seek bar, which pauses until
    /// [`end_scrub`](Self::end_scrub).
    pub fn begin_scrub(&mut self, cx: &mut Context<Self>) {
        self.state.begin_scrub();
        self.on_play_changed(cx);
    }

    /// Shows the keyframe before `position` while the seek bar is dragged,
    /// once the pipeline is done with the seek before.
    pub fn scrub_to(&mut self, position: Duration, cx: &mut Context<Self>) {
        // The same position again, as the mouse moves over it, is sought once.
        if self.state.is_scrubbing() && position != self.position {
            self.seek_to(position, false);
            cx.notify();
        }
    }

    /// Lets go of the seek bar: seeks to the exact frame, and plays again if
    /// it played before.
    pub fn end_scrub(&mut self, cx: &mut Context<Self>) {
        if !self.state.is_scrubbing() {
            return;
        }
        self.state.end_scrub();
        self.state.seek();
        self.seek_to(self.position, true);
        self.on_play_changed(cx);
    }

    /// Seeks [`SEEK_STEP`](deltaflens_core::SEEK_STEP) back or on, to the
    /// exact frame. A finished video becomes paused there.
    pub fn seek_by(&mut self, direction: SeekDirection, cx: &mut Context<Self>) {
        if self.player.is_none() || self.state.is_scrubbing() {
            return;
        }
        self.state.seek();
        self.seek_to(relative_seek(self.position, self.duration, direction), true);
        self.on_play_changed(cx);
    }

    /// Shows the next frame, while paused.
    pub fn step_frame(&mut self) {
        if let Some(player) = &self.player
            && self.state.can_step()
        {
            player.step_frame();
        }
    }

    /// Starts again at the end, or stops on the last frame.
    pub fn toggle_looping(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_looping();
        cx.notify();
    }

    /// Plays at `speed` if it is from 0.05 to 16. Returns whether it does.
    pub fn set_speed(&mut self, speed: f32, cx: &mut Context<Self>) -> bool {
        let before = self.state.speed();
        let set = self.state.set_speed(speed);
        self.on_speed_changed(before, cx);
        set
    }

    /// Plays at the fastest preset slower than the current speed, if there
    /// is one.
    pub fn decrease_speed(&mut self, cx: &mut Context<Self>) {
        let before = self.state.speed();
        self.state.decrease_speed();
        self.on_speed_changed(before, cx);
    }

    /// Plays at the slowest preset faster than the current speed, if there
    /// is one.
    pub fn increase_speed(&mut self, cx: &mut Context<Self>) {
        let before = self.state.speed();
        self.state.increase_speed();
        self.on_speed_changed(before, cx);
    }

    /// Plays at the speed the file records.
    pub fn reset_speed(&mut self, cx: &mut Context<Self>) {
        let before = self.state.speed();
        self.state.reset_speed();
        self.on_speed_changed(before, cx);
    }

    /// Plays at `volume`, within 0 to 1, if it has audio.
    pub fn set_volume(&mut self, volume: f64, cx: &mut Context<Self>) {
        if self.has_audio {
            self.state.set_volume(volume);
            self.on_volume_changed(cx);
        }
    }

    /// Turns the volume up or down by `delta`, within 0 to 1, if it has
    /// audio.
    pub fn adjust_volume(&mut self, delta: f64, cx: &mut Context<Self>) {
        if self.has_audio {
            self.state.adjust_volume(delta);
            self.on_volume_changed(cx);
        }
    }

    /// Mutes, or unmutes back to the volume before, if it has audio.
    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.has_audio {
            self.state.toggle_mute();
            self.on_volume_changed(cx);
        }
    }

    /// Tells the pipeline of the volume and whether it is muted.
    fn on_volume_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(player) = &self.player {
            player.set_volume(self.state.volume());
            player.set_muted(self.state.is_muted());
        }
        cx.notify();
    }

    /// Tells the pipeline of the speed, if it changed from `before`, as that
    /// takes a seek.
    fn on_speed_changed(&mut self, before: f32, cx: &mut Context<Self>) {
        let speed = self.state.speed();
        if (speed - before).abs() > f32::EPSILON {
            if let Some(player) = &self.player {
                player.set_speed(speed);
            }
            cx.notify();
        }
    }

    fn seek_to(&mut self, position: Duration, accurate: bool) {
        self.position = position;
        if let Some(player) = &self.player {
            player.seek(position, accurate);
        }
    }

    /// Plays or pauses the pipeline as the state now does.
    fn on_play_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(player) = &self.player {
            if self.state.is_playing() {
                player.play();
            } else {
                player.pause();
            }
        }
        self.update_refresh(cx);
        cx.notify();
    }

    /// Reads the position while it plays, unless it does already, and stops
    /// otherwise.
    fn update_refresh(&mut self, cx: &mut Context<Self>) {
        if self.player.is_none() || !self.state.is_playing() {
            self.refresh = None;
            return;
        }
        if self.refresh.is_some() {
            return;
        }
        self.refresh = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH_INTERVAL).await;
                let read = this.update(cx, |this, cx| {
                    if let Some(position) = this.player.as_ref().and_then(VideoPlayer::position)
                        && this.state.is_playing()
                    {
                        this.position = position;
                        cx.notify();
                    }
                });
                if read.is_err() {
                    break;
                }
            }
        }));
    }

    /// Takes what the player told.
    fn receive(&mut self, cx: &mut Context<Self>) {
        let Some(player) = &self.player else {
            return;
        };
        for event in player.take_events() {
            match event {
                VideoEvent::Frame(frame) => self.show(frame, cx),
                VideoEvent::Duration(duration) => self.duration = Some(duration),
                VideoEvent::HasAudio(has_audio) => self.has_audio = has_audio,
                VideoEvent::EndOfStream => self.reach_end(cx),
                VideoEvent::Error(error) => {
                    self.fail(
                        format!("failed to play {}: {error}", self.path.display()),
                        cx,
                    );
                    break;
                }
            }
        }
        cx.notify();
    }

    /// Draws `frame` instead of the frame drawn before, whose texture is
    /// freed. The frames that came while the session was busy were dropped
    /// by the player before they were drawn, so they have no textures.
    fn show(&mut self, frame: VideoFrame, cx: &mut App) {
        let natural_size = frame.natural_size();
        let position = frame.position();
        self.size = Some(natural_size);
        // While the seek bar is dragged, the thumb stays under the mouse
        // rather than at the keyframe shown; once finished, it stays at the
        // duration even when a size refresh re-renders the last frame.
        if let Some(position) = position
            && !self.state.is_scrubbing()
            && !self.state.is_finished()
        {
            self.position = position;
        }
        match VideoSurface::from_frame(frame) {
            Ok(surface) => {
                if let Some(old) = self.shown.replace(Shown { surface, position }) {
                    old.surface.release(cx);
                }
            }
            Err(error) => tracing::warn!("{}: {error:#}", self.path.display()),
        }
    }

    /// Plays again from the start if it loops, or else stops on the last
    /// frame, with the seek bar at the end.
    fn reach_end(&mut self, cx: &mut Context<Self>) {
        if self.state.reach_end() {
            self.seek_to(Duration::ZERO, true);
        } else if self.state.is_finished()
            && let Some(duration) = self.duration
        {
            self.position = duration;
        }
        self.on_play_changed(cx);
    }

    /// Stops the pipeline for good, telling why.
    fn fail(&mut self, error: String, cx: &mut App) {
        tracing::warn!("{error}");
        self.error = Some(error.into());
        self.stop(cx);
    }

    /// Stops the pipeline and frees the texture of the frame.
    fn stop(&mut self, cx: &mut App) {
        self.player = None;
        self.refresh = None;
        if let Some(shown) = self.shown.take() {
            shown.surface.release(cx);
        }
    }
}

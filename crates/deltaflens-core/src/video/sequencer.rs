//! When the pipeline of a video is sought, sped up, played and paused.
//!
//! `GStreamer` takes these only once the pipeline has prerolled, that is,
//! decoded the first frame; so what is asked for before is done then. A seek
//! made while the seek bar is dragged waits for the one under way, and only
//! the latest that waits is made, so that the pipeline is not flooded.

use std::time::Duration;

use super::VideoStart;

/// A seek to ask the pipeline for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Seek {
    /// Where to, or `None` to stay where it is and change the rate only.
    pub position: Option<Duration>,
    pub rate: f64,
    /// Whether to the exact frame, or else to the keyframe before, which is
    /// much faster.
    pub accurate: bool,
}

/// What to ask the pipeline for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Command {
    Seek(Seek),
    Play,
    Pause,
}

/// Decides what to ask the pipeline for, and when. The pipeline is opened
/// paused, and [`prerolled`](Self::prerolled) is told each time it prerolls.
#[derive(Debug)]
pub(crate) struct Sequencer {
    phase: Phase,
    playing: bool,
    rate: f64,
}

#[derive(Debug)]
enum Phase {
    /// Not prerolled yet.
    Opening {
        /// Where to seek once prerolled, if not to stay at the start at the
        /// speed the file records.
        start: Option<Duration>,
    },
    Prerolled {
        /// Whether a seek is under way, until it prerolls again or ends.
        seeking: bool,
        /// The latest seek of a drag, made once the one under way is done.
        pending: Option<Duration>,
    },
}

impl Sequencer {
    pub fn new(start: &VideoStart) -> Self {
        let rate = f64::from(start.speed);
        #[expect(clippy::float_cmp, reason = "speeds are never computed")]
        let sped = rate != 1.0;
        Self {
            phase: Phase::Opening {
                start: (sped || !start.position.is_zero()).then_some(start.position),
            },
            playing: start.playing,
            rate,
        }
    }

    /// The pipeline prerolled. The first time, it seeks where it starts and
    /// plays, as asked before; afterwards, a seek is done, as by
    /// [`settled`](Self::settled).
    pub fn prerolled(&mut self) -> Vec<Command> {
        let Phase::Opening { start } = self.phase else {
            return self.settled().into_iter().collect();
        };
        self.phase = Phase::Prerolled {
            seeking: start.is_some(),
            pending: None,
        };
        let seek = start.map(|position| {
            Command::Seek(Seek {
                position: Some(position),
                rate: self.rate,
                accurate: true,
            })
        });
        // The pipeline is opened paused.
        let play = self.playing.then_some(Command::Play);
        seek.into_iter().chain(play).collect()
    }

    /// The seek under way is done, or failed, or the video ended: the seek of
    /// a drag that waited for it is made now.
    pub fn settled(&mut self) -> Option<Command> {
        let Phase::Prerolled { seeking, pending } = &mut self.phase else {
            return None;
        };
        let position = pending.take();
        *seeking = position.is_some();
        Some(Command::Seek(Seek {
            position: Some(position?),
            rate: self.rate,
            accurate: false,
        }))
    }

    /// Seeks to `position`: to the exact frame if `accurate`, or else to the
    /// keyframe before, once the seek under way is done.
    pub fn seek(&mut self, position: Duration, accurate: bool) -> Option<Command> {
        match &mut self.phase {
            Phase::Opening { start } => {
                *start = Some(position);
                None
            }
            Phase::Prerolled {
                seeking: true,
                pending,
            } if !accurate => {
                *pending = Some(position);
                None
            }
            Phase::Prerolled { seeking, pending } => {
                *pending = None;
                *seeking = true;
                Some(Command::Seek(Seek {
                    position: Some(position),
                    rate: self.rate,
                    accurate,
                }))
            }
        }
    }

    /// Plays at `rate`, by a seek to where it is, or to where a drag waits to
    /// seek to.
    pub fn set_rate(&mut self, rate: f64) -> Option<Command> {
        self.rate = rate;
        match &mut self.phase {
            Phase::Opening { start } => {
                *start = Some(start.unwrap_or_default());
                None
            }
            Phase::Prerolled { seeking, pending } => {
                *seeking = true;
                Some(Command::Seek(Seek {
                    position: pending.take(),
                    rate,
                    accurate: true,
                }))
            }
        }
    }

    /// Plays or pauses, unless it does already.
    pub fn set_playing(&mut self, playing: bool) -> Option<Command> {
        if self.playing == playing {
            return None;
        }
        self.playing = playing;
        let command = if playing {
            Command::Play
        } else {
            Command::Pause
        };
        self.is_prerolled().then_some(command)
    }

    /// Whether the pipeline can step to the next frame: once prerolled, while
    /// paused.
    pub fn can_step(&self) -> bool {
        self.is_prerolled() && !self.playing
    }

    /// Seeks accurately to `position` to re-render the current frame (for
    /// example after output caps change) while paused, unless a seek is
    /// already under way. Before preroll, records `position` so prerolling
    /// seeks there instead.
    pub fn refresh_at(&mut self, position: Duration) -> Option<Command> {
        if self.playing {
            return None;
        }
        match &mut self.phase {
            Phase::Opening { start } => {
                start.get_or_insert(position);
                None
            }
            Phase::Prerolled {
                seeking: false,
                pending: None,
            } => {
                self.phase = Phase::Prerolled {
                    seeking: true,
                    pending: None,
                };
                Some(Command::Seek(Seek {
                    position: Some(position),
                    rate: self.rate,
                    accurate: true,
                }))
            }
            Phase::Prerolled { .. } => None,
        }
    }

    fn is_prerolled(&self) -> bool {
        matches!(self.phase, Phase::Prerolled { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn seek(position: Option<Duration>, rate: f64, accurate: bool) -> Command {
        Command::Seek(Seek {
            position,
            rate,
            accurate,
        })
    }

    /// Prerolled, playing from the start at the recorded speed.
    fn ready() -> Sequencer {
        let mut sequencer = Sequencer::new(&VideoStart::default());
        assert_eq!(sequencer.prerolled(), [Command::Play]);
        sequencer
    }

    #[test]
    fn plays_once_prerolled() {
        let mut sequencer = Sequencer::new(&VideoStart::default());
        assert!(!sequencer.can_step());
        assert_eq!(sequencer.prerolled(), [Command::Play]);
    }

    #[test]
    fn stays_paused_if_started_paused() {
        let mut sequencer = Sequencer::new(&VideoStart {
            playing: false,
            ..VideoStart::default()
        });
        assert_eq!(sequencer.prerolled(), Vec::new());
        assert!(sequencer.can_step());
    }

    #[test]
    fn starts_where_and_as_fast_as_it_was_left() {
        let mut sequencer = Sequencer::new(&VideoStart {
            position: secs(30),
            speed: 2.0,
            ..VideoStart::default()
        });
        assert_eq!(
            sequencer.prerolled(),
            [seek(Some(secs(30)), 2.0, true), Command::Play]
        );
    }

    #[test]
    fn what_is_asked_before_prerolling_is_done_then() {
        let mut sequencer = Sequencer::new(&VideoStart::default());
        assert_eq!(sequencer.seek(secs(5), false), None);
        assert_eq!(sequencer.seek(secs(8), true), None);
        assert_eq!(sequencer.set_rate(0.5), None);
        assert_eq!(sequencer.set_playing(false), None);
        assert!(!sequencer.can_step());
        assert_eq!(sequencer.prerolled(), [seek(Some(secs(8)), 0.5, true)]);
        assert!(sequencer.can_step());
    }

    #[test]
    fn speed_set_early_seeks_from_the_start() {
        let mut sequencer = Sequencer::new(&VideoStart::default());
        sequencer.set_rate(1.5);
        assert_eq!(
            sequencer.prerolled(),
            [seek(Some(Duration::ZERO), 1.5, true), Command::Play]
        );
    }

    #[test]
    fn drag_seeks_wait_for_the_one_under_way() {
        let mut sequencer = ready();
        assert_eq!(
            sequencer.seek(secs(1), false),
            Some(seek(Some(secs(1)), 1.0, false))
        );
        // Only the latest that waits is made.
        assert_eq!(sequencer.seek(secs(2), false), None);
        assert_eq!(sequencer.seek(secs(3), false), None);
        assert_eq!(sequencer.prerolled(), [seek(Some(secs(3)), 1.0, false)]);
        assert_eq!(sequencer.prerolled(), Vec::new());
        assert_eq!(
            sequencer.seek(secs(4), false),
            Some(seek(Some(secs(4)), 1.0, false))
        );
    }

    #[test]
    fn accurate_seeks_are_made_at_once_and_drop_the_waiting_one() {
        let mut sequencer = ready();
        sequencer.seek(secs(1), false);
        assert_eq!(sequencer.seek(secs(2), false), None);
        assert_eq!(
            sequencer.seek(secs(5), true),
            Some(seek(Some(secs(5)), 1.0, true))
        );
        assert_eq!(sequencer.prerolled(), Vec::new());
    }

    #[test]
    fn the_end_or_a_failure_lets_the_waiting_seek_go() {
        let mut sequencer = ready();
        sequencer.seek(secs(1), false);
        sequencer.seek(secs(2), false);
        assert_eq!(sequencer.settled(), Some(seek(Some(secs(2)), 1.0, false)));
        assert_eq!(sequencer.settled(), None);
        assert_eq!(
            sequencer.seek(secs(3), false),
            Some(seek(Some(secs(3)), 1.0, false))
        );
    }

    #[test]
    fn rate_changes_seek_where_it_is() {
        let mut sequencer = ready();
        assert_eq!(sequencer.set_rate(2.0), Some(seek(None, 2.0, true)));
        sequencer.prerolled();
        // Later seeks keep the rate.
        assert_eq!(
            sequencer.seek(Duration::ZERO, true),
            Some(seek(Some(Duration::ZERO), 2.0, true))
        );
    }

    #[test]
    fn rate_change_during_a_drag_seeks_where_it_waits_to() {
        let mut sequencer = ready();
        sequencer.seek(secs(1), false);
        sequencer.seek(secs(2), false);
        assert_eq!(
            sequencer.set_rate(0.5),
            Some(seek(Some(secs(2)), 0.5, true))
        );
        assert_eq!(sequencer.prerolled(), Vec::new());
    }

    #[test]
    fn plays_and_pauses_only_when_it_changes() {
        let mut sequencer = ready();
        assert_eq!(sequencer.set_playing(true), None);
        assert!(!sequencer.can_step());
        assert_eq!(sequencer.set_playing(false), Some(Command::Pause));
        assert_eq!(sequencer.set_playing(false), None);
        assert!(sequencer.can_step());
        assert_eq!(sequencer.set_playing(true), Some(Command::Play));
    }

    #[test]
    fn refresh_at_seeks_only_when_paused_and_idle() {
        let mut opening = Sequencer::new(&VideoStart {
            playing: false,
            ..VideoStart::default()
        });
        assert_eq!(opening.refresh_at(secs(2)), None);
        assert_eq!(opening.prerolled(), [seek(Some(secs(2)), 1.0, true)]);

        let mut playing = ready();
        assert_eq!(playing.refresh_at(secs(2)), None);

        playing.set_playing(false);
        assert_eq!(
            playing.refresh_at(secs(2)),
            Some(seek(Some(secs(2)), 1.0, true))
        );
        // A seek is now under way, so another refresh is skipped.
        assert_eq!(playing.refresh_at(secs(3)), None);
        playing.prerolled();
        assert_eq!(
            playing.refresh_at(secs(3)),
            Some(seek(Some(secs(3)), 1.0, true))
        );
    }
}

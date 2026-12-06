//! MOCK PLAYBACK for Milestone 1: a wall-clock "player" that advances position over the real
//! `PlayQueue`, so the UI behaves as it will with the audio engine (replaced in Milestone 2).

use crate::player::{PlayQueue, RepeatMode};

/// What happened during a `tick`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickEvent {
    None,
    /// A new track started (or the same one restarted with repeat-one).
    TrackChanged,
    /// The queue ran out; playback stopped.
    Ended,
}

/// Going "previous" later than this restarts the current track instead.
const RESTART_THRESHOLD_SECS: f64 = 3.0;

pub struct MockPlayback {
    pub queue: PlayQueue<usize>,
    position: f64,
    playing: bool,
    durations: Vec<u32>,
}

impl MockPlayback {
    /// `durations[i]` is the length of catalogue track `i` in seconds.
    pub fn new(durations: Vec<u32>, seed: u64) -> Self {
        Self {
            queue: PlayQueue::new(seed),
            position: 0.0,
            playing: false,
            durations,
        }
    }

    pub fn current(&self) -> Option<usize> {
        self.queue.current().copied()
    }

    pub fn playing(&self) -> bool {
        self.playing
    }

    pub fn position(&self) -> f64 {
        self.position
    }

    pub fn duration(&self) -> f64 {
        self.current()
            .and_then(|i| self.durations.get(i))
            .map_or(0.0, |d| f64::from(*d))
    }

    /// Start a new queue (catalogue indices) at `start` and play.
    pub fn play_queue(&mut self, tracks: Vec<usize>, start: usize) {
        self.queue.replace(tracks, start);
        self.position = 0.0;
        self.playing = !self.queue.is_empty();
    }

    pub fn toggle_play(&mut self) {
        if self.current().is_some() {
            self.playing = !self.playing;
        }
    }

    pub fn seek(&mut self, seconds: f64) {
        self.position = seconds.clamp(0.0, self.duration());
    }

    /// Manual "next". Returns false at the end of the queue (repeat off).
    pub fn next(&mut self) -> bool {
        let moved = self.queue.advance(false).is_some();
        if moved {
            self.position = 0.0;
            self.playing = true;
        }
        moved
    }

    /// Manual "previous": restart if we are past the threshold, otherwise go back one track.
    /// Returns true when the track changed.
    pub fn previous(&mut self) -> bool {
        if self.position > RESTART_THRESHOLD_SECS {
            self.position = 0.0;
            return false;
        }
        let before = self.queue.position();
        self.queue.previous();
        self.position = 0.0;
        self.queue.position() != before
    }

    pub fn jump_to(&mut self, position: usize) -> bool {
        let changed = self.queue.jump_to(position).is_some();
        if changed {
            self.position = 0.0;
            self.playing = true;
        }
        changed
    }

    pub fn toggle_shuffle(&mut self) {
        let on = !self.queue.shuffle();
        self.queue.set_shuffle(on);
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        let next = self.queue.repeat().next();
        self.queue.set_repeat(next);
        next
    }

    /// Advance the clock by `dt` seconds.
    pub fn tick(&mut self, dt: f64) -> TickEvent {
        if !self.playing || self.current().is_none() {
            return TickEvent::None;
        }
        self.position += dt.max(0.0);
        if self.position < self.duration() {
            return TickEvent::None;
        }
        self.position = 0.0;
        if self.queue.advance(true).is_some() {
            TickEvent::TrackChanged
        } else {
            self.playing = false;
            TickEvent::Ended
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player() -> MockPlayback {
        let mut p = MockPlayback::new(vec![10, 20, 30], 7);
        p.play_queue(vec![0, 1, 2], 0);
        p
    }

    #[test]
    fn ticks_through_the_queue_and_stops() {
        let mut p = player();
        assert_eq!(p.tick(5.0), TickEvent::None);
        assert_eq!(p.tick(5.0), TickEvent::TrackChanged);
        assert_eq!(p.current(), Some(1));
        assert_eq!(p.tick(20.0), TickEvent::TrackChanged);
        assert_eq!(p.tick(30.0), TickEvent::Ended);
        assert!(!p.playing());
        assert_eq!(p.current(), Some(2));
    }

    #[test]
    fn paused_player_does_not_move() {
        let mut p = player();
        p.toggle_play();
        assert_eq!(p.tick(100.0), TickEvent::None);
        assert_eq!(p.position(), 0.0);
    }

    #[test]
    fn previous_restarts_after_threshold_and_seek_clamps() {
        let mut p = player();
        p.next();
        p.seek(15.0);
        assert!(!p.previous());
        assert_eq!(p.current(), Some(1));
        assert_eq!(p.position(), 0.0);
        assert!(p.previous());
        assert_eq!(p.current(), Some(0));
        p.seek(1_000.0);
        assert_eq!(p.position(), 10.0);
    }

    #[test]
    fn repeat_one_replays() {
        let mut p = player();
        assert_eq!(p.cycle_repeat(), RepeatMode::All);
        assert_eq!(p.cycle_repeat(), RepeatMode::One);
        assert_eq!(p.tick(10.0), TickEvent::TrackChanged);
        assert_eq!(p.current(), Some(0));
    }
}

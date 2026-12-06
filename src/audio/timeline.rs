//! Maps the callback's read position (frames since engine start) back to "which track, where".
//! The mixer reports a segment whenever the audio it writes stops being contiguous (new track,
//! seek, device change) and an end marker when the queue runs out. Pure logic, UI-thread side.

use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    /// Output-stream frame where this segment starts.
    pub at: u64,
    pub token: u64,
    /// Track position at `at`, seconds.
    pub offset_secs: f64,
    pub rate: u32,
}

/// What is audible right now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Now {
    pub token: Option<u64>,
    pub position_secs: f64,
    /// Everything that was queued has been played.
    pub ended: bool,
}

#[derive(Debug, Default)]
pub struct Timeline {
    segments: VecDeque<Segment>,
    end: Option<u64>,
}

impl Timeline {
    pub fn push_segment(&mut self, seg: Segment) {
        // A segment at or before the last one replaces it (e.g. two seeks before any audio).
        while self.segments.back().is_some_and(|s| s.at >= seg.at) {
            self.segments.pop_back();
        }
        // New audio is coming, so an earlier end marker no longer applies.
        self.end = None;
        self.segments.push_back(seg);
    }

    pub fn push_end(&mut self, at: u64) {
        self.end = Some(at);
    }

    pub fn now(&mut self, read_pos: u64) -> Now {
        while self.segments.len() > 1 && self.segments[1].at <= read_pos {
            self.segments.pop_front();
        }
        let ended = self.end.is_some_and(|e| read_pos >= e);
        match self.segments.front() {
            Some(s) if s.at <= read_pos || self.segments.len() == 1 => {
                let into = read_pos.saturating_sub(s.at) as f64 / f64::from(s.rate.max(1));
                let end_cap = self
                    .end
                    .map(|e| e.saturating_sub(s.at) as f64 / f64::from(s.rate.max(1)));
                let into = end_cap.map_or(into, |cap| into.min(cap));
                Now {
                    token: Some(s.token),
                    position_secs: s.offset_secs + into,
                    ended,
                }
            }
            _ => Now {
                token: None,
                position_secs: 0.0,
                ended,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(at: u64, token: u64, offset_secs: f64) -> Segment {
        Segment {
            at,
            token,
            offset_secs,
            rate: 100,
        }
    }

    #[test]
    fn follows_tracks_and_seeks() {
        let mut t = Timeline::default();
        assert_eq!(t.now(0).token, None);
        t.push_segment(seg(0, 1, 0.0));
        t.push_segment(seg(500, 1, 60.0)); // seek to 1:00
        t.push_segment(seg(800, 2, 0.0)); // next track
        let n = t.now(250);
        assert_eq!((n.token, n.position_secs), (Some(1), 2.5));
        let n = t.now(600);
        assert_eq!((n.token, n.position_secs), (Some(1), 61.0));
        let n = t.now(900);
        assert_eq!((n.token, n.position_secs, n.ended), (Some(2), 1.0, false));
    }

    #[test]
    fn reports_the_end_and_clears_it_on_new_audio() {
        let mut t = Timeline::default();
        t.push_segment(seg(0, 1, 0.0));
        t.push_end(300);
        assert!(!t.now(299).ended);
        let n = t.now(500);
        assert!(n.ended);
        assert_eq!(n.position_secs, 3.0);
        t.push_segment(seg(500, 3, 0.0));
        let n = t.now(510);
        assert_eq!((n.token, n.ended), (Some(3), false));
    }
}

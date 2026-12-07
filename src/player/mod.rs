//! Playback logic that does not depend on audio output: queue order, shuffle, repeat.

pub mod queue;

pub use queue::{PlayQueue, RepeatMode};

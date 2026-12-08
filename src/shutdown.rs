//! The process-wide "Neiro is closing" flag, and waiting for a thread only so long.
//!
//! Async work needs neither: ending the I/O runtime drops every task where it awaits. These are
//! for what cannot be dropped, our own threads and the blocking pool.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

static CLOSING: AtomicBool = AtomicBool::new(false);

/// From now on, work that only a longer session would profit from is not started.
pub fn begin() {
    CLOSING.store(true, Ordering::Relaxed);
}

pub fn closing() -> bool {
    CLOSING.load(Ordering::Relaxed)
}

/// Join `thread` if it ends within `limit`; else leave it to end with the process and return
/// `false`. A panic in it is logged.
pub fn join_within(thread: JoinHandle<()>, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    if thread.join().is_err() {
        tracing::warn!("a thread panicked");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn does_not_wait_for_a_stuck_thread() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let stuck = thread::spawn(move || {
            let _ = held.recv();
        });
        assert!(!join_within(stuck, Duration::from_millis(10)));
        drop(release);
        assert!(join_within(thread::spawn(|| {}), Duration::from_secs(5)));
    }
}

//! TEMPORARY diagnostics for the crackle heard when Plasma's volume applet opens. Delete this
//! module and its few call sites once the cause is found.
//!
//! The callback side ([`Probe`], and the counters `render` bumps) only touches atomics and reads
//! the monotonic clock: no allocation, locks, logging or I/O (CLAUDE.md constraint 3). A dedicated
//! thread prints through [`Reporter`] once a second.

use std::{
    sync::{
        Weak,
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(1);
/// No value yet, in the minimum counters.
const NONE: u64 = u64::MAX;

pub struct Diag {
    pub rate: AtomicU32,
    // Totals since the engine started.
    callbacks: AtomicU64,
    len_changes: AtomicU64,
    /// Callbacks that wrote any silence while a track should have been playing.
    pub short_callbacks: AtomicU64,
    pub short_frames: AtomicU64,
    /// The read position jumped over stale audio (seek, skip, load).
    pub flush_jumps: AtomicU64,
    /// The graph clock moved by more than the audio handed over since the previous callback.
    cycle_gaps: AtomicU64,
    missed_ns: AtomicU64,
    /// Two callbacks much closer together than one buffer.
    cycle_repeats: AtomicU64,
    /// cpal saw the graph recovering from an xrun.
    pub xrun_reports: AtomicU64,
    pub reroutes: AtomicU64,
    /// A dedicated wrote a position that does not follow the previous one of the same track.
    pub mixer_jumps: AtomicU64,
    // Since the previous report.
    len_min: AtomicU64,
    len_max: AtomicU64,
    /// Lowest ring fill in frames, seen on entry while audio was flowing.
    pub fill_min: AtomicU64,
    cycle_max_ns: AtomicU64,
    /// How much later after its graph cycle a callback ran than the best one so far.
    late_max_ns: AtomicU64,
    busy_max_ns: AtomicU64,
}

impl Default for Diag {
    fn default() -> Self {
        let zero = || AtomicU64::new(0);
        Self {
            rate: AtomicU32::new(48000),
            callbacks: zero(),
            len_changes: zero(),
            short_callbacks: zero(),
            short_frames: zero(),
            flush_jumps: zero(),
            cycle_gaps: zero(),
            missed_ns: zero(),
            cycle_repeats: zero(),
            xrun_reports: zero(),
            reroutes: zero(),
            mixer_jumps: zero(),
            len_min: AtomicU64::new(NONE),
            len_max: zero(),
            fill_min: AtomicU64::new(NONE),
            cycle_max_ns: zero(),
            late_max_ns: zero(),
            busy_max_ns: zero(),
        }
    }
}

/// What one callback remembers for the next. Owned by the callback.
pub struct Probe {
    rate: u32,
    origin: Instant,
    last_len: Option<usize>,
    /// Graph time and frame count of the previous callback.
    last_cycle: Option<(u64, u64)>,
    /// Smallest (own clock − graph clock) seen: the punctual callback.
    best_offset: i64,
}

impl Probe {
    pub fn new(rate: u32) -> Self {
        Self {
            rate: rate.max(1),
            origin: Instant::now(),
            last_len: None,
            last_cycle: None,
            best_offset: i64::MAX,
        }
    }

    /// Call on entry with `data.len()` and the graph's time of this cycle. Returns the entry time.
    pub fn begin(&mut self, diag: &Diag, len: usize, channels: usize, graph_ns: u64) -> Instant {
        let now = Instant::now();
        diag.callbacks.fetch_add(1, Relaxed);
        diag.len_min.fetch_min(len as u64, Relaxed);
        diag.len_max.fetch_max(len as u64, Relaxed);
        if self.last_len.replace(len).is_some_and(|last| last != len) {
            diag.len_changes.fetch_add(1, Relaxed);
        }

        let frames = (len / channels.max(1)) as u64;
        if let Some((last_ns, last_frames)) = self.last_cycle.replace((graph_ns, frames)) {
            let expected = last_frames * 1_000_000_000 / u64::from(self.rate);
            let delta = graph_ns.saturating_sub(last_ns);
            diag.cycle_max_ns.fetch_max(delta, Relaxed);
            if expected > 0 && delta > expected + expected / 2 {
                diag.cycle_gaps.fetch_add(1, Relaxed);
                diag.missed_ns.fetch_add(delta - expected, Relaxed);
            } else if delta < expected / 2 {
                diag.cycle_repeats.fetch_add(1, Relaxed);
            }
        }

        let offset = now.duration_since(self.origin).as_nanos() as i64 - graph_ns as i64;
        self.best_offset = self.best_offset.min(offset);
        diag.late_max_ns
            .fetch_max((offset - self.best_offset) as u64, Relaxed);
        now
    }

    /// Call on the way out with what [`Probe::begin`] returned.
    pub fn end(&self, diag: &Diag, entered: Instant) {
        diag.busy_max_ns
            .fetch_max(entered.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// Prints the counters.
pub struct Reporter {
    /// The totals that mean trouble, as last printed.
    seen: [u64; 9],
    #[cfg(target_os = "linux")]
    scheduling: Option<String>,
}

impl Reporter {
    pub fn start(shared: Weak<super::output::Shared>) {
        let result = thread::Builder::new()
            .name("neiro-diag".into())
            .spawn(move || {
                let mut reporter = Self {
                    seen: [0; 9],
                    #[cfg(target_os = "linux")]
                    scheduling: None,
                };
                loop {
                    thread::sleep(INTERVAL);
                    let Some(shared) = shared.upgrade() else {
                        break;
                    };
                    reporter.tick(
                        &shared.diag,
                        shared.active.load(Relaxed) && !shared.paused(),
                        shared.underruns.load(Relaxed),
                        shared.diag.rate.load(Relaxed),
                    );
                }
            });
        if let Err(err) = result {
            tracing::warn!(%err, "audio diagnostics unavailable");
        }
    }

    fn tick(&mut self, diag: &Diag, playing: bool, underruns: u64, rate: u32) {
        let load = |a: &AtomicU64| a.load(Relaxed);
        let trouble = [
            load(&diag.len_changes),
            load(&diag.short_callbacks),
            underruns,
            load(&diag.flush_jumps),
            load(&diag.cycle_gaps),
            load(&diag.cycle_repeats),
            load(&diag.xrun_reports),
            load(&diag.reroutes),
            load(&diag.mixer_jumps),
        ];
        let len_min = diag.len_min.swap(NONE, Relaxed);
        let len_max = diag.len_max.swap(0, Relaxed);
        let fill_min = diag.fill_min.swap(NONE, Relaxed);
        let ms = |ns: u64| ns as f64 / 1e6;
        let cycle_max = ms(diag.cycle_max_ns.swap(0, Relaxed));
        let late_max = ms(diag.late_max_ns.swap(0, Relaxed));
        let busy_max = ms(diag.busy_max_ns.swap(0, Relaxed));
        let changed = trouble != self.seen;
        if !changed && !playing {
            return;
        }
        self.seen = trouble;

        let len = match len_min {
            NONE => "no callbacks".to_owned(),
            min => format!("len {min}..{len_max} samples"),
        };
        let fill = match fill_min {
            NONE => "-".to_owned(),
            frames => format!(
                "{frames} frames ({} ms)",
                frames * 1000 / u64::from(rate.max(1))
            ),
        };
        let [
            len_changes,
            short,
            underruns,
            flushes,
            gaps,
            repeats,
            xruns,
            reroutes,
            mixer_jumps,
        ] = trouble;
        let line = format!(
            "audio diag: {len}, len changes {len_changes}, ring min {fill}, short callbacks \
             {short} ({} frames), underruns {underruns}, flush jumps {flushes}, cycle gaps {gaps} \
             ({:.1} ms missed), repeats {repeats}, max cycle {cycle_max:.1} ms, max late \
             {late_max:.1} ms, max busy {busy_max:.2} ms, xrun reports {xruns}, reroutes \
             {reroutes}, mixer jumps {mixer_jumps}, callbacks {}",
            load(&diag.short_frames),
            ms(load(&diag.missed_ns)),
            load(&diag.callbacks),
        );
        if changed {
            tracing::warn!("{line}");
        } else {
            tracing::info!("{line}");
        }
        #[cfg(target_os = "linux")]
        self.report_scheduling();
    }

    /// Say once (and again if it changes) how cpal's PipeWire callback thread is scheduled.
    #[cfg(target_os = "linux")]
    fn report_scheduling(&mut self) {
        let Some(found) = callback_scheduling() else {
            return;
        };
        if self.scheduling.as_ref() != Some(&found) {
            tracing::warn!("audio diag: callback thread pw_out is {found}");
            self.scheduling = Some(found);
        }
    }
}

#[cfg(target_os = "linux")]
fn callback_scheduling() -> Option<String> {
    std::fs::read_dir("/proc/self/task")
        .ok()?
        .flatten()
        .find(|task| {
            std::fs::read_to_string(task.path().join("comm")).is_ok_and(|c| c.trim() == "pw_out")
        })
        .and_then(|task| std::fs::read_to_string(task.path().join("stat")).ok())
        .and_then(|stat| scheduling(&stat))
}

/// The policy (field 41) and real-time priority (field 40) of a `/proc/…/stat` line.
#[cfg(target_os = "linux")]
fn scheduling(stat: &str) -> Option<String> {
    // The name in parentheses may hold spaces: count from after it (field 3 on).
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(37);
    let priority = fields.next()?;
    let policy = match fields.next()? {
        "0" => "SCHED_OTHER (NOT real-time)",
        "1" => "SCHED_FIFO",
        "2" => "SCHED_RR",
        _ => "another policy",
    };
    Some(format!("{policy}, rt priority {priority}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_counts_size_changes_and_skipped_cycles() {
        let diag = Diag::default();
        let mut probe = Probe::new(48_000);
        let period = 1_000_000_000 * 480 / 48_000;
        for (len, cycle) in [(960, 1), (960, 2), (960, 4), (480, 5), (480, 5)] {
            probe.begin(&diag, len, 2, cycle * period);
        }
        assert_eq!(diag.len_min.load(Relaxed), 480);
        assert_eq!(diag.len_max.load(Relaxed), 960);
        assert_eq!(diag.len_changes.load(Relaxed), 1);
        assert_eq!(diag.cycle_gaps.load(Relaxed), 1);
        assert_eq!(diag.missed_ns.load(Relaxed), period);
        assert_eq!(diag.cycle_repeats.load(Relaxed), 1);
    }

    #[test]
    fn reporting_resets_interval_peaks_but_preserves_totals() {
        let diag = Diag::default();
        let mut reporter = Reporter {
            seen: [0; 9],
            #[cfg(target_os = "linux")]
            scheduling: None,
        };
        let mut probe = Probe::new(48_000);
        probe.begin(&diag, 960, 2, 0);
        reporter.tick(&diag, false, 0, 48_000);
        assert_eq!(diag.len_min.load(Relaxed), NONE);
        assert_eq!(diag.len_max.load(Relaxed), 0);
        assert_eq!(diag.callbacks.load(Relaxed), 1);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn reads_policy_and_priority_from_stat() {
        let stat = format!("12 (a ) name) S{} 20 2 0", " 0".repeat(36));
        assert_eq!(
            scheduling(&stat).as_deref(),
            Some("SCHED_RR, rt priority 20")
        );
    }
}

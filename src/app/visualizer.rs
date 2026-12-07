//! The spectrum bars: the output's tap is analysed on a UI timer, only while the bars can be seen.
//! A transform of 2048 samples takes microseconds, so it does not hold up the UI.

use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::{
    audio::spectrum::{Analyzer, BANDS, Tap},
    ui::{AppState, AppWindow, PlayerState},
};

use super::Controller;

const FRAME: Duration = Duration::from_millis(33);

struct State {
    analyzer: Analyzer,
    /// `PlayerState.spectrum`: rows are changed in place, so the bars are not rebuilt.
    bars: Rc<VecModel<f32>>,
    last: Instant,
}

impl State {
    fn show(bars: &VecModel<f32>, levels: &[f32]) {
        for (row, &level) in levels.iter().enumerate() {
            if bars.row_data(row) != Some(level) {
                bars.set_row_data(row, level);
            }
        }
    }

    fn frame(&mut self) {
        let now = Instant::now();
        let levels = self.analyzer.step(now - self.last);
        Self::show(&self.bars, levels);
        self.last = now;
    }

    fn clear(&mut self) {
        self.analyzer.reset();
        Self::show(&self.bars, &[0.0; BANDS]);
        self.last = Instant::now();
    }
}

pub(super) struct Visualizer {
    state: Rc<RefCell<State>>,
    timer: Timer,
}

impl Visualizer {
    pub fn new(window: &AppWindow) -> Self {
        let bars = Rc::new(VecModel::from(vec![0.0; BANDS]));
        window
            .global::<PlayerState>()
            .set_spectrum(ModelRc::from(Rc::clone(&bars)));
        Self {
            state: Rc::new(RefCell::new(State {
                analyzer: Analyzer::new(),
                bars,
                last: Instant::now(),
            })),
            timer: Timer::default(),
        }
    }

    fn connect(&self, tap: Tap) {
        self.state.borrow_mut().analyzer.connect(tap);
    }

    /// Run while there is something to show: `watched` bars of `playing` music, or bars still
    /// falling after it stopped.
    fn update(&self, watched: bool, playing: bool) {
        let running = self.timer.running();
        if watched && playing {
            if !running {
                self.state.borrow_mut().clear();
                let state = Rc::clone(&self.state);
                self.timer.start(TimerMode::Repeated, FRAME, move || {
                    state.borrow_mut().frame();
                });
            }
        } else if running && (!watched || self.state.borrow().analyzer.is_silent()) {
            self.timer.stop();
            self.state.borrow_mut().clear();
        }
    }
}

impl Controller {
    pub(super) fn sync_visualizer(&self) {
        if let Some(tap) = self.player.engine.take_tap() {
            self.visualizer.connect(tap);
        }
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        let watched = app.get_visualizer()
            && app.get_now_playing_open()
            && !app.get_mini()
            && window.window().is_visible()
            && !window.window().is_minimized();
        let playing = self.player.is_playing();
        self.player.engine.set_tapping(watched && playing);
        self.visualizer.update(watched, playing);
    }
}

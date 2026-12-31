//! The browser session that playlists are changed with: its entry in Settings and its dialog.

use std::sync::Arc;

use slint::ComponentHandle;

#[cfg(target_os = "linux")]
use crate::{
    linux::browser::{self, Family},
    storage::UserDirs,
    ytm::YtMusic,
};
use crate::{
    ui::{BrowserError, BrowserState, BrowserStatus},
    ytm::{self, BrowserLink},
};

use super::{Controller, Msg};

/// Why no session was connected.
pub(super) type Failure = (BrowserError, String);

#[derive(Default)]
pub(super) struct BrowserFlow {
    /// The running import or paste; aborting it cancels it.
    task: Option<tokio::task::JoinHandle<()>>,
    /// Drops the answers of one that was cancelled.
    generation: u64,
}

#[cfg(target_os = "linux")]
fn import_failure(err: browser::Error) -> Failure {
    let kind = match err {
        browser::Error::NoProfile => BrowserError::NoProfile,
        browser::Error::NotSignedIn => BrowserError::NotSignedIn,
        browser::Error::Keyring => BrowserError::Keyring,
        browser::Error::Read(_) => BrowserError::Other,
    };
    (kind, err.to_string())
}

fn connect_failure(err: ytm::Error) -> Failure {
    let kind = match err {
        ytm::Error::BrowserCookie => BrowserError::NotACookie,
        _ => BrowserError::Other,
    };
    (kind, err.to_string())
}

#[cfg(target_os = "linux")]
async fn import(yt: Arc<YtMusic>, family: Family) -> Result<(), Failure> {
    let dirs = UserDirs::from_env().map_err(|e| (BrowserError::Other, e.to_string()))?;
    let found = browser::import(dirs, family)
        .await
        .map_err(import_failure)?;
    yt.connect_browser(&found.header, found.browser)
        .await
        .map_err(connect_failure)
}

impl Controller {
    fn set_browser_ui(&self, set: impl FnOnce(BrowserState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<BrowserState>());
        }
    }

    /// Show whether playlists can be changed.
    pub(super) fn show_browser_link(&self) {
        let (status, source) = match self.yt.browser_link() {
            BrowserLink::Missing => (BrowserStatus::Missing, String::new()),
            BrowserLink::Connected { source } => (BrowserStatus::Connected, source),
            BrowserLink::Expired => (BrowserStatus::Expired, String::new()),
        };
        self.set_browser_ui(|ui| {
            ui.set_status(status);
            ui.set_source(source.into());
        });
    }

    pub(super) fn open_browser_dialog(&mut self) {
        // The session is only of use to a signed-in account, and is deleted with it.
        if !self.yt.session().is_signed_in() {
            self.sign_in();
            return;
        }
        self.stop_connecting();
        self.set_browser_ui(|ui| {
            ui.set_error(BrowserError::None);
            ui.set_dialog_open(true);
        });
    }

    fn stop_connecting(&mut self) {
        if let Some(task) = self.browser.task.take() {
            task.abort();
        }
        self.browser.generation += 1;
        self.set_browser_ui(|ui| ui.set_busy(false));
    }

    pub(super) fn close_browser_dialog(&mut self) {
        self.stop_connecting();
        self.set_browser_ui(|ui| ui.set_dialog_open(false));
        self.show_browser_link();
    }

    fn connect_with(&mut self, work: impl Future<Output = Result<(), Failure>> + Send + 'static) {
        self.stop_connecting();
        self.set_browser_ui(|ui| {
            ui.set_error(BrowserError::None);
            ui.set_busy(true);
        });
        let (generation, tx) = (self.browser.generation, self.tx.clone());
        self.browser.task = Some(self.runtime.spawn(async move {
            let result = work.await;
            // The receiver only disappears when the app is closing.
            let _ = tx.send(Msg::BrowserConnected { generation, result });
        }));
    }

    /// `family` is the dialog's button: 0 Firefox, 1 Chrome and its relatives.
    #[cfg(target_os = "linux")]
    pub(super) fn read_browser(&mut self, family: i32) {
        let family = if family == 0 {
            Family::Firefox
        } else {
            Family::Chromium
        };
        self.connect_with(import(Arc::clone(&self.yt), family));
    }

    pub(super) fn use_cookie(&mut self, text: String) {
        let yt = Arc::clone(&self.yt);
        self.connect_with(
            async move { yt.connect_browser(&text, "").await.map_err(connect_failure) },
        );
    }

    pub(super) fn on_browser_connected(&mut self, generation: u64, result: Result<(), Failure>) {
        if generation != self.browser.generation {
            return;
        }
        self.browser.task = None;
        self.set_browser_ui(|ui| ui.set_busy(false));
        match result {
            Ok(()) => {
                self.set_browser_ui(|ui| ui.set_dialog_open(false));
                // What failed for want of a session can be tried again.
                self.clear_create_error();
            }
            Err((kind, detail)) => {
                tracing::warn!(?kind, %detail, "could not connect the browser session");
                self.set_browser_ui(|ui| {
                    ui.set_error(kind);
                    ui.set_error_detail(detail.into());
                });
            }
        }
        self.show_browser_link();
    }

    pub(super) fn disconnect_browser(&mut self) {
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            yt.disconnect_browser().await;
            Msg::BrowserDisconnected
        });
    }
}

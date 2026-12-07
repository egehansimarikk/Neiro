//! The self-update dialog: look for a release once a day, download, install, restart.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

use crate::{
    linux::{
        self,
        install::{self, InstallKind},
        update::{self, CHECK_EVERY, Outcome, Release, Updater},
    },
    storage::Store,
    ui::{UpdateError, UpdateStage, UpdateState},
};

use super::{Controller, Msg};

/// Database key.
const KEY: &str = "update";

/// When GitHub was last asked, and what it offered then.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Memory {
    checked_at: u64,
    release: Option<Release>,
}

#[derive(Default)]
pub(super) struct UpdateFlow {
    updater: Option<Arc<Updater>>,
    kind: Option<InstallKind>,
    release: Option<Release>,
    /// Downloading or installing.
    task: Option<tokio::task::JoinHandle<()>>,
    /// Restart once the window has closed.
    pub restart: bool,
}

impl UpdateFlow {
    pub fn new(updates_dir: PathBuf, exe: Option<PathBuf>) -> Self {
        let updater = exe.and_then(|exe| match Updater::new(updates_dir, exe) {
            Ok(updater) => Some(Arc::new(updater)),
            Err(err) => {
                tracing::warn!(%err, "updates are unavailable");
                None
            }
        });
        Self {
            updater,
            ..Self::default()
        }
    }
}

/// What the dialog shows when something goes wrong: kind, detail, command to run by hand.
pub(super) struct UpdateFailure {
    kind: UpdateError,
    detail: String,
    command: String,
}

impl From<linux::Error> for UpdateFailure {
    fn from(err: linux::Error) -> Self {
        let detail = err.to_string();
        let (kind, detail, command) = match err {
            linux::Error::Checksum => (UpdateError::Checksum, String::new(), String::new()),
            linux::Error::NotAuthorised { command } => {
                (UpdateError::Authorisation, String::new(), command)
            }
            linux::Error::Install { detail, command } => (UpdateError::Install, detail, command),
            _ => (UpdateError::Download, detail, String::new()),
        };
        Self {
            kind,
            detail,
            command,
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Find out how Neiro is installed and, at most once a day, whether there is something newer.
/// The boolean says whether to open the dialog: only for the answer of a fresh check.
async fn check(updater: Arc<Updater>, store: Option<Arc<Store>>) -> Msg {
    let kind = install::detect(updater.exe()).await;
    if kind == InstallKind::Managed {
        return Msg::UpdateChecked(kind, None, false);
    }
    // Without the database there is no telling when the last check was: do not ask GitHub.
    let Some(store) = store else {
        return Msg::UpdateChecked(kind, None, false);
    };
    let reading = Arc::clone(&store);
    let memory = tokio::task::spawn_blocking(move || reading.get::<Memory>(KEY))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or_default();
    let now = unix_now();
    if now.saturating_sub(memory.checked_at) < CHECK_EVERY.as_secs() {
        let known = memory.release.filter(Release::is_newer);
        return Msg::UpdateChecked(kind, known, false);
    }
    let found = updater.check(kind).await.unwrap_or_else(|err| {
        tracing::warn!(%err, "could not check for updates");
        None
    });
    let memory = Memory {
        checked_at: now,
        release: found.clone(),
    };
    let saved = tokio::task::spawn_blocking(move || store.put(KEY, &memory)).await;
    if let Ok(Err(err)) = saved {
        tracing::warn!(%err, "could not remember the update check");
    }
    Msg::UpdateChecked(kind, found, true)
}

impl Controller {
    fn set_update(&self, set: impl FnOnce(UpdateState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<UpdateState>());
        }
    }

    pub(super) fn start_update_check(&self, store: Option<Arc<Store>>) {
        self.set_update(|state| {
            state.set_current_version(update::running_version().to_string().into());
        });
        if let Some(updater) = &self.update.updater {
            self.spawn(check(Arc::clone(updater), store));
        }
    }

    pub(super) fn on_update_checked(
        &mut self,
        kind: InstallKind,
        release: Option<Release>,
        prompt: bool,
    ) {
        tracing::debug!(?kind, found = release.is_some(), "update check");
        self.update.kind = Some(kind);
        self.update.release = release;
        let found = self.update.release.as_ref();
        self.set_update(|state| {
            state.set_managed(kind == InstallKind::Managed);
            if let Some(release) = found {
                state.set_version(release.version.as_str().into());
                state.set_notes(release.notes.as_str().into());
                state.set_available(true);
                state.set_stage(UpdateStage::Available);
                state.set_dialog_open(prompt);
            }
        });
    }

    /// Reopen the dialog from Settings.
    pub(super) fn show_update(&self) {
        if self.update.release.is_some() {
            self.set_update(|state| state.set_dialog_open(true));
        }
    }

    pub(super) fn install_update(&mut self) {
        let (Some(updater), Some(kind), Some(release)) = (
            self.update.updater.clone(),
            self.update.kind,
            self.update.release.clone(),
        ) else {
            return;
        };
        if self.update.task.is_some() {
            return;
        }
        self.set_update(|state| {
            state.set_progress(0.0);
            state.set_stage(UpdateStage::Downloading);
        });
        let tx = self.tx.clone();
        self.update.task = Some(self.runtime.spawn(async move {
            let result = async {
                let progress = tx.clone();
                // The receiver only disappears when the app is closing.
                let file = updater
                    .download(&release, move |done| {
                        let _ = progress.send(Msg::UpdateProgress(done));
                    })
                    .await?;
                let _ = tx.send(Msg::UpdateInstalling);
                updater.install(kind, &file).await
            }
            .await;
            let _ = tx.send(Msg::UpdateDone(result.map_err(UpdateFailure::from)));
        }));
    }

    pub(super) fn on_update_progress(&self, done: f32) {
        self.set_update(|state| state.set_progress(done));
    }

    pub(super) fn on_update_installing(&self) {
        // The message may have been queued just before a "Cancel" stopped the task.
        if self.update.task.is_some() {
            self.set_update(|state| state.set_stage(UpdateStage::Installing));
        }
    }

    pub(super) fn on_update_done(&mut self, result: Result<Outcome, UpdateFailure>) {
        self.update.task = None;
        self.set_update(|state| match result {
            Ok(Outcome::Installed) => {
                state.set_stage(UpdateStage::Done);
                state.set_available(false);
                state.set_installed(true);
                state.set_dialog_open(true);
            }
            Ok(Outcome::Dismissed) => state.set_stage(UpdateStage::Available),
            Err(failure) => {
                tracing::warn!(kind = ?failure.kind, detail = %failure.detail, "update failed");
                state.set_error(failure.kind);
                state.set_error_detail(failure.detail.into());
                state.set_command(failure.command.into());
                state.set_stage(UpdateStage::Failed);
                state.set_dialog_open(true);
            }
        });
    }

    /// "Later", "Cancel" or "Close". An install waiting for authorisation cannot be cancelled.
    pub(super) fn dismiss_update(&mut self) {
        let Some(window) = self.window() else { return };
        let state = window.global::<UpdateState>();
        match state.get_stage() {
            UpdateStage::Installing => return,
            UpdateStage::Downloading => {
                if let Some(task) = self.update.task.take() {
                    task.abort();
                }
                state.set_stage(UpdateStage::Available);
            }
            UpdateStage::Failed => state.set_stage(UpdateStage::Available),
            UpdateStage::Available | UpdateStage::Done => {}
        }
        state.set_dialog_open(false);
    }

    pub(super) fn restart_to_update(&mut self) {
        self.update.restart = true;
        if let Err(err) = slint::quit_event_loop() {
            tracing::warn!(%err, "could not quit to restart");
        }
    }
}

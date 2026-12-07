//! The self-updater: look for a release once a day or when asked, download, install, restart.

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
    ui::{NoticeKind, UpdateCheck, UpdateError, UpdateStage, UpdateState},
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

/// Who asked for a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Every start: GitHub is only asked if a day has passed since the last time.
    Automatic,
    /// The button in Settings.
    Button,
    /// `--check-update`.
    CommandLine,
}

/// What a check found out.
pub(super) struct Checked {
    kind: InstallKind,
    trigger: Trigger,
    /// The newer release if there is one, or why GitHub could not tell.
    result: Result<Option<Release>, String>,
    /// GitHub was asked just now, rather than remembered.
    fresh: bool,
}

#[derive(Default)]
pub(super) struct UpdateFlow {
    updater: Option<Arc<Updater>>,
    /// Where the last check is remembered.
    store: Option<Arc<Store>>,
    checking: bool,
    kind: Option<InstallKind>,
    release: Option<Release>,
    /// Downloading or installing.
    task: Option<tokio::task::JoinHandle<()>>,
    /// Restart once the window has closed.
    pub restart: bool,
}

impl UpdateFlow {
    pub fn new(updates_dir: PathBuf, exe: Option<PathBuf>, store: Option<Arc<Store>>) -> Self {
        let updater = exe.and_then(|exe| match Updater::new(updates_dir, exe) {
            Ok(updater) => Some(Arc::new(updater)),
            Err(err) => {
                tracing::warn!(%err, "updates are unavailable");
                None
            }
        });
        Self {
            updater,
            store,
            ..Self::default()
        }
    }

    /// Let go of the database, so a restarted Neiro finds it free.
    pub fn close(&mut self) {
        self.store = None;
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

/// Find out how Neiro is installed and whether there is something newer. An automatic check asks
/// GitHub at most once a day; a manual one always does.
async fn check(updater: Arc<Updater>, store: Option<Arc<Store>>, trigger: Trigger) -> Msg {
    let kind = install::detect(updater.exe()).await;
    let done = |result, fresh| {
        Msg::UpdateChecked(Checked {
            kind,
            trigger,
            result,
            fresh,
        })
    };
    if kind == InstallKind::Managed {
        return done(Ok(None), false);
    }
    let now = unix_now();
    if trigger == Trigger::Automatic {
        // Without the database there is no telling when the last check was: do not ask GitHub.
        let Some(reading) = store.clone() else {
            return done(Ok(None), false);
        };
        let memory = tokio::task::spawn_blocking(move || reading.get::<Memory>(KEY))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
            .unwrap_or_default();
        if now.saturating_sub(memory.checked_at) < CHECK_EVERY.as_secs() {
            let known = memory.release.filter(Release::is_newer);
            return done(Ok(known), false);
        }
    }
    let result = updater.check(kind).await.map_err(|err| {
        tracing::warn!(%err, "could not check for updates");
        match err {
            // The address is always the same and would crowd out the reason.
            linux::Error::Network(err) => linux::Error::Network(err.without_url()).to_string(),
            err => err.to_string(),
        }
    });
    // A failed automatic check still counts as today's. A failed manual one changes nothing.
    if let Some(store) = store
        && (result.is_ok() || trigger == Trigger::Automatic)
    {
        let memory = Memory {
            checked_at: now,
            release: result.clone().ok().flatten(),
        };
        let saved = tokio::task::spawn_blocking(move || store.put(KEY, &memory)).await;
        if let Ok(Err(err)) = saved {
            tracing::warn!(%err, "could not remember the update check");
        }
    }
    done(result, true)
}

impl Controller {
    fn set_update(&self, set: impl FnOnce(UpdateState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<UpdateState>());
        }
    }

    pub(super) fn start_update_check(&mut self, trigger: Trigger) {
        self.set_update(|state| {
            state.set_current_version(update::running_version().to_string().into());
        });
        self.check_for_update(trigger);
    }

    /// Does nothing while a check or an update is already under way.
    pub(super) fn check_for_update(&mut self, trigger: Trigger) {
        let installed = self
            .window()
            .is_some_and(|w| w.global::<UpdateState>().get_installed());
        if self.update.checking || self.update.task.is_some() || installed {
            return;
        }
        let Some(updater) = self.update.updater.clone() else {
            if trigger != Trigger::Automatic {
                self.set_update(|state| state.set_check(UpdateCheck::Unavailable));
            }
            if trigger == Trigger::CommandLine {
                self.notice(NoticeKind::UpdateUnavailable, "", "");
            }
            return;
        };
        self.update.checking = true;
        self.set_update(|state| state.set_check(UpdateCheck::Checking));
        self.spawn(check(updater, self.update.store.clone(), trigger));
    }

    pub(super) fn on_update_checked(&mut self, checked: Checked) {
        let Checked {
            kind,
            trigger,
            result,
            fresh,
        } = checked;
        tracing::debug!(?kind, ?trigger, ?result, "update check");
        self.update.checking = false;
        self.update.kind = Some(kind);
        let managed = kind == InstallKind::Managed;
        let manual = trigger != Trigger::Automatic;
        let (status, detail) = match &result {
            Err(err) if manual => (UpdateCheck::Failed, err.as_str()),
            Ok(None) if manual && !managed => (UpdateCheck::UpToDate, ""),
            _ => (UpdateCheck::Idle, ""),
        };
        // A failed check says nothing about the release already on offer.
        if let Ok(release) = &result {
            self.update.release.clone_from(release);
        }
        let found = self.update.release.as_ref();
        self.set_update(|state| {
            state.set_managed(managed);
            state.set_check(status);
            state.set_check_detail(detail.into());
            state.set_available(found.is_some());
            if let Some(release) = found {
                state.set_version(release.version.as_str().into());
                state.set_notes(release.notes.as_str().into());
                state.set_stage(UpdateStage::Available);
                // Only the answer of a fresh check opens the dialog by itself.
                if fresh && result.is_ok() {
                    state.set_dialog_open(true);
                }
            }
        });
        if trigger != Trigger::CommandLine {
            return;
        }
        match status {
            UpdateCheck::UpToDate => {
                tracing::info!("you are on the latest version");
                self.notice(NoticeKind::UpdateLatest, "", "");
            }
            UpdateCheck::Failed => self.notice(NoticeKind::UpdateCheckFailed, "", detail),
            _ if managed => {
                tracing::info!("updates are managed by your package manager");
                self.notice(NoticeKind::UpdateManaged, "", "");
            }
            _ => {}
        }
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
